# Mini-SQLite：用 Rust 实现 SQLite（从字节到并发事务）

`mini-sqlite` 是《用 Rust 实现 SQLite：从字节到并发事务》配套的教学型关系数据库内核实现，行文与工程组织致敬 Tokio 官方教程 `mini-redis`。

## 核心特性

1. **真实 SQLite 3 文件格式离线双向互操作（Level 2）**
   - 兼容 100 字节文件头、4096 字节 Slotted Page、SQLite 1–9 字节大端 Varint、完整 Serial Type Record（含 24/48-bit 整数与常量 0/1）、Payload Overflow Page 溢出页链表与 Freelist 空闲页链表。
   - 严格区分 **Table B+Tree（`0x0D`/`0x05`）** 与 **Index B-Tree（`0x0A`/`0x02` 中序遍历与内部键存储）**，并支持 N-Way 字节感知变长记录分裂。
   - 关闭连接（完成 Checkpoint 与同步）后生成的 `.db` 文件可直接用系统官方 `sqlite3` 打开并执行 `PRAGMA integrity_check;` 及双向 CRUD。
2. **完整 SQL 编译与 VDBE 虚拟机**
   - `Lexer → Pratt/递归下降 Parser → Binder → LogicalPlan → PhysicalPlan → BytecodeCompiler → VDBE`。
   - 独立 SQL 三值逻辑（`TruthValue`）、列类型亲和性（Type Affinity）与零精度损失 `i64`/`f64` 混合比较器。
   - 支持单表/多表 `CRUD`、二级索引自动选路（`EXPLAIN`）、`INNER JOIN` / `LEFT JOIN`、`ORDER BY`、`GROUP BY` / `HAVING` 与流式排序聚合。
3. **ACID 事务、断电崩溃恢复与单进程 MVCC 并发**
   - 自存储层起建立统一事务读写边界（`ReadTransaction` / `WriteTransaction`）与语句级 `StatementGuard` Savepoint（`ABORT` 原子性）。
   - 支持 11 步持久化 **Rollback Journal** 与基于 `FaultInjectionStorage` 的断电恢复验证。
   - 支持 **WAL 预写日志**、三层版本安全缓存与基于 **活跃读者注册表（Snapshot Registry）** 保护的安全 Checkpoint，实现单进程内多读者与单写者快照隔离并发。

## 快速上手

```bash
# 运行全部单元测试、属性测试、差分测试、故障注入与并发测试
cargo test

# 启动交互式 REPL 打开或创建数据库
cargo run -- demo.db

# 生成精排中文 PDF 电子书 (输出至 dist/mini-sqlite-book.pdf)
python3 book/build_pdf.py
```

## 逐章代码版本导航

本仓库使用 Git Tag 保留了从第 1 章到第 24 章的演进快照：

```bash
git tag -l
git diff ch08-schema..ch09-btree-insert
```

详细架构与兼容性边界请参阅 [`docs/`](./docs/) 目录下的五份技术规范文档。
