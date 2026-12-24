# 第 10 章：记录删除、页面重平衡与 Freelist 复用

> **运行版本**　章末独立实验使用 `ch10`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

在第 9 章中，我们让 Table B+Tree 学会了“向外生长”：当叶子页装不下新记录时，按字节权重进行 2-way 甚至 3-way 分裂；当内部节点放不下新分隔键时，向上逐层分裂，最终通过把 `root_page` 改写为 `0x05` 内部页来实现树高增长。

但数据库不是只写不删的日志追加器。一旦用户执行 `DELETE FROM t WHERE ...` 或 `DROP TABLE t;`，树就必须具备**“向内收缩”**与**“物理页回收复用”**的能力。如果删除只做最朴素的“从页内 Cell 指针数组里 `remove()` 掉一项”，那么不出几轮业务删改，数据库文件就会出现大量僵尸空页、悬空溢出链、永远只增不减的文件体积，更致命的是——官方 `sqlite3` 的 `PRAGMA integrity_check;` 会直接判定文件损坏。

本章将沿着 10 步渐进式路径，完整实现：
1. SQLite 官方 Freelist（Trunk / Leaf 链表）空闲页分配与回收器（`src/storage/freelist.rs`）；
2. 溢出页链表安全回收 `free_overflow_chain`（`src/storage/overflow.rs`）；
3. Table B+Tree 删除、叶/内部子节点重平衡、**Page 1 虚根和独立的收缩容量检查**、根页收缩以及 `DROP TABLE` 全树回收 `free_table_btree`（`src/storage/btree/balance.rs`）；
4. 对标 `std::collections::BTreeMap`、强制触发 `tree_height >= 3` 并全量清空收缩回 `height == 1` 的确定性属性测试（`tests/btree_proptest.rs`）。

完成本章后，整个 **M2 可写存储引擎里程碑** 将正式收官。

---

## 10.1 观察官方 `sqlite3`：删除与 `DROP TABLE` 的物理足迹

在写一行 Rust 代码之前，先用本机官方 `sqlite3` 做一个小实验，看看删除数据与删除整张表之后，SQLite 文件头和页分布究竟发生了什么变化。

```bash
lab=$(mktemp -d)
db="$lab/del_demo.db"
sqlite3 "$db" <<'SQL'
CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT);
WITH RECURSIVE cnt(x) AS (
  SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 30
)
INSERT INTO items SELECT x, printf('%.*c', 2200, 'A') FROM cnt;
PRAGMA page_count;
PRAGMA freelist_count;
DELETE FROM items WHERE id <= 25;
PRAGMA page_count;
PRAGMA freelist_count;
PRAGMA integrity_check;
SQL
```

<!-- measured:10 -->

**本机实测**　第 10.1 节的删除实验。依次为删除前后的总页数、空闲页数和最终完整性检查。

```text
32
0
32
25
ok
```

<!-- end:10 -->

观察输出结果，你会立刻发现三个关键事实：

1. **文件不会自动截断**：删除 25 条各 2200 字节的大记录后，`PRAGMA page_count;` 依然维持原样（本机 32 页），但 `PRAGMA freelist_count;` 从 `0` 猛增到了 `25`。这是因为在默认的 `auto_vacuum = NONE` 模式下，SQLite 不会调用 `ftruncate()` 搬移尾部页，而是把不再使用的物理页全部挂到 **Freelist** 上，供后续 `INSERT` 或 `CREATE TABLE` 原地复用。
2. **文件头偏移 32..40 记录 Freelist 入口**：第 2 章解析的 100 字节 Database Header 中，偏移 `32..36` 是 `first_freelist_trunk`（首个 Trunk 页号，无空闲页时为 `0`），偏移 `36..40` 是 `total_freelist_pages`（空闲页总数，含 Trunk 页本身和所有 Leaf 页）。
3. **不允许孤儿页，也不允许非根 0-cell 内部页**：如果在 `DROP TABLE` 时只删掉了 `sqlite_schema` 里那一行记录，而忘记把表的所有数据页挂进 Freelist，官方 `sqlite3` 执行 `PRAGMA integrity_check;` 时会立刻报错：

```text
*** in database main ***
Page 2: never used
```

这就是 `mini-sqlite` 在开发早期踩过的真实 P0 级缺陷之一。如果某个物理页既不属于 `sqlite_schema`，也不属于任何存活的表/索引 B-Tree，又不在 Freelist 链表中，SQLite 的一致性校验器就会将其标记为 `never used` 孤儿页。

---

## 10.2 最简删除原型为什么会翻车？

设想我们写一个“教科书最简版”的 B+Tree 删除函数：
- 沿着内部节点向下查找 `target`；
- 到达叶子页后二分找到 `target`，从 `entries` 中 `remove(pos)`，重新压缩写回叶子页；
- 完事返回 `Ok(true)`。

这个 20 行的实现在只删一两条短记录的单元测试里看起来完美无缺，但在真实负载下会连续撞上**四堵高墙**：

| 缺陷编号 | 触发场景 | 造成的物理后果 | `PRAGMA integrity_check` 表现 |
| :--- | :--- | :--- | :--- |
| **墙 1：溢出链泄漏** | 删除一条 > 4061B 的记录 | 叶子页 Cell 没了，但挂在它后面的 Overflow Page 链成了孤儿页 | `Page N: never used` |
| **墙 2：空叶页与 0-cell 非根内部页** | 连续删除某子树的全部记录 | 叶子页变空，若直接释放导致其父内部页 `cell_count == 0` | SQLite 禁止非根内部页退化为 0-cell 透传节点 |
| **墙 3：Page 1 容量陷阱** | `sqlite_schema` 所在根页 `Page 1` 仅剩 2 个子页且尝试合并收缩 | 子页 Cell 与槽位可能只能装入普通页的 4088B，不能装入 Page 1 的 3988B；强行收缩将超容量 | 正确做法是保留 Page 1 零 Cell 虚根，完整性检查仍应为 ok |
| **墙 4：树高只增不减** | 插满 1000 行使树高升至 3，再全部删空 | 根节点 `0x05` 仍指向唯一空子页，查询和空间双重浪费 | 树高停留在 2 或 3，Freelist 回收页数少于 `page_count - 2` |

