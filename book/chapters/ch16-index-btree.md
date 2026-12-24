# 第 16 章：Index B-Tree 深度剖析：为什么它不是 B+Tree？

> **对应代码模块**：`src/storage/btree/index.rs`、`src/storage/btree/cell.rs`、`src/sql/comparison.rs`、`tests/review_reference_cases.rs`  
> **对应教学标签**：`ch16`。章末的阶段测试在此标签运行。正文的完整 CLI 与跨模块回归测试在 `ch24` 仓库根目录运行。

---

## 16.1 本章目标与架构位置：一个让无数数据库初学者翻车的“常识误区”

在大学数据库教材里，人们习惯把所有磁盘索引统称为“B+Tree”。在第 7～10 章中，我们实现的 SQLite **Table B-Tree**（页类型 `0x05` 内节点 + `0x0D` 叶子节点）也确实是一棵标准的 B+Tree：所有真实数据行都存放在 `0x0D` 叶子页里，`0x05` 内节点只存放 64 位整数 `rowid` 路由分隔键。

然而，当你打开 SQLite 官方文件格式规范，准备实现二级索引 **Index B-Tree**（页类型 `0x02` 内节点 + `0x0A` 叶子节点）时，会迎面撞上一个颠覆直觉的真相：

> **SQLite 的 Index B-Tree 不是 B+Tree，而是一棵经典 B-Tree！**

在 Index B-Tree 中，**真实的索引记录不仅存放在 `0x0A` 叶子页中，也直接存放在 `0x02` 内节点中，而且绝不会在子节点中重复存储！**

如果一个开发者带着“B+Tree 思维定势”去写索引游标或分裂逻辑，会产生三个灾难性后果：
1. **静默丢数据**：游标只扫描 `0x0A` 叶子页，直接漏掉所有躺在 `0x02` 内节点里的索引项！对一张 1000 行的表建索引后，`SELECT v FROM b WHERE v >= 1` 可能只扫出 998 行，凭空消失 2 行！
2. **分裂产生重复键或破坏格式**：如果像 B+Tree 那样分裂时把 pivot 键“复制”一份留在线上叶子页里、再提升一份到内节点，不仅违反 SQLite 磁盘格式（官方 `sqlite3 PRAGMA integrity_check` 直接报错），还会导致 `UNIQUE` 索引和范围扫描全部错乱。
3. **删除内节点键破坏树结构**：当被 `DELETE` 或 `UPDATE` 删掉的恰好是某个 `0x02` 内节点里的索引项时，你不能简单删掉这个 Cell（那会让它的 `left_child` 变成孤儿子树），应先评估左子树最大前驱或右子树最小后继是否可安全搬移；若两侧都无法安全替换，则在同一事务内进行保守重建。

本章将深入 `src/storage/btree/index.rs` 的每一处精妙实现，配合官方 `sqlite3` 的 1000 行实测证据（`interior > 0 && leaf + interior == 1000`），彻底吃透 Index B-Tree 的编码、显式栈中序遍历、无重复提升分裂、前驱/后继安全替换及保守重建与复合 `DESC` 键比较。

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
| 删除内节点键 | 无需删除（数据只在叶子） | **安全前驱或后继替换**；若源叶将空或父页装不下则重新组织索引树 |

> **💡 SQLite 内核揭秘：为什么 SQLite 刻意把 Index 做成经典 B-Tree 而不是 B+Tree？**  
> 原因极其务实：**节省存储空间与 I/O**。Table B+Tree 的路由键只是一个 1～9 字节的整数 `rowid`，在 `0x05` 内节点中复制一份几乎没有成本。但二级索引的键可能是长达几百字节的字符串或复合列组合！如果采用 B+Tree 在每一层内节点都把完整索引键再复制一份，索引文件体积会显著膨胀，且内节点扇出（Fan-out）下降。采用经典 B-Tree 将索引记录直接留在 `0x02` 内节点（且不重复存储），既消除了冗余拷贝，又让热点上层键在下降途中就能直接命中！

---

## 16.3 索引键编码、复合 `DESC` 比较与 Cell 零拷贝视图

### 16.3.1 索引 Record 编码：`[col_0, ..., col_{k-1}, rowid]`

在 `src/storage/btree/index.rs` 中，一条二级索引项的载荷就是一笔标准的 SQLite Record，把被索引的列按声明顺序依次排列，最后追加一个 `Value::Integer(rowid.get())` 作为唯一决胜列（Tie-breaker）。即便非唯一索引上有多行具有相同的列值，末尾的 `rowid` 也能保证整棵 Index B-Tree 中的每一个完整键都是全局唯一的：

