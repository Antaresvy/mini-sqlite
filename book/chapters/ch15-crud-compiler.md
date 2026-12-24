# 第 15 章：编译单表 CRUD、`rowid` 主键别名与语句原子性

## 15.1 万圣节问题（Halloween Problem）与两阶段 `UPDATE`

试想执行下面这条非常普通的 SQL：

```sql
UPDATE users SET id = id + 1;
```

如果你一边用 `TableBtreeCursor` 按 `rowid` 升序遍历表，一边原地删掉 `id = 1` 再插入 `id = 2`——游标前进到 `2` 时会再次读到刚才已经被改成 `2` 的那一行，然后把它改成 `3`、再改成 `4`……最终陷入死循环或主键冲突！这就是数据库史上著名的 **万圣节问题**。

在 `src/database.rs` 的 `exec_update()` 与 `exec_delete()` 中，我们统一采用干净利落的 **两阶段执行策略**：
1. **收集阶段**：用只读快照扫描并计算所有命中行的 `(old_rowid, old_vals, new_rowid, new_vals)`；
2. **变异阶段**：先批量删除旧行与旧索引项，再批量插入新行与新索引项（全程包在 `StatementGuard` Savepoint 内，中途若违反唯一约束，整条语句原子回滚！）。

## 15.2 `INTEGER PRIMARY KEY` 的三项铁律

- 插入 `NULL` 时自动分配 `max_table_rowid + 1`（空表为 `1`）；
- 允许显式插入负数或极大 `rowid`；
- 写入磁盘 Record 时，主键别名列固定编码为 `Value::Null`（Serial Type `0`），读取时用 cell 头的 `rowid` 还原，与官方 `sqlite3` 字节级一致！

> **🔬 动手与 sqlite3 互测：达成单表离线双向 CRUD！**
> 在 `tests/differential.rs` 中，`mini-sqlite` 创建表、插入、执行 `UPDATE users SET id = id + 10;` 后调用 `prepare_for_sqlite3()` 并关闭，官方 `sqlite3` 立即验证 `PRAGMA integrity_check` 为 `ok` 且查得 `11, 12, 13, 14, 15`。本章对应 Git Tag：`ch15-crud-compiler`。