要同时推倒这四堵墙，我们必须先打造一块可靠的底层基石——**SQLite 兼容的 Freelist 空闲页管理器**。

---

## 10.3 SQLite Freelist 二进制格式与 Trunk/Leaf 分配器

SQLite 没有使用单独的位图页（Bitmap Page）来管理空闲页，而是用一种零额外元数据开销的**两级链表（Trunk + Leaf）**把空闲页自身组织起来：

```text
Database Header (Page 1, bytes 32..40)
  first_freelist_trunk = Page 15
  total_freelist_pages = 5
                 │
                 ▼
┌───────────────────────────────────────────────────────────┐
│ Freelist Trunk Page (Page 15, 4096 bytes)                 │
├──────────────────────┬──────────────────────┬─────────────┤
│ Bytes 0..4 (u32 BE)  │ Bytes 4..8 (u32 BE)  │ Bytes 8..   │
│ next_trunk = 0       │ leaf_count = 4       │ [12, 9, 7, 4│
└──────────────────────┴──────────────────────┴─────────────┘
                                                 │  │  │  │
                                                 ▼  ▼  ▼  ▼
                                            Freelist Leaf Pages
                                            (内容任意，分配时清零)
```

每个 4096 字节的 Freelist Trunk Page 布局极其简洁：
- `0..4` 字节：大端 `u32`，指向下一个 Trunk 页的页号（`0` 表示这是最后一个 Trunk 页）；
- `4..8` 字节：大端 `u32`，当前 Trunk 页内存储的 Leaf 页号数组长度 `L`；
- `8 .. 8 + 4*L` 字节：`L` 个大端 `u32` 页号，每个都指向一个完全空闲的 **Freelist Leaf Page**。

一页物理上最多可放 `(4096 - 8) / 4 = 1022` 个 Leaf 指针。官方 SQLite 习惯在达到 1022 前预留少量槽位，在 `src/storage/freelist.rs` 中我们将单 Trunk 上限设为 `MAX_FREELIST_LEAVES_PER_TRUNK = 1016`（读取校验时仍允许合法的官方上限 `1022`）。

### 分配与回收的 LIFO 状态机

Freelist 的操作天然是一个**栈（LIFO）**：

- **`allocate_page(tx)`**：
  1. 若 `header.first_freelist_trunk` 为 `None`，调用 `tx.extend_new_page()` 向文件末尾追加新页；
  2. 若存在 Trunk 页且 `leaf_count > 0`，从数组末尾弹出最后一个 `leaf_id`，将 `leaf_count` 减 1、清零该槽位、`total_freelist_pages -= 1`，然后把 `leaf_id` 整页清零后返回；
  3. 若 Trunk 页的 `leaf_count == 0`，说明该 Trunk 本身已经没有下属 Leaf 了——直接把 `header.first_freelist_trunk` 推进到 `next_trunk`，`total_freelist_pages -= 1`，把**这个空 Trunk 页自己**清零后返回！
- **`free_page(tx, page_id)`**：
  1. 绝不允许释放 `Page 1`（`page_id.is_root_page()` 直接报错）；
  2. 若当前表头 Trunk 存在且 `leaf_count < 1016`，直接把 `page_id` 追加到该 Trunk 的槽位数组末尾，`leaf_count += 1`，`total_freelist_pages += 1`；
  3. 若当前没有 Trunk 或表头 Trunk 已满，就把 `page_id` **晋升为新的表头 Trunk**，其 `next_trunk` 指向旧表头，`leaf_count = 0`，更新文件头即可。

以下是 `src/storage/freelist.rs` 的完整实现：

