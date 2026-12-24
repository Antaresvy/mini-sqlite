# 第 9 章：Table B+Tree 插入与 3-Way 分裂算法

> **运行版本**　章末独立实验使用 `ch9`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

经过前八章的厚积薄发，我们的 `mini-sqlite` 已经可以读取本书支持的 SQLite 文件格式子集（包括测试覆盖的多级表树和溢出载荷）；不支持的格式和 schema 仍会被拒绝。从本章开始，我们正式跨入 **M2 里程碑：可写存储引擎**！

写 B+Tree 最难的不是把一条记录塞进有空位的叶页，而是**当 4096 字节叶页放不下新记录时如何分裂（Split）**，以及**如何把分裂逐层向上传播直到根节点下沉长高**。更令人拍案叫绝的是：教科书里“一分为二（2-Way Split）”的 B+Tree 算法，在 SQLite 这种支持**变长记录**的真实数据库里竟然是**数学上不成立的**！

本章我们将沿着“定长对半劈 → 按字节权重 2-Way 分裂 → 变长极限场景 `[1800B, 3000B, 1800B]` 的 3-Way / K-Way 分裂”三阶段演进路径，深入剖析 `src/storage/overflow.rs` 的 `store_overflow_payload()` 写路径与 `src/storage/btree/balance.rs` 的完整插入与分裂实现，并攻克两个极易写坏磁盘的隐蔽工程难题：**分裂时如何通过 `raw_cell` 零重分配保留溢出链**，以及**根页下沉分裂时为何必须死死保住 `root_page` 页号与 Page 1 的 100 字节文件头**！

---

## 9.1 为什么教科书的 2-Way B+Tree 分裂在变长记录下会崩溃？

几乎所有算法教材在讲 B+Tree 插入分裂时，都假设每条记录大小相等（比如每个 Key 都是固定 8 字节整数），于是顺理成章地写出：
> “当节点满时，把前 `N / 2` 条记录留在左页，后 `N / 2` 条记录搬到右页，向上推送一个分隔键。”

下面我们用三个递进阶段，亲眼见证这个朴素假设是如何在 SQLite 4096 字节变长页上一步步瓦解的！

### 阶段 1：按条数对半劈（`N / 2`）——立刻翻车

假设普通 4096 字节的 `TableLeaf`（扣除 8 字节页头后可用 `4088` 字节）里已有 10 个完整编码长度为 10B 的短 Cell（每项加 2B 指针，共 120B），外加 2 个完整长度为 1800B 的大 Cell（含指针共 3604B），总计 `3724` 字节。现在在末尾插入第 3 个 1800B Cell，总占用 `5526 > 4088`。这里的 10/1800 均指已编码 Cell 长度（不含槽指针），并非 SQL 文本或 Record 的长度。

如果按条数 `13 / 2 = 6` 对半劈：
- 左页分到 6 条 10B 短记录：总计 **72 字节**（浪费 98% 空间！）；
- 右页分到 4 条 10B 短记录 + **3 条 1800B 大记录**：总计 **5454 字节 > 4088 字节**——**右页直接装不下，二次溢出崩溃！**

### 阶段 2：按字节权重 2-Way 分裂——依然存在数学无解的反例！

聪明的你马上想到修正方案：不按条数劈，而是计算每条 Cell 的字节开销 `cost[i] = 2 + cell_slot_footprint(cell.len())`，在所有分割点 `split_at in 1..len` 中，寻找一个让**左半字节和 $\le 4088$ 且右半字节和 $\le 4088$**、并且左右字节差最小的分割点！

这解决了许多常见情况——**直到遇到下面这组按完整编码 Cell 长度计算的容量反例**：

1. 一个 `TableLeaf` 里当前装着两条记录：`rowid = 1`（**1800 字节**）和 `rowid = 3`（**1800 字节**），合计 `3604 <= 4088` 字节，完全合法地共存于同一页！
2. 现在在中间插入一个完整编码长度为 3000B 的 Cell，rowid = 2。可以选择足够短的 Record 本地载荷使整个 Cell 恰为该长度。
   - 此处 3000B 是 Cell 的假定长度，不是文本字节数；真正判断是否溢出要使用 Record payload 长度与阈值 4061B。后文会用实机 1800B/3000B 文本构造实际大小并核对。
3. 排序后的三条记录变成：**`[1800B, 3000B, 1800B]`**！

现在请你尝试把这 3 条记录按顺序切成 **2 份**（2-Way Split），一共有两种切法：
- **切法 A**：`[1800B]` | `[3000B, 1800B]` → 右页占用 **4804 字节 > 4088 字节**（装不下！）
- **切法 B**：`[1800B, 3000B]` | `[1800B]` → 左页占用 **4804 字节 > 4088 字节**（还是装不下！）

**在数学上，任意 2-Way 分裂都无解！**

### 阶段 3：3-Way（通用 K-Way）贪心切分——一劳永逸

[[DIAGRAM:three_way_split]]

唯一的合法解是将 `[1800B, 3000B, 1800B]` 一次性分裂成 **3 个兄弟叶页**，并向父节点推送 **2 个分隔键**：
- 叶页 1：`[rowid=1 (1800B)]`
- 叶页 2：`[rowid=2 (3000B)]`
- 叶页 3：`[rowid=3 (1800B)]`
- 向上返回：`pages = [P_left, P_mid, P_right]`，`separators = [RowId(1), RowId(2)]`！

