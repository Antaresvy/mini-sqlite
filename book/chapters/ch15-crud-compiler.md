# 第 15 章：DDL 与 DML 执行：从 `CREATE TABLE` 到驯服万圣节问题

> **对应代码模块**：`src/database.rs`、`src/vdbe/dml.rs`、`tests/dml_bytecode.rs`、`src/storage/btree/balance.rs`、`src/storage/btree/index.rs`、`tests/acceptance_review.rs`  
> **对应教学标签**：`ch15`。章末的阶段测试在此标签运行。正文的完整 CLI 与跨模块回归测试在 `ch24` 仓库根目录运行。

---

## 15.1 本章目标与架构位置：写路径如何保持“表 + 索引 + 目录”强一致？

在第 14 章我们完成了只读查询的 VDBE 字节码执行引擎。然而，一个真正的数据库不能只会 `SELECT`——它还必须处理 DDL（`CREATE TABLE`、`CREATE INDEX`、`DROP TABLE`）与 DML（`INSERT`、`UPDATE`、`DELETE`）。

在写路径上，数据库面对的挑战远比读路径凶险，核心难点集中在四个方面：

1. **多结构同步原子性**：一条 `INSERT` / `UPDATE` / `DELETE` 不仅要改写基表的 Table B+Tree，还必须同步维护该表上的所有二级 Index B-Tree；一条 `DROP TABLE` 不仅要删掉 `sqlite_schema` 里的目录项，还必须把表和所有关联索引占用的**每一个 B-Tree 页与 Overflow 页**完整归还给 Freelist，否则官方 `sqlite3` 的 `PRAGMA integrity_check` 会立刻报“孤立页泄漏”。
2. **格式兼容性红线**：SQLite 的 `INTEGER PRIMARY KEY` 列在磁盘 Record 中必须写入 `NULL` 占位符，真正的主键值保存在 Cell 头的 `rowid` varint 中；而 `UNIQUE` 列或非 `INTEGER PRIMARY KEY`（例如 `INT PRIMARY KEY`）在官方 SQLite 中要求隐式创建 `sqlite_autoindex_*` B-Tree。如果我们既不建索引又不拦截，就会产出损坏的 `.db` 文件。
3. **万圣节问题（The Halloween Problem）**：执行 `UPDATE t SET v = v + 1` 或 `UPDATE t SET id = id + 1` 时，如果边扫描边修改同一棵 B-Tree，刚改完的新行可能会被移动或插入到游标前方，被游标再次扫描、反复加 1，甚至陷入死循环。
4. **约束冲突与语句级回滚（`ABORT` 语义）**：解决万圣节问题时，很容易写出“先批量删光所有旧行、再批量插入所有新行”的幼稚两阶段实现——但正如我们在真实验收测试中踩到的 **P1-3 陷阱**，这种写法会彻底破坏 `UPDATE t SET id = id + 1` 在 `(1, 0), (2, 0)` 上的 `UNIQUE` 冲突语义！

本章我们从 `src/database.rs` 中的 `apply_dml_or_ddl` 出发，先拆解 DDL 过程式执行路径，再进入 `src/vdbe/dml.rs` 的真实写字节码编译器与步进虚拟机，并结合 `StatementGuard`（第 20 章详述其事务保存点内核）展示如何同时解决万圣节问题与 `UNIQUE` 冲突回滚。

---

## 15.2 写路径事务框架与总控分发

在 `mini-sqlite` 中，每一条 DDL / DML 语句都不会直接裸写磁盘，而是统一在 `WriteTransaction` 的脏页叠加层上执行。更关键的是，**显式事务中的单条失败语句必须能原子回滚到该语句开始前的状态**，而不能把半成品留在当前事务里污染后续语句。

把写路径分成三层。最外层的会话决定采用显式事务还是自动提交模式，以及何时获取单写者租约；中间层的 `apply_dml_or_ddl` 只负责分发语句；最内层的 DDL 函数或 DML 字节码解释器改变内存中的页及目录。


```rust
fn apply_dml_or_ddl(tx: &mut WriteTransaction, stmt: &Statement) -> Result<()> {
    match stmt {
        Statement::CreateTable(ct) => exec_create_table(tx, ct),
        Statement::CreateIndex(ci) => exec_create_index(tx, ci),
        Statement::DropTable { name, if_exists } => exec_drop_table(tx, name, *if_exists),
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            let program = compile_dml(&tx.catalog, stmt)?;
            DmlVm::new(program, tx)?.run()
        }
        _ => unreachable!(),
    }
}
```

显式事务调用 `execute_in_session_tx`，先尝试升级为写者，再创建外层 `StatementGuard`。DDL 函数可以直接通过 `guard.tx_mut()` 取得写接口。DML 又在 `DmlVm::new` 创建自己的内部保存点，确保即使独立驱动 VM、只执行几条指令后就关闭，也不会遗留部分语句的修改。这里两层保存点作用范围相近，主要原因是 API 独立安全性与旧 DDL 路径共用外层保护。将来可以通过更细粒度的分发避免 DML 的冗余外层快照，当前仍然保留这个明确的防御层。

自动提交使用一个临时事务句柄，取得写者租约之后执行语句。只在执行成功后才调用数据库的提交方法；若执行失败，临时事务被释放，主库未发生改变。注意 DML 虚拟机的 `Halt` 只提交语句保存点，它不会把 WAL 或主数据库同步到磁盘。真正的持久化提交由第 21 至 23 章中的事务协议负责。

可以画出两条执行路径：

```text
显式事务：
BEGIN -> transaction handle -> acquire writer
      -> outer StatementGuard -> DML inner StatementGuard
      -> opcode loop -> Halt -> preserve transaction write set
      -> outer guard commit -> 下一条 SQL -> COMMIT / ROLLBACK

自动提交：
temporary transaction handle -> acquire writer
      -> compile -> DML VM (StatementGuard)
      -> Halt -> commit_write_tx -> release handle
```

同一个 `WriteTransaction` 负责维护 `dirty_pages`、数据库头和内存目录。因此不论错误发生在 DDL 的目录更新、DML 的类型检查还是写最后一个索引页，只要语句尚未完成，就可以回到语句前的内存写集合。这里的语句原子性与崩溃恢复是不同的两个层次：进程内语句失败由 Savepoint 处理，跨持久化提交的断电则必须由日志协议处理。

| 语句类型 | 修改的结构 | 是否递增 `schema_cookie` | 失败回滚机制 |
| :--- | :--- | :--- | :--- |
| `CREATE TABLE` | 分配空 Table 根页 + 插入 `sqlite_schema` | 是 | `StatementGuard` / 丢弃 `tx` |
| `CREATE INDEX` | 分配空 Index 根页 + 插入 `sqlite_schema` + 回填全表 | 是 | `StatementGuard` / 丢弃 `tx` |
| `DROP TABLE` | 递归回收所有索引树 + 递归回收表树 + 删除 `sqlite_schema` 对应行 | 是 | `StatementGuard` / 丢弃 `tx` |
| `INSERT` | 插入 Table B+Tree + 插入全部二级 Index B-Tree | 否 | `StatementGuard` / 丢弃 `tx` |
| `UPDATE` | 两阶段收集目标行 + 逐行删旧插新（表与所有索引） | 否 | `StatementGuard` / 丢弃 `tx` |
| `DELETE` | 两阶段收集目标行 + 逐行删除（所有索引与表） | 否 | `StatementGuard` / 丢弃 `tx` |

---

## 15.3 DDL 实现：`CREATE TABLE`、`CREATE INDEX` 与 `DROP TABLE` 全页回收

### 15.3.1 `CREATE TABLE` 与隐式自动索引保护（P0-7 修复）

在 SQLite 中，表结构本身就存放在 Page 1 的 `sqlite_schema`（一棵普通的 Table B+Tree）里。创建一张表需要四步：校验重名与特性边界、分配空表根页、向 `sqlite_schema` 插入一条五列 Record、递增 `schema_cookie` 并刷新内存 `Catalog`。

但这里暗藏一个极其致命的互操作陷阱（**真实问题 P0-7**）：在 SQLite 语义中，只有严格声明为单列 `INTEGER PRIMARY KEY` 的列才是 `rowid` 别名，不需要额外建索引。而像 `CREATE TABLE t(v TEXT UNIQUE)` 或 `CREATE TABLE t(v INT PRIMARY KEY)`（注意是 `INT` 而不是 `INTEGER`！），官方 SQLite 会在后台隐式创建名为 `sqlite_autoindex_t_1` 的唯一索引 B-Tree。如果我们的引擎接受了这种 DDL 却没有在磁盘上创建对应的 `sqlite_autoindex_*`，官方 `sqlite3` 打开文件后虽然可能看到表定义，但唯一约束与索引结构已经处于不一致状态！

因此，`exec_create_table` 选择**显式拒绝（Fail-fast）**需要隐式自动索引的列定义，引导用户使用 `INTEGER PRIMARY KEY` 或显式 `CREATE UNIQUE INDEX`。第三轮回归还确认：重复列名（含大小写变体）必须在分配根页之前拒绝；即使 `INTEGER PRIMARY KEY UNIQUE` 在官方 SQLite 中能建立额外索引，我们也不能在没有实现隐式索引的前提下接受它。下面代码中保守地拒绝所有列级 `UNIQUE`，包括 rowid 别名上的冗余声明：

```rust
fn exec_create_table(tx: &mut WriteTransaction, stmt: &CreateTableStmt) -> Result<()> {
    if tx
        .catalog
        .indexes
        .iter()
        .any(|i| i.name.eq_ignore_ascii_case(&stmt.name))
    {
        return Err(Error::Schema(format!("index {} already exists", stmt.name)));
    }
    if tx.catalog.find_table(&stmt.name).is_some() {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("table {} already exists", stmt.name)));
    }
    if stmt.name.to_ascii_lowercase().starts_with("sqlite_") || stmt.columns.is_empty() {
        return Err(Error::Schema(format!(
            "invalid user table definition: {}",
            stmt.name
        )));
    }
    let mut seen_cols = HashSet::new();
    let pk_count = stmt.columns.iter().filter(|c| c.primary_key).count();
    for col in &stmt.columns {
        if !seen_cols.insert(col.name.to_ascii_lowercase()) {
            return Err(Error::Schema(format!(
                "duplicate column name: {}",
                col.name
            )));
        }
        let is_rowid_alias =
            col.primary_key && pk_count == 1 && col.declared_type.eq_ignore_ascii_case("INTEGER");
        if col.unique || (col.primary_key && !is_rowid_alias) {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for UNIQUE or non-rowid PRIMARY KEY on '{}.{}' is not supported (use INTEGER PRIMARY KEY or CREATE UNIQUE INDEX)",
                stmt.name, col.name
            )));
        }
    }
    let root = init_empty_table_root(tx)?;
    let schema_rowid = allocate_table_rowid(tx, PageId::ROOT)?;

    let schema_rec = encode_record(&[
        Value::Text("table".into()),
        Value::Text(stmt.name.clone()),
        Value::Text(stmt.name.clone()),
        Value::Integer(root.get() as i64),
        Value::Text(stmt.raw_sql.clone()),
    ])?;
    table_btree_insert(tx, PageId::ROOT, schema_rowid, &schema_rec, false)?;
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;
    Ok(())
}
```

这里按 ASCII 忽略大小写，同时保留引号内的空格。`" INTEGER"` 的首字符是空格，SQLite 会为这种主键建自动索引。如果先调用 `trim()`，引擎就会把它误当作 rowid 别名。建表和重新读取目录时必须使用相同的判断。

