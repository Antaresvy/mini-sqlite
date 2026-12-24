# 第 16 章：Index B-Tree 深度剖析：为什么它不是 B+Tree？

> **对应代码模块**：`src/storage/btree/index.rs`、`src/storage/btree/cell.rs`、`src/sql/comparison.rs`、`tests/review_reference_cases.rs`  
> **对应初版历史 Git Tag**：`ch16-index-btree`

---

## 16.1 本章目标与架构位置：一个让无数数据库初学者翻车的“常识误区”

在大学数据库教材里，人们习惯把所有磁盘索引统称为“B+Tree”。在第 7～10 章中，我们实现的 SQLite **Table B-Tree**（页类型 `0x05` 内节点 + `0x0D` 叶子节点）也确实是一棵标准的 B+Tree：所有真实数据行都存放在 `0x0D` 叶子页里，`0x05` 内节点只存放 64 位整数 `rowid` 路由分隔键。

然而，当你打开 SQLite 官方文件格式规范，准备实现二级索引 **Index B-Tree**（页类型 `0x02` 内节点 + `0x0A` 叶子节点）时，会迎面撞上一个颠覆直觉的真相：

> **SQLite 的 Index B-Tree 不是 B+Tree，而是一棵经典 B-Tree！**

在 Index B-Tree 中，**真实的索引记录不仅存放在 `0x0A` 叶子页中，也直接存放在 `0x02` 内节点中，而且绝不会在子节点中重复存储！**

如果一个开发者带着“B+Tree 思维定势”去写索引游标或分裂逻辑，会产生三个灾难性后果：
1. **静默丢数据**：游标只扫描 `0x0A` 叶子页，直接漏掉所有躺在 `0x02` 内节点里的索引项！对一张 1000 行的表建索引后，`SELECT v FROM b WHERE v >= 1` 可能只扫出 998 行，凭空消失 2 行！
2. **分裂产生重复键或破坏格式**：如果像 B+Tree 那样分裂时把 pivot 键“复制”一份留在线上叶子页里、再提升一份到内节点，不仅违反 SQLite 磁盘格式（官方 `sqlite3 PRAGMA integrity_check` 直接报错），还会导致 `UNIQUE` 索引和范围扫描全部错乱。
3. **删除内节点键破坏树结构**：当被 `DELETE` 或 `UPDATE` 删掉的恰好是某个 `0x02` 内节点里的索引项时，你不能简单删掉这个 Cell（那会让它的 `left_child` 变成孤儿子树），必须像经典 B-Tree 教科书那样，从左子树提取最大前驱（Predecessor）顶替上来！

本章将深入 `src/storage/btree/index.rs` 的每一处精妙实现，配合官方 `sqlite3` 的 1000 行实测证据（`interior > 0 && leaf + interior == 1000`），彻底吃透 Index B-Tree 的编码、显式栈中序遍历、无重复提升分裂、前驱替换删除与复合 `DESC` 键比较。

---

## 16.2 Table B+Tree 与 Index B-Tree 的本质差异

下面这张架构对比图直观展示了两种树在物理布局、键承载位置与遍历路径上的根本区别：

[[DIAGRAM:table_vs_index_btree]]

从字节级结构到算法逻辑，二者的核心差异汇总如下：

| 对比维度 | Table B+Tree (`0x05` / `0x0D`) | Index B-Tree (`0x02` / `0x0A`) |
| :--- | :--- | :--- |
| 树类型 | B+Tree（数据全在叶子） | **经典 B-Tree（数据分布在叶子与内节点）** |
| 内节点 Cell 载荷 | `[left_child: u32][key: varint_i64]`（仅路由键） | `[left_child: u32][payload_len: varint][local_payload][overflow?]`（**完整索引记录**） |
| 叶子节点 Cell 载荷 | `[payload_len][rowid][local_payload][overflow?]` | `[payload_len: varint][local_payload][overflow?]`（无独立 rowid 头） |
| `rowid` 存放位置 | Cell 头部独立 varint | 作为最后一列拼在 Record 载荷末尾：`[col_0, ..., col_{k-1}, rowid]` |
| 内联溢出阈值（4096B 页） | `X = U - 35 = 4061` 字节 | `X = ((U - 12) * 64 / 255) - 23 = 1002` 字节（保证每页至少放 4 个 Cell） |
| 顺序遍历方式 | 只需依次访问所有 `0x0D` 叶子 | **必须做严格中序遍历**：`left_child -> cell[i] -> right_neighbor` |
| 分裂提升策略 | 复制最大键作路由分隔符 | **移动（Move）**中间 Cell body 到父 `0x02` 节点，绝不重复 |
| 删除内节点键 | 无需删除（数据只在叶子） | **前驱替换（`pop_rightmost_entry`）**从左子树最右叶提取最大项顶替 |

> **💡 SQLite 内核揭秘：为什么 SQLite 刻意把 Index 做成经典 B-Tree 而不是 B+Tree？**  
> 原因极其务实：**节省存储空间与 I/O**。Table B+Tree 的路由键只是一个 1～9 字节的整数 `rowid`，在 `0x05` 内节点中复制一份几乎没有成本。但二级索引的键可能是长达几百字节的字符串或复合列组合！如果采用 B+Tree 在每一层内节点都把完整索引键再复制一份，索引文件体积会显著膨胀，且内节点扇出（Fan-out）下降。采用经典 B-Tree 将索引记录直接留在 `0x02` 内节点（且不重复存储），既消除了冗余拷贝，又让热点上层键在下降途中就能直接命中！