对于普通叶页溢满，通常需要 `K >= 2` 路分裂；为统一表达下沉结果，我们在 `src/storage/btree/balance.rs` 中将分裂结果建模为变长向量结构体 `TableSplitResult`，而不是写死的二元组 `(PageId, RowId, PageId)`：

```rust
// src/storage/btree/balance.rs
/// Result of splitting an overflowing B-Tree node into `K >= 2` sibling pages.
///
/// Using variable-length `Vec` instead of a fixed binary pair `(left, right)` allows
/// clean handling of legal variable-length records such as `[1800B, 3000B, 1800B]`
/// that require a 3-way leaf split on 4096-byte pages.
#[derive(Debug)]
pub struct TableSplitResult {
    /// `K` sibling pages in ascending key order (`pages.len() >= 2`).
    pub pages: Vec<PageId>,
    /// `K - 1` separator `RowId`s separating `pages[i]` from `pages[i + 1]`.
    pub separators: Vec<RowId>,
}

enum InsertOutcome {
    FitInPlace,
    Split(TableSplitResult),
}
```

> **💡 SQLite 内核揭秘：官方 SQLite C 源码是如何解决 `[1800B, 3000B, 1800B]` 的？**
> SQLite 的 `balance_nonroot()` 函数采用相关的多页重分配思路的“多页重分配器”：它把目标页连同最多 2 个相邻兄弟页的所有 Cell 汇总到一个临时池里，按每页最大容量动态切分成 `k` 个新页（`k` 可能大于原来页数 + 1，即支持 1 拆 3、2 拆 4 等），然后一次性用新生成的 `k - 1` 个分隔键替换父节点中对应的旧槽位！我们的 `TableSplitResult` 用不到 60 行 Rust 代码，精准抓住了这一核心不变量。

---

## 9.2 写路径前置：Overflow 写入与 Cell 编码

在把新行插入叶页之前，如果 `record_payload.len() > 4061`，必须先通过第 6 章预告过的 `store_overflow_payload()` 将溢出尾部写入新分配的溢出页链，再组装成完整的 `TableLeaf` Cell 字节流。

### 1. 写入溢出页链：`store_overflow_payload()`

让我们翻开 `src/storage/overflow.rs` 的写路径实现：

```rust
// src/storage/overflow.rs
/// Write any overflow portion of `payload` into a newly allocated chain of overflow pages,
/// returning `(local_len, first_overflow_page)`.
pub fn store_overflow_payload(
    tx: &mut impl PageWriter,
    payload: &[u8],
    page_type: BtreePageType,
) -> Result<(usize, Option<PageId>)> {
    let (local_len, has_overflow) = compute_local_payload_len(payload.len(), page_type);
    if !has_overflow {
        return Ok((local_len, None));
    }

    let overflow_tail = &payload[local_len..];
    let chunks: Vec<&[u8]> = overflow_tail.chunks(OVERFLOW_CHUNK_CAPACITY).collect();
    let mut page_ids = Vec::with_capacity(chunks.len());
    for _ in 0..chunks.len() {
        page_ids.push(allocate_page(tx)?);
    }

    for (idx, &chunk) in chunks.iter().enumerate() {
        let pid = page_ids[idx];
        let next_pid = page_ids.get(idx + 1).copied();
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..4].copy_from_slice(&PageId::opt_to_be_bytes(next_pid));
        buf[4..4 + chunk.len()].copy_from_slice(chunk);
        tx.write_page(pid, buf)?;
    }

    Ok((local_len, page_ids.first().copied()))
}
```

看看这里每一步的严谨之处：
- 调用 `compute_local_payload_len()` 拿到与官方 100% 一致的 `local_len`；若不溢出直接返回 `(local_len, None)`。
- 将 `&payload[local_len..]` 按 `OVERFLOW_CHUNK_CAPACITY = 4092` 切块，预先通过 `allocate_page(tx)?`（优先复用 Freelist，空时扩展文件尾页）一次性拿到全部 `page_ids`。
- 逐块构造清零的 `[0u8; 4096]`，前 4 字节用 `PageId::opt_to_be_bytes(next_pid)` 写入下一页页号（尾页自动填 `0x0000_0000`），第 4 字节起写入分块数据，并调用 `tx.write_page(pid, buf)?` 存入事务脏页缓冲。

### 2. 编码 `TableLeaf` 与 `TableInterior` Cell

在 `src/storage/btree/cell.rs` 中，两个编码器与第 7 章的解析器严丝合缝对称：

```rust
// src/storage/btree/cell.rs
/// Encode a `TableLeaf` (`0x0D`) cell, allocating overflow pages via `tx` if `payload.len() > 4061`.
pub fn encode_table_leaf_cell(
    tx: &mut impl PageWriter,
    rowid: RowId,
    payload: &[u8],
) -> Result<Bytes> {
    let (local_len, first_ovf) =
        crate::storage::overflow::store_overflow_payload(tx, payload, BtreePageType::TableLeaf)?;
    let mut out = BytesMut::with_capacity(18 + local_len + 4);
    put_varint(payload.len() as u64, &mut out);
    put_varint_i64(rowid.get(), &mut out);
    out.put_slice(&payload[..local_len]);
    if let Some(ovf) = first_ovf {
        out.put_u32(ovf.get());
    }
    Ok(out.freeze())
}

/// Encode a `TableInterior` (`0x05`) routing cell (`[left_child: u32 BE][key: varint_i64]`).
pub fn encode_table_interior_cell(left_child: PageId, key: RowId) -> Bytes {
    let mut out = BytesMut::with_capacity(13);
    out.put_u32(left_child.get());
    put_varint_i64(key.get(), &mut out);
    out.freeze()
}
```