```bash
cargo test --offline --locked --test v6_sql_edges quoted_type_whitespace_requires_an_autoindex_in_both_ddl_paths
```

#### 表与索引共用的名称空间

如果先有 `CREATE TABLE t(a INTEGER); CREATE INDEX ix ON t(a);`，再执行 `CREATE TABLE IX(b INTEGER)`，官方 SQLite 会拒绝，因为已有索引叫 ix。旧版分别只检查表重名或索引重名，导致跨类型同名的 Schema 也能写入。v3 在分配根页之前验证另一类对象是否占用该名字，并对名称使用 ASCII 大小写不敏感比较。CREATE TABLE IF NOT EXISTS 只能跳过同名表，不能跳过同名索引；CREATE INDEX IF NOT EXISTS 同理。还要先查找目标表，因为 IF NOT EXISTS 不会令不存在的目标表变得有效。拒绝路径不分配页、不递增 schema_cookie。Catalog 重加载会独立再次检查表/索引是否共享名称或根页，防止外部错误目录绕过 DDL 前置检查。

```bash
cargo test --offline --locked --test schema_dml_regression table_and_index_names_share_one_case_insensitive_namespace
```

第三轮回归同时在官方 sqlite3 与 mini-sqlite 的临时库执行五个拒绝案例和两个合法 IF NOT EXISTS no-op，并互测完整性与 sqlite_schema 最终记录。

### 15.3.2 `CREATE INDEX` 与存量数据回填

`exec_create_index` 除了把索引元信息写入 `sqlite_schema` 之外，还必须扫描基表的全部存量数据并回填到新建的 Index B-Tree 中。注意一个非常精妙的顺序细节：我们先把 `type='index'` 的目录项插入 `Page 1` 并立即调用 `tx.catalog = Catalog::load(tx)?`，随后从刚刚重新解析出的 `Catalog` 里取出 `idx_meta`。这样做可以确保 `CREATE INDEX` 时的列顺序（`ASC`/`DESC`）、唯一性标志（`UNIQUE`）与数据库重启后从 `sqlite_schema` 恢复出来的元数据**100% 同源**。

如果这是一条 `CREATE UNIQUE INDEX` 且存量数据中已经存在重复值，`index_btree_insert` 会立即返回 `Error::Constraint`，外层的 `StatementGuard` 会把刚刚分配的索引根页与 `sqlite_schema` 记录一并回滚：

```rust
fn exec_create_index(tx: &mut WriteTransaction, stmt: &CreateIndexStmt) -> Result<()> {
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();
    if tx.catalog.find_table(&stmt.name).is_some() {
        return Err(Error::Schema(format!("table {} already exists", stmt.name)));
    }
    if tx
        .catalog
        .indexes
        .iter()
        .any(|i| i.name.eq_ignore_ascii_case(&stmt.name))
    {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("index {} already exists", stmt.name)));
    }
    if stmt.name.to_ascii_lowercase().starts_with("sqlite_") || stmt.columns.is_empty() {
        return Err(Error::Schema(format!(
            "invalid user index definition: {}",
            stmt.name
        )));
    }
    for (name, _) in &stmt.columns {
        if table.find_column(name).is_none() {
            return Err(Error::Schema(format!(
                "no such column: {}.{name}",
                table.name
            )));
        }
    }

    let root = init_empty_index_root(tx)?;
    let schema_rowid = allocate_table_rowid(tx, PageId::ROOT)?;
    let schema_rec = encode_record(&[
        Value::Text("index".into()),
        Value::Text(stmt.name.clone()),
        Value::Text(table.name.clone()),
        Value::Integer(root.get() as i64),
        Value::Text(stmt.raw_sql.clone()),
    ])?;
    table_btree_insert(tx, PageId::ROOT, schema_rowid, &schema_rec, false)?;
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;

    // Backfill all existing rows into the new Index B-Tree!
    let idx_meta = tx
        .catalog
        .indexes
        .iter()
        .find(|i| i.name.eq_ignore_ascii_case(&stmt.name))
        .unwrap()
        .clone();
    let orders: Vec<SortOrder> = idx_meta.columns.iter().map(|c| c.order).collect();
    let existing = scan_table_all(tx, table.root_page)?;
    for (rid, row_vals) in existing {
        let row_vals = table.materialize_row(row_vals)?;
        let key_cols = extract_index_cols(&table, &idx_meta.columns, rid, &row_vals);
        index_btree_insert(tx, root, &key_cols, rid, &orders, idx_meta.unique)?;
    }
    Ok(())
}
```

### 15.3.3 `DROP TABLE` 全页递归回收（P0-5 修复）

初学者实现 `DROP TABLE` 时最容易犯的错误是：只删除 `sqlite_schema` 中的那一行，或者只调用一次 `free_page(tx, table.root_page)`。一旦表发生过分裂（存在多个内节点和叶子页）、包含长文本（存在 Overflow 链表）、或者建有二级索引，这种“浅释放”会留下大量既不在任何 B-Tree 中、也不在 Freelist 中的**孤立页（Orphan Pages）**。官方 `sqlite3` 运行 `PRAGMA integrity_check` 会直接报错：`Page X is never used`！

在 **P0-5 修复** 中，我们实现了对称的递归回收函数 `free_table_btree`（`src/storage/btree/balance.rs`）和 `free_index_btree`（`src/storage/btree/index.rs`），采用**后序遍历**——先释放所有 Cell 挂载的 Overflow 链，再递归释放所有子页，最后才释放当前页本身：

```rust
// src/storage/btree/balance.rs
pub fn free_table_btree(tx: &mut impl PageWriter, root_page: PageId) -> Result<()> {
    free_table_btree_recursive(tx, root_page, 0)
}

fn free_table_btree_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Table B-Tree cycle during DROP TABLE".into(),
        ));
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

而在 `exec_drop_table` 中，先依次回收并注销所有二级索引，再回收并注销主表，最后递增 `schema_cookie` 并重新加载 `Catalog`：

```rust
fn exec_drop_table(tx: &mut WriteTransaction, name: &str, if_exists: bool) -> Result<()> {
    let Some(table) = tx.catalog.find_table(name).cloned() else {
        if if_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("no such table: {name}")));
    };
    // P0-5 fix: reclaim EVERY B-Tree & Overflow page of all secondary indexes and the table itself!
    let indexes: Vec<_> = tx.catalog.indexes_for_table(&table.name).cloned().collect();
    for ix in &indexes {
        free_index_btree(tx, ix.root_page)?;
        if !table_btree_delete(tx, PageId::ROOT, ix.schema_rowid)? {
            return Err(Error::Corrupt(format!(
                "missing schema row for index '{}'",
                ix.name
            )));
        }
    }
    free_table_btree(tx, table.root_page)?;
    if !table_btree_delete(tx, PageId::ROOT, table.schema_rowid)? {
        return Err(Error::Corrupt(format!(
            "missing schema row for table '{}'",
            table.name
        )));
    }
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;
    Ok(())
}
```

> **🦀 Rust 惯用法与避坑：为什么释放前先把 `ovfs` 和 `children` 收集到临时 `Vec`？**  
> 在 `free_table_btree_recursive` 中，`buf = tx.read_page(page_id)?` 返回 `Arc<PageBuf>`，`view` 借用了 `buf`。而在循环里调用 `free_overflow_chain(tx, ovf)` 或递归调用 `free_table_btree_recursive(tx, ch, ...)` 需要 `&mut impl PageWriter`。将子页 ID 和溢出页指针先提取到局部 `Vec` 中再释放，不仅让借用检查器完全满意，还保证了在 `free_page(tx, page_id)` 覆盖当前页内容（写入 Freelist 指针）之前，所有元数据都已安全读出。

---

## 15.4 `INSERT` 实现：类型亲和性、`NOT NULL` 与 `INTEGER PRIMARY KEY` 的 NULL 槽位编码

插入一条记录看似简单，实则必须严丝合缝地遵守 SQLite 的三项核心规则：

1. **列映射与缺省填充**：如果 SQL 指定了列名列表（`INSERT INTO t(b, a) VALUES (1, 2)`），未指定的列初始化为 `Value::Null`；若未指定列名，则 `VALUES` 长度必须与表定义列数严格相等。
2. **类型亲和性（Type Affinity）与 `NOT NULL` 检查**：对每个非 `rowid` 别名列调用 `apply_affinity(&full_row[ci], col.affinity)`（例如向 `INTEGER` 列插入 `'42'` 会被规范化为 `Value::Integer(42)`），随后检查 `col.not_null && full_row[ci].is_null()`。
3. **`INTEGER PRIMARY KEY` 的 `NULL` 槽位编码**：这是 SQLite 磁盘格式中最经典的省空间设计。如果某列是 `INTEGER PRIMARY KEY`（`col.is_rowid_alias == true`），它的整数值会被提取为 B+Tree 的 `rowid`（若传入 `NULL` 则通过 `allocate_table_rowid` 自动分配：通常 max + 1，最大值饱和时随机探测），而**写入 Record 载荷的对应列槽位必须强制置为 `Value::Null`**（仅占 1 字节的 serial type `0`），绝不能在 Record 中重复存一遍 64 位整数！

下表总结了不同列定义在 `INSERT` 时的类型亲和性与存储编码行为：

| 列定义 | 插入值 | 亲和性后内存值 | Cell `rowid` | Record 槽位编码 | 结果 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `id INTEGER PRIMARY KEY` | `NULL` | — | `allocate_table_rowid` | `Value::Null` (serial type 0) | 自动分配主键 |
| `id INTEGER PRIMARY KEY` | `'42'` | `Integer(42)` | `RowId(42)` | `Value::Null` (serial type 0) | 强转整数成功 |
| `id INTEGER PRIMARY KEY` | `'abc'` | `Text("abc")` | — | — | `Error::Constraint` 报错 |
| `v INTEGER NOT NULL` | `'42'` | `Integer(42)` | 独立 `rowid` | `Integer(42)` | 正常写入 |
| `v INTEGER NOT NULL` | `NULL` | `Null` | — | — | `NOT NULL constraint failed` |
| `v INT PRIMARY KEY` | — | — | — | — | 建表阶段已被 P0-7 拦截 |

### 15.4.1 从过去的 Rust 大函数到可观察的写字节码

旧版使用一个 `exec_insert(tx, stmt)` 函数完成了上述所有任务。虽然最终数据可能正确，读者却不能像观察 SELECT 那样观察写入指令，也无法让一个字节码解释器驱动写事务。若在 `EXPLAIN INSERT` 中打印一份凭空生成的列表，再让执行器绕开列表调用整条 SQL 的 Rust 函数，这只是伪字节码；测试该列表即使全部通过，也不能证明 SQL 执行路径正确。

因此我们实现独立的写侧指令集 `DmlOpcode`（`src/vdbe/dml.rs`）。为什么不直接把所有写指令塞进只读的 `Opcode` 枚举？第 14 章的读取 VM 有一个泛型参数 `R: PageReader`，只保存共享引用 `&R`；它在类型层面就不允许写页。让它同时支持 `PageWriter` 意味着每一个读快照都需要额外引入可变引用或动态可变性，不仅扩大了接口，还模糊了写入必须持有语句保存点的约束。

写侧 `DmlVm<'tx>` 则接收 `&'tx mut WriteTransaction`，唯一所有者在运行期间持有该可变借用。其暂存寄存器不是完全通用的标量寄存器堆，而是结构化的旧行、新行、rowid 和编码后的 Record。相比 SQLite 生产级 VDBE，这仍然是教学型指令集；它不兼容官方 SQLite 的 opcode 编号，也没有用它来运行 DDL、事务控制语句或者 PRAGMA。


```rust
pub enum DmlOpcode {
    InitInsertRow,
    EvalInsertValue {
        column: usize,
        expr: BoundExpr,
    },
    EvalInsertDiscard {
        expr: BoundExpr,
    },
    ApplyInsertAffinity {
        column: usize,
    },
    ResolveInsertRowid,
    MaterializeSource,
    NextSource {
        jump_if_done: usize,
    },
    Filter {
        expr: BoundExpr,
        jump_if_false: usize,
    },
    EvalAssignment {
        column: usize,
        expr: BoundExpr,
    },
    StageMutation,
    NextStaged {
        jump_if_done: usize,
    },
    MakeRecord,
    TableInsert,
    TableDelete,
    IndexInsert {
        index: usize,
    },
    IndexDelete {
        index: usize,
    },
    Goto {
        target: usize,
    },
    Halt,
}
```


编译与执行边界如下：

```text
              Statement::Insert / Update / Delete
                              |
                    compile_dml(&catalog, stmt)
                              |
               +--------------+---------------+
               |                              |
             EXPLAIN                     DmlVm::new
             .explain()                  (program, &mut tx)
               |                              |
         打印指令与元数据                    step() 循环
                                              |
                                写行寄存器、表页、索引页
                                              |
                                   Halt：保留语句写集合
                                              |
                           外层事务 COMMIT 后才持久化