---

## 16.3 索引键编码、复合 `DESC` 比较与 Cell 零拷贝视图

### 16.3.1 索引 Record 编码：`[col_0, ..., col_{k-1}, rowid]`

在 `src/storage/btree/index.rs` 中，一条二级索引项的载荷就是一笔标准的 SQLite Record，把被索引的列按声明顺序依次排列，最后追加一个 `Value::Integer(rowid.get())` 作为唯一决胜列（Tie-breaker）。即便非唯一索引上有多行具有相同的列值，末尾的 `rowid` 也能保证整棵 Index B-Tree 中的每一个完整键都是全局唯一的：

```rust
// src/storage/btree/index.rs (第 36-59 行)
pub fn encode_index_key(cols: &[Value], rowid: RowId) -> Result<Bytes> {
    let mut all = Vec::with_capacity(cols.len() + 1);
    all.extend_from_slice(cols);
    all.push(Value::Integer(rowid.get()));
    encode_record(&all)
}

pub fn decode_index_key(payload: &[u8]) -> Result<(Vec<Value>, RowId)> {
    let mut vals = decode_record(payload)?;
    let rowid_val = vals
        .pop()
        .ok_or_else(|| Error::Corrupt("index key record missing trailing rowid".into()))?;
    let rowid = match rowid_val {
        Value::Integer(r) => RowId(r),
        other => {
            return Err(Error::Corrupt(format!(
                "index key trailing rowid must be INTEGER, found {other:?}"
            )));
        }
    };
    Ok((vals, rowid))
}
```

### 16.3.2 复合索引与 `DESC` 排序比较（含 $2^{53}$ 精确整数/浮点比较）

二级索引可能是多列复合索引，且每一列可以独立声明 `ASC` 或 `DESC`（例如 `CREATE INDEX idx ON t(a ASC, b DESC)`）。在 `src/sql/comparison.rs` 中，`compare_index_key_slices` 严格按 SQLite 存储类全序 `NULL < Numeric < Text < Blob` 逐列比较，对标记为 `SortOrder::Desc` 的列翻转比较结果，而末尾的 `rowid` 决胜列保持默认的 `ASC`：

```rust
// src/sql/comparison.rs (第 147-164 行)
pub fn compare_index_key_slices(
    lhs: &[Value],
    rhs: &[Value],
    orders: &[SortOrder],
    collation: Collation,
) -> Ordering {
    let common = lhs.len().min(rhs.len());
    for i in 0..common {
        let mut ord = compare_storage_values(&lhs[i], &rhs[i], collation);
        if orders.get(i) == Some(&SortOrder::Desc) {
            ord = ord.reverse();
        }
        if ord != Ordering::Equal {
            return ord;
        }
    }
    lhs.len().cmp(&rhs.len())
}
```

而在 `compare_storage_values` 内部，混合比较 `Value::Integer(i)` 与 `Value::Real(f)` 时绝对不能偷懒写 `(i as f64).total_cmp(&f)`——当 $|i| > 2^{53}$ 时（例如 `9007199254740993_i64` 对比 `9007199254740992.0_f64`），`i as f64` 会发生精度舍入导致两个不等的值被误判为 `Ordering::Equal`！我们的 `cmp_int_real` 先检查 `f` 是否超出 `[-2^63, 2^63)` 边界，再将 `f.trunc()` 无损转为 `i128` 与 `i as i128` 比较，最后比较小数部分 `f - f.trunc()`，彻底保证全 64 位整数与 IEEE-754 双精度浮点的严格全序。

### 16.3.3 `IndexInteriorCellRef` 与溢出链零复制提升

仔细观察 `src/storage/btree/cell.rs` 中 `IndexInteriorCellRef` 的内存布局，你会发现 SQLite 设计者的神来之笔：

```rust
// src/storage/btree/cell.rs (第 160-189 行, 240-247 行)
pub struct IndexInteriorCellRef<'a> {
    pub left_child: PageId,
    pub payload_len: usize,
    pub local_payload: &'a [u8],
    pub first_overflow: Option<PageId>,
    /// 去掉前 4 字节 left_child 后，剩余字节与 IndexLeaf Cell 的格式 100% 字节级一致！
    pub leaf_body: &'a [u8],
    pub raw_cell: &'a [u8],
}

pub fn encode_index_interior_cell(left_child: PageId, leaf_cell_body: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(4 + leaf_cell_body.len());
    out.put_u32(left_child.get());
    out.put_slice(leaf_cell_body);
    out.freeze()
}
```

因为 `IndexLeaf` (`0x0A`) 与 `IndexInterior` (`0x02`) 的溢出阈值完全相同（4096B 页上都是 `1002` 字节），所以 **一个 `IndexInterior` Cell 的载荷部分（`leaf_body`）和 `IndexLeaf` Cell 在字节级上 100% 等价！** 这意味着无论是分裂时把叶子项提升到内节点，还是删除内节点时把左子树前驱拉上来顶替，我们只需原样搬运 `leaf_body` 字节切片，**完全不需要重新分配或改写它背后挂着的 Overflow Page 链表**！