---

## 9.3 关键技巧：分裂与重建时通过 `raw_cell` 零重分配保留溢出链

在进入分裂代码前，请先思考一个极易埋雷的细节：
> 当一个 `TableLeaf` 页面发生插入（或分裂）时，页内原本已经存着 20 条旧记录，其中有 3 条带有 50KB 的溢出页链。现在我们需要把这 20 条旧记录连同 1 条新记录重新打包进原页或分裂后的 2~3 个新叶页里。**那些旧记录的溢出页链怎么办？**

### 反例：把旧记录读出完整 Payload 再重新编码！

如果你在提取旧页内容时调用 `cell.read_full_payload(tx)` 再调用 `encode_table_leaf_cell(tx, ...)`：
1. **灾难级写放大**：每插入 1 条 50 字节的小记录，都要把同页里 3 条 50KB 的旧溢出链全部读出来再重新分配新溢出页写一遍！
2. **溢出页泄漏（Page Leak）**：如果忘了同时 `free_overflow_chain()` 释放旧链，磁盘文件就会迅速膨胀出大量无人引用的幽灵页，直接导致官方 `sqlite3` 的 `PRAGMA integrity_check` 报 `Page X is never used` 错误！

### 正解：原样搬运 `c.raw_cell`！

回头看看第 7 章 `TableLeafCellRef` 保存的 `raw_cell: &'a [u8]` 字段——它恰好精确包含 `[payload_len][rowid][local_payload][可选 4B first_overflow]`！
**搬移旧记录到新叶页时，它的溢出页链安安稳稳躺在原地一动不动，我们只需要 `Bytes::copy_from_slice(c.raw_cell)` 把这几十到几百字节的原始 Cell 原封不动搬进新叶页即可！**
- **零溢出页读取**；
- **零溢出页分配**；
- **零 Freelist 释放**；
- 唯一需要释放旧溢出链的时刻，是当 `replace_existing == true` 且新插入的 `rowid` **覆盖了同主键旧行**时（我们在调用 `encode_table_leaf_cell()` 之前，精准调用 `free_overflow_chain(tx, old_ovf)?` 回收被覆盖行的旧溢出链）。

---

## 9.4 根页下沉（Root Sink）与 Page 1 的 100 字节守护神

另一个让无数手写 B-Tree 折戟的陷阱是 **根节点分裂（Root Split）**。

在普通内存 B-Tree 中，根节点满了怎么办？通常做法是：把旧根保留为左子节点，新分配一个右子节点，再**新分配一个页面作为新的根节点**，并把树的 `root_page` 指针更新成这个新页号。

**在当前 B-Tree 插入/删除算法中，保持一张表的 `root_page` 不随分裂、收缩而改变。** 这不是 SQLite 对所有操作的永久页号保证；VACUUM 等重建、auto_vacuum 等特性可以迁移页并修订元数据。mini 当前不支持 auto_vacuum。 原因有二：
1. **`Page 1`（`sqlite_schema`）的根页号永远是 `1`**——SQLite 规范硬编码了 `sqlite_schema` 位于 Page 1，它根本不可能搬去 Page 5！
2. **任何用户表的 `root_page` 都记录在 `sqlite_schema` 的 `rootpage` 列里**：如果每次用户表长高一层都要去改写 `sqlite_schema`，不仅会把一次普通的 `INSERT` 变成跨表元数据修改，而且当 `sqlite_schema` 自身也满页时还会引发无限递归！

### SQLite 的优雅解法：根页下沉（Root Sink）

当根节点（`depth == 0`）溢出需要分裂成 `K` 个兄弟页时：
- **绝不复用 `root_page` 作为最左子节点**！而是为全部 `K` 个子节点都调用 `allocate_page(tx)?` 分配新页，把数据全部“下沉”到新页里；
- 然后**原地把 `root_page` 自己改写成 `TableInterior`（`0x05`）父节点**，填入指向这 `K` 个新子页的路由 Cell 和 `right_most_child`！
- 如此一来，表的 `root_page` 在分裂时不变，`sqlite_schema` 纹丝不动，且当 `root_page == PageId::ROOT`（Page 1）时，原本紧巴巴的 100 字节文件头依然稳稳留在 `Page 1` 的 `0..100` 字节里，下沉出去的新子页则享受完整的 4088 字节标准容量！

**Page 1 的单子页例外（虚根）**：源码中的旧注释写成 `K >= 2`，但 `partition_table_leaf_cells` 还支持一个合法边界：Page 1 叶页只有 3988B 的 Cell 和槽位空间，普通叶页有 4088B。若仅一条超大目录 Cell 在普通页能装下、在 Page 1 不能装下，分组结果是 `pages.len() == 1`，`separators.len() == 0`。重写根为零 Cell 的 `TableInterior`，仅设置 `right_most_child`，这叫 virtual root；有效契约是 `pages.len() >= 1`，且 `separators.len() == pages.len() - 1`。不能把普通叶页分裂的 K≥2 一概套到 Page 1。

使用最终版 CLI 创建 `CREATE TABLE big(v TEXT<4000 个空格>);`（用程序生成空格），随后官方 SQLite 的 `PRAGMA integrity_check` 返回 ok，`dbstat` 可见 Page 1 为 internal、ncell=0，普通子叶 ncell=1、payload=4043。第 10 章会处理该虚根在删除后的收缩。