```

这里“编译”不是把数据本身提前写入，而是把表名解析、列名解析、二级索引元数据和表达式绑定转换成一个不可变程序。例如 `INSERT INTO t(v,id) VALUES('c',NULL)` 在编译期解析 `v` 是第 1 列、`id` 是第 0 列。运行期只需要执行这些已经带有列号的指令。对于 `UPDATE`，编译器创建 `scope_idx=0` 的单表作用域并在该作用域中绑定 `WHERE` 和每条赋值表达式。编译阶段不计算表达式、也不扫描表格，不会升格另一个会话的写锁。

这还有一个实用好处：错误可以尽早暴露。在 `INSERT INTO t(nonexistent) ...` 中，列号查询失败直接返回 `Error::Schema`，而不必先修改其他行再去解析列名。但运行期约束检查仍然不可缺少，因为未来值、rowid 分配、索引碰撞依赖于事务的当前可见状态。把这些检查提前成编译器中的布尔常量反而会制造错误。

### 15.4.2 编译 INSERT：一组 VALUES 生成一个线性写入序列

阅读 `compile_dml` 的 INSERT 分支。它首先在 `Catalog` 中查找目标表，并冻结 `TableMeta` 与 `Vec<IndexMeta>`。定义列号解析函数后，依次处理每个 VALUES 元组：


为什么给隐藏行号单独留一个槽？`rowid`、`oid` 和 `_rowid_` 可以写入同一个键。若存在同名声明列，它只遮蔽自己的拼写。有 INTEGER PRIMARY KEY 时复用主键槽，否则额外的槽只用于识别目标，不能写进 Record 或增加位置参数个数。下列代码在 INSERT 和 UPDATE 之前执行。

```rust
let rowid_slot = table.rowid_alias_col.unwrap_or(table.columns.len());
let target_count = table.columns.len() + usize::from(table.rowid_alias_col.is_none());
let col_index = |name: &str| -> Result<usize> {
    let target = Expr::Column {
        table: Some(table.name.clone()),
        name: name.to_owned(),
    };
    let BoundExpr::Column(col) = bind_expr(&scope, &target)? else {
        unreachable!("a bound target must be a column")
    };
    Ok(if col.is_rowid_alias {
        rowid_slot
    } else {
        col.col_idx
    })
};
```

```rust
Statement::Insert(ins) => {
    let target_cols = if let Some(ref names) = ins.columns {
        names
            .iter()
            .map(|n| col_index(n))
            .collect::<Result<Vec<_>>>()?
    } else {
        (0..table.columns.len()).collect()
    };
    // SQLite uses the first occurrence of an ordinary target column,
    // but the last supplied value for a rowid alias. Compare resolved
    // column numbers, not spelling (column names are case insensitive).
    let mut selected = vec![None; target_count];
    for (pos, &column) in target_cols.iter().enumerate() {
        if selected[column].is_none() || column == rowid_slot {
            selected[column] = Some(pos);
        }
    }
    for values in &ins.values {
        if values.len() != target_cols.len() {
            return Err(Error::Execution(
                "column count does not match VALUES count".into(),
            ));
        }
        ops.push(DmlOpcode::InitInsertRow);
        for (pos, (&column, expr)) in target_cols.iter().zip(values).enumerate() {
            let expr = bind_scalar(&[], expr)?;
            if selected[column] == Some(pos) {
                ops.push(DmlOpcode::EvalInsertValue { column, expr });
            } else {
                ops.push(DmlOpcode::EvalInsertDiscard { expr });
            }
        }
        for column in 0..table.columns.len() {
            ops.push(DmlOpcode::ApplyInsertAffinity { column });
        }
        ops.push(DmlOpcode::ResolveInsertRowid);
        append_insert(&mut ops, indexes.len());
    }
}
```


`append_insert` 是另一个最小、可复用的编译步骤。同一序列也会在 UPDATE 的写阶段使用：


```rust
// src/vdbe/dml.rs（节选）
fn append_insert(ops: &mut Vec<DmlOpcode>, indexes: usize) {
    ops.push(DmlOpcode::MakeRecord);
    ops.push(DmlOpcode::TableInsert);
    for index in 0..indexes {
        ops.push(DmlOpcode::IndexInsert { index });
    }
}
```


如果目标表有 c 列、给出 k 个目标值、有 m 个二级索引，一组 VALUES 的静态指令数为

- 初始化行：1 条；
- 计算表达式或丢弃重复表达式：k 条；
- 施加类型亲和性与非空检查：c 条；
- 决定 rowid：1 条；
- 生成 Record 并写表：2 条；
- 写每个索引：m 条。

合计 4+k+c+m 条；若有 n 组 VALUES，整个程序最后再加 1 条 `Halt`。例如 `n=1,c=2,k=2,m=1` 时就是 10 条。VALUES 的静态展开是为了便于教学和观察，并不是说大批量导入一定要复制 n 份指令；真实产品可以把 VALUES 变成输入缓冲区，让一组指令反复读取下一行。当前代价是程序长度随 VALUES 数量线性增长。

注意两个顺序：一是填充目标列的顺序由 SQL 列清单决定，应用亲和性的顺序由表的列定义决定；二是先写表再写索引。后者不是一个任意的性能选择，而是在生成新的 rowid、计算索引键和检查唯一性之间建立可追踪的先后关系。它并不意味着可以向外部会话暴露“表已经有了，但索引还未有”的中间状态，因为 VM 所有操作均位于事务写集合内部，且在语句结束前存在可回滚的保存点。

### 15.4.2.1 同一 INSERT 里重复列名到底取哪一个？

不能把目标列清单简单地转换为映射然后覆盖。例如下列 SQL 中，A 与 a 在 SQLite 中指同一列：

```sql
CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER NOT NULL, b TEXT);
INSERT INTO t(A,a,ID,id,b,B)
VALUES(2,NULL,NULL,99,'first','last'),
      (4,5,1,77,'x','y');
SELECT id,a,b FROM t ORDER BY id;
```

如果仅逐个发射 EvalInsertValue 到相同的列槽位，后写入的普通列将覆盖前一个。本例 a 最终变为 NULL，还会触发 NOT NULL 错误。但官方 SQLite 的真实行为是普通列采用第一个目标值。更有趣的是 rowid 别名 id 的多次指定采用最后一个；不能用统一的 first-wins 简化 rowid 特例。这不是常规教学 SQL 推荐写法，但数据库必须在实现已支持语法时给出确定语义，不能用字符串大小写或列出现顺序的偶然实现差异决定结果。

我们在编译阶段按已绑定列序号建立 selected 表。首次遇到普通列时记下目标参数位置；若再次遇到它，则保留第一次位置；若它是 rowid 别名，则改为最新位置。这样第一个例子中的选择结果为：

| 输入位置 | 名字 | 物理列号 | 是否写入行槽位 | 值 |
| :--- | :--- | :--- | :--- | :--- |
| 0 | A | 1 | 是 | 2 |
| 1 | a | 1 | 否 | NULL |
| 2 | ID | 0 | 否 | NULL |
| 3 | id | 0 | 是 | 99 |
| 4 | b | 2 | 是 | first |
| 5 | B | 2 | 否 | last |

注意我们仍会绑定每个 VALUES 表达式，不能因为其目标槽位最终不使用就忽略未知列或未知函数。为此新增真实指令 EvalInsertDiscard，对未被选择的表达式求值但不覆盖目标列。这样既保留指令级可观察性，也保证后续约束只检查最终被选择的值。被丢弃的表达式不能写进 Record，也不能改变自动 rowid 选择结果。

在 `ch24` 的仓库根目录运行下列命令。

```bash
lab2=$(mktemp -d)
cargo run --offline --locked --quiet -- "$lab2/duplicate.db" \
  "CREATE TABLE t(id INTEGER PRIMARY KEY,a INTEGER NOT NULL,b TEXT); EXPLAIN INSERT INTO t(A,a,ID,id,b,B) VALUES(2,NULL,NULL,99,'first','last');"
```

实际指令（完整 Debug 字面值）：

```text
plan
-- DML Bytecode --
Target table=t root=2
addr  opcode
0000  InitInsertRow
0001  EvalInsertValue { column: 1, expr: Literal(Integer(2)) }
0002  EvalInsertDiscard { expr: Literal(Null) }
0003  EvalInsertDiscard { expr: Literal(Null) }
0004  EvalInsertValue { column: 0, expr: Literal(Integer(99)) }
0005  EvalInsertValue { column: 2, expr: Literal(Text("first")) }
0006  EvalInsertDiscard { expr: Literal(Text("last")) }
0007  ApplyInsertAffinity { column: 0 }
0008  ApplyInsertAffinity { column: 1 }
0009  ApplyInsertAffinity { column: 2 }
0010  ResolveInsertRowid
0011  MakeRecord
0012  TableInsert
0013  Halt
```

现在真正执行写入及官方互测：

```bash
cargo run --offline --locked --quiet -- "$lab2/duplicate.db" \
  "INSERT INTO t(A,a,ID,id,b,B) VALUES(2,NULL,NULL,99,'first','last'),(4,5,1,77,'x','y'); SELECT id,a,b FROM t ORDER BY id;"