---

## 16.4 显式栈中序遍历：`IndexBtreeCursor`

为了同时支持 VDBE 字节码的逐行步进（`IdxRewind` / `IdxSeek` / `IdxNext`），我们不能使用递归函数遍历索引树，必须用显式栈 `stack: Vec<IndexStackFrame>` 实现可挂起的**严格中序遍历游标**。

### 16.4.1 `IndexStackFrame` 状态机的核心不变量

来看 `IndexStackFrame` 与 `IndexBtreeCursor` 的定义（`src/storage/btree/index.rs` 第 61-85 行）：

```rust
// src/storage/btree/index.rs (第 61-85 行)
#[derive(Debug)]
struct IndexStackFrame {
    page_id: PageId,
    buf: Arc<PageBuf>,
    page_type: BtreePageType,
    cell_count: u16,
    /// 对 IndexLeaf：当前停留的 cell 下标 (`0..cell_count`)。
    /// 对 IndexInterior：当前正停留（准备产出）的 cell 下标（刚从其 left_child 返回），
    /// 或等于 `cell_count`（表示正在/刚从 right_most_child 返回）。
    slot_idx: u16,
}

pub struct IndexBtreeCursor {
    root_page: PageId,
    orders: Vec<SortOrder>,
    stack: Vec<IndexStackFrame>,
    visited_pages: HashSet<PageId>,
    exhausted: bool,
}
```

理解 `IndexBtreeCursor` 的全部奥秘，只需要记住栈顶元素 `stack.last()` 在两种页类型下的精准语义：

- **当栈顶是 `IndexLeaf` (`0x0A`)**：游标正指向该叶子页的第 `slot_idx` 个 Cell。调用 `advance()` 时：
  1. `slot_idx += 1`；若仍在 `0..cell_count` 内，直接返回 `Ok(true)`；
  2. 若本叶子页耗尽，弹出该叶子帧并向上回溯父栈帧：只要找到某个 `IndexInterior` 父帧满足 `parent.slot_idx < parent.cell_count`，说明我们刚刚遍历完 `parent.cell[slot_idx].left_child`——于是**直接停在父帧上返回 `Ok(true)`，此时 `current_entry()` 就会产出该内节点自身的 `cell[slot_idx]`！**
  3. 如果父帧的 `slot_idx == cell_count`（说明刚从 `right_most_child` 返回），继续弹出向上回溯，直到栈空标记 `exhausted = true`。
- **当栈顶是 `IndexInterior` (`0x02`)**：游标刚刚产出了内节点自身的 `cell[slot_idx]`。下一次调用 `advance()` 时，必须立刻进入它的**右邻子树**（即 `slot_idx + 1` 的 `left_child`，若 `slot_idx + 1 == cell_count` 则是 `right_most_child`），并沿该子树一路向左下潜（`descend_leftmost`）到最左叶子的第 0 个 Cell！

来看 `advance_after_current` 的完整实现——不到 40 行代码，精准实现了经典 B-Tree 的无遗漏中序状态机：

```rust
// src/storage/btree/index.rs (第 246-286 行)
fn advance_after_current(&mut self, reader: &impl PageReader) -> Result<bool> {
    let Some(top) = self.stack.last_mut() else {
        self.exhausted = true;
        return Ok(false);
    };

    if top.page_type == BtreePageType::IndexLeaf {
        top.slot_idx += 1;
        if top.slot_idx < top.cell_count {
            return Ok(true);
        }
        // 本叶子页耗尽：弹出它，并停在右侧紧邻的父内节点 Cell 上产出内节点键！
        self.stack.pop();
        while let Some(parent) = self.stack.last() {
            if parent.slot_idx < parent.cell_count {
                // 刚从 parent.cell[slot_idx].left_child 返回，
                // 因此 parent.cell[slot_idx] 本身就是下一个严格中序元素！
                return Ok(true);
            }
            // 从 parent.right_most_child 返回：继续向上弹栈。
            self.stack.pop();
        }
        self.exhausted = true;
        Ok(false)
    } else {
        // 刚产出了 interior.cell[slot_idx]：现在推进到 slot_idx + 1 并下潜其右邻子树！
        let frame = self.stack.pop().unwrap();
        let next_slot = frame.slot_idx + 1;
        let view = parse_index_page(frame.page_id, &frame.buf)?;
        let right_child = if next_slot < frame.cell_count {
            IndexInteriorCellRef::parse(view.cell_slice_from_offset(next_slot)?)?.left_child
        } else {
            view.right_most_child().unwrap()
        };
        self.stack.push(IndexStackFrame {
            slot_idx: next_slot,
            ..frame
        });
        self.descend_leftmost(reader, right_child)
    }
}
```

### 16.4.2 前缀定位 `seek_prefix` 与环路防护

