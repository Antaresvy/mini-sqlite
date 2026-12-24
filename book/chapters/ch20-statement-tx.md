# 第 20 章：事务、内存写集撤销与语句级原子性 `StatementGuard`

## 20.1 仅有 `BEGIN`/`COMMIT`/`ROLLBACK` 是不够的

考虑下面这段极其常见的 SQL：

```sql
BEGIN;
INSERT INTO users VALUES (1, 'Alice');
INSERT INTO users VALUES (2, 'Bob'), (3, 'Charlie'), (1, 'Duplicate');
COMMIT;
```

按 SQLite 默认的 **`ABORT`** 冲突处理语义，第二条语句在插入 `1 ('Duplicate')` 时触发主键冲突报错：**但同一条语句前面已经插入的 Bob 和 Charlie 必须撤销，同时事务里第一条语句成功插入的 Alice 必须保留！**

## 20.2 用 Rust 的生命周期与 `Drop` RAII 表达语句保存点

在 `src/transaction/statement.rs` 中，`StatementGuard<'tx>` 把数据库 Savepoint 状态机直接编码进 Rust 类型系统：

```rust
pub struct StatementGuard<'tx> {
    tx: &'tx mut WriteTransaction,
    savepoint: Option<Savepoint>,
    committed: bool,
}

impl Drop for StatementGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(sp) = self.savepoint.take()
        {
            self.tx.rollback_to(sp);
        }
    }
}
```

只要执行路径中任意一行返回 `Err(...)`（或提前 `return`、甚至栈展开），`?` 运算符退出作用域时 `Drop` 会自动把 `dirty_pages`、`header` 与 `catalog` 精确回退到本条语句开始前；唯有整条语句 100% 成功后显式调用 `guard.commit()` 才会保留修改。

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test crash_recovery statement_guard_rolls_back_only_failing_statement_inside_explicit_tx`，最终提交结果精确为 `1|Alice`！本章对应 Git Tag：`ch20-statement-tx`。