sqlite3 -batch -bail -init /dev/null "$lab2/duplicate.db" 'PRAGMA integrity_check; SELECT id,a,b FROM t ORDER BY id;'
```

实际结果如下：

```text
id|a|b
77|4|x
99|2|first
ok
77|4|x
99|2|first
```

这里 NULL 未覆盖第一个普通列值，a 的 NOT NULL 约束正常通过；rowid 分别采用最后一个指定 id（99、77）。如果反过来令首次 a 为 NULL、第二个 a 为 1，则必须触发 NOT NULL 约束，而不是被后一个值悄悄填补。

```bash
cargo test --offline --locked --test schema_dml_regression duplicate_insert_target_matches_sqlite_for_columns_and_rowid_aliases
```



### 15.4.3 解释器的 rowid、约束与 Record 寄存器

`CurrentRow` 是写侧最重要的临时状态。其 `old` 字段携带旧 rowid 与旧列值，仅 UPDATE/DELETE 阶段填充；`new_rowid` 在 INSERT 初始化时为 `None`，随后可由用户提供的主键或当前树的最大 rowid 决定；`new_values` 始终按照 Catalog 列顺序存储，而不是 SQL 中列参数的顺序；`record` 最后由 `encode_record` 生成。


```rust
// src/vdbe/dml.rs（节选）
#[derive(Default)]
struct CurrentRow {
    old: Option<(RowId, Vec<Value>)>,
    new_rowid: Option<RowId>,
    new_values: Vec<Value>,
    record: bytes::Bytes,
}
```


`InitInsertRow` 故意将每个槽位填为 `Null`，这一点非常容易被实现时的 `Vec::with_capacity` 混淆：容量是分配了空间，但没有构造可索引的元素；而初始化为 `vec![Value::Null; table.columns.len()]` 才保证未指定列真正有 NULL 值。它会替换上一行的完整临时状态，因此多行 VALUES 不会把上一行的主键、Record 字节或列值残留到下一行。

`EvalInsertValue` 调用 `eval_expr(&expr, &Vec::new())`，输入为空作用域，因为当前支持的 VALUES 表达式不引用表中其他行。每个表达式结果写入已经绑定的列槽位。整个求值结束后再施加 `ApplyInsertAffinity`，避免遗漏 NULL 填充的未指定列。


```rust
DmlOpcode::ApplyInsertAffinity { column } => {
    let col = table
        .columns
        .get(column)
        .ok_or_else(|| Error::Execution("DML column outside schema".into()))?;
    let value = field_mut(&mut current.new_values, column)?;
    if col.is_rowid_alias {
        if !value.is_null() {
            current.new_rowid = Some(integer_rowid(value, col.affinity)?);
        }
        *value = Value::Null; // rowid alias is stored outside the SQLite record
    } else {
        *value = apply_affinity(value, col.affinity);
        check_not_null(table, column, value)?;
    }
}
DmlOpcode::ResolveInsertRowid => {
    if current.new_rowid.is_none() {
        current.new_rowid = Some(allocate_table_rowid(tx, table.root_page)?);
    }
}
```


普通列的非空检查放在亲和性之后进行。rowid 别名列特殊处理：若插入值不为 NULL，就调用 `integer_rowid` 对值应用亲和性并要求其为真实整数；若是 NULL，保留 `new_rowid=None` 等待分配。无论路径如何，Record 中这个槽位都写 NULL。这样，不需要在磁盘行内重复存储实际 rowid。

一个常见问题是：既然槽位是 NULL，SELECT 为什么输出整数主键而非 NULL？回想第 13 章的 `BoundColumnRef::is_rowid_alias` 与第 7 章的 `rowid` 解析。表达式读取的是 `ScopeRows` 中的行元组，而不是盲目地从 Record 读取槽位。同理，构造索引键时的 `index_key` 会检查 `table.rowid_alias_col`，把 rowid 还原成 `Value::Integer`。因此同一列的主表存储和逻辑索引表达式有不同职责，但逻辑值一致。

#### V9 复核：普通列转换不等于行号类型检查

第 13 章中的普通 INTEGER/NUMERIC 列已修订 REAL 下界与负零转换。行号是独立的 B-Tree 整数键，真实 SQLite 的 INTEGER PRIMARY KEY 类型检查比普通列严格。V9 修复 `integer_rowid`（`src/vdbe/dml.rs`），施加亲和性之后仍保留对**原始输入存储类**的判断：

```rust
fn integer_rowid(value: &Value, affinity: crate::catalog::TypeAffinity) -> Result<RowId> {
    match apply_affinity(value, affinity) {
        Value::Integer(r) => Ok(RowId(r)),
        // SQLite requires TEXT rowid inputs to convert to INTEGER through
        // affinity. A TEXT negative zero or decimal at the -2^63 boundary
        // instead converts to REAL and must fail the rowid constraint.
        // An originally REAL operand may still be assigned if it is integral
        // and in range (including -0.0 and -2^63).
        Value::Real(f)
            if matches!(value, Value::Real(_))
                && f.fract() == 0.0
                && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f) =>
        {
            Ok(RowId(f as i64))
        }
        _ => Err(Error::Constraint(
            "INTEGER PRIMARY KEY requires integer value".into(),
        )),
    }
}
```

**第十轮审查的错误与修复**：v8 未区分原始值是 REAL 还是由 TEXT 转出的 REAL。SQLite 3.55.0 与 V9 都接受直接 REAL `-0.0` 与 `-9223372036854775808.0`，但拒绝主键中的 TEXT `'-0.0'`、`'-1e-999'`、`'-9223372036854775808.0'` 等；文本 `'0.0'`、`'1.0'`、`'-9223372036854775808'` 则可转成 INTEGER。必须先分清 TEXT 经亲和性是否真的得到 INTEGER，再决定能否写入整数行号。普通列的 REAL 保留规则不因此被放宽或改窄。

用独立空库观察语句级约束失败（不要用于已有数据）：

```sql
CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT);
INSERT INTO t VALUES(1,'original');
INSERT INTO t VALUES(2,'good'),(' -0.0 ','bad');
```

官方 SQLite 3.55.0 报 datatype mismatch，V9 报 INTEGER PRIMARY KEY requires integer value，第二条 INSERT 均全部回退，随后由官方 SQLite 读取两份文件都只有 `1|original`，且 integrity_check 为 ok。旧版曾错误写入 `0|bad` 与 `2|good`，物理完整性检查仍为 ok，因此只看 integrity_check 不足以发现语义约束错误。完整引擎 `cargo test --offline --locked --test v9_sql` 中的两项持久化回归，分别在 DELETE、WAL 模式下测试含唯一二级索引的多行 INSERT 与多行 UPDATE 失败，并在显式交接后以官方 SQLite 比较剩余行和完整性；另一项检查显式事务在语句 ABORT 后仍能继续提交。14 项相关回归全部通过。

#### V4 复核：rowid 到达 i64::MAX 不能回绕到 1

旧版本把 `max_table_rowid(...).and_then(RowId::next_after).unwrap_or(RowId::FIRST)` 写得很简短，却混淆了两个不同的状态：空表与最大 rowid 已经等于 i64::MAX。当表同时含 1 和 9223372036854775807 时，旧算法会尝试再次写入 1，错误报告重复主键。

SQLite 普通自动 rowid 分配规则并非 AUTOINCREMENT：空表取 1；否则最大 rowid 加一（包括负数或零）。只有已经达到 i64::MAX 时才进入正整数随机候选探测模式。V4 的 `allocate_table_rowid` 使用最多 100 次随机探测，候选范围为 1..=i64::MAX；每个候选通过 B-Tree 游标点定位验证是否占用。拒绝任何已存在键；100 次碰撞全部失败时明确返回空间耗尽错误，不覆盖旧行，不回绕。这个 RandomState 哈希生成器只用于探测，不承诺密码学安全性或和官方 SQLite 生成完全相同的随机值。整个分配在 StatementGuard 保护的写事务内进行，能看见当前语句前面 VALUES 已成功暂存的行。

```rust
const MAX_ROWID_PROBES: usize = 100;

/// Allocate an SQLite-compatible automatic rowid without AUTOINCREMENT.
/// Normally the maximum rowid plus one is used (including negative and zero
/// results), or 1 for an empty table. At i64::MAX, use up to 100 random
/// positive candidates as SQLite does; an occupied candidate is never used.
/// Exhausted probes produce an error rather than wrapping or overwriting.
pub fn allocate_table_rowid(reader: &impl PageReader, root_page: PageId) -> Result<RowId> {
    let Some(max) = max_table_rowid(reader, root_page)? else {
        return Ok(RowId::FIRST);
    };
    if let Some(next) = max.next_after() {
        return Ok(next);
    }

    // RandomState seeds its hash function independently for each allocation.
    // This is a collision-probing policy, not a security token generator.
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new();
    let candidates = (0..MAX_ROWID_PROBES)
        .map(|attempt| RowId(((random.hash_one(attempt) & i64::MAX as u64).max(1)) as i64));
    probe_positive_rowid(reader, root_page, candidates)
}