在范围查询或等值查找（如 `WHERE v >= 50` 或 `WHERE v = 50`）中，我们需要 `seek_prefix(reader, key_prefix, inclusive)` 定位到整棵树中**第一个**满足前导列 `>= key_prefix`（或 `> key_prefix`）的索引项。

思考一个精妙的边界情况：如果目标键恰好就躺在一个 `0x02` 内节点里，或者满足条件的第一个键是某个 `0x02` 内节点的 `cell[lo]`，而它左边的 `left_child` 叶子页里所有键都比 `key_prefix` 小，我们的 `seek_prefix` 是怎么精准落到该内节点上的？

答案就藏在 `seek_prefix` 与 `advance_after_current` 的天作之合里：
1. 在每个 `IndexInterior` 页内二分查找第一个满足 `cell_prefix >= key_prefix` 的下标 `lo`，将 `(page_id, slot_idx: lo)` 压栈，然后**总是下降到 `cell[lo].left_child`**（因为左子树末尾可能存在前缀同样等于 `key_prefix`、但 `rowid` 更小的记录！）；
2. 到达 `IndexLeaf` 后同样二分查找 `lo`；如果该叶子页所有键都小于 `key_prefix`（即 `lo >= count`），我们只需调用 `self.advance_after_current(reader)`——它会自动弹出这个叶子帧，**恰好停在父内节点的 `slot_idx = lo` 上**，瞬间命中内节点键！

来看 `seek_prefix` 的完整实现（`src/storage/btree/index.rs` 第 107-189 行）：

```rust
// src/storage/btree/index.rs (第 107-189 行)
pub fn seek_prefix(
    &mut self,
    reader: &impl PageReader,
    key_prefix: &[Value],
    inclusive: bool,
) -> Result<bool> {
    self.stack.clear();
    self.visited_pages.clear();
    self.exhausted = false;

    let mut cur_id = self.root_page;
    loop {
        self.push_guard(cur_id)?;
        let buf = reader.read_page(cur_id)?;
        let view = parse_index_page(cur_id, &buf)?;
        let page_type = view.page_type();
        let count = view.cell_count();

        // 在当前页内二分查找第一个满足 `cell_prefix >= (或 >) key_prefix` 的下标
        let mut lo = 0u16;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let payload = match page_type {
                BtreePageType::IndexLeaf => {
                    IndexLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?
                        .read_full_payload(reader)?
                }
                BtreePageType::IndexInterior => {
                    IndexInteriorCellRef::parse(view.cell_slice_from_offset(mid)?)?
                        .read_full_payload(reader)?
                }
                _ => unreachable!(),
            };
            let (vals, _) = decode_index_key(&payload)?;
            let prefix_len = key_prefix.len().min(vals.len());
            let ord = compare_index_key_slices(
                &vals[..prefix_len],
                key_prefix,
                &self.orders,
                Collation::Binary,
            );
            let go_right = if inclusive {
                ord == Ordering::Less
            } else {
                ord != Ordering::Greater
            };
            if go_right {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }

        if page_type == BtreePageType::IndexLeaf {
            self.stack.push(IndexStackFrame {
                page_id: cur_id,
                buf,
                page_type,
                cell_count: count,
                slot_idx: lo,
            });
            if lo >= count {
                // 该叶子页所有键都小于目标前缀：向上回溯，自动落到右侧父内节点 Cell 上！
                return self.advance_after_current(reader);
            }
            return Ok(true);
        } else {
            let next_child = if lo < count {
                IndexInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
            } else {
                view.right_most_child().unwrap()
            };
            self.stack.push(IndexStackFrame {
                page_id: cur_id,
                buf,
                page_type,
                cell_count: count,
                slot_idx: lo,
            });
            cur_id = next_child;
        }
    }
}
```

同时，每次压栈前 `push_guard` 都会检查 `stack.len() >= MAX_BTREE_DEPTH` 以及 `visited_pages.insert(pid)`，防止恶意损坏的磁盘文件通过制造页指针环路让数据库陷入死循环。

---

## 16.5 插入分裂（无重复提升）与删除（内节点前驱替换）

### 16.5.1 插入分裂：`partition_index_leaf_promote` 与移动语义

向 Index B-Tree 插入新项时，除了在叶子页和内节点上检查 `UNIQUE` 约束（注意 SQL 标准：`NULL` 与 `NULL` 互不冲突，因此只有 `has_no_nulls(&full_key[..prefix_len])` 时才触发 `UNIQUE` 冲突！），最关键的区别发生在**叶子页溢出分裂**时。

看 `partition_index_leaf_promote`（`src/storage/btree/index.rs` 第 666-712 行）：