为了确保每次写入 `Page 1` 时保留当前的 100 字节文件头，我们在 `src/storage/btree/balance.rs` 中封装了统一的写入守卫 `write_compacted_with_page1_guard()`：

```rust
// src/storage/btree/balance.rs
pub(crate) fn write_compacted_with_page1_guard<S: AsRef<[u8]>>(
    tx: &mut impl PageWriter,
    page_id: PageId,
    page_type: BtreePageType,
    right_most_child: Option<PageId>,
    cells: &[S],
) -> Result<()> {
    let mut p1_hdr = [0u8; HEADER_SIZE];
    let hdr_opt = if page_id.is_root_page() {
        tx.header().encode(&mut p1_hdr)?;
        Some(&p1_hdr)
    } else {
        None
    };

    let buf: PageBuf = build_compacted_page(page_id, page_type, right_most_child, cells, hdr_opt)?
        .ok_or_else(|| {
            Error::Execution(format!(
                "compacted cells unexpectedly exceeded 4096-byte page capacity on {page_id}"
            ))
        })?;
    tx.write_page(page_id, buf)
}
```

---

## 9.5 逐行精读 `table_btree_insert()` 与 `insert_recursive()`

现在我们把所有机制串起来，逐行研读 `src/storage/btree/balance.rs` 中的完整插入与分裂代码。

### 1. 顶层入口与根页下沉：`table_btree_insert()`

```rust
// src/storage/btree/balance.rs
/// Insert or replace `(rowid, record_payload)` in the Table B+Tree rooted at `root_page`.
///
/// If `replace_existing` is `false` and `rowid` already exists, returns `Err(Error::Constraint)`.
/// Note: `root_page`'s `PageId` NEVER changes even when the root splits downward!
pub fn table_btree_insert(
    tx: &mut impl PageWriter,
    root_page: PageId,
    rowid: RowId,
    record_payload: &[u8],
    replace_existing: bool,
) -> Result<()> {
    match insert_recursive(tx, root_page, rowid, record_payload, replace_existing, 0)? {
        InsertOutcome::FitInPlace => Ok(()),
        InsertOutcome::Split(split) => {
            // Root split: `split.pages` already reside on newly allocated child pages!
            // Rewrite `root_page` itself as the new `TableInterior` parent pointing to `split.pages`.
            let int_cells: Vec<Bytes> = split
                .pages
                .iter()
                .zip(split.separators.iter())
                .map(|(&child, &sep)| encode_table_interior_cell(child, sep))
                .collect();
            let right_most = *split.pages.last().unwrap();
            write_compacted_with_page1_guard(
                tx,
                root_page,
                BtreePageType::TableInterior,
                Some(right_most),
                &int_cells,
            )?;
            Ok(())
        }
    }
}
```

### 2. 叶页分支：原地插入 / 覆盖 / K-Way 分裂

```rust
// src/storage/btree/balance.rs
fn insert_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    rowid: RowId,
    record_payload: &[u8],
    replace_existing: bool,
    depth: usize,
) -> Result<InsertOutcome> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt("Table B-Tree exceeded MAX_BTREE_DEPTH on insert".into()));
    }

    let page_arc = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut entries: Vec<(RowId, Bytes, Option<PageId>)> =
                Vec::with_capacity(view.cell_count() as usize + 1);
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                entries.push((c.rowid, Bytes::copy_from_slice(c.raw_cell), c.first_overflow));
            }

            match entries.binary_search_by_key(&rowid, |(r, _, _)| *r) {
                Ok(pos) => {
                    if !replace_existing {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: duplicate rowid {rowid}"
                        )));
                    }
                    let old_ovf = entries[pos].2;
                    free_overflow_chain(tx, old_ovf)?;
                    let new_cell = encode_table_leaf_cell(tx, rowid, record_payload)?;
                    entries[pos] = (rowid, new_cell, None);
                }
                Err(pos) => {
                    let new_cell = encode_table_leaf_cell(tx, rowid, record_payload)?;
                    entries.insert(pos, (rowid, new_cell, None));
                }
            }

            let raw_cells: Vec<Bytes> = entries.iter().map(|(_, b, _)| b.clone()).collect();
            if cells_fit_in_page(page_id, BtreePageType::TableLeaf, &raw_cells) {
                write_compacted_with_page1_guard(
                    tx,
                    page_id,
                    BtreePageType::TableLeaf,
                    None,
                    &raw_cells,
                )?;
                return Ok(InsertOutcome::FitInPlace);
            }

            // Overflowing leaf: partition into `K >= 2` balanced leaf groups!
            let keyed: Vec<(RowId, Bytes)> =
                entries.into_iter().map(|(k, b, _)| (k, b)).collect();
            let groups = partition_table_leaf_cells(&keyed)?;
            let is_root = depth == 0;
            let mut result_pages = Vec::with_capacity(groups.len());
            let mut separators = Vec::with_capacity(groups.len() - 1);

            for (g_idx, group) in groups.iter().enumerate() {
                let target_pid = if !is_root && g_idx == 0 {
                    // Reuse `page_id` for the leftmost sibling when splitting a non-root leaf.
                    page_id
                } else {
                    allocate_page(tx)?
                };
                let group_cells: Vec<&[u8]> = group.iter().map(|(_, b)| b.as_ref()).collect();
                write_compacted_with_page1_guard(
                    tx,
                    target_pid,
                    BtreePageType::TableLeaf,
                    None,
                    &group_cells,
                )?;
                result_pages.push(target_pid);
                if g_idx + 1 < groups.len() {
                    // SQLite Table B+Tree separator key is the maximum `rowid` in the left child!
                    separators.push(group.last().unwrap().0);
                }
            }

            Ok(InsertOutcome::Split(TableSplitResult {
                pages: result_pages,
                separators,
            }))
        }
```