```rust
use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::pager::{PageReader, PageWriter};
use crate::types::PageId;

/// Maximum leaf page pointers stored per 4096-byte freelist trunk page.
/// `(4096 - 8) / 4 = 1022` physically fits; SQLite conventionally caps slightly below max.
pub const MAX_FREELIST_LEAVES_PER_TRUNK: usize = 1016;

/// Allocate a clean zeroed page, reusing a page from the SQLite Freelist if available,
/// or extending the end of the database file otherwise.
pub fn allocate_page(tx: &mut impl PageWriter) -> Result<PageId> {
    let Some(trunk_id) = tx.header().first_freelist_trunk else {
        return tx.extend_new_page();
    };

    if tx.header().total_freelist_pages == 0 {
        return Err(Error::Corrupt(
            "header has non-zero first_freelist_trunk but total_freelist_pages == 0".into(),
        ));
    }

    let trunk_arc = tx.read_page(trunk_id)?;
    let next_trunk = PageId::from_be_bytes_opt([trunk_arc[0], trunk_arc[1], trunk_arc[2], trunk_arc[3]]);
    let leaf_count = u32::from_be_bytes([trunk_arc[4], trunk_arc[5], trunk_arc[6], trunk_arc[7]]);

    let max_leaves = (PAGE_SIZE - 8) / 4;
    if (leaf_count as usize) > max_leaves {
        return Err(Error::Corrupt(format!(
            "freelist trunk {trunk_id} declares {leaf_count} leaves (max {max_leaves})"
        )));
    }

    if leaf_count > 0 {
        let slot_offset = 8 + ((leaf_count - 1) as usize) * 4;
        let raw_leaf = u32::from_be_bytes([
            trunk_arc[slot_offset], trunk_arc[slot_offset + 1],
            trunk_arc[slot_offset + 2], trunk_arc[slot_offset + 3],
        ]);
        let leaf_id = PageId::try_from_u32(raw_leaf, "freelist leaf pointer")?;
        if leaf_id.is_root_page() || leaf_id.get() > tx.page_count() {
            return Err(Error::Corrupt(format!("invalid freelist leaf page pointer {leaf_id}")));
        }

        let mut updated_trunk: PageBuf = *trunk_arc;
        updated_trunk[4..8].copy_from_slice(&(leaf_count - 1).to_be_bytes());
        updated_trunk[slot_offset..slot_offset + 4].fill(0);
        tx.write_page(trunk_id, updated_trunk)?;
        tx.header_mut().total_freelist_pages -= 1;

        tx.write_page(leaf_id, [0u8; PAGE_SIZE])?;
        Ok(leaf_id)
    } else {
        tx.header_mut().first_freelist_trunk = next_trunk;
        tx.header_mut().total_freelist_pages -= 1;
        tx.write_page(trunk_id, [0u8; PAGE_SIZE])?;
        Ok(trunk_id)
    }
}

/// Return an unused page (`page_id >= 2`) back to the SQLite Freelist.
pub fn free_page(tx: &mut impl PageWriter, page_id: PageId) -> Result<()> {
    if page_id.is_root_page() {
        return Err(Error::Corrupt("cannot put Page 1 onto the freelist".into()));
    }

    if let Some(trunk_id) = tx.header().first_freelist_trunk {
        let trunk_arc = tx.read_page(trunk_id)?;
        let leaf_count = u32::from_be_bytes([trunk_arc[4], trunk_arc[5], trunk_arc[6], trunk_arc[7]]);
        if (leaf_count as usize) < MAX_FREELIST_LEAVES_PER_TRUNK {
            let mut updated_trunk: PageBuf = *trunk_arc;
            let slot_offset = 8 + (leaf_count as usize) * 4;
            updated_trunk[4..8].copy_from_slice(&(leaf_count + 1).to_be_bytes());
            updated_trunk[slot_offset..slot_offset + 4]
                .copy_from_slice(&page_id.get().to_be_bytes());
            tx.write_page(trunk_id, updated_trunk)?;
            tx.header_mut().total_freelist_pages += 1;
            return Ok(());
        }
    }

    // Either no trunk exists or the current trunk is full: promote `page_id` into the new trunk head.
    let prev_trunk = tx.header().first_freelist_trunk;
    let mut new_trunk = [0u8; PAGE_SIZE];
    new_trunk[0..4].copy_from_slice(&PageId::opt_to_be_bytes(prev_trunk));
    new_trunk[4..8].copy_from_slice(&0u32.to_be_bytes());
    tx.write_page(page_id, new_trunk)?;
    tx.header_mut().first_freelist_trunk = Some(page_id);
    tx.header_mut().total_freelist_pages += 1;
    Ok(())
}
```

此外，为了在测试与一致性检查中验证 Freelist 绝无成环、重复释放或计数漂移，`src/storage/freelist.rs` 还提供了 `collect_freelist_pages(reader: &impl PageReader) -> Result<Vec<PageId>>`：它一边遍历 Trunk 链和所有 Leaf 槽位，一边用 `HashSet<PageId>` 检查重复页与越界页号，最后严格断言 `pages.len() == reader.header().total_freelist_pages as usize`。

---

## 10.4 安全回收溢出链：`free_overflow_chain`

在删除任意一条叶子记录（或者在第 9 章的 `replace_existing = true` 覆盖更新旧记录）之前，如果该 Cell 带有溢出页指针 `first_overflow: Option<PageId>`，必须先把整条溢出链归还 Freelist。

但磁盘上的链表指针不可信——如果文件被恶意篡改，导致 `Page 7 -> Page 8 -> Page 7` 形成死循环，或者指向了 `Page 1`，盲目递归/循环释放会引发死循环或破坏数据库文件头。因此在 `src/storage/overflow.rs` 中，`free_overflow_chain` 内置了三重防线：

```rust
/// Free an entire overflow page chain back to the Freelist, guarding against cycles.
pub fn free_overflow_chain(tx: &mut impl PageWriter, first_overflow: Option<PageId>) -> Result<()> {
    let mut visited = HashSet::new();
    let max_pages = tx.page_count() as usize;
    let mut cur = first_overflow;

    while let Some(pid) = cur {
        if pid.is_root_page() {
            return Err(Error::Corrupt("overflow chain points to Page 1".into()));
        }
        if !visited.insert(pid) || visited.len() > max_pages {
            return Err(Error::Corrupt(format!(
                "cycle detected while freeing overflow chain at {pid}"
            )));
        }
        let page = tx.read_page(pid)?;
        let next = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
        free_page(tx, pid)?;
        cur = next;
    }
    Ok(())
}
```

注意这里的执行顺序：**必须先 `read_page(pid)` 提取出 `next` 指针，再调用 `free_page(tx, pid)`**！因为如果 `pid` 恰好被晋升为新的 Freelist Trunk 头，它的 `0..4` 字节会被立刻覆盖成 `prev_trunk`——如果先 `free_page` 再读 `next`，就会顺着 Freelist 链表把整个空闲页池错误地二次释放！

---

## 10.5 Table B+Tree 删除与根页收缩全貌

有了 `free_page` 与 `free_overflow_chain` 之后，来看 `src/storage/btree/balance.rs` 中 `table_btree_delete` 与 `delete_recursive` 的核心骨架：

```rust
/// Delete `target` from the Table B+Tree rooted at `root_page`, freeing any overflow chain,
/// coalescing empty/underfull sibling pages back to the Freelist, and collapsing an empty root.
///
/// Returns `Ok(true)` if the row existed and was deleted, or `Ok(false)` if not found.
pub fn table_btree_delete(
    tx: &mut impl PageWriter,
    root_page: PageId,
    target: RowId,
) -> Result<bool> {
    let deleted = delete_recursive(tx, root_page, target, 0)?;
    if !deleted {
        return Ok(false);
    }

    // Check if `root_page` is an interior node that shrank to 0 cells (only `right_most_child` left)
    // and can collapse its sole child back into `root_page` (shrinking tree height!).
    let root_buf = tx.read_page(root_page)?;
    let root_view = parse_table_page(root_page, &root_buf)?;
    if root_view.page_type() == BtreePageType::TableInterior && root_view.cell_count() == 0 {
        let sole_child = root_view.right_most_child().unwrap();
        let child_buf = tx.read_page(sole_child)?;
        let child_view = parse_table_page(sole_child, &child_buf)?;

        let mut raw_cells: Vec<Bytes> = Vec::with_capacity(child_view.cell_count() as usize);
        for i in 0..child_view.cell_count() {
            let slice = child_view.cell_slice_from_offset(i)?;
            let raw = match child_view.page_type() {
                BtreePageType::TableLeaf => TableLeafCellRef::parse(slice)?.raw_cell,
                BtreePageType::TableInterior => TableInteriorCellRef::parse(slice)?.raw_cell,
                _ => unreachable!(),
            };
            raw_cells.push(Bytes::copy_from_slice(raw));
        }

        if cells_fit_in_page(root_page, child_view.page_type(), &raw_cells) {
            write_compacted_with_page1_guard(
                tx,
                root_page,
                child_view.page_type(),
                child_view.right_most_child(),
                &raw_cells,
            )?;
            free_page(tx, sole_child)?;
        }
    }

    Ok(true)
}
```