```rust
// src/storage/btree/index.rs (第 666-712 行)
fn partition_index_leaf_promote(cells: &[Bytes]) -> Result<(Vec<Vec<Bytes>>, Vec<Bytes>)> {
    let max_cap = crate::storage::io::PAGE_SIZE - BtreePageType::IndexLeaf.header_size();
    if cells.len() >= 3 {
        let mid = cells.len() / 2;
        let left = &cells[..mid];       // 0 .. mid-1
        let right = &cells[mid + 1..];  // mid+1 .. len-1（注意：跳过 mid！）
        let l_cost: usize = left.iter().map(|b| 2 + cell_slot_footprint(b.len())).sum();
        let r_cost: usize = right.iter().map(|b| 2 + cell_slot_footprint(b.len())).sum();
        if l_cost <= max_cap && r_cost <= max_cap {
            return Ok((
                vec![left.to_vec(), right.to_vec()],
                vec![cells[mid].clone()], // cells[mid] 被直接“移动”提升到父 0x02 节点！
            ));
        }
    }

    // 变长记录多路分裂兜底：[g0], promoted[0], [g1], promoted[1], [g2], ...
    let mut groups: Vec<Vec<Bytes>> = Vec::new();
    let mut promoted: Vec<Bytes> = Vec::new();
    let mut cur: Vec<Bytes> = Vec::new();
    let mut cur_cost = 0usize;

    for (idx, cell) in cells.iter().enumerate() {
        let cost = 2 + cell_slot_footprint(cell.len());
        if !cur.is_empty() && cur_cost + cost > max_cap {
            groups.push(std::mem::take(&mut cur));
            cur_cost = 0;
            if idx + 1 < cells.len() {
                promoted.push(cell.clone());
                continue;
            }
        }
        cur.push(cell.clone());
        cur_cost += cost;
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    if groups.len() != promoted.len() + 1 {
        while promoted.len() + 1 > groups.len() {
            let p = promoted.pop().unwrap();
            groups.push(vec![p]);
        }
    }
    Ok((groups, promoted))
}
```

请重点品味第 670-677 行：左半页拿 `cells[..mid]`，右半页拿 `cells[mid + 1..]`，而 **`cells[mid]` 既不在左叶，也不在右叶**，而是被放进 `promoted_leaf_bodies` 返回给父节点！父节点收到分裂结果后，用 `encode_index_interior_cell(left_pid, &body)` 把它拼成一条 `0x02` 内节点 Cell 写入父页。

如果父内节点插入提升键后也满了，同样按 `mid = leaf_bodies.len() / 2` 把中间的 `leaf_bodies[mid]` 移动提升到更上一层；若是根节点分裂，则在 `root_page` 原地重写为新的 `0x02` 内节点，树高加 1。整个过程中，任意一条索引记录在整棵树里**有且仅出现一次**！

### 16.5.2 删除内节点键：`pop_rightmost_entry` 前驱替换

现在看删除（`index_btree_delete`）。如果目标键在 `0x0A` 叶子页里，直接移除该 Cell 并释放其可能挂载的 Overflow 链即可。但如果目标键恰好落在某个 `0x02` 内节点的 `keys[idx]` 位置呢？

算法步骤非常优雅：
1. 进入 `children[idx]`（即该内节点键的左子树），调用 `pop_rightmost_entry` 沿着 `right_most_child` 一路向右下降到底部叶子页；
2. 取出并移除该叶子页的最后一个 Cell（也就是严格小于目标键、但大于左子树所有其他键的**最大前驱** `pred_body`），注意**绝不释放 `pred_body` 的 Overflow 链**，因为它要整体搬家到内节点继续服役；
3. 释放被删目标键原本的溢出链 `free_overflow_chain(tx, ovf_ptrs[idx])?`，用 `pred_body` 原地替换 `leaf_bodies[idx]`，重新编码并写回该 `0x02` 内节点！

来看 `src/storage/btree/index.rs` 中的真实代码：

```rust
// src/storage/btree/index.rs (第 828-857 行，内节点命中分支)
if idx < keys.len()
    && compare_index_key_slices(&keys[idx], target_key, orders, Collation::Binary)
        == Ordering::Equal
{
    // 目标键直接位于当前 0x02 内节点中！
    // 从左子树 children[idx] 的最右叶提取最大前驱顶替上来。
    let Some((pred_body, _pred_key)) = pop_rightmost_entry(tx, children[idx], depth + 1)?
    else {
        return Ok(false);
    };
    free_overflow_chain(tx, ovf_ptrs[idx])?;
    leaf_bodies[idx] = pred_body;

    let int_cells: Vec<Bytes> = children[..leaf_bodies.len()]
        .iter()
        .zip(leaf_bodies.iter())
        .map(|(&ch, b)| encode_index_interior_cell(ch, b))
        .collect();
    let rmc = *children.last().unwrap();
    if cells_fit_in_page(page_id, BtreePageType::IndexInterior, &int_cells) {
        crate::storage::btree::balance::write_compacted_with_page1_guard(
            tx,
            page_id,
            BtreePageType::IndexInterior,
            Some(rmc),
            &int_cells,
        )?;
    }
    return Ok(true);
}
```

以及 `pop_rightmost_entry` 的实现（第 865-906 行）：