fn probe_positive_rowid(
    reader: &impl PageReader,
    root_page: PageId,
    candidates: impl IntoIterator<Item = RowId>,
) -> Result<RowId> {
    let mut cursor = TableBtreeCursor::new(root_page);
    for candidate in candidates.into_iter().take(MAX_ROWID_PROBES) {
        if candidate.get() > 0
            && (!cursor.seek_ge(reader, candidate)? || cursor.current_rowid()? != candidate)
        {
            return Ok(candidate);
        }
    }
    Err(Error::Execution(
        "database or disk is full: automatic rowid probes exhausted".into(),
    ))
}
```

同时，显式 `INTEGER PRIMARY KEY` 的数值转换不能直接复用 NUMERIC 亲和性的全部规则：精确的 REAL -2^63 是有效 rowid，REAL +2^63 则越界。必须先排除小数与超出半开区间的浮点数，再作整数转换。

```bash
cargo test --offline --locked --lib random_rowid_probe_budget_and_collision_are_enforced
cargo test --offline --locked --test dml_v4 automatic_rowids_follow_signed_maximum_until_saturation
cargo test --offline --locked --test dml_v4 saturated_rowid_allocator_probes_positive_holes_and_keeps_indexes_consistent
```

第三条测试使用真实 SQLite 构造索引数据库，插入 1 到 250、-2 和 i64::MAX 后删掉 139，再验证三个新 rowid 都是不同且未占用的正整数，最后交回 SQLite 执行完整性检查。另一个注入测试提供「100 个碰撞候选后紧跟一个可用项」来确认探测预算确实有效，不能偷偷执行第 101 次探测。

本项目仍不支持 AUTOINCREMENT 的 sqlite_sequence 语义。

### 15.4.4 真实 EXPLAIN 实验：列映射、Record、索引逐层观察

在 `ch24` 仓库根目录创建独立的写入实验库。请在同一终端保留 `$lab`，15.5 和 15.8.2 会继续使用它。

```bash
lab=$(mktemp -d)
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT NOT NULL); CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,'a'),(2,'b');"
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "EXPLAIN INSERT INTO t(v,id) VALUES('c',NULL);"
```

本例使用真实 CLI 输出（表根页 2、索引根页 3 对应上面的全新数据库；不是固定写死在程序中的页号）：

```text
plan
-- DML Bytecode --
Target table=t root=2
Index slot=0 name=ix root=3
addr  opcode
0000  InitInsertRow
0001  EvalInsertValue { column: 1, expr: Literal(Text("c")) }
0002  EvalInsertValue { column: 0, expr: Literal(Null) }
0003  ApplyInsertAffinity { column: 0 }
0004  ApplyInsertAffinity { column: 1 }
0005  ResolveInsertRowid
0006  MakeRecord
0007  TableInsert
0008  IndexInsert { index: 0 }
0009  Halt
```

`Target` 和 `Index slot` 行只是程序的元数据说明，不是 PC 可达的指令。`EvalInsertValue` 中的列号已经被绑定，后续无需查找列名。真实执行的地址恰好从 0000 到 0009。

为了理解每条指令的效果，假设真正运行此 INSERT。执行 `0005` 时已有最大 rowid 为 2，因此自动分配 3。注意 EXPLAIN 本身没有运行这一分配，所以它不会显示当前实际分配出来的 rowid，也不会改变表数据：

| PC | `new_rowid` | `new_values` | 事务写集合的语义状态 |
| :--- | :--- | :--- | :--- |
| 0 | None | [NULL,NULL] | 无改写 |
| 1 | None | [NULL,"c"] | 无改写 |
| 2 | None | [NULL,"c"] | 无改写 |
| 3 | None | [NULL,"c"] | 无改写 |
| 4 | None | [NULL,"c"] | 无改写 |
| 5 | 3 | [NULL,"c"] | 无改写 |
| 6 | 3 | [NULL,"c"] | 编码出 Record |
| 7 | 3 | [NULL,"c"] | 表页发生变化，索引仍未更新 |
| 8 | 3 | [NULL,"c"] | 主表和索引写集合都包含新行 |
| 9 | 3 | [NULL,"c"] | 语句成功，外层事务仍负责持久化 |

和第 4 章的 Record 规则结合：两个列的 serial type 分别是 0（NULL，无内容字节）和 15（长度为 1 的 UTF-8 TEXT），头部记录大小值和两个 serial type 占 3 字节，内容为 `63`。因此新行表 payload 的字节序列可以手工推算为 `03 00 0f 63`。在表叶 Cell 外还有 payload 长度与 rowid 的 Varint。别把这四个 payload 字节和整个 Cell 的长度混为一谈。

用如下命令检查刚才只执行 EXPLAIN 的结果：

```bash
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "SELECT id,v FROM t ORDER BY id;"
```

```text
id|v
1|a
2|b
```

此时不应该出现 `3|c`。EXPLAIN 是读操作，不调用 `DmlVm::new`，不创建新的写语句保存点，不执行 Begin、TableInsert 或 IndexInsert。要进一步观察未提交 Schema 也可以运行下面的回归用例：连接 A 创建未提交的表，A 可以 EXPLAIN 该表的 INSERT；而另一会话不能。因为编译器得到的是调用者会话的 Catalog，不是全局共享的活动事务。

```bash
cargo test --offline --locked --test dml_bytecode explain_uses_the_active_session_catalog
```

结果是一个测试通过。它在 API 层同时验证了 `Connection` 安全边界与 EXPLAIN 的只读语义。


V8 的多语句返回契约也与原子性不同：`Database::execute` 和 `Connection::execute` 都返回最后一个**带列元数据的结果表**，其后不产生结果表的 DML/COMMIT/ROLLBACK 不覆盖该结果。零行的 SELECT 仍是结果表；若所有语句都不返回表则返回空结果。错误仍通过 Result 立即返回，多语句调用也不会因此变成隐式的整批事务。

```sql
CREATE TABLE t(x);
INSERT INTO t VALUES(11),(22),(33);
BEGIN;
SELECT x FROM t LIMIT 1;
COMMIT;
```

两边返回的数据行为 11。这是查询结果传递规则而非整批事务保证。V9 同时令流式正 LIMIT 在最后一个有效结果后直接停机；排序/聚合仍可能先物化输入，详见第 14、19 章。REPL 的 `.tables`、`.schema` 也改为使用会话可见的 Catalog，因而能看到本会话尚未提交的 DDL。见完整引擎 `tests/v8_api.rs`。

---

## 15.5 万圣节问题与两阶段 `UPDATE` / `DELETE`

### 15.5.1 为什么不能让游标一边扫描一边修改同一颗树？

考虑一张员工表，`salary` 有索引；执行

```sql
UPDATE employees SET salary = salary * 1.1 WHERE salary < 25000;
```

若查询计划按 salary 从小到大扫描，遇到 10000 就提升到 11000 并重新插入索引；旧条目消失，新条目移动到靠后的位置。游标后续又会看见 11000，再修改成 12100。结果同一员工可能反复涨薪，直到超过过滤条件，这就是数据库内核常说的万圣节问题（Halloween Problem）。它不仅出现在二级索引中：对 Table B+Tree 的 rowid 进行递增更新也可能让刚才修改过的主键被重复访问。

DELETE 也不能简化为“每读一条就立刻删除”：在页分裂、合并或 Overflow 回收过程中，下一条记录可能移动到不同页；若游标仍持有旧页位置，就会漏读或者跟随释放后的页。要给这些操作建立稳定的目标集，我们采用两个阶段。第一次只读出目标行，第二次只遍历已物化的行，不再依赖原 B-Tree 的游标位置。

### 15.5.2 读阶段：冻结原始行与计算最终新值

写侧程序从 `MaterializeSource` 开始。它调用 `scan_table_all` 扫描物理记录，并使用 `TableMeta::materialize_row` 解释当前事务快照的逻辑列，再组成 `VecDeque<(RowId, Vec<Value>)>`。因此它看到调用者本事务此前执行的语句，而不会读取另一个连接尚未提交的数据。

后续 `NextSource` 每次取出一行，建立 old/new 两份状态。普通列的 old/new 值初始相同。接着 `Filter` 用 SQL 三值逻辑判断原始行：只有 True 才让 PC 继续；False 与 Unknown 跳回 `NextSource`，不进入 `StageMutation`。

对于 UPDATE，`EvalAssignment` 只求值同一目标列的最后一条 SET 表达式，使用的是 `old_scope(current)`，不是逐次修改的 new values。这个区别在 `UPDATE t SET a=b,b=a` 中至关重要：旧行 a=1,b=2 时，结果为 (2,1)，如果错误地使用第一个 SET 改后的 a 值求第二个 SET，则结果会变成 (2,2)。同一条语句的右值必须来自原始行快照。


```rust
DmlOpcode::MaterializeSource => {
    self.source = scan_table_all(tx, table.root_page)?
        .into_iter()
        .map(|(rid, physical)| Ok((rid, table.materialize_row(physical)?)))
        .collect::<Result<_>>()?;
}
DmlOpcode::NextSource { jump_if_done } => {
    if let Some((rid, values)) = self.source.pop_front() {
        *current = CurrentRow {
            old: Some((rid, values.clone())),
            new_rowid: Some(rid),
            new_values: values,
            record: bytes::Bytes::new(),
        };
    } else {
        self.pc = jump_if_done;
    }
}
DmlOpcode::Filter {
    expr,
    jump_if_false,
} => {
    if !eval_predicate(&expr, &old_scope(current))? {
        self.pc = jump_if_false;
    }
}
DmlOpcode::EvalAssignment { column, expr } if column == table.columns.len() => {
    let value = eval_expr(&expr, &old_scope(current))?;
    current.new_rowid = Some(integer_rowid(&value, TypeAffinity::Integer)?);
}
DmlOpcode::EvalAssignment { column, expr } => {
    // Every RHS observes the original row, not earlier SET assignments.
    let val = eval_expr(&expr, &old_scope(current))?;
    let col = table
        .columns
        .get(column)
        .ok_or_else(|| Error::Execution("DML column outside schema".into()))?;
    let field = field_mut(&mut current.new_values, column)?;
    if col.is_rowid_alias {
        current.new_rowid = Some(integer_rowid(&val, col.affinity)?);
        *field = Value::Null;
    } else {
        let value = apply_affinity(&val, col.affinity);
        check_not_null(table, column, &value)?;
        *field = value;
    }
}
DmlOpcode::StageMutation => self.staged.push_back(std::mem::take(current)),
```


由于 `NextSource` 消费队列，`StageMutation` 通过 `std::mem::take(current)` 移动整行候选变更到第二个队列，避免把整行再重复 clone 一次。这个 Rust 所有权模式很适合解释器：字段保留所有权，在下一个循环进入时可直接复位为默认值；旧临时状态转由暂存队列负责释放。DELETE 不执行 EvalAssignment，对它来说当前行新值实际上不需要，仍用同一个状态结构便于代码共享。

V7/V8 的上下文布尔名称修复也直接作用于写侧 `bind_scalar`：SET 右值与 WHERE 中，真实声明的 TRUE/FALSE 列必须先于字面量解析。如下独立实验：

```sql
CREATE TABLE t("true","false",x);
INSERT INTO t VALUES(0,7,1),(1,8,2),(1,0,3);
UPDATE t SET x=false WHERE true;
SELECT * FROM t ORDER BY rowid;
```

本版与 SQLite 的数据行一致：

```text
0|7|1
1|8|8
1|0|0
```

同一道绑定规则须覆盖 DELETE 的 WHERE，相关差分见完整引擎 `tests/v7_sql.rs`。这与第二阶段如何变更表和索引无关：即使物理写入原子，错误的列绑定仍会写错数据。

#### V4 复核：磁盘 Record 比 Catalog 的列数少也是合法的

官方 SQLite 的 `ALTER TABLE ... ADD COLUMN` 可以只改 sqlite_schema，而不重写此前每条物理记录。例如：

```bash
alter_lab=$(mktemp -d)
sqlite3 -batch -bail -init /dev/null "$alter_lab/alter.db" "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT; CREATE INDEX ix ON t(b);"
cargo run --offline --locked --quiet -- "$alter_lab/alter.db" "UPDATE t SET b='hello';"
sqlite3 -batch -bail -init /dev/null "$alter_lab/alter.db" "PRAGMA integrity_check; SELECT * FROM t;"
# ok
# 1|hello
# 保留 15.4.4 的 $lab，后文还会读取 write.db。
```

旧 DML 将解码得到的一元素 Vec 当作完整逻辑行，随后直接写入 new_values[1]，在官方合法 SQLite 文件上也会越界 panic。修复必须发生在读入物理行的边界，而不能简单在赋值处把 Vec 补到目标列号，否则未访问的其他尾列、索引回填、检查器和 WHERE 可能观察到不同逻辑值。

```rust
/// Decode a physical row against the current schema. SQLite ALTER TABLE
/// ADD COLUMN can append nullable columns without rewriting old records.
/// Non-NULL DEFAULT expressions are not supported by this catalog, so
/// absent nullable tail columns are logically NULL; never invent data.
pub fn materialize_row(&self, mut values: Vec<Value>) -> Result<Vec<Value>> {
    if values.len() > self.columns.len() {
        return Err(Error::Corrupt(format!(
            "record in '{}' has {} values, but schema contains {} columns",
            self.name,
            values.len(),
            self.columns.len()
        )));
    }
    for (i, col) in self.columns.iter().enumerate() {
        let physical = values.get(i);
        if col.is_rowid_alias {
            if !matches!(physical, Some(Value::Null)) {
                return Err(Error::Corrupt(format!(
                    "record in '{}' lacks the NULL placeholder for rowid alias '{}'",
                    self.name, col.name
                )));
            }
        } else if col.not_null && physical.is_none_or(Value::is_null) {
            return Err(Error::Corrupt(format!(
                "record in '{}' has missing or NULL required column '{}'",
                self.name, col.name
            )));
        }
    }
    values.resize(self.columns.len(), Value::Null);
    // Integral REALs may use a smaller integer serial type on disk.
    // Restore their SQL type before expressions (especially division).
    for (col, value) in self.columns.iter().zip(&mut values) {
        if col.affinity == TypeAffinity::Real
            && let Value::Integer(i) = value
        {
            *value = Value::from_f64(*i as f64);
        }
    }
    Ok(values)
}
```

只支持没有 DEFAULT 的 nullable 新增列，缺失尾部物理值解释为 NULL；Catalog 对未支持的 DEFAULT 定义 fail closed，不错误填入 NULL。超过当前列数的物理值、缺失或为空的 NOT NULL 字段以及错误的 rowid 别名占位均返回 Corrupt。SELECT 在快照的编译程序里保存表 schema，Rewind、Next 和 SeekRowid 都使用同一物化检查；CREATE INDEX 回填和 integrity_check 也共享该边界。

旧行进入 `EvalAssignment` 前已经恢复了 REAL 列的逻辑类型。用 SQLite 创建 `t(a REAL)` 并写入 `5.0`，再由本引擎运行 `UPDATE t SET a=a/2`。交接后查到的值应为 2.5。若等到赋值结束才转换，整数除法已经丢掉小数部分，只能写回 2.0。

#### V4 复核：重复 SET 名称与检查顺序

`UPDATE t SET a=NULL,A=3` 里的 a 和 A 解析成同一列索引，SQLite 只应用最后一次赋值。因此只能对最终值做类型亲和性、NOT NULL、rowid 类型校验和索引更新。若先校验第一项 NULL，就会把官方 SQLite 接受的合法 SQL 错误拒绝。仍应在编译期绑定每条表达式并验证语义（如未定义列或不允许的聚合调用），不能因后续覆盖而忽略语法和名称错误。编译器建立每列最后位置映射，只发射获胜的 EvalAssignment 指令；每个新值右侧都读取旧行。

```bash
cargo test --offline --locked --test dml_v4 short_records_are_semantic_rows_across_scan_seek_index_update_and_delete
cargo test --offline --locked --test dml_v4 short_record_snapshot_isolation_preserves_old_missing_tail
cargo test --offline --locked --test dml_v4 unsupported_tail_defaults_are_rejected_without_modifying_the_main_db
cargo test --offline --locked --test dml_v4 update_duplicate_assignments_use_final_values_but_original_rhs_row
```

### 15.5.3 编译器如何将两个循环直接写进程序计数器

编译器先发射 `NextSource { jump_if_done: 0 }`，这里的 0 是暂时的回填占位符；因为整个读阶段的所有指令尚未发射完成，此时还不知道写阶段起始地址。当读阶段收集结束，编译器记录 `write_loop = ops.len()`，再把此前的跳转目标回填为 write_loop。写阶段 `NextStaged` 同理，在发射全部变更和循环回边后，才把跳转目标回填为最终 Halt 的地址。


```rust
// src/vdbe/dml.rs（节选）
Statement::Update(_) | Statement::Delete(_) => {
    let (filter, assignments) = match stmt {
        Statement::Update(upd) => (upd.filter.as_ref(), Some(&upd.assignments)),
        Statement::Delete(del) => (del.filter.as_ref(), None),
        _ => unreachable!(),
    };
    ops.push(DmlOpcode::MaterializeSource);
    let source_loop = ops.len();
    ops.push(DmlOpcode::NextSource { jump_if_done: 0 });
    if let Some(f) = filter {
        ops.push(DmlOpcode::Filter {
            expr: bind_scalar(&scope, f)?,
            jump_if_false: source_loop,
        });
    }
    if let Some(assigns) = assignments {
        // SQLite resolves every target and RHS even if it is later
        // overwritten, but applies only the last assignment to each
        // column. In particular an earlier NULL must not trigger a
        // NOT NULL check if a later value replaces it.
        let mut last = vec![None; target_count];
        let assignments = assigns
            .iter()
            .enumerate()
            .map(|(pos, (name, expr))| {
                let column = col_index(name)?;
                let expr = bind_scalar(&scope, expr)?;
                last[column] = Some(pos);
                Ok((column, expr))
            })
            .collect::<Result<Vec<_>>>()?;
        for (pos, (column, expr)) in assignments.into_iter().enumerate() {
            if last[column] == Some(pos) {
                ops.push(DmlOpcode::EvalAssignment { column, expr });
            }
        }
    }
    ops.push(DmlOpcode::StageMutation);
    ops.push(DmlOpcode::Goto {
        target: source_loop,
    });
    let write_loop = ops.len();
    ops[source_loop] = DmlOpcode::NextSource {
        jump_if_done: write_loop,
    };
    ops.push(DmlOpcode::NextStaged { jump_if_done: 0 });
    for index in 0..indexes.len() {
        ops.push(DmlOpcode::IndexDelete { index });
    }
    ops.push(DmlOpcode::TableDelete);
    if assignments.is_some() {
        append_insert(&mut ops, indexes.len());
    }
    ops.push(DmlOpcode::Goto { target: write_loop });
    let end = ops.len();
    ops[write_loop] = DmlOpcode::NextStaged { jump_if_done: end };
}
```


这比一个 Rust `for` 循环更便于 EXPLAIN 和测试：所有跳转均用绝对 PC 编码；读循环退出地址恰好指向写循环首条指令，写循环退出地址恰好指向 Halt。两者之间不存在一个隐蔽的“执行整条 UPDATE”指令。真正操作 B-Tree 的每一条写指令都能在列表中找到。

对之前实验的数据库执行：

```bash
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "EXPLAIN UPDATE t SET v=v||'!' WHERE id>1;"
```

绑定表达式很长，下面是本例实际输出的地址和指令名，省略了 Filter 和 EvalAssignment 的完整 Rust Debug 树，方便对照控制流：

```text
0000  MaterializeSource
0001  NextSource { jump_if_done: 6 }
0002  Filter { ..., jump_if_false: 1 }
0003  EvalAssignment { column: 1, ... }
0004  StageMutation
0005  Goto { target: 1 }
0006  NextStaged { jump_if_done: 13 }
0007  IndexDelete { index: 0 }
0008  TableDelete
0009  MakeRecord
0010  TableInsert
0011  IndexInsert { index: 0 }
0012  Goto { target: 6 }
0013  Halt
```

读者可以像调试 CPU 指令一样手工模拟程序计数器。初始表为 `(1,'a'), (2,'b')`，第一行的 `id>1` 为 False；第二行为 True，进入 StageMutation；源队列为空再跳到 6。写队列唯一项更新后，NextStaged 发现空队列，跳到 13。预测真实执行轨迹如下：

```text
0, 1, 2, 1, 2, 3, 4, 5, 1,
6, 7, 8, 9, 10, 11, 12, 6, 13
```

这里用地址跟踪可以揭示一些普通结果测试发现不了的问题。如果把 `Filter` 未命中时的跳转错误设置为 5，程序还可能在一些 SELECT 结果上看似正确，但与编译的真实控制流不符。如果把 `NextSource` 耗尽目标设置为 7，空表上也会在不存在 current row 的情况下运行 IndexDelete。如果某个高级函数绕开这些循环，打印出的地址就没有意义了。因此测试不仅比较最终 SQL 输出，还统计 `StageMutation`、`IndexDelete`、`TableInsert` 等关键指令被访问的次数，并确认所有暂存都发生在第一条写指令之前。

### 15.5.4 写阶段：逐行维护表与索引

每次 `NextStaged` 将一个已经冻结的变更候选取出，重设 `CurrentRow`。对 UPDATE，先删除旧索引键，删除旧表行，再根据 new values 编码 Record，插入新表行，最后恢复全部新索引项。对于 DELETE，执行旧索引删除和旧表删除即可。注意索引操作并不选择任意一个最方便的索引，而是由编译器按 Catalog 中的全部索引列举生成指令。


```rust
DmlOpcode::NextStaged { jump_if_done } => {
    if let Some(row) = self.staged.pop_front() {
        *current = row;
    } else {
        self.pc = jump_if_done;
    }
}
DmlOpcode::MakeRecord => current.record = encode_record(&current.new_values)?,
DmlOpcode::TableInsert => {
    table_btree_insert(
        tx,
        table.root_page,
        current.new_rowid.expect("resolved rowid"),
        &current.record,
        false,
    )?;
}
DmlOpcode::TableDelete => {
    let rowid = current.old.as_ref().expect("old row").0;
    if !table_btree_delete(tx, table.root_page, rowid)? {
        return Err(Error::Corrupt(format!(
            "missing table row {} in '{}'",
            rowid.get(),
            table.name
        )));
    }
}
DmlOpcode::IndexInsert { index } => {
    let ix = &indices[index];
    let rid = current.new_rowid.expect("resolved rowid");
    let key = index_key(table, ix, rid, &current.new_values)?;
    let orders = ix.columns.iter().map(|col| col.order).collect::<Vec<_>>();
    index_btree_insert(tx, ix.root_page, &key, rid, &orders, ix.unique)?;
}
DmlOpcode::IndexDelete { index } => {
    let ix = &indices[index];
    let (rid, values) = current.old.as_ref().expect("old row");
    let key = index_key(table, ix, *rid, values)?;
    let orders = ix.columns.iter().map(|col| col.order).collect::<Vec<_>>();
    if !index_btree_delete(tx, ix.root_page, &key, *rid, &orders)? {
        return Err(Error::Corrupt(format!(
            "missing index entry for row {} in '{}'",
            rid.get(),
            ix.name
        )));
    }
}
```


设一张表有三个二级索引，UPDATE 的每个候选行需要执行三次 IndexDelete、一次 TableDelete、一次 MakeRecord、一次 TableInsert、三次 IndexInsert，共九条具体变更/编码操作；接着还存在 NextStaged 和 Goto 两条控制指令。即使两个索引键不受 SET 影响，当前实现仍删旧重插。生产实现可以通过比较 old/new index key 和 rowid 跳过完全相同的索引项，但要确保对所有索引排序规则和 NULL 唯一性语义都成立。这个教学实现选择更直接的形式。

进一步注意每次删除操作的布尔结果。底层 `index_btree_delete` 和 `table_btree_delete` 返回 `Ok(false)` 表示目标键不存在。此处 VM 已根据旧行快照计算出必须存在的表行与索引键；对于正常库它们必须删除成功。不能把 false 当成成功继续，否则可能静默掩盖早已损坏的索引。v3 在该路径返回 `Error::Corrupt`，借助 StatementGuard 撤销同一语句已生效的所有表页和索引页变更。

这个场景由另一项回归实际复现：用官方 SQLite 建表、插入两行并创建两个索引，故意改变测试副本的第二个索引键字节。随后试图 DELETE 整张表时，第一行处理可能已成功，第二行的一个索引项也已删除，但另一个期望键缺失。测试要求整个操作报错、两个原始表行保留、此前的正常索引仍可查询且主文件逐字节不变。

```bash
cargo test --offline --locked --test schema_dml_regression missing_expected_index_entry_aborts_all_changes_in_the_statement
```

请区别「一条 VM 指令」与「一次页写」。TableInsert 可能导致表叶分裂，分配新页并重写多层内节点；IndexDelete 也可能平衡树结构甚至释放 Overflow。我们这里只承诺逐条执行有意义的存储操作，不承诺每条指令只接触一页。实际磁盘持久化仍由外层事务提交决定。

### 15.5.5 DELETE 的独立路径与两阶段验证

对同一测试表执行

```bash
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "EXPLAIN DELETE FROM t WHERE id=1;"
```

得到十条指令，地址结构如下（同样缩短了完整的 BoundExpr）：

```text
0000  MaterializeSource
0001  NextSource { jump_if_done: 5 }
0002  Filter { ..., jump_if_false: 1 }
0003  StageMutation
0004  Goto { target: 1 }
0005  NextStaged { jump_if_done: 9 }
0006  IndexDelete { index: 0 }
0007  TableDelete
0008  Goto { target: 5 }
0009  Halt
```

相比 UPDATE，完全不涉及 `EvalAssignment`、`MakeRecord`、`TableInsert` 或 `IndexInsert`，这是通过编译时判断语句种类直接省去的。运行时没有在每次循环内部重新匹配整个 `Statement`。

这两个操作仍然有一个明显的内存限制：假设表有 N 行、平均解码宽度 W，`MaterializeSource` 会先读取全部 NW 成本的数据。若全部匹配，队列中的每个变更候选还同时持有 old/new 两份列向量，最高可能达到约 2NW 加容器、字符串、Blob 的分配开销。即使 WHERE 只匹配一行，也先扫描并物化全部来源数据；不能把该方案描述为生产级流式扫描。更合理的长期优化是让读阶段游标顺序计算目标集并向一个可溢出的临时存储写入 rowid 与赋值结果，而写阶段再扫描临时存储。只有在保证阶段隔离的前提下，这些优化才划算。

---

## 15.6 工程避坑与真实踩坑复盘：为什么“先批量全删再批量全插”是错的（P1-3）？

这是我们在开发第 15 章时踩到的最经典的语义坑之一。在修复万圣节问题后，最初的 Phase 2 曾写成过下面这样看似“很聪明”的批量两轮循环：

```rust
// ❌ 反例（曾导致 P1-3 验收测试失败）：先批量删完所有旧行，再批量插入所有新行
for (old_rid, old_vals, _, _) in &updates {
    // 删除所有旧索引和旧表行...
    table_btree_delete(tx, table.root_page, *old_rid)?;
}
for (_, _, new_rid, new_vals) in &updates {
    // 再插入所有新表行和新索引...
    table_btree_insert(tx, table.root_page, *new_rid, &encoded, false)?;
}
```

### 15.6.1 反例推演：`UPDATE t SET id = id + 1`

假设表 `t(id INTEGER PRIMARY KEY, v INTEGER)` 里有两行：`(1, 0)` 和 `(2, 0)`。现在执行：

```sql
UPDATE t SET id = id + 1;
```

- **幼稚批量删再插的行为**：第一轮把 `id=1` 和 `id=2` **全部删空**，表里变成 0 行；第二轮再依次插入 `id=2` 和 `id=3`，竟然**成功了**！表里的行变成了 `(2, 0)` 和 `(3, 0)`。
- **官方 SQLite 的真实行为**：SQLite 的 `UNIQUE` / `PRIMARY KEY` 约束是**行级即时检查（Immediate Row-by-row Enforcement）**，而不是延迟到语句末尾才检查的集合级约束！当 SQLite 按升序更新第一行 `id=1 -> id=2` 时，此时 `id=2` 依然躺在表里，因此立刻触发 `UNIQUE constraint failed: t.id`，并按默认的 `ON CONFLICT ABORT` 策略撤销本语句的全部修改，表里必须依然保持 `(1, 0)` 和 `(2, 0)`！

| 实现方式 | 解决万圣节死循环？ | `UPDATE t SET id = id + 1` on `(1, 2)` 的结果 | 符合 SQLite 语义？ |
| :--- | :--- | :--- | :--- |
| 边扫边改（无物化） | 否（无限递增死循环） | 死循环或数据损坏 | 否 |
| 先全删、再全插（旧版代码） | 是 | 静默成功变为 `(2, 3)` | **否（违背行级即时冲突语义）** |
| **收集目标行 + 逐行删旧插新 + `StatementGuard`** | **是** | **更新第 1 行时 `id=2` 冲突报错，语句整体回滚为 `(1, 2)`** | **与本例即时冲突语义一致** |

### 15.6.2 逐行变更 + `StatementGuard` 的双重保障

再进一步思考：如果表里有 3 行 `(1, 0), (3, 0), (4, 0)`，执行 `UPDATE t SET id = id + 1`：
1. 第 1 行 `1 -> 2`：此时 `2` 不存在，删除 `1`、插入 `2` 成功；
2. 第 2 行 `3 -> 4`：此时 `4` 已经存在，`table_btree_insert(..., RowId(4), ..., false)` 立即返回 `Err(Error::Constraint("UNIQUE constraint failed: rowid 4"))`！
3. 如果没有 `StatementGuard`，第 1 行的修改（`1 -> 2`）就会残留在事务的脏页里，违背 SQL 语句的原子性；
4. DML 虚拟机持有的 `StatementGuard` 会在失败时恢复语句前的快照；第 1 行的修改也会被撤销。外层事务此前成功的语句仍然保留。

---

## 15.7 与系统其余模块的集成：索引提取与多连接隔离

在多索引表上进行 DML 时，如何从一行数据里准确抽出每个二级索引所需的列值？`src/database.rs` 中的 `extract_index_cols` 供 CREATE INDEX 回填使用，而 `src/vdbe/dml.rs` 中的 `index_key` 承担 DML 的对应工作。它们的 rowid 别名还原规则一致：

```rust
fn field_mut(values: &mut [Value], column: usize) -> Result<&mut Value> {
    values
        .get_mut(column)
        .ok_or_else(|| Error::Execution("DML row is not materialized".into()))
}