这里的**根页原地收缩（Root Height Shrink）**和第 9 章的根页下沉分裂是完美的镜像对称：
- 为保持当前引擎普通删除时的 catalog rootpage 号稳定，先判断唯一子页的所有 Cell 能否装入根页；若能放下，把子页的页型、Cell 和最右子指针复制回 root_page 并释放子页，否则不强行收缩。Page 1 容量特殊而保留唯一非空子页的虚根是合法状态。
- 如果 `root_page == PageId::ROOT`（Page 1），`write_compacted_with_page1_guard` 会自动把最新的 100 字节数据库文件头拼装在 Page 1 开头。

再看递归下降过程 `delete_recursive`：

```rust
fn delete_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    target: RowId,
    depth: usize,
) -> Result<bool> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Table B-Tree exceeded MAX_BTREE_DEPTH on delete".into(),
        ));
    }

    let page_arc = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut entries: Vec<(RowId, Bytes, Option<PageId>)> =
                Vec::with_capacity(view.cell_count() as usize);
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                entries.push((
                    c.rowid,
                    Bytes::copy_from_slice(c.raw_cell),
                    c.first_overflow,
                ));
            }
            let Ok(pos) = entries.binary_search_by_key(&target, |(r, _, _)| *r) else {
                return Ok(false);
            };
            let (_, _, old_ovf) = entries.remove(pos);
            free_overflow_chain(tx, old_ovf)?;

            let remaining: Vec<Bytes> = entries.into_iter().map(|(_, b, _)| b).collect();
            write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::TableLeaf,
                None,
                &remaining,
            )?;
            Ok(true)
        }

        BtreePageType::TableInterior => {
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 1);
            let mut keys = Vec::with_capacity(count);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
                keys.push(c.key);
            }
            children.push(view.right_most_child().unwrap());

            let child_idx = keys.partition_point(|&k| k < target);
            let child_pid = children[child_idx];
            if !delete_recursive(tx, child_pid, target, depth + 1)? {
                return Ok(false);
            }

            // Rebalance `child_pid` if it became empty or underfull (< 35% full).
            rebalance_table_child(tx, &mut children, &mut keys, child_idx)?;

            let int_cells: Vec<Bytes> = children[..keys.len()]
                .iter()
                .zip(keys.iter())
                .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                .collect();
            let rmc = *children.last().unwrap();
            write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::TableInterior,
                Some(rmc),
                &int_cells,
            )?;
            Ok(true)
        }
        _ => unreachable!(),
    }
}
```

`rebalance_table_child` 既处理叶子子页的合并，也处理非根内部子页缩成 0-cell 时的合并/重分配。

---

## 10.6 核心攻防：叶合并、Page 1 虚根与非根内部页平衡

在 `rebalance_table_child` 中，我们分两大分支处理被删除后的子页 `children[child_idx]`：

### 分支一：子页是 `TableLeaf`（在普通页容量内合并）

什么时候需要重平衡一个叶子子页？当它**完全为空**，或者占用字节数低于 `PAGE_SIZE / 3`（约 33.3%）时。我们先挑选一个相邻兄弟页 `(left_idx, right_idx)`（优先左兄弟，若自己是最左子页则选右兄弟），把两页的 Cell 拼到 `merged` 中。

旧版曾错误地要求“Page 1 最后两个子页合并后必须立刻收缩进 Page 1”，于是阻止能在普通页完成的合并，再尝试把幸存记录拆成两个非空叶。若只剩一条超大目录 Cell，根本无法拆分；旧做法可能使空叶残留，才是真正的格式问题。

**合法特殊形态**：普通非根空页不合法，但 Page 1 是例外的虚根：它可以是 ncell=0 的内部页，`right_most_child` 指向唯一非空普通子页。若幸存 Cell 与槽位合计占 4040B，普通叶内容区 4088B 可放下，Page 1 内容区仅 3988B 装不下，这是合法虚根，并非损坏。

现在将两个操作分开：先以幸存的普通子页容量检查并合并，以便释放一个子页；最后由 `table_btree_delete` 判断是否能将唯一子页复制回 Page 1，不能放下就保留虚根。若普通子页已为空且合并却失败，则显式报告 Corrupt，而不把坏状态当成功。对未空、尚不能合并的稀疏叶，当前实现不强制重分配。

来看 `src/storage/btree/balance.rs` 当前的 `TableLeaf` 分支：