```rust
// src/storage/btree/index.rs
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
// src/sql/comparison.rs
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

而在 `compare_storage_values` 内部，混合比较 `Value::Integer(i)` 与 `Value::Real(f)` 时绝对不能偷懒写 `(i as f64).total_cmp(&f)`——当 $|i| > 2^{53}$ 时（例如 `9007199254740993_i64` 对比 `9007199254740992.0_f64`），`i as f64` 会发生精度舍入导致两个不等的值被误判为 `Ordering::Equal`！我们的 `cmp_int_real` 先检查 `f` 是否超出 `[-2^63, 2^63)` 边界，再将 `f.trunc()` 无损转为 `i128` 与 `i as i128` 比较，最后比较小数部分 `f - f.trunc()`，保证全 64 位整数与 IEEE-754 双精度浮点的数值等价类有一致的全序。

### 16.3.3 `IndexInteriorCellRef` 与溢出链零复制提升

仔细观察 `src/storage/btree/cell.rs` 中 `IndexInteriorCellRef` 的内存布局，你会发现 SQLite 设计者的神来之笔：

```rust
// src/storage/btree/cell.rs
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

来看 `IndexStackFrame` 与 `IndexBtreeCursor` 的定义（`src/storage/btree/index.rs`）：

```rust
// src/storage/btree/index.rs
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
// src/storage/btree/index.rs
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

来看 `seek_prefix` 的完整实现（`src/storage/btree/index.rs`）：

```rust
// IndexBtreeCursor::seek_prefix (src/storage/btree/index.rs)
    pub fn seek_prefix(
        &mut self,
        reader: &impl PageReader,
        key_prefix: &[Value],
        inclusive: bool,
    ) -> Result<bool> {
        if key_prefix.len() > self.orders.len() {
            return Err(Error::Execution(
                "index seek prefix exceeds indexed columns".into(),
            ));
        }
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

            // Binary search for first cell where `cell_prefix >= (or >) key_prefix`.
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
                if vals.len() != self.orders.len() {
                    return Err(Error::Corrupt("index key arity mismatch in seek".into()));
                }
                let prefix_len = key_prefix.len();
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

## 16.5 插入与删除：以完整索引键次序和页所有权为核心

本章初稿只演示“分裂时移动中间键”和“删除时前驱替换”，但第四轮实机验收揭示了隐藏前提：移动记录必须同时满足源节点仍有记录、目标页能容纳新记录、记录和溢出链恰好存在一份。任何一条不成立，都不能返回成功。

### 16.5.1 唯一性检查先于插入

假设表中已有 `(k=333,rowid=333)`，它恰好是根内节点的真实记录。准备插入 `(k=333,rowid=1001)`。完整键比较结果为“大于”，于是按旧算法向右子树下降；旧实现只检查将要访问的下一个内节点键，却漏掉刚跨过的前一个键。右侧叶子完全可能没有 `333`——该真实记录已移动到父节点。这样两个不同 rowid 相同 k 的记录都被插入，破坏 SQL UNIQUE。

修订版在分配任何溢出页之前，用索引列前缀做全树 lower bound 的独立检查：

- 对有 k 列的索引，查询前缀只包含这 k 列；rowid 只用来唯一标识物理条目，不参与唯一约束。
- `seek_prefix` 沿着根到叶做 lower bound 二分。若落点叶页没有满足条件的记录，游标向上回溯，访问真实的内节点键。它并不要求索引键必须出现在叶子。
- 找到第一项大于等于待插前缀后，判断索引列按对应 ASC/DESC、存储类比较规则是否相等。由于中序序列有序，相同前缀天然形成连续区间，检查第一个足够；无需扫完整棵树。
- 若任一索引列为 NULL，SQLite 的 UNIQUE 不把这些 NULL 当成相等约束；可以保存多条相同的含 NULL 组合。物理完整键仍应严格递增。

以下为当前已编译的实际入口：

```rust
pub fn index_btree_insert(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
    unique: bool,
) -> Result<()> {
    if cols.len() != orders.len() {
        return Err(Error::Corrupt(
            "index key arity disagrees with index metadata".into(),
        ));
    }

    // UNIQUE compares only indexed columns, not rowid. Lower-bound search
    // across the whole B-Tree visits an interior pivot as well as its leaves.
    // Do this before allocating any overflow pages for the new record.
    if unique && has_no_nulls(cols) {
        let mut cursor = IndexBtreeCursor::new(root_page, orders.to_vec());
        if cursor.seek_prefix(tx, cols, true)? {
            let (existing, _) = cursor.current_entry(tx)?;
            if existing.len() != cols.len() {
                return Err(Error::Corrupt("index key arity mismatch".into()));
            }
            if compare_index_key_slices(&existing, cols, orders, Collation::Binary)
                == Ordering::Equal
            {
                return Err(Error::Constraint(
                    "UNIQUE constraint failed on index".into(),
                ));
            }
        }
    }

    let mut full_key = cols.to_vec();
    full_key.push(Value::Integer(rowid.get()));
    let encoded_payload = encode_record(&full_key)?;
    let new_leaf_body = encode_index_leaf_cell(tx, &encoded_payload)?;
    insert_raw_entry(tx, root_page, &full_key, &new_leaf_body, orders)
}
```

这样拒绝重复值时尚未分配溢出页，也就不会在普通约束失败中制造泄漏。后续分配和写入仍需处于 `StatementGuard` 中：它承担 I/O 失败或页重排失败后的回滚职责。

### 16.5.2 字节平衡，而非数量中位数

对于页容量为 4096 字节的索引，任意记录的 local payload 不超过 1002 字节，超过阈值的余量进入 overflow；索引叶 Cell 还包括 payload 长度 varint、可能的溢出指针，以及页槽位开销。内节点格式再附加 4 字节左孩子指针。单纯按 Cell 数量一刀切，可能使其中一页的字节数超过容量。

本次修订利用每次插入最多新增一个提升键、单个 Cell local 尺寸受限的前提，枚举所有非边缘 pivot，检查左右页面的实际字节成本；选出同时能容纳、平衡程度最好的 pivot。找不到合法 pivot 就返回错误（不能写入半成品）。

```rust
fn choose_split_pivot(bodies: &[Bytes], page_type: BtreePageType) -> Result<usize> {
    let ptr_bytes = if page_type == BtreePageType::IndexInterior {
        4
    } else {
        0
    };
    let capacity = crate::storage::io::PAGE_SIZE - page_type.header_size();
    let cost = |body: &Bytes| 2 + cell_slot_footprint(body.len() + ptr_bytes);
    let total: usize = bodies.iter().map(cost).sum();
    let mut left = 0usize;
    let mut best: Option<(usize, usize)> = None;
    for (i, body) in bodies.iter().enumerate() {
        let pivot_cost = cost(body);
        let right = total - left - pivot_cost;
        if i > 0 && i + 1 < bodies.len() && left <= capacity && right <= capacity {
            let imbalance = left.abs_diff(right);
            if best.is_none_or(|(old, _)| imbalance < old) {
                best = Some((imbalance, i));
            }
        }
        left += pivot_cost;
    }
    best.map(|(_, i)| i)
        .ok_or_else(|| Error::Corrupt("no legal byte-balanced index split".into()))
}

fn partition_index_leaf_promote(cells: &[Bytes]) -> Result<(Vec<Vec<Bytes>>, Vec<Bytes>)> {
    let mid = choose_split_pivot(cells, BtreePageType::IndexLeaf)?;
    Ok((
        vec![cells[..mid].to_vec(), cells[mid + 1..].to_vec()],
        vec![cells[mid].clone()],
    ))
}
```

`cells[..mid]` 留在左孙页，`cells[mid+1..]` 留在右孙页，而 `cells[mid]` 只被移动至父节点。父节点装不下时同样应用字节平衡策略，但成本还计入每条内节点 Cell 的 4 字节孩子指针。这个版次的索引分裂在验证左右实际字节成本后采用两路分裂，不要与第 9 章 v7 修复后的表树多路变长分裂混淆。表树的平衡规则与表树完整性核查发生了修订，但本章索引实现没有因 v7/v8 的这些修订改用另一种分裂算法。库中保留向量形式的分裂结果接口，当前每次索引分裂实际提升一项。

### 16.5.3 删除内节点键：先证明能够安全移动

旧删除实现有两个非常危险的分支：当目标处于内节点而左子树最右叶已经为空时，返回 `Ok(false)`；当替换记录导致父页超容量时，仍返回成功，尽管源叶已经失去前驱。若上层 DML 继续删除表记录，索引中留下真实的旧键或失去替换键。下文用 1000 行索引检查这条路径。删除全部行后，索引也必须为空。

新版采用两层策略：

1. 普通叶删除：非根叶移除后仍有记录，就重写该叶并释放目标记录自己的 overflow；根叶允许变成空页。
2. 内节点删除：先只读观察左子树最大前驱及右子树最小后继。候选源叶至少有两项，保证移动后不留空叶；同时计算替换后的父页 Cell 容量。优先选前驱，不合适则试后继。验证完毕才开始修改。
3. 候选不足、替换超容量、非根叶即将变空：返回明确的“需要重建”状态，进入下一节的保守结构重排。
4. 确认写入开始后，不因写失败而猜测另一条路线。错误上浮由 StatementGuard 回滚整个 DML；目标索引条目确实不存在时，上层也不能无视返回值继续处理。

当前源码主流程（`RawIndexEntry` 持有完整解码键、原始叶 Cell body、可选 overflow 页号；`movable_extreme` 先只读查找极端叶）：

```rust
fn index_delete_local(
    tx: &mut impl PageWriter,
    root: PageId,
    target: &[Value],
    orders: &[SortOrder],
) -> Result<DeleteOutcome> {
    let mut page = root;
    let mut ancestors = HashSet::new();
    loop {
        if ancestors.len() >= MAX_BTREE_DEPTH || !ancestors.insert(page) {
            return Err(Error::Corrupt("index cycle/depth while deleting".into()));
        }
        let buf = tx.read_page(page)?;
        let view = parse_index_page(page, &buf)?;
        let mut entries = Vec::with_capacity(view.cell_count() as usize);
        for i in 0..view.cell_count() {
            let entry = read_raw_entry(tx, view.page_type(), view.cell_slice_from_offset(i)?)?;
            if entry.key.len() != target.len() {
                return Err(Error::Corrupt("index key arity mismatch".into()));
            }
            entries.push(entry);
        }
        let i = entries.partition_point(|e| {
            compare_index_key_slices(&e.key, target, orders, Collation::Binary) == Ordering::Less
        });
        let found = i < entries.len()
            && compare_index_key_slices(&entries[i].key, target, orders, Collation::Binary)
                == Ordering::Equal;
        if view.page_type() == BtreePageType::IndexLeaf {
            if !found {
                return Ok(DeleteOutcome::Missing);
            }
            if page != root && entries.len() == 1 {
                // No empty leaf may remain attached to a parent.
                return Ok(DeleteOutcome::Rebuild);
            }
            let removed = entries.remove(i);
            write_index_leaf(tx, page, &entries)?;
            free_overflow_chain(tx, removed.overflow)?;
            return Ok(DeleteOutcome::Done);
        }

        let mut children = Vec::with_capacity(entries.len() + 1);
        for j in 0..view.cell_count() {
            children.push(IndexInteriorCellRef::parse(view.cell_slice_from_offset(j)?)?.left_child);
        }
        children.push(view.right_most_child().unwrap());
        if !found {
            page = children[i];
            continue;
        }

        // Interior cells are real entries, not separator copies. Prefer
        // the predecessor, then successor. Only move if the source leaf
        // remains occupied AND the new parent cell list fits in bytes.
        for (child, largest) in [(children[i], true), (children[i + 1], false)] {
            let Some((leaf, mut source, k)) = movable_extreme(tx, child, largest, &ancestors)?
            else {
                continue;
            };
            let candidate = &source[k];
            if candidate.key.len() != target.len() {
                return Err(Error::Corrupt(
                    "index replacement key arity mismatch".into(),
                ));
            }
            let order = compare_index_key_slices(&candidate.key, target, orders, Collation::Binary);
            if order
                != if largest {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            {
                return Err(Error::Corrupt("index replacement key out of order".into()));
            }
            let cells = entries
                .iter()
                .enumerate()
                .map(|(j, e)| {
                    encode_index_interior_cell(
                        children[j],
                        if j == i { &candidate.body } else { &e.body },
                    )
                })
                .collect::<Vec<_>>();
            if !cells_fit_in_page(page, BtreePageType::IndexInterior, &cells) {
                continue;
            }
            // No fall-back after mutation: any write/free failure is an
            // error, rolled back by the encompassing StatementGuard.
            let _moved = source.remove(k);
            write_index_leaf(tx, leaf, &source)?;
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                page,
                BtreePageType::IndexInterior,
                children.last().copied(),
                &cells,
            )?;
            free_overflow_chain(tx, entries[i].overflow)?;
            return Ok(DeleteOutcome::Done);
        }
        // Both replacements unavailable (or too large) / an emptied
        // predecessor/successor leaf would require rebalancing. The
        // conservative teaching engine rebuilds the remaining index in
        // the same statement, preserving the catalog's root page.
        return Ok(DeleteOutcome::Rebuild);
    }
}
```

注意 `source.remove(k)` 取出的记录只是移动了存储位置，没有释放自身 overflow 页。最后释放的是被删目标原本指向的链。这条差异正是“删除”和“搬家”的页所有权边界。

### 16.5.4 保守重建：解决空子树、根页收缩和超长替换

工业级 SQLite 在兄弟页之间借键、合并、重新分配变长字节，并向上递归修复父页。在教学引擎中，如果局部安全前驱/后继移动不成立，使用更容易验证的全树重建兜底。它不是高性能的原地兄弟平衡算法，但保持存储格式正确及事务原子性。

- 通过中序 DFS 收集完整原始 Cell body、解码键和各 overflow 指针。验证页不得重复、键必须严格递增、所有键长度一致；沿溢出链检查无别名与循环，并与 freelist 归属验证。
- 确认目标存在，仅剔除精确的完整键。其余 body 原样保存，仍持有各自 overflow 所有权。释放原 B-Tree 非根页及被删除记录的 overflow 页；重新将原根页写成空叶（不改 `sqlite_schema.rootpage`）。
- 用正常插入路径把剩余已编码 body 重新加入树中，必要时重新分裂。它使用同一个 allocator，释放的页可立即回收再利用。
- 这整个过程都在调用方的 StatementGuard 内；若任何一步失败，之前写入、释放及页头修改全部回退。中途没有可读取的提交状态。

```rust
fn rebuild_without_entry(
    tx: &mut impl PageWriter,
    root: PageId,
    target: &[Value],
    orders: &[SortOrder],
) -> Result<bool> {
    let mut pages = HashSet::new();
    let mut entries = Vec::new();
    collect_raw_index(tx, root, 0, &mut pages, &mut entries)?;

    // Validate all full keys and all overflow chain ownership before freeing
    // a page. Moving raw bodies keeps surviving overflow pages allocated.
    if entries.iter().any(|e| e.key.len() != target.len())
        || entries.windows(2).any(|w| {
            compare_index_key_slices(&w[0].key, &w[1].key, orders, Collation::Binary)
                != Ordering::Less
        })
    {
        return Err(Error::Corrupt(
            "invalid key arity/order during index rebuild".into(),
        ));
    }
    let mut all_occupied = pages.clone();
    for entry in &entries {
        let mut cur = entry.overflow;
        while let Some(pid) = cur {
            if !all_occupied.insert(pid) {
                return Err(Error::Corrupt("shared/cyclic index overflow page".into()));
            }
            let page = tx.read_page(pid)?;
            cur = PageId::from_be_bytes_opt(page[..4].try_into().unwrap());
        }
    }
    let pos = entries.partition_point(|e| {
        compare_index_key_slices(&e.key, target, orders, Collation::Binary) == Ordering::Less
    });
    if pos == entries.len()
        || compare_index_key_slices(&entries[pos].key, target, orders, Collation::Binary)
            != Ordering::Equal
    {
        return Ok(false);
    }
    let removed = entries.remove(pos);
    // Deterministic page recycling (and hence deterministic physical layout).
    for page in crate::storage::freelist::collect_freelist_pages(tx)? {
        if all_occupied.contains(&page) {
            return Err(Error::Corrupt(
                "index tree or overflow page on freelist".into(),
            ));
        }
    }
    let mut obsolete = pages.into_iter().filter(|p| *p != root).collect::<Vec<_>>();
    obsolete.sort();
    for page in obsolete {
        free_page(tx, page)?;
    }
    free_overflow_chain(tx, removed.overflow)?;
    write_index_leaf(tx, root, &[])?;
    for entry in entries {
        insert_raw_entry(tx, root, &entry.key, &entry.body, orders)?;
    }
    Ok(true)
}

/// Delete a full index entry. Ordinary leaf edits and safe interior pivot
/// replacement are local. When an empty non-root leaf or oversized replacement
/// needs structural rebalancing, rebuild with the same root page, release all
/// obsolete tree pages, and preserve surviving overflow chains. The fallback is
/// O(n log n), intentionally simpler than SQLite's production sibling balancing.
/// Callers MUST wrap this mutation in a statement savepoint.
pub fn index_btree_delete(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
) -> Result<bool> {
    if cols.len() != orders.len() {
        return Err(Error::Corrupt("index delete key arity mismatch".into()));
    }
    let mut full_key = cols.to_vec();
    full_key.push(Value::Integer(rowid.get()));
    match index_delete_local(tx, root_page, &full_key, orders)? {
        DeleteOutcome::Missing => Ok(false),
        DeleteOutcome::Done => Ok(true),
        DeleteOutcome::Rebuild => rebuild_without_entry(tx, root_page, &full_key, orders),
    }
}
```

时间复杂度的代价应如实写清：普通叶写和可行的内节点替换仍为局部操作；最坏全树重建需要 O(n log n) 次索引维护，并保留 O(n) 原始键及键值内存。大量随机删除可能多次触发，因此不能宣称达到生产级 SQLite 的性能。设计收益是当键移动或合并极端情况频繁出现时，算法不丢键、不重复键、不遗留空子树或孤儿页，且根页可在删除最后一条记录后收缩为一个空叶。更快的兄弟重平衡是清晰的下一步练习。

`DROP TABLE` 释放整棵树则与删除单项不同：所有子页和所有真实索引 Cell 的 overflow 链都要释放，包括 0x02 内节点记录。当前完整实现：

```rust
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

在开发 Index B-Tree 时，我们特意设计了一个针对物理结构的诊断函数 `count_index_cells_by_level(reader, root_page) -> Result<(usize, usize)>`（`src/storage/btree/index.rs`），分别统计一棵 Index B-Tree 中 `0x0A` 叶子页的 Cell 总数和 `0x02` 内节点的 Cell 总数：

```rust
// src/storage/btree/index.rs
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
                walk(
                    reader,
                    view.right_most_child().unwrap(),
                    depth + 1,
                    leaf_total,
                    interior_total,
                )
            }
            _ => unreachable!(),
        }
    }
    let mut leaf = 0;
    let mut interior = 0;
    walk(reader, root_page, 0, &mut leaf, &mut interior)?;
    Ok((leaf, interior))
}
```

当我们用官方 `sqlite3` 创建表 `b(v INTEGER)`、插入 `1..=1000` 并执行 `CREATE INDEX ix_b ON b(v)` 后，用 16.8 的 `dbstat` 按页类型统计。下列数字来自 SQLite 3.55.0、4096 字节页和这组键。

- **叶子节点 Cell 数**：`leaf = 998`
- **内节点 Cell 数**：`interior = 2`（根页是 `0x02` 内节点，持有 2 个真实索引项和 3 个叶子页指针）
- **总数恒等式**：`leaf + interior == 1000`，且 `interior > 0`！

| 遍历实现 | 扫到的行数 | 是否通过 `PRAGMA integrity_check` | 隐患 |
| :--- | :--- | :--- | :--- |
| 只计算叶子项（按 dbstat 推算） | **998 行** | —（只读不改） | 漏掉根页的 2 个键 |
| 正确的显式栈中序遍历 `IndexBtreeCursor` | **1000 行** | `ok` | 严格按 `1, 2, ..., 1000` 有序输出，覆盖所有叶子与内节点 |

> **🦀 Rust 惯用法与避坑：为什么只测 10 行数据的单元测试会让你产生致命幻觉？**  
> 一棵尚未分裂的树只有根叶页，扫描叶子就能返回全部行。第一次分裂的时机取决于键宽、页大小和建树过程。为确保测试真的经过内节点，先断言 `interior > 0`，再检查 `leaf + interior == N`。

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
// tests/review_reference_cases.rs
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
        assert!(
            interior > 0,
            "expected interior keys, got leaf={leaf} interior={interior}"
        );
        assert_eq!(leaf + interior, 1000);
        drop(snap);

        // Range scan via Index B-Tree MUST return all 1000 rows without dropping interior keys!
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

在 `ch24` 仓库根目录运行。先用带有 `dbstat` 的 SQLite 创建临时文件，再让项目 CLI 读取同一棵树。两次调用分别检查物理页布局和范围扫描的结果。

```bash
index_lab=$(mktemp -d)
sqlite3 -batch -bail -init /dev/null "$index_lab/index.db" "
  PRAGMA page_size=4096;
  CREATE TABLE a(v TEXT);
  INSERT INTO a VALUES(printf('%01200d', 0));
  CREATE INDEX ix_a ON a(v);
  CREATE TABLE b(v INTEGER);
  WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<1000)
    INSERT INTO b SELECT i FROM seq;
  CREATE INDEX ix_b ON b(v);
  SELECT name, pagetype, count(*), sum(ncell) FROM dbstat
    WHERE name IN ('ix_a','ix_b') GROUP BY name, pagetype ORDER BY name, pagetype;
  PRAGMA integrity_check;