fn index_key(
    table: &TableMeta,
    ix: &IndexMeta,
    rowid: RowId,
    values: &[Value],
) -> Result<Vec<Value>> {
    ix.columns
        .iter()
        .map(|col| {
            if table.rowid_alias_col == Some(col.table_col_idx) {
                Ok(Value::Integer(rowid.get()))
            } else {
                values.get(col.table_col_idx).cloned().ok_or_else(|| {
                    Error::Corrupt(format!(
                        "index '{}' refers to column outside materialized row",
                        ix.name
                    ))
                })
            }
        })
        .collect()
}
```

此外，当用户在独立会话 `Connection`（`src/connection.rs`）中开启 `BEGIN` 事务时，`Database::execute_in_session_tx`（`src/database.rs`）同样用 `StatementGuard::begin(&mut handle.tx)` 包裹所有 DDL/DML 语句。这样一来，连接 A 在事务中执行 `UPDATE kv SET v = 99 WHERE id = 1` 后，连接 A 的后续 `SELECT` 能通过 `&handle.tx` 立刻看到 `99`，而在 WAL 模式中，连接 B 的读快照依然看到已提交的旧值 `10`，直到连接 A 执行 `COMMIT` 或 `ROLLBACK`。

---

## 15.8 测试验证与 sqlite3 互测

在 `tests/acceptance_review.rs` 中，我们为本章的三个核心工程难点（P0-5 全页回收、P0-7 隐式索引保护、P1-3 `UPDATE` 主键冲突回滚）建立了直接与官方 `sqlite3` 对拍的自动化回归测试：

```rust
// tests/acceptance_review.rs (节选)
#[test]
fn drop_reclaims_table_and_index_pages() {
    let (_dir, path, db) = file_db();
    db.execute("CREATE INDEX ix ON t(v);DROP TABLE t;").unwrap();
    let reported = db
        .execute("PRAGMA integrity_check")
        .unwrap()
        .to_sqlite_list();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        official(&path, "PRAGMA integrity_check;"),
        "ok",
        "mini-sqlite reported {reported}"
    );
}