```rust
        BtreePageType::TableLeaf => {
            let child_cells = extract_leaf_raw_cells(&child_view)?;
            let used = required_page_bytes(child_pid, BtreePageType::TableLeaf, &child_cells);
            if !child_cells.is_empty() && used >= PAGE_SIZE / 3 {
                return Ok(());
            }

            // Pick an adjacent sibling to attempt merging (`left_idx, right_idx`).
            let (left_idx, right_idx) = if child_idx > 0 {
                (child_idx - 1, child_idx)
            } else if children.len() >= 2 {
                (0, 1)
            } else {
                return Ok(());
            };

            let left_pid = children[left_idx];
            let right_pid = children[right_idx];
            let left_buf = tx.read_page(left_pid)?;
            let right_buf = tx.read_page(right_pid)?;
            let left_view = parse_table_page(left_pid, &left_buf)?;
            let right_view = parse_table_page(right_pid, &right_buf)?;
            if left_view.page_type() != BtreePageType::TableLeaf
                || right_view.page_type() != BtreePageType::TableLeaf
            {
                return Ok(());
            }

            let mut merged = extract_leaf_raw_cells(&left_view)?;
            let right_cells = extract_leaf_raw_cells(&right_view)?;
            merged.extend(right_cells.iter().cloned());

            // Merging children and collapsing the root are separate
            // operations. A virtual Page 1 root may keep one ordinary
            // child, even when the 100-byte header prevents collapse.
            if cells_fit_in_page(left_pid, BtreePageType::TableLeaf, &merged) {
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableLeaf,
                    None,
                    &merged,
                )?;
                free_page(tx, right_pid)?;
                children.remove(right_idx);
                keys.remove(left_idx);
                // Refresh separator key for `left_pid` if `left_idx < keys.len()`.
                if left_idx < keys.len()
                    && let Some(max_k) = max_table_rowid(tx, left_pid)?
                {
                    keys[left_idx] = max_k;
                }
            } else if child_cells.is_empty() {
                // On valid input all sibling cells already fit an ordinary
                // page, so merging an empty child cannot overflow.
                return Err(Error::Corrupt(
                    "empty table leaf cannot merge with sibling".into(),
                ));
            }
            Ok(())
        }
```

### 分支二：子页是 `TableInterior`（消灭 0-cell 非根内部页）

当树高达到 3 以上时，连续删除会导致某个**非根内部节点**的最后两个子页合并成 1 个子页，于是这个非根内部节点的 `cell_count` 降为 `0`（只剩 `right_most_child`）。

如果放任不管，非根内部页就会退化成一个无意义的 0-cell 单链节点，违反 SQLite B-Tree 平衡不变量。因此当 `child_view.cell_count() == 0` 时，我们同样寻找它的相邻内部兄弟 `(left_pid, right_pid)`：
1. 取出左兄弟的 `(l_ch, l_keys)` 与右兄弟的 `(r_ch, r_keys)`；
2. 计算连接 `l_ch.last()` 与 `r_ch.first()` 的**桥接分隔键 `bridge_key`**——即左子树的最大 `rowid`（`max_table_rowid(tx, *l_ch.last().unwrap())?.unwrap_or(keys[left_idx])`）；
3. 拼出合并后的完整子指针与分隔键列表；
4. 按幸存的普通子页 `left_pid` 容量检查；若放得下，合并并释放 `right_pid`。Page 1 的较小容量只在随后根收缩判断时使用；
5. 若合并不下（说明相邻兄弟非常满），则调用 `partition_table_interior(&l_ch, &l_keys)` **借位重分配**，把中间的分隔键上提到父节点 `keys[left_idx]`，确保左右两个内部节点都至少拥有 1 个以上分隔键！

```rust
        BtreePageType::TableInterior => {
            if child_view.cell_count() > 0 {
                return Ok(());
            }
            // Non-root interior child reached 0 cells (only `sole_grandchild` left).
            // Merge or borrow with an adjacent interior sibling so NO interior page ever stays at 0 cells!
            let (left_idx, right_idx) = if child_idx > 0 {
                (child_idx - 1, child_idx)
            } else if children.len() >= 2 {
                (0, 1)
            } else {
                return Ok(());
            };

            let left_pid = children[left_idx];
            let right_pid = children[right_idx];
            let left_buf = tx.read_page(left_pid)?;
            let right_buf = tx.read_page(right_pid)?;
            let left_view = parse_table_page(left_pid, &left_buf)?;
            let right_view = parse_table_page(right_pid, &right_buf)?;
            let (mut l_ch, mut l_keys) = extract_interior_children_keys(&left_view)?;
            let (r_ch, r_keys) = extract_interior_children_keys(&right_view)?;

            // Separator key between `l_ch.last()` and `r_ch.first()` is `max_table_rowid(l_ch.last())`.
            let bridge_key = max_table_rowid(tx, *l_ch.last().unwrap())?.unwrap_or(keys[left_idx]);
            l_keys.push(bridge_key);
            l_keys.extend(r_keys);
            l_ch.extend(r_ch);

            let merged_cells: Vec<Bytes> = l_ch[..l_keys.len()]
                .iter()
                .zip(l_keys.iter())
                .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                .collect();
            // As for leaves, capacity is that of the surviving child;
            // Page 1's smaller capacity matters only when collapsing root.
            if cells_fit_in_page(left_pid, BtreePageType::TableInterior, &merged_cells) {
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableInterior,
                    Some(*l_ch.last().unwrap()),
                    &merged_cells,
                )?;
                free_page(tx, right_pid)?;
                children.remove(right_idx);
                keys.remove(left_idx);
                if left_idx < keys.len()
                    && let Some(max_k) = max_table_rowid(tx, left_pid)?
                {
                    keys[left_idx] = max_k;
                }
            } else {
                // Redistribute `l_ch` / `l_keys` evenly across `left_pid` and `right_pid`!
                let (parts, pulled) = partition_table_interior(&l_ch, &l_keys)?;
                let (lc, lk) = &parts[0];
                let (rc, rk) = &parts[1];
                let l_cells: Vec<Bytes> = lc[..lk.len()]
                    .iter()
                    .zip(lk.iter())
                    .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                    .collect();
                let r_cells: Vec<Bytes> = rc[..rk.len()]
                    .iter()
                    .zip(rk.iter())
                    .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                    .collect();
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableInterior,
                    Some(*lc.last().unwrap()),
                    &l_cells,
                )?;
                write_compacted_with_page1_guard(
                    tx,
                    right_pid,
                    BtreePageType::TableInterior,
                    Some(*rc.last().unwrap()),
                    &r_cells,
                )?;
                keys[left_idx] = pulled[0];
            }
            Ok(())
        }
```