"
cargo run --offline --locked --quiet -- "$index_lab/index.db" \
  "SELECT COUNT(*) AS n FROM b WHERE v>=1;"
```

前四行依次给出索引名、页类型、页数和条目数。最后两行是项目 CLI 的列名和计数。

```text
ix_a|leaf|1|1
ix_a|overflow|1|0
ix_b|internal|1|2
ix_b|leaf|3|998
ok
n
1000
```

溢出页保存索引记录的剩余字节，不会增加条目数。要验证反向交接，运行 `cargo test --offline --locked --test review_reference_cases`。其中前两项让项目写库，再由 SQLite 检查文件。

---

### 16.8.1 第四轮专项回归与差分实验

下面的测试保留了独立审核提出的两个失败案例，并扩展到不同 rowid 方向、复合 DESC/ASC 与 NULL，以及长可变记录造成的深层索引：

```bash
cargo test --offline --locked --test v3_review index_delete_all_including_pivots
cargo test --offline --locked --test v3_review unique_index_interior_key
cargo test --offline --locked --test index_integrity_v3
```

专项测试的三个案例：官方 SQLite 构建 1000 行复合唯一索引后拒绝不同 rowid 的重复前缀但允许含 NULL 的重复组合；用官方 SQLite 创建普通非唯一索引再在测试副本中修改 schema 声称 UNIQUE，保证所有行物理存在、条目数匹配，却存在重复前缀，要求本引擎独立检测；构建 180 行两棵索引，键长度从 20 字节到 5000 字节变化，要求深度至少三层，随后进行 8 轮共 96 条确定性随机 INSERT / UPDATE / DELETE，每轮分别交给官方 SQLite 做完整性检查及差分查询，最后删除全部记录并验证两棵索引仅保留空根页。三个测试均实际通过。每个数据库文件位于独立临时目录，避免误改读者已有文件。

## 16.9 本章小结

本章彻底揭开了 SQLite Index B-Tree 的真实面貌：

1. **经典 B-Tree 而非 B+Tree**：`0x02` 内节点直接存储真实索引记录而不向下复制，使得 `leaf_cells + interior_cells == N`。分裂后的多层索引还应满足 `interior_cells > 0`。
2. **显式栈严格中序遍历**：`IndexBtreeCursor` 利用 `IndexStackFrame` 的 `slot_idx` 语义，在叶子耗尽回溯父帧时产出内节点键，再推进到右邻子树最左叶，完美兼容 `seek_prefix` 定位与 VDBE 逐行步进。
3. **无重复分裂与安全删除**：字节平衡 pivot 将真实 Cell 移至内节点；安全前驱/后继移动预先检查源叶和目标容量，复杂下溢使用事务内根页保留重建，`free_index_btree` 释放内节点和叶子的全部溢出链。

现在底层已经同时拥有了高速的 `Table B+Tree`（按 `rowid` $O(\log N)$ 定位）和 `Index B-Tree`（按索引列 $O(\log N + K)$ 范围扫描）。下一章，我们就来打造查询规划器（Planner & Optimizer），教数据库自动把一条 SQL `WHERE` 翻译成 `RowidSeek` 或 `IndexScan`，并复盘一个极其隐蔽的 **P1-1 亲和性丢失线上级 Bug**！

---

## 16.10 动手练习与思考题

1. **验证 `DESC` 复合索引扫描**：建表 `CREATE TABLE scores(dept TEXT, score INTEGER)` 并建立降序复合索引 `CREATE INDEX idx_ds ON scores(dept ASC, score DESC)`，插入 500 条随机数据。调用 `scan_index_all(&snap, ix.root_page, &[SortOrder::Asc, SortOrder::Desc])`，验证返回结果严格满足 `dept` 升序、`score` 降序，且经过官方 `sqlite3 PRAGMA integrity_check` 为 `ok`。
2. **模拟删除全部内节点键**：在 1000 行的 `b(v INTEGER)` 表上建索引 `ix_b`，先找出哪些 `v` 值恰好落在 `0x02` 根内节点上，然后只用 `DELETE FROM b WHERE v = 333` 这样的语句（333 仅作示例，应替换为实际内节点键；当前 SQL 子集不实现 ? 参数绑定）精准删除这几个内节点键！随后重新扫描索引并运行 `PRAGMA integrity_check`，验证前驱、后继替换与重建后的树依然严格有序且无任何孤立页。
3. **思考题（覆盖索引与回表优化）**：在 `IndexBtreeCursor` 中，每条索引项已经包含了 `[col_0, ..., col_{k-1}, rowid]`。如果用户执行 `SELECT v FROM b WHERE v >= 100 AND v <= 200`（查询所需的所有列都已经在索引里了），当前执行计划仍然会做一次 `IdxRowid -> SeekRowid` 回表。请思考：在什么条件下可以安全跳过 `SeekRowid` 实现 **Covering Index（覆盖索引）**？如果 `b` 表还有额外的 `WHERE other_col > 0` 呢？
4. **思考题（前驱替换导致内节点溢出）**：在 `index_delete_local` 的内节点替换中，我们构造候选的新父页 Cell 列表，而不是先修改源叶再检查容量。如果被删的键很短（比如 10 字节），而拉上来的前驱键很长（比如 900 字节），导致替换后的 `0x02` 内节点超过了 4096 字节怎么办？现有实现会改试后继或进行同根重建。请结合 `cells_fit_in_page` 设计局部兄弟页重平衡或分裂补救流程。

## 阶段源码实验

在干净的学习副本内切换到 `ch16`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch16
cargo test --offline --locked --test chapter_16
cargo test --offline --locked
```