```rust
// src/storage/btree/index.rs (第 865-906 行)
fn pop_rightmost_entry(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<Option<(Bytes, Vec<Value>)>> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt("Index B-Tree cycle in pop_rightmost_entry".into()));
    }
    let page_arc = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &page_arc)?;
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            if view.cell_count() == 0 {
                return Ok(None);
            }
            let last_idx = view.cell_count() - 1;
            let last_cell = IndexLeafCellRef::parse(view.cell_slice_from_offset(last_idx)?)?;
            let payload = last_cell.read_full_payload(tx)?;
            let decoded = decode_record(&payload)?;
            let body = Bytes::copy_from_slice(last_cell.raw_cell);

            let mut remaining = Vec::with_capacity(last_idx as usize);
            for i in 0..last_idx {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                remaining.push(Bytes::copy_from_slice(c.raw_cell));
            }
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::IndexLeaf,
                None,
                &remaining,
            )?;
            Ok(Some((body, decoded)))
        }
        BtreePageType::IndexInterior => {
            let rmc = view.right_most_child().unwrap();
            pop_rightmost_entry(tx, rmc, depth + 1)
        }
        _ => unreachable!(),
    }
}
```

最后，当 `DROP TABLE` 需要释放整棵索引树时，`free_index_btree`（第 913-961 行）与 `free_table_btree` 有一个极其关键的区别：**在 `BtreePageType::IndexInterior` 分支中，除了递归释放所有子页 `children`，还必须遍历每个内节点 Cell 并释放它们各自挂载的 `first_overflow` 溢出链**——因为内节点里存着真实索引记录，长字符串索引键完全可能在内节点上挂载 Overflow Page！

```rust
// src/storage/btree/index.rs (第 913-961 行)
pub fn free_index_btree(tx: &mut impl PageWriter, root_page: PageId) -> Result<()> {
    free_index_btree_recursive(tx, root_page, 0)
}

fn free_index_btree_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt("Index B-Tree cycle during DROP".into()));
    }
    let buf = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &buf)?;
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
            }
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
        }
        BtreePageType::IndexInterior => {
            let mut children = Vec::with_capacity(view.cell_count() as usize + 1);
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
                children.push(c.left_child);
            }
            children.push(view.right_most_child().unwrap());
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
            for ch in children {
                free_index_btree_recursive(tx, ch, depth + 1)?;
            }
        }
        _ => {}
    }
    free_page(tx, page_id)
}
```

---

## 16.6 工程避坑与真实踩坑复盘：1000 行索引为什么少了 2 行？

在开发 Index B-Tree 时，我们特意设计了一个针对物理结构的诊断函数 `count_index_cells_by_level(reader, root_page) -> Result<(usize, usize)>`（`src/storage/btree/index.rs` 第 348-390 行），分别统计一棵 Index B-Tree 中 `0x0A` 叶子页的 Cell 总数和 `0x02` 内节点的 Cell 总数：

```rust
// src/storage/btree/index.rs (第 348-390 行)
pub fn count_index_cells_by_level(
    reader: &impl PageReader,
    root_page: PageId,
) -> Result<(usize, usize)> {
    fn walk(
        reader: &impl PageReader,
        pid: PageId,
        depth: usize,
        leaf_total: &mut usize,
        interior_total: &mut usize,
    ) -> Result<()> {
        if depth >= MAX_BTREE_DEPTH {
            return Err(Error::Corrupt("Index B-Tree cycle".into()));
        }
        let buf = reader.read_page(pid)?;
        let view = parse_index_page(pid, &buf)?;
        match view.page_type() {
            BtreePageType::IndexLeaf => {
                *leaf_total += view.cell_count() as usize;
                Ok(())
            }
            BtreePageType::IndexInterior => {
                *interior_total += view.cell_count() as usize;
                for i in 0..view.cell_count() {
                    let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                    walk(reader, c.left_child, depth + 1, leaf_total, interior_total)?;
                }
                walk(reader, view.right_most_child().unwrap(), depth + 1, leaf_total, interior_total)
            }
            _ => unreachable!(),
        }
    }
    let (mut leaf, mut interior) = (0, 0);
    walk(reader, root_page, 0, &mut leaf, &mut interior)?;
    Ok((leaf, interior))
}
```

当我们用官方 `sqlite3` 创建表 `b(v INTEGER)`、插入 `1..=1000` 并执行 `CREATE INDEX ix_b ON b(v)` 后，运行 `count_index_cells_by_level` 得到了一个极具说服力的数字：

- **叶子节点 Cell 数**：`leaf = 998`
- **内节点 Cell 数**：`interior = 2`（根页是 `0x02` 内节点，持有 2 个真实索引项和 3 个叶子页指针）
- **总数恒等式**：`leaf + interior == 1000`，且 `interior > 0`！

| 遍历实现 | 扫到的行数 | 是否通过 `PRAGMA integrity_check` | 隐患 |
| :--- | :--- | :--- | :--- |
| 错误的“B+Tree 叶子扫描器” | **998 行** | —（只读不改） | **静默丢掉 2 行！**且在 100 行以内的小表测试里（单叶未分裂，`interior == 0`）完全测不出来！ |
| 正确的显式栈中序遍历 `IndexBtreeCursor` | **1000 行** | `ok` | 严格按 `1, 2, ..., 1000` 有序输出，覆盖所有叶子与内节点 |