> **💡 为什么当前实现选择用 `max_table_rowid` 收紧 `bridge_key`？**
> 在 SQLite 的 Table B+Tree 中，内部节点的分隔键满足 `left_subtree_max_rowid <= separator_key < right_subtree_min_rowid`。如果在更早的删除中，左子树原本的最大键已经被删掉了，旧的 `keys[left_idx]` 仍然大于等于新的左子树最大键（合法，不破坏查找），但用 `max_table_rowid(tx, *l_ch.last().unwrap())` 重新刷新成紧致上界，可以让合并/重分配后的分隔键始终紧贴真实数据边界，避免在连续删除后出现分隔键陈旧漂移。

---

#### 真实 SQLite 互操作：虚根并非损坏

在最终版运行 `cargo test --offline --locked --test v7_btree deleting_schema_row_can_leave_one_oversized_child_under_page_one`。测试用官方 SQLite 分别先后创建两个表，其中大表 DDL 含 4000 个空格；由 mini 删除小表并执行完整性检查、正常交接，官方完整性检查仍为 ok，Page 1 的 Cell 数由 1 变为 0。随后 mini 写入大表、创建和删除临时表、删除大表，官方完整性检查均通过。单独建立只有该超大目录记录的 mini 文件也能观察到 Page 1 internal ncell=0，普通子叶 ncell=1、payload=4043。

`tests/v7_btree.rs` 还分别验证分隔键范围、允许合法陈旧分隔键、叶深度一致性与拒绝普通空叶。应对照这些结构性用例，而不仅检查行数。

## 10.7 `DROP TABLE` 全树回收：`free_table_btree`

单行删除解决之后，还有一条高频 DDL 路径：`DROP TABLE t;`。

前文提到，如果 `DROP TABLE` 只把 `sqlite_schema` 里的元数据行删掉，而不回收该表的根页、所有内部页、所有叶子页以及所有记录挂接的溢出页，官方 `sqlite3` 会立刻报 `Page 2: never used`。

在 `src/storage/btree/balance.rs` 中，我们用后序遍历实现 `free_table_btree`：先递归释放所有子页或溢出链，最后释放当前页 `page_id` 本身。同时用 `depth >= MAX_BTREE_DEPTH` 防止损坏树成环导致栈溢出：

```rust
/// Recursively free EVERY page and overflow chain belonging to a Table B+Tree (`DROP TABLE`).
pub fn free_table_btree(tx: &mut impl PageWriter, root_page: PageId) -> Result<()> {
    free_table_btree_recursive(tx, root_page, 0)
}

fn free_table_btree_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt("Table B-Tree cycle during DROP TABLE".into()));
    }
    let buf = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &buf)?;
    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
            }
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
        }
        BtreePageType::TableInterior => {
            let mut children = Vec::with_capacity(view.cell_count() as usize + 1);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
            }
            children.push(view.right_most_child().unwrap());
            for ch in children {
                free_table_btree_recursive(tx, ch, depth + 1)?;
            }
        }
        _ => {}
    }
    free_page(tx, page_id)
}
```

在 `src/database.rs` 的 `exec_drop_table` 中，我们会先释放该表附属的全部二级索引 B-Tree（`free_index_btree`）并删除它们在 `sqlite_schema` 中的条目，再调用 `free_table_btree(tx, table.root_page)?`，最后删除表本身在 `sqlite_schema` 中的条目并递增 `schema_cookie`。

> **🦀 Rust 惯用法与避坑：为什么先 `collect` 到 `Vec` 再释放，而不是边遍历边释放？**
> 仔细看 `free_table_btree_recursive` 中的 `buf = tx.read_page(page_id)?` 与 `view = parse_table_page(page_id, &buf)?`：`view` 不可变借用了 `buf`（虽然 `buf` 是 `Arc<PageBuf>`，但调用 `free_overflow_chain(tx, ...)` 需要 `&mut impl PageWriter`）。即使借用检查器放行，如果在迭代 `view` 的过程中直接修改/释放 `tx` 中的页缓存，也极易在逻辑上破坏遍历前置条件。先把当前页需要释放的 `ovfs: Vec<Option<PageId>>` 或 `children: Vec<PageId>` 提取为拥有所有权的临时 `Vec`，再统一递归释放，既让借用生命周期清晰明了，又彻底杜绝了“边读边写同一页”的隐患。

---

## 10.8 工程权衡：`mini-sqlite` vs 生产级 C SQLite

在进入测试之前，我们坦诚对比 `mini-sqlite` 的删除与重平衡算法和官方 C SQLite（`btree.c` 中的 `balance()`）的设计取舍：

| 维度 | `mini-sqlite` 实现 | 官方 C SQLite (`btree.c`) | 权衡说明 |
| :--- | :--- | :--- | :--- |
| **重平衡触发时机** | 空或占用率 < 1/3 的叶页尝试与一个相邻叶页合并；零 Cell 非根内部页尝试合并或重分配 | `balance_nonroot` 一次最多拉取 3 个连续兄弟页统一打包重排 | 3-sibling 打包可进一步减少页数，但代码量超 600 行；这里选择简单的相邻页局部处理；用 SQLite 完整性与数据差分验证实际结果，不推断覆盖全部输入 |
| **页内写回方式** | 全页重建压缩（`build_compacted_page`） | 原地维护 Freeblock 链表，空间碎片过多时才 Defragment | 重建压缩每次写入自动消除碎片，实现简洁且零碎片泄漏，单页 4KB 内存拷贝耗时仅 ~1μs |
| **Freelist Trunk 上限** | 固定 `1016`（读取兼容至 `1022`） | 物理上限 `usable_size / 4 - 2`，兼容性写入时保留最后 6 个槽位 | 4096B 页：物理/读上限 1022，保守写入上限 1016 = 4096/4−8 |
| **空闲页清零** | `allocate_page` 复用时整页填 `0` | 默认不清零（除非开启 `PRAGMA secure_delete = ON`） | 清零可防止旧页残留字节干扰调试与二进制比对 |

---

## 10.9 对标 `BTreeMap` 的确定性属性测试（`tree_height >= 3`）