请仔细品味第 146~165 行的两个精妙细节：
1. **非根节点原地复用最左页（`!is_root && g_idx == 0`）**：
   分裂非根叶页时，最左一组直接覆写原 `page_id`，其余 `K - 1` 组调用 `allocate_page(tx)?` 分配新页，避免白白把原 `page_id` 释放再分配一次。而当 `is_root == true`（`depth == 0`）时，所有 `K` 组都分配新页，把 `page_id` 完整空出来给外层 `table_btree_insert()` 改写成 `TableInterior` 根！
2. **分隔键取左组最大 `rowid`（`group.last().unwrap().0`）**：
   严格遵守第 7 章确立的 SQLite Table B+Tree 路由不变量——`left_child` 中所有行满足 `rowid <= key`！

### 3. 内部页分支：路由下潜、无缝拼接与内部页分裂

```rust
// src/storage/btree/balance.rs
        BtreePageType::TableInterior => {
            // Decode full child list `[c_0, ..., c_n]` and separator keys `[k_0, ..., k_{n-1}]`.
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 3);
            let mut keys = Vec::with_capacity(count + 2);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
                keys.push(c.key);
            }
            children.push(view.right_most_child().unwrap());

            // Locate target child index via binary search on `keys` (`rowid <= keys[idx]` goes to `children[idx]`).
            let child_idx = keys.partition_point(|&k| k < rowid);
            let target_child = children[child_idx];

            match insert_recursive(
                tx,
                target_child,
                rowid,
                record_payload,
                replace_existing,
                depth + 1,
            )? {
                InsertOutcome::FitInPlace => Ok(InsertOutcome::FitInPlace),
                InsertOutcome::Split(child_split) => {
                    // Splice `child_split.pages` in place of `children[child_idx]`
                    // and `child_split.separators` at `keys[child_idx..child_idx]`.
                    children.splice(child_idx..=child_idx, child_split.pages);
                    keys.splice(child_idx..child_idx, child_split.separators);

                    let int_cells: Vec<Bytes> = children[..keys.len()]
                        .iter()
                        .zip(keys.iter())
                        .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                        .collect();
                    let rmc = *children.last().unwrap();

                    if cells_fit_in_page(page_id, BtreePageType::TableInterior, &int_cells) {
                        write_compacted_with_page1_guard(
                            tx,
                            page_id,
                            BtreePageType::TableInterior,
                            Some(rmc),
                            &int_cells,
                        )?;
                        return Ok(InsertOutcome::FitInPlace);
                    }

                    // Interior node split! Partition `(children, keys)` into `K >= 2` interior nodes,
                    // pulling up `K - 1` pivot separator keys between adjacent interior siblings.
                    let is_root = depth == 0;
                    let (groups, pulled_separators) = partition_table_interior(&children, &keys)?;
                    let mut result_pages = Vec::with_capacity(groups.len());

                    for (g_idx, (g_children, g_keys)) in groups.into_iter().enumerate() {
                        let target_pid = if !is_root && g_idx == 0 {
                            page_id
                        } else {
                            allocate_page(tx)?
                        };
                        let g_cells: Vec<Bytes> = g_children[..g_keys.len()]
                            .iter()
                            .zip(g_keys.iter())
                            .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                            .collect();
                        let g_rmc = *g_children.last().unwrap();
                        write_compacted_with_page1_guard(
                            tx,
                            target_pid,
                            BtreePageType::TableInterior,
                            Some(g_rmc),
                            &g_cells,
                        )?;
                        result_pages.push(target_pid);
                    }

                    Ok(InsertOutcome::Split(TableSplitResult {
                        pages: result_pages,
                        separators: pulled_separators,
                    }))
                }
            }
        }
        _ => unreachable!(),
    }
}
```

> **🦀 Rust 惯用法与避坑：`Vec::splice` 与 `slice::partition_point` 让代码美如诗**
> 看看第 186 行与第 201~202 行：
> - `keys.partition_point(|&k| k < rowid)` 是 Rust 标准库自带的泛型二分查找，返回第一个不满足 `k < rowid`（即 `k >= rowid`）的下标——**1 行代码零 bug 替代手写 `lo/hi/mid` 二分循环**！
> - `children.splice(child_idx..=child_idx, child_split.pages)` 用半闭区间把原来的 1 个子页替换成 `K` 个新子页；`keys.splice(child_idx..child_idx, child_split.separators)` 用空区间原地插入 `K - 1` 个新分隔键！无论子节点是 2-Way 还是 3-Way 分裂，这两行 `splice` 永远保持 `children.len() == keys.len() + 1` 的核心不变量！

---

## 9.6 核心分裂算法：`partition_table_leaf_cells()` 与 `partition_table_interior()`

### 1. 两阶段自适应叶页切分：`partition_table_leaf_cells()`