#[test]
fn update_collision_must_abort() {
    let db = Database::open_in_memory().unwrap();
    db.execute(INIT).unwrap();
    db.execute("INSERT INTO t VALUES(2,0);").unwrap();
    assert!(db.execute("UPDATE t SET id=id+1;").is_err());
    assert_eq!(
        db.execute("SELECT id FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "1\n2"
    );
}
```

> **🔬 动手与 sqlite3 互测：验证 `DROP TABLE` 页回收与 `UPDATE` 冲突语义**  
> 在终端中直接运行官方 `sqlite3` 验证 `UPDATE t SET id = id + 1` 的行为：
> ```bash
> sqlite3 :memory: "
>   CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
>   INSERT INTO t VALUES(1, 0), (2, 0);
>   UPDATE t SET id = id + 1;
> "
> # 预期输出：Runtime error: UNIQUE constraint failed: t.id (19)
> ```
> 再运行 `cargo test --test acceptance_review`，确认 12 项验收用例全部通过，且生成的 `.db` 文件经官方 `sqlite3 PRAGMA integrity_check` 返回 `ok`。

---

### 15.8.1 解释器生命期和失败状态测试

写侧虚拟机完整拥有一个保存点，因此运行到任意 PC 后被丢弃也应该恢复状态。`step()` 首先检查 halted：如果已经到达 Halt，再次执行只能得到 Done，不能重复执行变更。如果 guard 已经因为错误被释放，则再次调用返回 Execution。它既不会重新注册一个事务，也不会从下一条指令接着写。

这段代码中 `Option<StatementGuard<'tx>>` 并不是为了逃避生命周期约束，而是为了明确转移 RAII guard 所有权的时机：`take()` 把它从 VM 中取走，发生错误时立即析构触发回滚，正常 Halt 时调用它的 `commit()`，将本条语句的写集合留在外层事务中。只要 VM 仍持有可变借用，其他写代码不能在语句中途随意修改该事务对象。

```rust
    pub fn step(&mut self) -> Result<DmlStep> {
        if self.halted {
            return Ok(DmlStep::Done);
        }
        if self.guard.is_none() {
            return Err(Error::Execution("DML VM previously failed".into()));
        }
        let result = self.step_inner();
        if result.is_err() {
            self.guard.take(); // rollback now, not only at eventual VM destruction
        }
        result
    }

    pub fn run(&mut self) -> Result<()> {
        while self.step()? != DmlStep::Done {}
        Ok(())
    }
```

`DmlVm::new` 还会比较编译得到的表和全部索引元数据与运行事务的 Catalog 是否一致。编译后删除或新建索引会使旧程序失效。假设有一个旧程序只认识索引 ix，然后我们在同一个事务中建了新索引 ix2。若继续使用旧程序，就可能插入表和 ix 却漏掉 ix2。因此构造 VM 时会拒绝 stale DML program，而不是盲目使用旧根页号。这是一种简化的 Schema 失效保护；它不是完整的 SQL Prepared Statement 缓存或跨库程序持久化协议。

从实际测试 `tests/dml_bytecode.rs` 中，我们可以取得真正的 `DmlProgram` 对象（与 SELECT 的 CompiledProgram 不同）并直接驱动它。完整测试如下，从而不必另写一个隐藏构建步骤的示例程序：

```rust
#[test]
fn mutation_vm_steps_real_operations_and_matches_explain() {
    use mini_sqlite::catalog::Catalog;
    use mini_sqlite::sql::parse_one_statement;
    use mini_sqlite::storage::btree::table::scan_table_all;
    use mini_sqlite::transaction::statement::WriteTransaction;
    use mini_sqlite::vdbe::{DmlOpcode, DmlStep, DmlVm, compile_dml};
    use std::sync::Arc;

    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER); CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,10),(2,20),(3,30);").unwrap();
    let snap = db.begin_read_snapshot().unwrap();
    let catalog = Catalog::load(&snap).unwrap();
    let root = catalog.find_table("t").unwrap().root_page;
    let mut tx = WriteTransaction::new(Arc::new(snap), catalog.clone());

    let sql = "UPDATE t SET v=v+1 WHERE id>1";
    let program = compile_dml(&catalog, &parse_one_statement(sql).unwrap()).unwrap();
    let ops = program.ops().to_vec();
    let explain = db
        .execute(&format!("EXPLAIN {sql}"))
        .unwrap()
        .to_sqlite_list();
    assert_eq!(
        explain,
        format!("-- DML Bytecode --\n{}", program.explain().trim_end())
    );
    let mut vm = DmlVm::new(program, &mut tx).unwrap();

    // One call advances exactly one instruction, and the source loop runs before writes.
    assert_eq!(vm.step().unwrap(), DmlStep::Continue);
    assert_eq!(vm.trace_pcs(), &[0]);
    while vm.step().unwrap() != DmlStep::Done {}
    let visited: Vec<_> = vm.trace_pcs().iter().map(|&pc| &ops[pc]).collect();
    let count = |pred: fn(&DmlOpcode) -> bool| visited.iter().filter(|op| pred(op)).count();
    assert_eq!(count(|op| matches!(op, DmlOpcode::NextSource { .. })), 4);
    assert_eq!(
        count(|op| matches!(op, DmlOpcode::EvalAssignment { .. })),
        2
    );
    assert_eq!(count(|op| matches!(op, DmlOpcode::TableDelete)), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::TableInsert)), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::IndexDelete { .. })), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::IndexInsert { .. })), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::Halt)), 1);
    let first_write = visited
        .iter()
        .position(|op| matches!(op, DmlOpcode::IndexDelete { .. }))
        .unwrap();
    let last_stage = visited
        .iter()
        .rposition(|op| matches!(op, DmlOpcode::StageMutation))
        .unwrap();
    assert!(first_write > last_stage);
    drop(vm);
    let vals: Vec<_> = scan_table_all(&tx, root)
        .unwrap()
        .iter()
        .map(|(_, values)| values[1].format_sqlite_text())
        .collect();
    assert_eq!(vals, ["10", "21", "31"]);
    assert_eq!(
        db.execute("SELECT v FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "10\n20\n30"
    );
    drop(tx); // release the standalone rollback-journal snapshot before committing
    db.execute(sql).unwrap();
    assert_eq!(
        db.execute("SELECT v FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "10\n21\n31"
    );
}
```

注意测试明确释放 standalone `WriteTransaction` 及其底层读快照之后，才通过数据库句柄执行真正的提交写入。Rollback Journal 模式中的外部读快照可以阻止主库被覆盖；这是隔离机制的预期效果，而不是字节码执行失败。对于 WAL，版本化帧则允许读者在旧快照下和新提交并行，只要 Checkpoint 不越过活跃读者保护边界。

通过这一测试我们分别验证了三件事：

1. 编译之后的 `program.explain()` 与数据库 EXPLAIN 命令实际输出完全相等，而不是仅包含几个字样；
2. `step()` 每次真正向前执行一条指令，source 和 staged 循环的访问次数由输入行数和匹配数决定；
3. 由解释器执行的临时事务写集合确实产生新值，实际数据库的默认 SQL 路径也产生同样的结果。

在一个不同的回归测试里，我们故意在第一组 INSERT 刚执行完 IndexInsert、还没到达 Halt 时 drop VM，然后断言事务的 dirty pages 与运行前相同。这能检测「写侧 VM 使用者主动停止」而不是异常约束返回的路径。第三个测试覆盖显式事务中发生多行 INSERT 冲突、UPDATE 唯一索引冲突和 rowid 冲突，保证其他已成功语句仍保留；它分别在 WAL 与 Rollback Journal 模式下执行。

```bash
cargo test --offline --locked --test dml_bytecode
cargo test --offline --locked --test new_review no_duplicate_columns
cargo test --offline --locked --test new_review unique_on_rowid_alias
cargo test --offline --locked --test acceptance_review update_collision_must_abort
```

第一条执行五项 DML 字节码测试；随后三条分别筛选 DDL 的重复列名保护、rowid 别名 UNIQUE 保护与 UPDATE 的主键冲突。应当全部通过。它们不依赖一个特殊的预先生成数据库文件，所有数据由测试临时构造。

### 15.8.2 与官方 SQLite 的完整写侧交叉验证

继续 15.4.4 建立的临时实验目录。EXPLAIN 阶段没有写入数据，所以现在的表仍包含 (1,a),(2,b)。使用 mini-sqlite 执行真正的写操作：

```bash
cargo run --offline --locked --quiet -- "$lab/write.db" \
  "INSERT INTO t(v,id) VALUES('c',NULL);UPDATE t SET v=v||'!' WHERE id>1;DELETE FROM t WHERE id=1;SELECT id,v FROM t ORDER BY id;"
sqlite3 -batch -bail -init /dev/null "$lab/write.db" 'PRAGMA integrity_check; SELECT id,v FROM t ORDER BY id;'
```

实际输出（mini-sqlite 行中带列标题，官方 sqlite3 默认不带）：

```text
id|v
2|b!
3|c!
ok
2|b!
3|c!
```

打开官方 SQLite 前上一条 mini-sqlite CLI 已正常退出并检查了交接条件。官方执行完整性检查得到 ok，且 SELECT 给出的行与 mini-sqlite 一致。这个实验同时覆盖了 INSERT 列位置映射、自动 rowid、UPDATE 拼接、唯一索引同步重写、DELETE 索引与表页同步维护。随后还可以用 `sqlite3 -batch -bail -init /dev/null "$lab/write.db" "SELECT id FROM t WHERE v='c!';"` 验证查询索引结果为 3。只有在测试目录不再使用时才清理实验文件。

对照两种反例：如果写表后忘记写索引，扫描原始表可能依然返回 2 和 3，但 `PRAGMA integrity_check` 会报告索引条目缺失；如果索引中的 rowid 仍是旧 rowid，则索引回表可能错误返回另一行。由此得到一个通用的数据库工程测试原则：对于多个冗余物理结构上的逻辑变更，仅测试 SELECT 全表扫描不足以证明一致性；还要独立验证索引读路径和完整性不变量。

---


## 15.9 本章小结

本章打通了当前支持的 SQL 写路径，并攻克了存储格式兼容与更新语义中的多个经典陷阱：

1. **DDL 完整性与安全边界**：`DROP TABLE` 通过后序遍历 `free_index_btree` 与 `free_table_btree` 回收所有内节点、叶子页与溢出链，杜绝孤立页泄漏；`CREATE TABLE` 显式拒绝需要隐式 `sqlite_autoindex_*` 的列约束，守住二进制兼容底线。
2. **`INSERT` 规范化**：执行普通列亲和性、`NOT NULL` 校验及 `INTEGER PRIMARY KEY` 的 Record NULL 槽位编码；主键转换保留原输入存储类：实际 REAL 可使用范围内整值，而 TEXT 必须按亲和性真正转换成 INTEGER；类型失败按语句回滚，见 15.4.3 的历史反例与 v9 回归。
3. **真实 DML 字节码**：编译器为 INSERT、UPDATE、DELETE 生成可步进的表达式、行收集和 B-Tree 变更指令；EXPLAIN 与执行共用指令流。
4. **两阶段 + 逐行变更 + `StatementGuard`**：先收集目标行快照彻底消灭万圣节问题，再逐行删旧插新精准匹配 SQLite 的行级即时 `UNIQUE` 冲突语义，并依赖 RAII `StatementGuard` 保证语句级原子回滚。

在 `CREATE INDEX`、`INSERT`、`UPDATE`、`DELETE` 中我们反复调用了 `index_btree_insert`、`index_btree_delete` 与 `free_index_btree`——下一章，我们就潜入 `src/storage/btree/index.rs`，揭开 SQLite **Index B-Tree** 最令人意外的底层结构真相：为什么它不是 B+Tree，以及这对遍历、分裂与删除意味着什么！

---

## 15.10 动手练习与思考题

1. **实现 `DROP INDEX`**：当前 `Database` 支持 `DROP TABLE` 时连带删除所有索引，请参考 `exec_drop_table` 为 `Statement::DropIndex { name, if_exists }` 实现独立的 `exec_drop_index`，注意释放 `free_index_btree`、删除 `sqlite_schema` 对应行并递增 `schema_cookie`，最后用官方 `sqlite3` 跑 `PRAGMA integrity_check` 验收。
2. **多行 `INSERT` 的部分失败回滚**：在显式事务 `BEGIN;` 中先插入一行合法数据 `(1, 'a')`，再执行一条包含两行的多值插入 `INSERT INTO t VALUES (2, 'b'), (1, 'dup');`。跟踪代码执行路径，验证第二行主键冲突后，`(2, 'b')` 会被 `StatementGuard` 自动回滚，而事务内第一条成功的 `(1, 'a')` 依然保留。
3. **思考题（大表 `UPDATE` 的内存开销）**：目前 DML VM 将数据读入 `source: VecDeque`，再将所有匹配行的旧行与新行收集到内存 `staged: VecDeque<CurrentRow>` 中。如果一张 1000 万行的表执行全表 `UPDATE`，内存会发生什么？真实 SQLite 是如何借助**临时表（Ephemeral Table / Temp B-Tree）**在有限内存下解决万圣节问题的？
4. **思考题（自增 `rowid` 溢出）**：当表中已经存在 `rowid = i64::MAX` 时，`RowId::next_after` 会返回 `None`。查阅 SQLite 官方文档，了解 SQLite 在遇到 `i64::MAX` 时如何尝试随机探测空闲 `rowid`，以及为什么 `AUTOINCREMENT` 与普通 `INTEGER PRIMARY KEY` 在此处的行为不同。

## 阶段源码实验

在干净的学习副本内切换到 `ch15`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch15
cargo test --offline --locked --test chapter_15
cargo test --offline --locked
```

下面是 `ch15` 中的 `tests/chapter_15.rs` 全文。

```rust
use mini_sqlite::{
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all},
    },
    types::{RowId, Value},
    vdbe::row_program::{Mutation, compile, execute},
};
use std::sync::Arc;
#[test]
fn compile_and_execute_mutations() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    let code = compile(&[
        Mutation::Insert {
            row: RowId(1),
            values: vec![Value::Integer(2)],
        },
        Mutation::Update {
            row: RowId(1),
            values: vec![Value::Integer(3)],
        },
        Mutation::Insert {
            row: RowId(2),
            values: vec![Value::Integer(4)],
        },
        Mutation::Delete { row: RowId(2) },
    ])
    .unwrap();
    execute(&mut tx, root, &code).unwrap();
    assert_eq!(
        scan_table_all(&tx, root).unwrap(),
        vec![(RowId(1), vec![Value::Integer(3)])]
    );
}