> **🦀 Rust 惯用法与避坑：为什么只测 10 行数据的单元测试会让你产生致命幻觉？**  
> 在 4096 字节页上，一条 `(INTEGER, rowid)` 索引记录大约只占 10～12 字节，单个 `0x0A` 根叶子页能塞下 300 多条记录。如果你的索引测试只插 10 条、50 条甚至 100 条数据，整棵 Index B-Tree 根本不会分裂，永远只有 1 个叶子页（`interior == 0`），叶子扫描和真正的中序遍历表现一模一样！直到生产环境数据量突破 400 行发生第一次分裂，内节点 `0x02` 出现，缺失数据的 Bug 才会突然爆发。**编写 B-Tree 测试时，必须显式断言 `interior > 0` 且 `leaf + interior == N`！**

另一个容易忽略的细节是 **1200 字节长文本索引的 Overflow Page**。因为 `IndexLeaf` / `IndexInterior` 的内联阈值是 `1002` 字节（远小于 `TableLeaf` 的 `4061` 字节），所以一条 1200 字节的字符串在主表 `TableLeaf` 里是完全内联的，但一旦给它建索引 `CREATE INDEX ix_a ON a(v)`，它在 Index B-Tree 里就会**立刻触发 Overflow Page 分配**！在 `IndexLeafCellRef::read_full_payload` 与 `IndexInteriorCellRef::read_full_payload` 中正确拼接溢出链，是双向兼容官方 `sqlite3` 的硬指标。

---

## 16.7 与系统其余模块的集成：从存储层到 VDBE 索引指令

`IndexBtreeCursor` 与 `index_btree_insert` / `index_btree_delete` / `free_index_btree` 向上无缝对接了两大子系统：

1. **写路径（第 15 章）**：`CREATE INDEX` 批量回填、`INSERT` 同步写入、`UPDATE` 删旧插新、`DELETE` 同步清理、`DROP TABLE` 全页回收。
2. **读路径（第 14、17、18 章）**：VDBE 的 `VmCursor::Index { cursor: IndexBtreeCursor, current }` 直接驱动六条索引指令：
   - `OpenReadIndex`：构造 `IndexBtreeCursor::new(root_page, orders)`；
   - `IdxRewind` / `IdxSeek` / `IdxNext`：分别调用 `cursor.rewind`、`cursor.seek_prefix`、`cursor.advance`；
   - `IdxKeyCol` / `IdxRowid`：直接从缓存的 `current: Some((cols, rid))` 提取索引列值和回表 `rowid`，再交给 `SeekRowid` 去主表 B+Tree 取完整行。

---

## 16.8 测试验证与 sqlite3 互测

我们在 `src/storage/btree/index.rs` 与 `tests/review_reference_cases.rs` 中构建了双向互测：既让 `mini-sqlite` 读取官方 `sqlite3` 生成的 1000 行索引 + 1200B 溢出索引，也让官方 `sqlite3` 用 `PRAGMA integrity_check` 和 `dbstat` 虚拟表检验 `mini-sqlite` 写出的索引文件！

```rust
// tests/review_reference_cases.rs (第 45-79 行)
#[test]
fn review_case_2_1000_row_index_covers_interior_keys_without_missing_rows() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index_interior.db");

    {
        let db = Database::open(&db_path).unwrap();
        db.execute("CREATE TABLE b(v INTEGER);").unwrap();
        let vals: Vec<String> = (1..=1000).map(|i| format!("({i})")).collect();
        db.execute(&format!("INSERT INTO b VALUES {};", vals.join(",")))
            .unwrap();
        db.execute("CREATE INDEX ix_b ON b(v);").unwrap();

        let snap = db.begin_read_snapshot().unwrap();
        let cat = mini_sqlite::catalog::Catalog::load(&snap).unwrap();
        let ix = cat.indexes.iter().find(|i| i.name == "ix_b").unwrap();
        let (leaf, interior) = count_index_cells_by_level(&snap, ix.root_page).unwrap();
        assert!(interior > 0, "expected interior keys, got leaf={leaf} interior={interior}");
        assert_eq!(leaf + interior, 1000);
        drop(snap);

        // 通过 Index B-Tree 范围扫描必须完整返回全部 1000 行，绝不漏掉内节点键！
        let res = db
            .execute("SELECT v FROM b WHERE v >= 1 ORDER BY v ASC;")
            .unwrap();
        assert_eq!(res.rows.len(), 1000);
        db.prepare_for_sqlite3().unwrap();
    }

    let out = Command::new("sqlite3")
        .arg(&db_path)
        .arg("PRAGMA integrity_check;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}
```

> **🔬 动手与 sqlite3 互测：亲眼用 `dbstat` 虚拟表验证 `0x02` 内节点与 `overflow` 页**  
> 在终端执行以下官方 `sqlite3` 命令，直接透视 `ix_a` 和 `ix_b` 的物理页类型分布：
> ```bash
> sqlite3 /tmp/idx_demo.db "
>   PRAGMA page_size=4096;
>   CREATE TABLE a(v TEXT);
>   INSERT INTO a VALUES(printf('%01200d', 0));
>   CREATE INDEX ix_a ON a(v);
>   CREATE TABLE b(v INTEGER);
>   WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<1000)
>     INSERT INTO b SELECT i FROM seq;
>   CREATE INDEX ix_b ON b(v);
>   SELECT name, pagetype, count(*), sum(ncell) FROM dbstat WHERE name IN ('ix_a','ix_b') GROUP BY name, pagetype;
> "
> ```
> 你会清晰看到：`ix_a` 有一张 `leaf` 页和一张 `overflow` 页；`ix_b` 有一张 `internal` 页（`sum(ncell) > 0`）和若干 `leaf` 页，两者 `sum(ncell)` 之和恰好等于 `1000`！再运行 `cargo test --test review_reference_cases`，确认 `review_case_1` 与 `review_case_2` 全部绿色通过。