```rust
// src/storage/btree/balance.rs
/// Partition sorted `(RowId, encoded_cell_bytes)` into `K >= 2` non-empty leaf groups,
/// each guaranteed to fit inside a standard 4096-byte `TableLeaf` page (`4088` usable bytes).
fn partition_table_leaf_cells(cells: &[(RowId, Bytes)]) -> Result<Vec<Vec<(RowId, Bytes)>>> {
    let max_cap = PAGE_SIZE - BtreePageType::TableLeaf.header_size(); // 4088
    let costs: Vec<usize> = cells
        .iter()
        .map(|(_, b)| 2 + cell_slot_footprint(b.len()))
        .collect();
    let total_cost: usize = costs.iter().sum();

    // Fast & optimal 2-way split when possible: pick split point closest to half byte weight.
    if cells.len() >= 2 {
        let mut prefix = 0usize;
        let mut best_split: Option<(usize, usize)> = None;
        for split_at in 1..cells.len() {
            prefix += costs[split_at - 1];
            let suffix = total_cost - prefix;
            if prefix <= max_cap && suffix <= max_cap {
                let diff = prefix.abs_diff(suffix);
                if best_split.is_none_or(|(_, best_diff)| diff < best_diff) {
                    best_split = Some((split_at, diff));
                }
            }
        }
        if let Some((split_at, _)) = best_split {
            return Ok(vec![
                cells[..split_at].to_vec(),
                cells[split_at..].to_vec(),
            ]);
        }
    }

    // 3-way (or K-way) variable-length fallback (e.g., `[1800B, 3000B, 1800B]` -> 3 leaves!).
    let mut groups: Vec<Vec<(RowId, Bytes)>> = Vec::new();
    let mut cur_group: Vec<(RowId, Bytes)> = Vec::new();
    let mut cur_cost = 0usize;

    for (item, &cost) in cells.iter().zip(costs.iter()) {
        if cost > max_cap {
            return Err(Error::Corrupt(format!(
                "single table leaf cell cost {cost} exceeds page capacity {max_cap}"
            )));
        }
        if !cur_group.is_empty() && cur_cost + cost > max_cap {
            groups.push(std::mem::take(&mut cur_group));
            cur_cost = 0;
        }
        cur_group.push(item.clone());
        cur_cost += cost;
    }
    if !cur_group.is_empty() {
        groups.push(cur_group);
    }
    Ok(groups)
}
```

看看这个函数两阶段配合得多么天衣无缝：
- **第一阶段（最优 2-Way 字节均衡）**：线性扫描一遍前缀和，寻找所有使 `prefix <= 4088 && suffix <= 4088` 的分割点，选出 `prefix.abs_diff(suffix)` 最小的一个。目标是让左右两组成本尽量接近各占总成本的一半，并非承诺每页填充率都接近 50%；当总成本接近两页容量时，两页填充率都可接近 100%。
- **第二阶段（3-Way / K-Way 贪心兜底）**：只有当不存在任何合法 2-Way 分割点时（如 `[1800B, 3000B, 1800B]`），才自动降级到贪心装箱，每装满 4088 字节切出一页。本地 Payload 上限及溢出指针、头部和槽位共同决定 Cell 成本，代码逐条检查 `cost <= max_cap`；对于每条合法且能装入普通页的 Cell，有限的有序贪心扫描会得到非空、满足容量的各组。Page 1 只有单个超大 Cell 时还可能只生成一组，详见 9.4 节。

### 2. 内部页分裂：`partition_table_interior()`（上提 Pivot 键！）

与叶页分裂“复制左组最大键作为分隔键”不同，**内部页分裂必须“上提（Pull Up）”中间的枢轴键 `keys[mid]`**，将其从左右两个新内部页中移除，推送给更上层的父节点：

```rust
// src/storage/btree/balance.rs
type InteriorPartition = (Vec<(Vec<PageId>, Vec<RowId>)>, Vec<RowId>);

/// Partition `(children, keys)` (`children.len() == keys.len() + 1`) into `K >= 2` valid interior nodes,
/// where every resulting interior node has at least 1 key (`>= 2` children) and fits in 4096 bytes.
fn partition_table_interior(children: &[PageId], keys: &[RowId]) -> Result<InteriorPartition> {
    debug_assert_eq!(children.len(), keys.len() + 1);
    if keys.len() < 3 {
        return Err(Error::Corrupt(
            "cannot split TableInterior page with fewer than 3 keys".into(),
        ));
    }

    let mid = keys.len() / 2;
    let pulled_key = keys[mid];
    let left_keys = keys[..mid].to_vec();
    let left_children = children[..=mid].to_vec();
    let right_keys = keys[mid + 1..].to_vec();
    let right_children = children[mid + 1..].to_vec();

    Ok((
        vec![(left_children, left_keys), (right_children, right_keys)],
        vec![pulled_key],
    ))
}
```

核对一下左右两半的子指针与分隔键数量不变量（假设 `keys.len() = 5`，`children.len() = 6`，`mid = 2`）：
- `pulled_key = keys[2]`（被上提至祖父节点）；
- **左内部页**：`left_keys = keys[0..2]`（2 个键），`left_children = children[0..=2]`（3 个子页，`children[2]` 成为左内部页新的 `right_most_child`）→ `3 == 2 + 1`！
- **右内部页**：`right_keys = keys[3..5]`（2 个键），`right_children = children[3..6]`（3 个子页，`children[5]` 成为右内部页的 `right_most_child`）→ `3 == 2 + 1`！
- 而且因为每个 `TableInterior` Cell 只有 5~13 字节（一个 4096 字节内部页溢满时有 300~500 个键），所以 `partition_table_interior` 永远不会出现 `[1800B, 3000B, 1800B]` 这种极端变长问题，直接对半劈既简单又绝对满足容量约束！