手写几个固定顺序的 `insert(1), insert(2), delete(1)` 单元测试，根本测不出 B+Tree 删除与重平衡的深层 Bug——比如第 537 次随机删除恰好触发非根内部页 0-cell 借位，或者某条溢出记录在更新替换时漏调 `free_overflow_chain`。

数据库存储引擎最有效的测试武器是**模型检查（Model-Based Property Testing）**：
- 用 Rust 标准库的 `BTreeMap<i64, Vec<Value>>` 作为绝对正确的内存参考模型；
- 使用固定种子 `StdRng::seed_from_u64(0x517E_2026_CAFE_BEEF)`，确保任何一次失败都可以 100% 确定性复现；
- **关键坑点**：如果只插 1000 条 20 字节的短记录，一页能装 ~100 条，1000 条只有 10 个叶子页，整棵树高度停留在 `2`，**内部节点分裂与非根内部页合并代码一行都不会被执行到**！
- 因此在 `tests/btree_proptest.rs` 中，我们故意插入 1,150 条 2100B~2600B 变长记录（外加每 20 条插一条 4800B 触发 Overflow Page 的记录，以及 `i64::MIN`、`-1_000_000_000_000`、`-1`、`0`、`1`、`i64::MAX` 等极端 `rowid`），使叶子页数突破 550 页，**强制断言 `observed_max_height >= 3`**！

来看 `tests/btree_proptest.rs` 的核心测试代码：

```rust
#[test]
fn property_test_table_btree_against_btreemap_height_ge_3_and_root_shrink() {
    let tmp = NamedTempFile::new().unwrap();
    let mut model: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    let mut rng = StdRng::seed_from_u64(0x517E_2026_CAFE_BEEF);
    let table_root = setup_prop_table_in_page1(tmp.path());
    let mut observed_max_height = 1usize;

    // Phase 1: Insert 1,150 large variable-length & overflow records (including extreme rowids)
    // so >550 leaf pages are allocated, genuinely overflowing the TableInterior root into `tree_height >= 3`!
    {
        let mut pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        let mut keys: Vec<i64> = vec![i64::MIN, -1_000_000_000_000, -1, 0, 1, i64::MAX];
        while keys.len() < 1_150 {
            let k = rng.gen_range(-500_000i64..500_000i64);
            if !keys.contains(&k) { keys.push(k); }
        }
        for (step, k) in keys.into_iter().enumerate() {
            let text_len = match step % 20 {
                0 => 4800, // Triggers Overflow Page (> 4061B)!
                _ => rng.gen_range(2100..2600), // 1..2 rows per leaf -> >550 leaves -> height >= 3!
            };
            let row = vec![Value::Null, Value::Integer(step as i64), Value::Text(format!("k={k}:{}", "R".repeat(text_len)))];
            table_btree_insert(&mut tx, table_root, RowId(k), &encode_record(&row).unwrap(), false).unwrap();
            model.insert(k, row);
            if step % 100 == 0 {
                observed_max_height = observed_max_height.max(table_tree_height(&tx, table_root).unwrap());
            }
        }
        observed_max_height = observed_max_height.max(table_tree_height(&tx, table_root).unwrap());
        tx.commit_in_place().unwrap();
    }
    assert!(observed_max_height >= 3);
    verify_sqlite3_integrity_ok(tmp.path());

    // Phase 2: 3 rounds × 200 random INSERT / UPDATE / DELETE / SEEK across reopen boundaries,
    // verifying `collect_freelist_pages()` + official `sqlite3 PRAGMA integrity_check` every round.
    // ... (完整循环见 tests/btree_proptest.rs 第 171-237 行)

    // Phase 3: Delete ALL remaining keys and assert tree shrinks cleanly back to height == 1
    {
        let mut pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);
        for k in model.keys().copied().collect::<Vec<_>>() {
            assert!(table_btree_delete(&mut tx, table_root, RowId(k)).unwrap());
            model.remove(&k);
        }
        assert_eq!(table_tree_height(&tx, table_root).unwrap(), 1);
        assert!(scan_table_all(&tx, table_root).unwrap().is_empty());
        let free = collect_freelist_pages(&tx).unwrap();
        assert_eq!(free.len() as u32, tx.page_count() - 2);
        tx.commit_in_place().unwrap();
    }
    verify_sqlite3_integrity_ok(tmp.path());
}
```

注意 Phase 3 最后那条极其苛刻的断言：`free.len() as u32 == tx.page_count() - 2`。整库只剩下 `Page 1`（`sqlite_schema`）和 `table_root`（空表根页），**哪怕只泄漏了 1 个溢出页或 1 个内部页，这条断言都会立刻亮红灯！**

> **🔬 动手与 sqlite3 互测：运行属性测试并验证 `DROP TABLE` 零孤儿页**
> 在仓库根目录运行以下命令，亲自见证 3 层高树分裂、600 步随机删改、全量清空收缩以及官方 `sqlite3 PRAGMA integrity_check;` 全绿通过：
> ```bash
> cargo test --test btree_proptest -- --nocapture
> ```
> 接着用 `mini-sqlite` 创建表、插入带溢出页的大记录再执行 `DROP TABLE`，最后交给官方 `sqlite3` 校验：
> ```bash
> lab=$(mktemp -d)
> db="$lab/drop_check.db"
> cargo run --quiet -- "$db" "CREATE TABLE t(id INTEGER PRIMARY KEY, big TEXT);"
> body=$(printf '%06000d' 0)
> cargo run --offline --locked -q -- "$db" "INSERT INTO t VALUES (1, '$body');"
> sqlite3 -init /dev/null "$db" "SELECT pagetype,payload FROM dbstat WHERE name='t';"
> cargo run --quiet -- "$db" "DROP TABLE t;"
> sqlite3 "$db" "PRAGMA integrity_check; PRAGMA freelist_count;"
> ```
> 6000 字节文本的 Record 发生真实溢出。上一次 dbstat 查询返回 leaf|1912 与 overflow|4092；删表后官方检查返回 ok 和 2（该样本释放表页及溢出页）。
> 预期输出：`ok` 以及大于 `0` 的 `freelist_count`（原表根页已完整归还 Freelist，无任何 `Page 2: never used` 报错）。

