# 第 9 章：变长记录插入、N-Way 分裂与 Page 1 根下沉

## 9.1 经典二分分裂的盲区：`[1800B, 3000B, 1800B]`

教科书上讲 B+Tree 分裂，通常假设记录定长，因此接口直接写死为 `split() -> (left_page, sep, right_page)`。但在真实 SQLite 中，记录是**变长**的！看看下面这段完全合法的 SQL：

```sql
CREATE TABLE c(id INTEGER PRIMARY KEY, v BLOB);
INSERT INTO c VALUES(1, zeroblob(1800));
INSERT INTO c VALUES(3, zeroblob(1800));
INSERT INTO c VALUES(2, zeroblob(3000));
```

三条记录各自都远低于 Table Leaf 的 `4061B` 溢出阈值，它们全部合法地住在叶节点内。但插入 `Key 2` 后，无论你怎么二分：
- `[1800]` 与 `[3000, 1800]` → 右页 **4800B > 4096B** ❌
- `[1800, 3000]` 与 `[1800]` → 左页 **4800B > 4096B** ❌

[[DIAGRAM:three_way_split]]

## 9.2 三阶段演进与 `TableSplitResult` 通用接口

在 `src/storage/btree/balance.rs` 中，我们把分裂返回值设计为不定长多页结果：

```rust
pub struct TableSplitResult {
    /// K 个按升序排列的子页 (常规为 2；极端变长如 1800/3000/1800 时为 3+)
    pub pages: Vec<PageId>,
    /// K - 1 个分隔 rowid（Table B+Tree 中为左子树最大 rowid）
    pub separators: Vec<RowId>,
}
```

`partition_table_leaf_cells()` 先尝试按字节总重寻找最均衡的 2-way 切分点；若不存在合法二分，则自动退化为贪心 K-way 装箱切分——恰好把 `[1800, 3000, 1800]` 切为 3 个叶页！

## 9.3 根节点（含 Page 1）下沉：永远不改 `root_page` 的 `PageId`

Table 的 `root_page` 记录在 `sqlite_schema` 中。如果根分裂时把根节点搬到新页号，不仅要更新系统表，而且 **`Page 1` 本身绝对不能搬走**（文件头永远在 Page 1！）。因此 `table_btree_insert` 采取**原地重写根下沉**策略：

1. 将原根页上的 Cell 与新 Cell 切分后全部写入**新分配的子页** `split.pages`；
2. 将 `root_page` 自身改写为 `TableInterior (0x05)`，指向 `split.pages`（若 `root_page == PageId::ROOT`，`write_compacted_with_page1_guard` 自动保留字节 `0..100` 的数据库文件头！）。

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test btree_proptest three_way_variable_length_split`：官方 `sqlite3` 的 `PRAGMA integrity_check` 返回 `ok`，`dbstat` 精确输出 `internal|1` 和 `leaf|3`！本章对应 Git Tag：`ch09-btree-insert`。