---

## 9.7 端到端追踪：亲手走一遍 `[1800B, 3000B, 1800B]` 根叶页 3-Way 下沉分裂

以下推演明确把 1800/3000B 定义为已经编码完成的 Record **Payload** 长度，不是原始 BLOB 字段长度，也不是 Cell 长度。rowid 1、2、3 的 Varint 都只有 1B，1800、3000 的长度 Varint 均为 2B；没有 Overflow 指针，因此 Cell 头均为 3B。

- `rowid = 1`：Cell 长 1803B（含头 3B），含槽位成本 1805B。
- `rowid = 3`：Cell 长 1803B（含槽位 1805B）。
- 当前占用：`8 + 1805 + 1805 = 3618 <= 4096` 字节。

现在调用 `table_btree_insert(tx, Page(2), RowId(2), &payload_3000b, false)`：

1. **插入并检查容量**：
   - `entries` 二分定位到 `pos = 1`，插入 `rowid = 2`（Cell 长 3003B，含槽位成本 3005B）。
   - `required_page_bytes = 8 + 1805 + 3005 + 1805 = 6623 > 4096`，触发分裂。
2. **执行 `partition_table_leaf_cells()`**：
   - `costs = [1805, 3005, 1805]`，`total_cost = 6615`，`max_cap = 4088`。
   - 2-Way 切点 1：右组 `4810 > 4088`；切点 2：左组 `4810 > 4088`，均不合法。
   - `best_split` 为 `None`，贪心扫描依次得到三个组，每组一条记录（1805B / 3005B / 1805B）。
3. **根叶页下沉（`is_root = true`）**：
   - 为 3 组分别调用 `allocate_page(tx)`，分得 `Page(3)`、`Page(4)`、`Page(5)`；
   - 写入 3 个新的 `TableLeaf` 页；
   - 收集 `separators = [RowId(1), RowId(2)]`，返回 `InsertOutcome::Split`。
4. **外层 `table_btree_insert()` 原地重写 `Page(2)`**：
   - 编码 2 条 `TableInterior` Cell：`(Page(3), key=1)` 和 `(Page(4), key=2)`；
   - `right_most_child = Page(5)`；
   - 将 `Page(2)` 改写为 `TableInterior`（`0x05`）！

结果验证：
- 表的 `root_page` 依然是 **`Page(2)`**；
- 树高平滑从 `1` 长到 `2`；
- 任何后续 `seek_table_rowid()` 查找 `1` → `1 <= 1` 进 `Page(3)`；查找 `2` → `2 <= 2` 进 `Page(4)`；查找 `3` → `3 > 2` 进 `right_most_child = Page(5)`——100% 精准命中！

---

如果使用章末的 `encode_record(&[Value::Blob(...)])`，其 BLOB 字段长 1800/3000B，还需加 3B Record 头后才能得到 Payload，Cell 成本依次为 1808/3008/1808B，仍产生三路分裂。进一步使用 SQL 表 `t(id INTEGER PRIMARY KEY, v BLOB)` 时，NULL 主键别名的 Serial Type 又占一字节；本机 mini 文件实测三个叶页的 payload 为 1804、3004、1804，官方 `integrity_check` 为 ok。

## 9.8 动手与官方 `sqlite3` 双向互测

先用 Rust 写一棵表树，再把文件交给本机 SQLite 检查。这个实验在 `main` 的仓库根目录运行，脚本只向新建的临时目录写入数据。

```bash
python3 book/verify_labs.py
```

插入主键 1、3、2，正文长度分别为 1800、1800、3000 字节。按键排列时中间的大行与左右任意一行都不能同页。脚本在此时读取 `dbstat`，然后按键 4 到 503 分批追加 500 条 6000 字节文本，逐次检查交接结果。最后用 `PRAGMA integrity_check` 和 `SELECT count(*),min(id),max(id) FROM items` 核对文件。

<!-- measured:9 -->

**本机实测**　前三行触发分裂后的页分布，以及追加 500 行后 SQLite 的完整性检查、行数、最小键和最大键。

```text
internal|1
leaf|3
ok
503|1|503
```

<!-- end:9 -->

---

## 9.9 工程权衡与常见陷阱

1. **Page 1 满载但 3988 字节恰好装不下时，分裂后的子页容量是 4088 字节！**
   注意 `partition_table_leaf_cells()` 中使用的 `max_cap = PAGE_SIZE - 8 = 4088`（而不是 3988）。这在 `Page 1` 分裂时完全正确，因为 `Page 1` 是根节点（`depth == 0`），分裂后所有叶页组都会下沉到新分配的普通页（`Page >= 2`），它们确实享有完整的 4088 字节空间！
2. **如果 `replace_existing == true` 覆盖了旧行，为什么必须在 `encode_table_leaf_cell()` 之前先 `free_overflow_chain()`？**
   这样做有一个隐蔽的好处：**新行如果同样需要溢出页，可以直接通过 `allocate_page(tx)` 复用刚刚释放回 Freelist 的旧溢出页**，避免数据库文件体积在原地更新大 BLOB 时无谓膨胀！