---

## 10.10 本章小结与延伸思考

本章对应教学标签：**`ch10`**。我们用 3 个核心模块彻底打通了存储引擎的“回收闭环”：
- **Freelist**：实现了 SQLite 原生 Trunk/Leaf 栈式页复用与环检测校验器；
- **Overflow 回收**：在删行与覆盖更新时先读后释，杜绝溢出页泄漏与成环死循环；
- **B+Tree 重平衡与收缩**：叶合并、非根内部页 0-cell 消除与根页原地收缩分开检查；Page 1 可以保留合法的零 Cell 虚根，避免让普通非根空叶残留。删除与 DROP TABLE 用真实 SQLite 文件和完整性检查交叉验收。

至此，**第二篇（M2 可写存储引擎）圆满收官**。从下一章开始，我们将迈入**第三篇：SQL 前端与三值逻辑语义**，亲手打造零正则词法分析器、Pratt 语法分析器与语义绑定器。

### 延伸练习

1. **多 Trunk 链表压力测试**：编写一个单元测试，连续分配并释放超过 `2500` 个物理页（跨越至少 3 个 Freelist Trunk 页），验证 `collect_freelist_pages()` 精确返回所有页，且再次全部分配后 `first_freelist_trunk` 准确回到 `None`、`total_freelist_pages == 0`。
2. **Page 1 虚根边界测试**：构造一条单独超大目录 Cell，在普通叶页能容纳而 Page 1 不能容纳。再创建一个小表、删除小表，验证普通页合并时不受 Page 1 收缩容量限制，保留唯一非空子页及零 Cell 虚根；继续创建、删除表使其最后收缩，检查 SQLite 的 integrity_check 与 dbstat。
3. **思考题**：为什么 SQLite 默认的 `DELETE` 不自动收缩文件大小，而是需要用户显式执行 `VACUUM`？如果只截断 Freelist 中的确实空闲的尾页，应怎样修改 Freelist 链、页数并保证事务持久性？为什么这些空闲页本来就不应有 B-Tree 或 Overflow 活跃引用？如果还要迁移在用的尾页，应该怎样更新其所有活跃引用？

### 第四轮复盘：表树能缩根并不能证明索引树无残留

第 10 章处理的是 Table B+Tree。其内节点只有用于导航的 rowid 分隔键，所有表数据均存于叶子；后续第 16 章的 Index B-Tree 内节点则保有真实完整索引键。因此，在表树删除最后一条记录后，必须与相应索引维护在同一个原子语句中完成，不能只凭表行数为零判断文件健康。旧的索引删除算法在左子树最右叶被清空后，无法删除父页中的真实键；官方 SQLite 验收表行数为零但索引残留两项。修订版在合法的局部前驱、后继移动之外，对非根叶将空和超容量替换使用保守的同根页索引重建，将旧非根页回收给 Freelist，仅释放被删项自己的溢出链，保留幸存条目的溢出所有权。细节见第 16.5 节。

用最终引擎实际验收：

```bash
cargo test --offline --locked --test v3_review index_delete_all_including_pivots
cargo test --offline --locked --test index_integrity_v3 multilevel_variable_length_index_mutations_and_root_shrink_match_sqlite
```

不仅检查本引擎的行数，还通过真实 SQLite 文件的 `integrity_check` 与 `dbstat` 验证两棵索引收缩至各自一个空根页、所有旧页均被正确回收。

## 阶段源码实验

在干净的学习副本内切换到 `ch10`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch10
cargo test --offline --locked --test chapter_10
cargo test --offline --locked
```

下面是 `ch10` 中的 `tests/chapter_10.rs` 全文。

```rust
use mini_sqlite::{
    format::encode_record,
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all, table_btree_delete, table_btree_insert},
    },
    types::{RowId, Value},
};
use std::sync::Arc;
#[test]
fn insert_and_remove() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    let rec = encode_record(&[Value::Integer(7)]).unwrap();
    table_btree_insert(&mut tx, root, RowId(1), &rec, false).unwrap();
    assert!(table_btree_delete(&mut tx, root, RowId(1)).unwrap());
    assert!(!table_btree_delete(&mut tx, root, RowId(1)).unwrap());
    assert!(scan_table_all(&tx, root).unwrap().is_empty());
}

#[test]
fn deletion_can_leave_one_nonempty_ordinary_child_under_page_one() {
    use mini_sqlite::{
        storage::{BtreePageType, FileStorage, PageReader, SlottedPageRef},
        types::PageId,
    };
    use std::process::Command;
    for big_first in [false, true] {
        let f = tempfile::NamedTempFile::new().unwrap();
        let big = format!("CREATE TABLE big(v TEXT{});", " ".repeat(4000));
        let sql = if big_first {
            format!("{big}CREATE TABLE small(a);")
        } else {
            format!("CREATE TABLE small(a);{big}")
        };
        assert!(
            Command::new("sqlite3")
                .arg(f.path())
                .arg(sql)
                .status()
                .unwrap()
                .success()
        );
        let mut p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut p);
        let rows = scan_table_all(&tx, PageId::ROOT).unwrap();
        let small = rows
            .iter()
            .find(|r| r.1[1].bit_identical(&Value::Text("small".into())))
            .unwrap()
            .0;
        assert!(table_btree_delete(&mut tx, PageId::ROOT, small).unwrap());
        let root = tx.read_page(PageId::ROOT).unwrap();
        let virtual_root = SlottedPageRef::parse(PageId::ROOT, &root).unwrap();
        assert_eq!(virtual_root.page_type(), BtreePageType::TableInterior);
        assert_eq!(virtual_root.cell_count(), 0);
        let child_id = virtual_root.right_most_child().unwrap();
        let child = tx.read_page(child_id).unwrap();
        assert_eq!(
            SlottedPageRef::parse(child_id, &child)
                .unwrap()
                .cell_count(),
            1
        );
        assert_eq!(scan_table_all(&tx, PageId::ROOT).unwrap().len(), 1);
    }
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