---

## 16.9 本章小结

本章彻底揭开了 SQLite Index B-Tree 的真实面貌：

1. **经典 B-Tree 而非 B+Tree**：`0x02` 内节点直接存储真实索引记录而不向下复制，使得 `leaf_cells + interior_cells == N` 且 `interior_cells > 0`。
2. **显式栈严格中序遍历**：`IndexBtreeCursor` 利用 `IndexStackFrame` 的 `slot_idx` 语义，在叶子耗尽回溯父帧时产出内节点键，再推进到右邻子树最左叶，完美兼容 `seek_prefix` 定位与 VDBE 逐行步进。
3. **无重复分裂与前驱替换删除**：`partition_index_leaf_promote` 将中间键**移动**提升至父节点；`index_btree_delete` 在命中内节点时通过 `pop_rightmost_entry` 拉取左子树最大前驱顶替，并复用 `leaf_body` 实现溢出链零拷贝搬迁；`free_index_btree` 同步释放内节点与叶子的所有溢出链。

现在底层已经同时拥有了高速的 `Table B+Tree`（按 `rowid` $O(\log N)$ 定位）和 `Index B-Tree`（按索引列 $O(\log N + K)$ 范围扫描）。下一章，我们就来打造查询规划器（Planner & Optimizer），教数据库自动把一条 SQL `WHERE` 翻译成 `RowidSeek` 或 `IndexScan`，并复盘一个极其隐蔽的 **P1-1 亲和性丢失线上级 Bug**！

---

## 16.10 动手练习与思考题

1. **验证 `DESC` 复合索引扫描**：建表 `CREATE TABLE scores(dept TEXT, score INTEGER)` 并建立降序复合索引 `CREATE INDEX idx_ds ON scores(dept ASC, score DESC)`，插入 500 条随机数据。调用 `scan_index_all(&snap, ix.root_page, &[SortOrder::Asc, SortOrder::Desc])`，验证返回结果严格满足 `dept` 升序、`score` 降序，且经过官方 `sqlite3 PRAGMA integrity_check` 为 `ok`。
2. **模拟删除全部内节点键**：在 1000 行的 `b(v INTEGER)` 表上建索引 `ix_b`，先找出哪些 `v` 值恰好落在 `0x02` 根内节点上，然后只用 `DELETE FROM b WHERE v = ?` 精准删除这几个内节点键！随后重新扫描索引并运行 `PRAGMA integrity_check`，验证 `pop_rightmost_entry` 前驱替换后的树依然严格有序且无任何孤立页。
3. **思考题（覆盖索引与回表优化）**：在 `IndexBtreeCursor` 中，每条索引项已经包含了 `[col_0, ..., col_{k-1}, rowid]`。如果用户执行 `SELECT v FROM b WHERE v >= 100 AND v <= 200`（查询所需的所有列都已经在索引里了），当前执行计划仍然会做一次 `IdxRowid -> SeekRowid` 回表。请思考：在什么条件下可以安全跳过 `SeekRowid` 实现 **Covering Index（覆盖索引）**？如果 `b` 表还有额外的 `WHERE other_col > 0` 呢？
4. **思考题（前驱替换导致内节点溢出）**：在 `index_delete_recursive` 的内节点前驱替换中，我们用 `pred_body` 替换了被删的 `leaf_bodies[idx]`。如果被删的键很短（比如 10 字节），而拉上来的前驱键很长（比如 900 字节），导致替换后的 `0x02` 内节点超过了 4096 字节怎么办？请结合 `cells_fit_in_page` 设计一套内节点重平衡或分裂补救流程。

## 阶段源码实验（v2）

以下是从**独立的教学源码标签 `v2-ch16-index-btree`** 直接读取的完整测试文件。此版本是逐章可编译的阶段实现；本章其他较晚出现的 SQL 或综合审核实验应在 `v2-ch24-final` 中运行。在学习副本中切换标签，不要切换有未提交修改的工作区。

```bash
git switch --detach v2-ch16-index-btree
cargo test --offline --locked --test chapter_16
```

文件 `tests/chapter_16.rs`：

```rust
use mini_sqlite::{
    storage::btree::{decode_index_key, encode_index_key},
    types::{RowId, Value},
};
#[test]
fn key_preserves_rowid() {
    let k = encode_index_key(&[Value::Text("x".repeat(1200))], RowId(42)).unwrap();
    let (cols, id) = decode_index_key(&k).unwrap();
    assert_eq!(id, RowId(42));
    assert_eq!(cols, vec![Value::Text("x".repeat(1200))]);
}
```

可进一步运行该阶段全部测试：`cargo test --offline --locked`。先阅读本阶段断言，再对照前一章的源码增量；如需复核全部阶段，无需手动切换主仓库，运行最终工程中的 `python3 book/verify_chapter_versions.py` 即可。