3. **插入失败（如 `UNIQUE constraint failed`）时的原子性**：
   注意在 `insert_recursive()` 中，当检测到重复 `rowid` 且 `replace_existing == false` 时，我们在**分配任何新页或写入任何脏页之前**就直接返回 `Err(Error::Constraint(...))`；而即使后续阶段出现意外 I/O 错误，因为修改先进入事务缓冲，语句失败应由上层丢弃该语句的脏页。真正的磁盘提交原子性仍依赖第 20–22 章的事务、日志和恢复机制；本章不独立提供断电安全。

---

## 9.10 本章小结与动手练习

本章我们攻克了存储引擎写路径上最核心的高地——**变长 B+Tree 插入与多路分裂**：
- 通过反例推演，揭示了固定条数与 2-Way 分裂在 `[1800B, 3000B, 1800B]` 变长场景下的数学死局，并用 `TableSplitResult` 实现了“最优 2-Way 字节均衡 + 3-Way / K-Way 贪心兜底”的自适应分裂算法。
- 实现了溢出页写路径 `store_overflow_payload()`，并通过原样搬运 `raw_cell` 彻底避免了分裂时的溢出链重分配与泄漏。
- 实现了不改变 `root_page` 的**根页下沉（Root Sink）**机制与 `write_compacted_with_page1_guard()`，并保留 Page 1 的 100 字节文件头。Page 1 原地容量不足而单个普通子页足以容纳唯一超大 Cell 时，下沉得到合法虚根。

至此，我们已经能让 B+Tree 不断“生长”了；下一章（第 10 章），我们将实现它的镜像操作——**B+Tree 删除、欠满页合并、根页坍缩以及 Freelist 空闲页链表回收**！

**本章对应教学标签：`ch9`**。

### 动手练习

1. **亲手构造 `[1800B, 3000B, 1800B]` 3-Way 分裂单元测试**：
   在 `src/storage/btree/balance.rs` 中编写一个单元测试：创建内存 `Pager` 与 `InMemoryWriteTx`，调用 `init_empty_table_root()` 创建根页，依次插入 `rowid = 1`（1800B）、`rowid = 3`（1800B）、`rowid = 2`（3000B）。断言：
   - 根页已变成 `BtreePageType::TableInterior` 且 `cell_count() == 2`（即 3 个子叶页！）；
   - `scan_table_all()` 返回的 3 行顺序与字节内容 100% 吻合。
2. **触发 Page 1（`sqlite_schema`）自身的根页下沉分裂**：
   往 `PageId::ROOT`（Page 1）持续插入 60 条模拟的 `sqlite_schema` 记录（每条约 120 字节），迫使 Page 1 从 `TableLeaf` 下沉分裂为 `TableInterior`。验证：
   - Page 1 的前 16 字节依然是 `"SQLite format 3\0"`；
   - `table_tree_height(&pager, PageId::ROOT)` 变为 `2`；
   - 所有 60 条记录全部可通过 `scan_table_all()` 无损读回。
3. **验证覆盖更新（`replace_existing = true`）不泄漏溢出页**：
   向表插入 `rowid = 1` 的 10,000 字节记录（产生 2 个溢出页），随后用 `replace_existing = true` 将 `rowid = 1` 覆盖为一条 20 字节的短记录。调用 `collect_freelist_pages(&pager)` 验证原来的 2 个溢出页已全部精准归还至 Freelist！
4. **压力测试：随机乱序插入 1000 行并交给 `sqlite3 PRAGMA integrity_check`**：
   用伪随机顺序（例如 `(i * 7919) % 1000`）向临时文件插入 1000 条长度在 10 字节到 5000 字节之间随机波动的记录，提交后调用系统 `sqlite3` 执行 `PRAGMA integrity_check;`，验证返回 `ok` 且全表扫描结果与 `BTreeMap` 参考模型完全一致！

## 阶段源码实验

在干净的学习副本内切换到 `ch9`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch9
cargo test --offline --locked --test chapter_09
cargo test --offline --locked
```

下面是 `ch9` 中的 `tests/chapter_09.rs` 全文。

```rust
use mini_sqlite::{
    format::encode_record,
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all, table_btree_insert, table_tree_height},
    },
    types::{RowId, Value},
};
use std::sync::Arc;
#[test]
fn n_way_split() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    for (id, n) in [(1, 1800), (3, 1800), (2, 3000)] {
        let rec = encode_record(&[Value::Blob(vec![0; n].into())]).unwrap();
        table_btree_insert(&mut tx, root, RowId(id), &rec, false).unwrap();
    }
    assert!(table_tree_height(&tx, root).unwrap() > 1);
    assert_eq!(
        scan_table_all(&tx, root)
            .unwrap()
            .iter()
            .map(|r| r.0.0)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn root_page_one_keeps_an_ordinary_child_for_a_large_record() {
    use mini_sqlite::{
        storage::{BtreePageType, PageReader, SlottedPageRef},
        types::PageId,
    };
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let rec = encode_record(&[Value::Text("x".repeat(4000))]).unwrap();
    table_btree_insert(&mut tx, PageId::ROOT, RowId(1), &rec, false).unwrap();
    let page = tx.read_page(PageId::ROOT).unwrap();
    let view = SlottedPageRef::parse(PageId::ROOT, &page).unwrap();
    assert_eq!(view.page_type(), BtreePageType::TableInterior);
    assert!(
        scan_table_all(&tx, PageId::ROOT).unwrap()[0].1[0]
            .bit_identical(&Value::Text("x".repeat(4000)))
    );
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
