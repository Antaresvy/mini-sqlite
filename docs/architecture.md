# Mini-SQLite 架构总览

`mini-sqlite` 自顶向下划分为六个职责正交的层次：

1. **连接与交互层（`database.rs`, `connection.rs`, `repl.rs`）**
   - 管理数据库文件级 `flock` 排他锁、检测外部活跃官方 `-wal/-journal` 文件并提供元命令交互界面（`.dbinfo`, `.hex`, `.tables`, `.schema`, `.checkpoint`，SQL `EXPLAIN`）。
2. **SQL 前端与语义层（`src/sql/`）**
   - `lexer.rs` & `parser.rs`：零正则词法扫描与递归下降 + Pratt 算符优先语法分析。
   - `binder.rs`：结合 `Catalog` 完成表/列/别名绑定与 `INTEGER PRIMARY KEY` `rowid` 别名映射。
   - `truth.rs`, `affinity.rs`, `collation.rs`, `comparison.rs`：实现 Kleene 三值逻辑、列类型亲和性与无损 `i64`/`f64` 比较语义。
3. **查询规划层（`src/planner/`）**
   - `logical.rs` → `optimizer.rs` → `physical.rs`：将绑定后的 AST 降维为关系算子树，自动执行主键 `RowidSeek`、二级索引 `IndexScan` 与索引嵌套循环连接选路。
4. **字节码虚拟机层（`src/vdbe/`）**
   - `compiler.rs` 将物理计划线性编译为寄存器字节码（`opcode.rs`），由 `vm.rs` 配合 `sorter.rs` 与 `aggregate.rs` 驱动游标和累加器执行。
   - `dml.rs` 构建写侧字节码 `DmlProgram`，`DmlVm::step` 显式执行求值、筛选、暂存、表/索引写入。读写两类 `EXPLAIN` 分别打印实际执行的程序。DDL 保留直接调用的事务内实现。
5. **事务与并发控制层（`src/transaction/`）**
   - 所有页面修改均经由 `WriteTransaction` 私有写集与 `StatementGuard` 语句保存点。
   - 支持 `RollbackJournal`（`-mini-journal`）与 `WalEngine`（`-mini-wal` + `WalState` 活跃读者注册表保护的 Checkpoint）。
6. **存储与二进制格式层（`src/format/`, `src/storage/`）**
   - `io.rs`：`trait Storage` 抽象（`FileStorage`, `MemoryStorage`, `FaultInjectionStorage`）。
   - `cache.rs`：分离 `MainDbCache`（仅缓存干净主库页）与 `WalFrameCache`（按 `(generation, frame_no)` 缓存不可变 WAL 页）。
   - `slotted.rs`, `overflow.rs`, `freelist.rs`, `btree/{table.rs, index.rs, balance.rs}`：实现 SQLite 3 标准 4096B 页面布局、溢出页链表、Table B+Tree 与 Index B-Tree。