#[test]
fn project_last_assignment_before_not_null_and_update_short_row() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER NOT NULL); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT").status().unwrap().success());
    let mut p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let raw = scan_table_all(&p, table.root_page).unwrap().remove(0);
    let writes = [
        (0, BoundExpr::Literal(Value::Null)),
        (0, BoundExpr::Literal(Value::Integer(3))),
        (1, BoundExpr::Literal(Value::Text("hello".into()))),
    ];
    assert!(project_update(table, raw.0, raw.1.clone(), &writes[..1]).is_err());
    let update = project_update(table, raw.0, raw.1, &writes).unwrap();
    let code = compile(&[update]).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    execute(&mut tx, table.root_page, &code).unwrap();
    assert_eq!(
        scan_table_all(&tx, table.root_page).unwrap()[0].1,
        vec![Value::Integer(3), Value::Text("hello".into())]
    );
}

#[test]
fn mutation_projection_keeps_negative_zero_numeric() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v NUMERIC); INSERT INTO t VALUES(1)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let row = scan_table_all(&p, table.root_page).unwrap().remove(0);
    let update = project_update(
        table,
        row.0,
        row.1,
        &[(0, BoundExpr::Literal(Value::Real(-0.0)))],
    )
    .unwrap();
    match update {
        Mutation::Update { values, .. } => assert!(values[0].bit_identical(&Value::Real(-0.0))),
        _ => panic!(),
    };
}

#[test]
fn staged_dml_refuses_rowid_changing_update_before_the_full_dml_vm() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg(
                "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'original')"
            )
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let row = scan_table_all(&p, table.root_page).unwrap().remove(0);
    // This explicit row-value teaching adapter cannot yet change rowid;
    // the integrated ch24 DML VM enforces SQLite's stricter TEXT coercion.
    assert!(matches!(
        project_update(
            table,
            row.0,
            row.1,
            &[(0, BoundExpr::Literal(Value::Text("-0.0".into())))]
        ),
        Err(mini_sqlite::Error::UnsupportedFeature(_))
    ));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
