# 第 10 章：记录删除、页面重平衡与 Freelist 复用

## 10.1 删除不只是从数组里 `remove()`

如果删除叶记录后任由空页或 0-cell 内部页留在树里，不仅磁盘空间永远只增不减，官方 `sqlite3` 的 `PRAGMA integrity_check` 也会立刻报错（SQLite 要求除空表根页外不能留有悬空空页，且 Page 1 下沉/收缩时需保持 100 字节文件头完好）。

在 `src/storage/btree/balance.rs` 的 `table_btree_delete()` 中，删除遵循三条清晰规则：

1. **释放溢出链**：删除叶 Cell 前先调用 `free_overflow_chain(tx, old_ovf)`，将挂接的所有 Overflow Page 归还 Freelist；
2. **叶/内部子节点重平衡**：若某子叶页为空或占用率低于 `1/3`，尝试与相邻兄弟页合并并把被释放页归还 Freelist；**特别守卫**：如果父节点是 `Page 1` 且仅剩 2 个子页，只有合并结果能放进 **3996 字节**（扣除 100B 文件头）的 Page 1 时才允许合并，否则在兄弟间对半重分配防止出现空叶页！
3. **根收缩**：若根节点 `0x05` 缩至 0 个分隔键（只剩 `right_most_child`），且该唯一子页能放进 `root_page`，则把子页内容拉回 `root_page` 并释放子页，树高减 1。

## 10.2 对标 `std::collections::BTreeMap` 的随机属性测试

在 `tests/btree_proptest.rs` 中，我们以 Rust 标准库 `BTreeMap<i64, Vec<Value>>` 作为真值参考模型，执行上千次混合 `INSERT` / `UPDATE` / `DELETE` / `SEEK`（含 `i64::MIN`、`i64::MAX`、负数 `rowid` 与 `>4KB` 溢出记录）：

- **强制断言 `observed_max_height >= 3`**：确保真正覆盖了**内部节点递归分裂**路径（短整数 1000 行通常只有树高 2，很容易漏测内部节点分裂！）；
- 每轮跨关闭/重开调用官方 `sqlite3 "PRAGMA integrity_check;"` 断言返回 `ok`；
- 最后清空全部键，断言树高收缩回 `1`，且 `collect_freelist_pages()` 恰好等于 `total_pages - 2`。

> **🦀 Rust 惯用法与避坑：先验证模型一致性，再谈优化**
> 数据库内核里最难排查的 Bug 是“插入 1000 次后某一次边界删除悄无声息漏掉了一页”。用 `BTreeMap` 参考模型 + 固定随机种子（`StdRng::seed_from_u64`），任何偶发 Bug 都能在 0.3 秒内 100% 确定性复现。

本章对应 Git Tag：`ch10-btree-delete-freelist`。至此 **M2 可写存储引擎里程碑** 正式收官！