下面是 `ch16` 中的 `tests/chapter_16.rs` 全文。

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

#[test]
fn unique_promoted_key_and_interior_delete() {
    use mini_sqlite::{
        catalog::{Catalog, SortOrder},
        storage::{
            FileStorage, InMemoryWriteTx, Pager,
            btree::{
                count_index_cells_by_level, index_btree_delete, index_btree_insert, scan_index_all,
            },
        },
    };
    use std::{process::Command, sync::Arc};
    let file = tempfile::NamedTempFile::new().unwrap();
    let sqlite = |sql: &str| {
        let out = Command::new("sqlite3")
            .arg(file.path())
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    sqlite(
        "PRAGMA page_size=4096; CREATE TABLE t(id INTEGER PRIMARY KEY,k INTEGER); CREATE UNIQUE INDEX ix ON t(k); WITH RECURSIVE nums(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM nums WHERE x<1000) INSERT INTO t SELECT x,x FROM nums;",
    );
    let pivot: i64 = sqlite(
        "SELECT ncell+1 FROM dbstat WHERE name='ix' AND pagetype='leaf' ORDER BY path LIMIT 1",
    )
    .parse()
    .unwrap();
    let mut p = Pager::open(Arc::new(FileStorage::open_main_db(file.path()).unwrap())).unwrap();
    let root = Catalog::load(&p).unwrap().indexes[0].root_page;
    let (_, interior) = count_index_cells_by_level(&p, root).unwrap();
    assert!(interior > 0);
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let order = [SortOrder::Asc];
    assert!(
        index_btree_insert(
            &mut tx,
            root,
            &[Value::Integer(pivot)],
            RowId(1001),
            &order,
            true
        )
        .is_err()
    );
    // A fresh transaction avoids relying on partially staged mutations after failed uniqueness validation.
    drop(tx);
    let mut tx = InMemoryWriteTx::begin(&mut p);
    assert!(
        index_btree_delete(
            &mut tx,
            root,
            &[Value::Integer(pivot)],
            RowId(pivot),
            &order
        )
        .unwrap()
    );
    let keys = scan_index_all(&tx, root, &order).unwrap();
    assert_eq!(keys.len(), 999);
    assert!(keys.iter().all(|(_, rid)| rid.get() != pivot));
}

#[test]
fn index_record_keeps_signed_real_zero() {
    let k = encode_index_key(&[Value::from_f64(-0.0)], RowId(7)).unwrap();
    let (cols, id) = decode_index_key(&k).unwrap();
    assert_eq!(id, RowId(7));
    assert!(cols[0].bit_identical(&Value::Real(-0.0)));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
