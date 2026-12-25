# 第 20 章：事务、内存写集撤销与语句级原子性 `StatementGuard`

> **运行版本**　章末独立实验使用 `ch20`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **本章目标**：正式进入 **Part 5：事务、崩溃恢复与并发控制**！很多人在写完 B-Tree 增删改和 SQL 执行器后，以为只要加上 `BEGIN` / `COMMIT` / `ROLLBACK` 三个关键字就算支持事务了。本章将用经典的 Tokio Mini-Redis 渐进式推导，揭示为什么仅有显式事务远远不够，为什么 Rust 的 `?` 运算符不会自动撤销已经改脏的 B-Tree 页面，并教你如何用 **Savepoint + Rust 生命周期 + RAII `Drop`** 打造编译期防漏的 `StatementGuard<'tx>`，最后拆解独立 `Connection` 会话事务隔离的设计。

---

## 20.1 开场反例：为什么仅有 `BEGIN / COMMIT / ROLLBACK` 是不够的？

假设我们已经为数据库加上了显式事务，所有修改都先暂存在内存写集 `WriteTransaction` 中，直到 `COMMIT` 才落盘。先在两台引擎各自的空数据库中建立 `CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);`。现在，用户在一个显式事务里执行了下面 4 条 SQL：

```sql
BEGIN;
INSERT INTO users VALUES (1, 'Alice');
INSERT INTO users VALUES (2, 'Bob'), (3, 'Charlie'), (1, 'Duplicate');
COMMIT;
```

请暂停 5 秒钟思考：**最后 `SELECT id, name FROM users ORDER BY id ASC;` 应该返回什么？**

按 SQLite 默认的 **`ABORT` 冲突解决语义（Conflict Resolution）**：
- 第 1 条 `INSERT`（Alice）完全合法，属于当前事务的合法历史；
- 第 2 条多行 `INSERT` 在插入第 1 行 `Bob(2)` 和第 2 行 `Charlie(3)` 时都成功了，但在插入第 3 行 `Duplicate(1)` 时触发了 `INTEGER PRIMARY KEY` 主键唯一性冲突，整条语句报错返回 `Err(Error::Constraint(...))`；
- **关键要求**：
  1. 第 2 条语句**前面已经插进 B-Tree 的 `Bob(2)` 和 `Charlie(3)` 必须全部撤销**（语句级原子性：一条语句要么全成功，要么全不做！）；
  2. 整个显式事务**不能**因此崩溃或丢失先前成果——第 1 条语句插入的 `Alice(1)` **必须完好保留**，用户可以继续执行后续语句并 `COMMIT`！

### 朴素写法为什么会彻底失败？

看看初学者最容易写出来的多行插入循环：

```rust
// ❌ 朴素反例：看似优雅的 `?` 运算符，实则制造了“半条语句泄漏”！
fn naive_exec_insert(tx: &mut WriteTransaction, rows: &[(RowId, Vec<u8>)]) -> Result<()> {
    for (rowid, record) in rows {
        table_btree_insert(tx, table_root, *rowid, record, false)?;
        for ix in &indexes {
            index_btree_insert(tx, ix.root_page, &key_cols, *rowid, &orders, ix.unique)?;
        }
    }
    Ok(())
}
```

追踪上面这段代码执行 `INSERT INTO users VALUES (2, 'Bob'), (3, 'Charlie'), (1, 'Duplicate')` 时的内存状态：

| 执行步骤 | 动作 | `tx.dirty_pages` 中的 Table B-Tree 状态 | 返回值 |
| :---: | :--- | :--- | :---: |
| 第 1 轮循环 | 插入 `(2, 'Bob')` | `{1: Alice, 2: Bob}`（叶页已改脏，可能已触发页分裂！） | `Ok(())` |
| 第 2 轮循环 | 插入 `(3, 'Charlie')` | `{1: Alice, 2: Bob, 3: Charlie}` | `Ok(())` |
| 第 3 轮循环 | 插入 `(1, 'Duplicate')` | 主键冲突！`?` 立即提前 `return Err(...)` | `Err(Constraint)` |

看到了吗？**Rust 的 `?` 运算符只会展开调用栈并把错误返回给调用者，它绝对不会自动帮你撤销 `tx.dirty_pages` 里已经改脏的 B-Tree 页面、已经分配的新页（`db_size_pages`）、已经递增的 `schema_cookie`，或是已经更新的内存 `catalog`！**

如果调用者捕获了这个 `Err` 后继续执行 `COMMIT;`，最终数据库里就会莫名其妙多出 `Bob(2)` 和 `Charlie(3)`！更可怕的是，如果表上还有二级索引，第 1 行插入表 B-Tree 成功、插入唯一索引时失败，表和索引甚至会直接陷入**永久不一致（Corrupt）**状态！

> **💡 SQLite 内核揭秘：Statement Journal（语句日志）**
> 在官方 SQLite 中，为了在显式事务内部支持单条语句的 `ABORT` 回滚，专门设计了一套次级日志机制——**Statement Journal**（也用于实现 SQL 的 `SAVEPOINT sp1` / `ROLLBACK TO sp1`）。每当一条可能修改多行或多索引的语句在活跃事务内启动时，SQLite 都会自动开启一个隐式语句保存点；一旦语句中途遭遇 `UNIQUE`、`NOT NULL` 或 `CHECK` 约束失败，只回滚该语句日志中的脏页，外层事务毫发无损。

---

## 20.2 内存写集 `WriteTransaction` 的精确建模

在把语句级回滚做对之前，我们先看清楚一笔写事务在提交前到底修改了哪些状态。

在 `mini-sqlite` 中，`WriteTransaction`（位于 `src/transaction/statement.rs`）是一个**完全自包含的内存写暂存区（Staging Buffer）**。它在提交之前**绝不触碰磁盘上的主 `.db` 文件**，而是把所有修改拦截在内存结构里：

```rust
// src/transaction/statement.rs
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::pager::{PageReader, PageWriter};
use crate::types::PageId;

/// Snapshot of a transaction's write-set and catalog captured before a single SQL statement begins.
#[derive(Debug, Clone)]
pub struct Savepoint {
    header: DatabaseHeader,
    dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
    catalog: Catalog,
}

/// Self-contained write transaction staging all dirty pages and schema updates in memory.
pub struct WriteTransaction {
    base_header: DatabaseHeader,
    base_reader: Arc<dyn PageReader + Send + Sync>,
    pub header: DatabaseHeader,
    pub dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
    pub catalog: Catalog,
    /// Original pre-transaction page images for existing pages (`pid <= orig_db_pages`)
    /// recorded on FIRST mutation of each page (for Rollback Journal).
    pub original_pages: BTreeMap<PageId, Arc<PageBuf>>,
}
```

请仔细端详 `WriteTransaction` 里的 6 个字段，每一个都有不可替代的职责：

| 字段 | 类型 | 作用与关键不变量 |
| :--- | :--- | :--- |
| `base_header` | `DatabaseHeader` | 事务开始瞬间的只读文件头（记录 `orig_db_pages`，永不修改） |
| `base_reader` | `Arc<dyn PageReader + Send + Sync>` | 事务依赖的只读底层视图（通常是 WAL 的 `WalReadSnapshot`） |
| `header` | `DatabaseHeader` | 事务内的可变文件头（`db_size_pages`、freelist 指针、`schema_cookie` 都在这里变） |
| `dirty_pages` | `BTreeMap<PageId, Arc<PageBuf>>` | 当前事务已修改或新分配的所有脏页；读穿透时**优先查这里** |
| `catalog` | `Catalog` | 当前事务可见的表/索引元数据（支持事务内 `CREATE TABLE` 后立刻 `INSERT`！） |
| `original_pages` | `BTreeMap<PageId, Arc<PageBuf>>` | 每个既有页**首次被修改前**的原始镜像，专供第 21 章 Rollback Journal 写前备份 |

### 为什么 `dirty_pages` 存的是 `Arc<PageBuf>` 而不是裸 `PageBuf`？

这是本章最值得拍案叫绝的一个 Rust 性能设计！

看看 `savepoint(&self)` 的实现：

```rust
// src/transaction/statement.rs
impl WriteTransaction {
    /// Capture a savepoint before executing a SQL statement.
    pub fn savepoint(&self) -> Savepoint {
        Savepoint {
            header: self.header.clone(),
            dirty_pages: self.dirty_pages.clone(),
            catalog: self.catalog.clone(),
        }
    }

    /// Restore the transaction write-set and catalog back to `sp`, discarding partial statement mutations.
    pub fn rollback_to(&mut self, sp: Savepoint) {
        self.header = sp.header;
        self.dirty_pages = sp.dirty_pages;
        self.catalog = sp.catalog;
    }
}
```

如果 `dirty_pages` 的值类型是裸 `[u8; 4096]`（4KB 字节数组），那么在一个已经改脏了 500 个页的长事务里，每执行一条小 `INSERT` 语句，`dirty_pages.clone()` 都要疯狂 `memcpy` 500 × 4KB = 2MB 的内存！

而当我们把值类型换成 **`Arc<PageBuf>`** 之后：
- `dirty_pages.clone()` 只复制 `BTreeMap` 的树节点并把每个 `Arc` 的原子引用计数 `+1`——**零 4KB 页拷贝（Copy-on-Write 结构共享）**！
- 当语句真正修改某个页时，`PageWriter::write_page` 传入一个新的 `PageBuf` 并包装成新的 `Arc::new(page)` 替换掉 `BTreeMap` 里的条目，完全不会污染 `Savepoint` 里保存的旧 `Arc<PageBuf>`！
- 如果语句成功，`Savepoint` 随 `StatementGuard` 一起 `Drop`，引用计数 `-1`；如果语句失败，`rollback_to(sp)` 直接把 `self.dirty_pages` 换回 `sp.dirty_pages`，所有失败语句新产生的脏页引用计数归零并瞬间释放！

### 为什么 `Savepoint` 必须同时快照 `header + dirty_pages + catalog`，却**不需要**回滚 `original_pages`？

这是一个极易被忽略的深度问题，我们逐项验证：
1. **必须快照 `dirty_pages`**：撤销失败语句对所有表 B-Tree、索引 B-Tree 和 Overflow 页的写入。
2. **必须快照 `header`**：失败语句可能触发了 B-Tree 页分裂（使 `header.db_size_pages` 增长），或者从 Freelist 弹出过页（修改了 `first_freelist_trunk_page` 和 `freelist_page_count`），或是执行了半途失败的 DDL（修改了 `schema_cookie`）。如果不回滚 `header`，这些元数据就会与 `dirty_pages` 错位！
3. **必须快照 `catalog`**：如果失败的语句是 `CREATE INDEX`（在回填既有行时遇到 `UNIQUE` 冲突！），`exec_create_index` 已经先往 `sqlite_schema` 插了记录并重新加载了 `tx.catalog`。如果不回滚 `catalog`，内存里就会残留下一个“幽灵索引”！
4. **为什么 `original_pages` 不必回滚**：`original_pages` 记录的是“事务开始前磁盘上的原始页”。哪怕某页被失败语句改过又被 Savepoint 撤回，它对应的磁盘原始镜像依然是准确的；最坏情况只是提交时 Rollback Journal 多备份了一个未变化的原页，对崩溃恢复的正确性 100% 无害（反而比误删原始镜像安全得多）。

---

## 20.3 `WriteTransaction` 的 `PageReader` / `PageWriter` 实现

`WriteTransaction` 实现了存储层的 `PageReader` 和 `PageWriter` trait，使得上层所有的 B-Tree、VDBE、Catalog 代码完全不需要区分自己正在读磁盘、读 WAL 快照，还是读一个尚未提交的写事务：

```rust
// src/transaction/statement.rs
impl PageReader for WriteTransaction {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds tx page count {}",
                self.header.db_size_pages
            )));
        }
        if let Some(dirty) = self.dirty_pages.get(&id) {
            return Ok(Arc::clone(dirty));
        }
        self.base_reader.read_page(id)
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

impl PageWriter for WriteTransaction {
    fn write_page(&mut self, id: PageId, mut page: PageBuf) -> Result<()> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "cannot write {id} beyond tx page count {}",
                self.header.db_size_pages
            )));
        }
        // Record the pre-transaction original image ONCE per existing page for Rollback Journal.
        if id.get() <= self.base_header.db_size_pages && !self.original_pages.contains_key(&id) {
            let orig = self.base_reader.read_page(id)?;
            self.original_pages.insert(id, orig);
        }
        if id.is_root_page() {
            self.header.encode(&mut page[..HEADER_SIZE])?;
        }
        self.dirty_pages.insert(id, Arc::new(page));
        Ok(())
    }

    fn extend_new_page(&mut self) -> Result<PageId> {
        let next = self
            .header
            .db_size_pages
            .checked_add(1)
            .ok_or_else(|| Error::Execution("database page count overflow".into()))?;
        let pid = PageId::new(next).unwrap();
        self.header.db_size_pages = next;
        self.dirty_pages.insert(pid, Arc::new([0u8; PAGE_SIZE]));
        Ok(pid)
    }

    fn set_page_count(&mut self, count: u32) {
        self.header.db_size_pages = count;
        self.dirty_pages.retain(|pid, _| pid.get() <= count);
    }

    fn header_mut(&mut self) -> &mut DatabaseHeader {
        &mut self.header
    }
}
```

请看 `finalize_dirty_pages(&mut self)` 在事务最终提交前做的收尾动作：

```rust
// src/transaction/statement.rs
pub fn finalize_dirty_pages(&mut self) -> Result<BTreeMap<PageId, Arc<PageBuf>>> {
    self.header.change_counter = self.header.change_counter.wrapping_add(1);
    self.header.version_valid_for = self.header.change_counter;

    let mut page1 = match self.dirty_pages.get(&PageId::ROOT) {
        Some(p) => **p,
        None => *self.read_page(PageId::ROOT)?,
    };
    if !self.original_pages.contains_key(&PageId::ROOT) && self.orig_db_pages() >= 1 {
        let orig = self.base_reader.read_page(PageId::ROOT)?;
        self.original_pages.insert(PageId::ROOT, orig);
    }
    self.header.encode(&mut page1[..HEADER_SIZE])?;
    self.dirty_pages.insert(PageId::ROOT, Arc::new(page1));
    Ok(self.dirty_pages.clone())
}
```

每次提交都会把 SQLite 文件头中的 `change_counter` 和 `version_valid_for` 同步递增 1，重新编码进 Page 1 前 100 字节，并确保 Page 1 的原始镜像也在 `original_pages` 中——这是让官方 `sqlite3` 感知到外部修改、避免读缓存陈旧的硬性协议要求！

---

## 20.4 用 Rust 类型系统与 RAII `Drop` 打造 `StatementGuard<'tx>`

现在回到开场的难题：就算我们有了 `tx.savepoint()` 和 `tx.rollback_to(sp)`，如果靠程序员在每个调用点手动写：

```rust
// ❌ 手动管理 Savepoint：一旦中间出现 `?` 或提前 `return`，立刻忘记回滚！
let sp = tx.savepoint();
if let Err(e) = apply_dml_or_ddl(tx, stmt) {
    tx.rollback_to(sp);
    return Err(e);
}
```

只要代码里多了一层分支、有人不小心多写了一个 `?`、或者某个底层函数触发了 panic 栈展开，手动回滚就会形同虚设。

在 Rust 里，**资源清理与状态回滚的黄金法则永远是 RAII（Resource Acquisition Is Initialization）**：把“未提交即回滚”绑定到栈对象的 `Drop` 析构函数上！

来看 `src/transaction/statement.rs` 中不到 40 行的 `StatementGuard<'tx>`：

```rust
// src/transaction/statement.rs
/// RAII guard enforcing statement-level atomicity (`ABORT` conflict resolution).
///
/// If a multi-row `INSERT` or `UPDATE` fails mid-way (e.g. duplicate primary key),
/// dropping `StatementGuard` without calling `commit()` automatically rolls back
/// ONLY that statement's changes while keeping prior statements in the same transaction!
pub struct StatementGuard<'tx> {
    tx: &'tx mut WriteTransaction,
    savepoint: Option<Savepoint>,
    committed: bool,
}

impl<'tx> StatementGuard<'tx> {
    pub fn begin(tx: &'tx mut WriteTransaction) -> Self {
        let savepoint = tx.savepoint();
        Self {
            tx,
            savepoint: Some(savepoint),
            committed: false,
        }
    }

    pub fn tx(&self) -> &WriteTransaction {
        self.tx
    }

    pub fn tx_mut(&mut self) -> &mut WriteTransaction {
        self.tx
    }

    pub fn commit(mut self) {
        self.committed = true;
    }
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

这短短 38 行代码把 Rust 的四大核心语言特性用到了极致：

1. **生命周期绑定 `tx: &'tx mut WriteTransaction`**：
   只要 `StatementGuard` 还活着，它就独占了 `tx` 的可变借用。编译器从静态层面保证了**在语句结束前，没有任何外部代码能绕过 `guard` 直接篡改 `tx`**！
2. **`Option<Savepoint>` 与 `.take()` 技巧**：
   `Drop::drop(&mut self)` 只拿到 `&mut self`，不能直接按值移出 `self.savepoint` 传给 `self.tx.rollback_to(sp: Savepoint)`。用 `Option<Savepoint>` 包裹，在 `drop` 中调用 `self.savepoint.take()`，既满足了所有权转移，又保证回滚逻辑绝不可能被重复执行。
3. **按值消费的 `commit(mut self)`**：
   注意签名是 `pub fn commit(mut self)` 而不是 `&mut self`！这意味着一旦调用 `guard.commit()`，`guard` 的所有权立即被消耗并在函数末尾析构（此时 `self.committed == true`，`Drop` 什么也不做），调用者**绝对不可能**在 `commit()` 之后继续误用同一个 `guard`！
4. **与 `?` 运算符天衣无缝的配合**：
   看看 `src/database.rs` 中的真实调用代码，清爽得像诗一样：

```rust
// src/database.rs（节选：同一 statement 在显式事务内的分支）
pub(crate) fn execute_in_session_tx(
    &self,
    handle: &mut ActiveTxHandle,
    stmt: &Statement,
) -> Result<QueryResult> {
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database is in RecoveryRequired state; session SQL blocked".into(),
        ));
    }
    match stmt {
        Statement::Select(sel) => {
            let bound = bind_select(&handle.tx.catalog, sel)?;
            let plan = build_physical_plan(&handle.tx.catalog, &bound);
            execute_physical_plan(&handle.tx, &plan, bound.tables.len())
        }
        Statement::CreateTable(_)
        | Statement::CreateIndex(_)
        | Statement::DropTable { .. }
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_) => {
            self.upgrade_session_to_writer(handle)?;
            let mut guard = StatementGuard::begin(&mut handle.tx);
            apply_dml_or_ddl(guard.tx_mut(), stmt)?;
            guard.commit();
            Ok(QueryResult::empty())
        }
        Statement::Explain(inner) => explain_with_catalog(&handle.tx.catalog, inner),
        Statement::Pragma { name, .. } if name.eq_ignore_ascii_case("integrity_check") => {
            // Include private writes while staying pinned to BEGIN's base snapshot.
            Self::integrity_result(&handle.tx)
        }
        _ => self.execute_autocommit_statement(stmt),
    }
}

pub(crate) fn execute_autocommit_statement(&self, stmt: &Statement) -> Result<QueryResult> {
    match stmt {
        Statement::Pragma { name, value } => self.execute_pragma(name, value.as_deref()),
        Statement::Explain(inner) => self.execute_explain(inner),
        Statement::Select(sel) => {
            let snap = self.begin_read_snapshot()?;
            let catalog = Catalog::load(&snap)?;
            let bound = bind_select(&catalog, sel)?;
            let plan = build_physical_plan(&catalog, &bound);
            execute_physical_plan(&snap, &plan, bound.tables.len())
        }
        Statement::CreateTable(_)
        | Statement::CreateIndex(_)
        | Statement::DropTable { .. }
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_) => {
            let mut handle = self.begin_session_tx()?;
            self.upgrade_session_to_writer(&mut handle)?;
            apply_dml_or_ddl(&mut handle.tx, stmt)?;
            self.commit_write_tx(&mut handle.tx, handle.base_wal_frame)?;
            Ok(QueryResult::empty())
        }
        _ => Err(Error::Transaction(
            "explicit transaction control must be executed on a session".into(),
        )),
    }
}
```

追踪这段代码的两种退出路径：
- **成功路径**：`apply_dml_or_ddl` 返回 `Ok(())` → 执行 `guard.commit()` → `committed` 置为 `true` → `guard` 离开作用域，`Drop` 跳过回滚 → 本条语句的脏页完美留在 `atx.tx` 中！
- **失败路径**：`apply_dml_or_ddl` 在插入第 3 行时遭遇主键冲突，`?` 立即返回 `Err(...)` → 跳过 `guard.commit()` → 栈帧展开触发 `StatementGuard::drop` → `committed` 仍为 `false` → `self.tx.rollback_to(sp)` 自动把 `dirty_pages`、`header`、`catalog` 还原到本条语句开始前！

> **🦀 Rust 惯用法与避坑：为什么不需要显式 `guard.rollback()`？**
> 在 Rust 的 RAII 守卫模式（Guard Pattern）中，“**默认回滚、显式提交（Rollback-by-Default, Explicit Commit）**”远比“默认提交、显式回滚”安全得多。因为任何异常路径（`?` 提前返回、逻辑 `return`、`break`、甚至 `panic!`）都会自动触发 `Drop`；开发者只需在唯一正确的成功终点调用 `guard.commit()` 即可。如果你确实想提前主动回滚，直接 `drop(guard)` 即可！

---

## 20.5 经典组合拳：两阶段 `UPDATE` 与 Halloween 问题

`StatementGuard` 不仅保护多行 `INSERT`，在 `UPDATE` 冲突回滚中也扮演着定海神针的角色。

考虑验收测试 `tests/acceptance_review.rs` 中的 `update_collision_must_abort` 用例：

```sql
CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
INSERT INTO t VALUES (1, 0), (2, 0);
UPDATE t SET id = id + 1;
```

这里同时藏着数据库教科书上的两个经典陷阱：
1. **Halloween 问题（万圣节问题）**：如果边扫描表 B-Tree 边把 `id = 1` 改成 `id = 2`，游标往前推进时可能再次扫到刚刚改完的行，导致 `1 -> 2 -> 3 -> 4 -> ...` 无限循环！
2. **主键碰撞回滚**：在 `mini-sqlite` 中，`DmlVm`（位于 `src/vdbe/dml.rs`）采用**两阶段更新**：
   - 第一阶段：先全表扫描，收集所有满足 `WHERE` 的 `(old_rid, old_vals, new_rid, new_vals)` 到内存候选行集合（避免扫描时改写同一棵树）；
   - 第二阶段：逐条执行删除旧键 + 插入新键。当把 `id = 1` 更新为 `id = 2` 时，表里原本的 `id = 2` 尚未被移走，触发主键冲突报错！此时如果没有 `StatementGuard` 护航，原本的 `id = 1` 已经被删掉，表里会凭空少一行！

因为整条 `UPDATE` 都运行在事务保护之下（显式事务里由 `StatementGuard` 保护；自动提交模式里整个 `WriteTransaction` 直接丢弃不提交），最终 `SELECT id FROM t ORDER BY id` 完好无损地保留 `1` 和 `2`！

---

## 20.6 独立会话隔离：`Connection` vs 共享 `Database`

细心的读者在读上面的 `Database::execute_statement` 时，可能敏锐地发现了一个架构局限：`Database` 内部的 `DbInner` 上挂着一个共享的 `active_tx: Mutex<Option<ActiveTx>>`。

如果两个并发客户端（或者同一进程里的两个业务模块）只是简单地 `db.clone()`，它们就会**共享同一个 `active_tx` 槽位**：
- 线程 A 执行 `BEGIN; UPDATE kv SET v = 99 WHERE id = 1;`；
- 线程 B 紧接着执行 `SELECT v FROM kv WHERE id = 1;`；
- 如果线程 B 用的是共享 `Database`，它会直接撞进 `active_tx`，看到线程 A **尚未提交的脏数据 `99`**（脏读！Dirty Read）；更糟的是，线程 B 如果执行 `BEGIN;`，还会收到 `cannot start a transaction within a transaction`！

为了彻底解决多会话事务隔离，我们在 `src/connection.rs` 中引入了独立的会话句柄 `Connection`：

```rust
// src/connection.rs（真实实现节选；use 声明见仓库）
pub struct Connection {
    db: Database,
    session_tx: Mutex<Option<ActiveTxHandle>>,
}

impl Connection {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            session_tx: Mutex::new(None),
        }
    }

    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        let stmts = parse_statements(sql)?;
        let mut last = QueryResult::empty();
        for stmt in stmts {
            let result = self.execute_statement(&stmt)?;
            if !result.columns.is_empty() {
                last = result;
            }
        }
        Ok(last)
    }

    pub fn execute_statement(&self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::Begin => {
                let mut g = self.session_tx.lock();
                if g.is_some() {
                    return Err(Error::Transaction(
                        "cannot start a transaction within a transaction".into(),
                    ));
                }
                *g = Some(self.db.begin_session_tx()?);
                Ok(QueryResult::empty())
            }
            Statement::Commit => {
                let Some(mut handle) = self.session_tx.lock().take() else {
                    return Err(Error::Transaction("no active transaction to commit".into()));
                };
                self.db.commit_session_tx(&mut handle)?;
                Ok(QueryResult::empty())
            }
            Statement::Rollback => {
                if self.session_tx.lock().take().is_none() {
                    return Err(Error::Transaction(
                        "no active transaction to rollback".into(),
                    ));
                }
                Ok(QueryResult::empty())
            }
            _ => {
                let mut g = self.session_tx.lock();
                if let Some(ref mut handle) = *g {
                    self.db.execute_in_session_tx(handle, stmt)
                } else {
                    drop(g);
                    self.db.execute_autocommit_statement(stmt)
                }
            }
        }
    }

    pub fn begin_read_snapshot(&self) -> Result<WalReadSnapshot> {
        self.db.begin_read_snapshot()
    }

    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        self.db.wal_checkpoint(mode)
    }

    pub fn database(&self) -> &Database {
        &self.db
    }
}
```

看看 `Database::execute_in_session_tx` 如何把 `Connection` 与 `StatementGuard` 串联起来：

```rust
// src/database.rs
pub(crate) fn begin_session_tx(&self) -> Result<ActiveTxHandle> {
    let snap = Arc::new(self.begin_read_snapshot()?);
    let mark = snap.read_mark();
    let base_version = snap.committed_version();
    let catalog = Catalog::load(snap.as_ref())?;
    let tx = WriteTransaction::new(snap, catalog);
    Ok(ActiveTxHandle {
        tx,
        base_wal_frame: Some(mark),
        base_version,
        has_written: false,
        writer_lease: None,
    })
}

fn upgrade_session_to_writer(&self, handle: &mut ActiveTxHandle) -> Result<()> {
    if handle.has_written {
        return Ok(());
    }
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database is in RecoveryRequired state; writes blocked".into(),
        ));
    }
    {
        let mut busy = self.inner.writer_busy.lock();
        if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database is in RecoveryRequired state; writes blocked".into(),
            ));
        }
        if *busy {
            return Err(Error::DatabaseLocked);
        }
        if handle.base_version != self.inner.wal.committed_version() {
            return Err(Error::BusySnapshot);
        }
        *busy = true;
    }
    handle.has_written = true;
    handle.writer_lease = Some(Arc::clone(&self.inner.writer_busy));
    Ok(())
}

pub(crate) fn commit_session_tx(&self, handle: &mut ActiveTxHandle) -> Result<()> {
    if !handle.has_written {
        return Ok(());
    }
    self.commit_write_tx(&mut handle.tx, handle.base_wal_frame)
}
```

第九版更新了批次 API 的返回约定：`Database::execute` 和 `Connection::execute` 都只保留最后一个结果表（有列名即可，零数据行也算结果）；COMMIT、ROLLBACK 和 DML 等不产生结果表的语句不会抹去上一结果。如果某条语句报错，则整个 API 调用返回错误，后续语句不执行；这并不自动撤销前面的独立 autocommit。官方 sqlite3 CLI 会分别展示多个有结果的语句，不能把其全部输出误认为本 API 的单一返回值。

例如 `BEGIN; SELECT v FROM t; COMMIT` 返回 SELECT 的结果；若最后一个 SELECT 为空，返回空行集及它自己的列名。默认 REPL 的 .tables/.schema 通过 session_catalog 查看默认会话内的未提交 DDL 或旧事务的固定 Catalog。独立 Connection 的 begin_read_snapshot 则另取已提交快照，不等于 SQL 会话内读己之写。回归见 `tests/v8_api.rs`。

两者的共享与隔离边界现在无比清晰：

| 组件 | 归属层级 | 两个 `Connection` 是否共享？ |
| :--- | :--- | :---: |
| `main_db` / `journal_storage` / `wal_storage` | `Database` (`Arc<DbInner>`) | 共享 |
| `MainDbCache` / `WalFrameCache` / `WalEngine` | `Database` (`Arc<DbInner>`) | 共享 |
| `session_tx: Mutex<Option<ActiveTxHandle>>` | 每个 `Connection` 实例独占 | **完全隔离** |
| `WriteTransaction::dirty_pages` & `StatementGuard` | 每个活跃事务独占 | **完全隔离** |

当 `conn_a` 开启 `BEGIN` 并修改 `v = 99` 时：
- `conn_a` 的 `SELECT` 走 `execute_in_session_tx`，读取 `&handle.tx`（包含 `dirty_pages`），看到自己的未提交修改 `99`（Read-Your-Own-Writes）；
- `conn_b` 的 `SELECT` 读的是已提交快照，依然看到 `10`（彻底杜绝脏读）；
- 如果 `conn_a` 被直接 `drop`（例如客户端断连）而未执行 `COMMIT`，`ActiveTxHandle` 随 `Connection` 一起析构，内存 `dirty_pages` 与其持有的 `WalReadSnapshot` 自动释放——等价于自动 `ROLLBACK`！

另一个修复比会话槽位更深一层：原先两个 `Connection` 即便各自持有私有写集，也会基于同一份旧页构造写事务。若允许两者一前一后提交整张页面，后一笔写集可能把前一笔的值覆盖掉。这里采用数据库级 `writer_busy` 租约及 `WalState::committed_version`（本次打开期间单调递增的提交版本号）：读事务可以共存，升级写事务时先持写者门闩复查恢复状态及租约，再比较快照记录的 `base_version` 与当前已提交版本；只有持有租约且基线未过时的会话才能继续。租约直到 `ActiveTxHandle::drop` 才释放，不只是单条语句期间持锁。失败、正常提交和丢弃事务都走同一释放路径。`commit_session_tx` 对从未升级成写者的纯读事务直接返回成功，因此不会追加空 WAL 帧，也不会让陈旧读者为了结束读事务而被迫升级。

**第十轮审查的 P2 反例与第九版修复。** 旧版先从 `DbInner` 的原子计数器读取提交版本，再获取读快照。两步之间若另一笔提交完成，新快照可能已经读到最新值，却携带旧 `base_version`；之后升级写事务时，即使写者早已退出，也误报 `BusySnapshot`。WAL、Rollback Journal 两模式合计 2400 次普通并发试验观察到 65 次此类保守拒绝；没有发现这条路径造成丢失更新。

修复不是把那次原子读取挪到取得快照之后：反向的交错会使旧快照错误携带新版本，允许覆盖已经确认的更新。现在提交版本由 `WalState` 持有，`WalEngine::begin_read` 在统一的 `write_lock` 与 `state.write()` 注册边界同时捕获读水位、逻辑页数和提交版本；`begin_session_tx` 只从同一 `WalReadSnapshot` 获取 `mark`、`base_version`。WAL 发布帧的临界区同时增加提交版本；Rollback Journal 在完成持久化和缓存发布后、仍持提交门闩时增加版本。Checkpoint 截断会重置帧号，但不改变进程内提交版本；初始化、回滚、恢复旧状态或切换日志模式均不是新提交，不递增版本。真正过时的快照仍须 `ROLLBACK` 后重新开启事务。

`tests/v9_snapshot.rs` 用可暂停一次同步屏障的真实内存 Storage 保持提交门闩，启动与提交重叠的 BEGIN；两种模式的新快照升级均由失败转为成功。控制组继续拒绝真正过时的 WAL 快照与阻塞原地写入的读者，并验证 `RecoveryRequired` 熔断和 Checkpoint/模式切换不篡改版本。修复后重跑 2400 次普通并发试验，未观察到误拒绝；这并非所有并发调度的形式化证明。队列与发布机制的代码见第 21–23 章。

读者登记同样受保护。Rollback Journal 会原地覆写主库页，无法像 WAL 提供多版本页；所以从读事务取快照到结束之间，只要有另一个读者，写事务提交就返回 `Error::DatabaseLocked`。这是本项目明确采用的 fail-fast 语义，不是官方 SQLite 繁杂的 busy-handler。调用方应先结束读事务，再重试写事务。当前 `COMMIT` 取走会话句柄；失败后应重新 `BEGIN`，不能假设同一显式事务仍有效。

---

## 20.7 端到端测试与 `sqlite3` 互测验证

我们通过两组核心测试分别验证 `StatementGuard` 语句级回滚与 `Connection` 独立会话隔离：

```rust
// tests/crash_recovery.rs
#[test]
fn statement_guard_rolls_back_only_failing_statement_inside_explicit_tx() {
    let db = Database::open_in_memory().unwrap();
    db.execute("BEGIN;").unwrap();
    db.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);")
        .unwrap();
    db.execute("INSERT INTO users VALUES(1, 'Alice');").unwrap();

    // Multi-row INSERT inserts Bob(2) and Charlie(3), then fails on duplicate Alice(1).
    let err = db.execute("INSERT INTO users VALUES(2, 'Bob'), (3, 'Charlie'), (1, 'Dup');");
    assert!(err.is_err());

    // Alice(1) MUST still be present; Bob(2) and Charlie(3) MUST be rolled back!
    db.execute("COMMIT;").unwrap();
    let res = db.execute("SELECT id, name FROM users ORDER BY id ASC;").unwrap();
    assert_eq!(res.to_sqlite_list(), "1|Alice");
}
```

以及多连接隔离测试：

```rust
// tests/vdbe_execution.rs
#[test]
fn independent_connections_isolate_explicit_transactions() {
    let db = Database::open_in_memory().unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE kv(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO kv VALUES(1, 10);")
        .unwrap();

    let conn_a = db.connect();
    let conn_b = db.connect();

    conn_a.execute("BEGIN;").unwrap();
    conn_a.execute("UPDATE kv SET v = 99 WHERE id = 1;").unwrap();

    // Connection A sees its own uncommitted write (99); Connection B still sees committed 10!
    assert_eq!(
        conn_a.execute("SELECT v FROM kv WHERE id = 1;").unwrap().to_sqlite_list(),
        "99"
    );
    assert_eq!(
        conn_b.execute("SELECT v FROM kv WHERE id = 1;").unwrap().to_sqlite_list(),
        "10"
    );

    conn_a.execute("ROLLBACK;").unwrap();
    assert_eq!(
        conn_a.execute("SELECT v FROM kv WHERE id = 1;").unwrap().to_sqlite_list(),
        "10"
    );
}
```

> **🔬 动手与 sqlite3 互测：验证 `ABORT` 语义一致性**
> 运行以下命令验证本章相关测试：
> ```bash
> cargo test --test crash_recovery statement_guard_rolls_back_only_failing_statement_inside_explicit_tx
> cargo test --test vdbe_execution independent_connections_isolate_explicit_transactions
> cargo test --offline --locked --test acceptance_review update_collision_must_abort
> cargo test --offline --locked --test durability_matrix connection_reader_and_writer_are_isolated_in_rollback_mode
> cargo test --offline --locked --test new_review wal_read_only_no_append
> cargo test --offline --locked --test new_review mixed_sessions_must_not_dirty_read
> ```
下面用相同 SQL 文件分别向两台引擎逐行输入语句。这里不能把整个 SQL 脚本作为 mini-sqlite 的第二个命令行参数（整批遇错会提前返回），官方 sqlite3 也不要使用 `-bail`。

```bash
tx_lab=$(mktemp -d)
cat > "$tx_lab/abort.sql" <<'SQL'
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
BEGIN;
INSERT INTO users VALUES(1,'Alice');
INSERT INTO users VALUES(2,'Bob'),(3,'Charlie'),(1,'Duplicate');
COMMIT;
SELECT id,name FROM users ORDER BY id;
SQL
sqlite3 -batch -init /dev/null -nullvalue NULL :memory: < "$tx_lab/abort.sql"
cargo run --offline --locked --quiet -- "$tx_lab/tx.db" < "$tx_lab/abort.sql"
```

实测两者均在多行 INSERT 报唯一键错误，但继续执行 COMMIT 后仍有下面这一条数据行；mini-sqlite REPL 还会显示提示符及列标题，sqlite3 批处理因曾发生错误返回非零退出码。

```text
1|Alice
```

---

## 20.8 本章小结与关键不变量

本章我们在纯内存层面建立起了坚如磐石的**事务隔离与语句级原子性**防线：

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-20.1** | `WriteTransaction` 提交前绝不写主 `.db`，仅通过 `dirty_pages` 拦截读写 | `src/transaction/statement.rs` |
| **I-20.2** | `Savepoint` 必须同时快照 `header + dirty_pages + catalog`，且用 `Arc<PageBuf>` 避免 4KB 页拷贝 | `src/transaction/statement.rs` |
| **I-20.3** | `StatementGuard<'tx>` 遵守“默认回滚、按值 `commit(mut self)`”原则，`Drop` 自动撤销失败语句 | `src/transaction/statement.rs` |
| **I-20.4** | `original_pages` 仅在每个既有页（`pid <= orig_db_pages`）首次修改时记录一次原始镜像 | `src/transaction/statement.rs` |
| **I-20.5** | 每个 `Connection` 独占 `session_tx`，与其它会话的未提交修改完全隔离 | `src/connection.rs` |

然而，内存终究是易失的——如果在 `COMMIT` 写磁盘写到一半时突然拔掉电源，内存里的 `WriteTransaction` 瞬间灰飞烟灭，磁盘上却留下了写了一半的残破 B-Tree！下一章，我们就用 **Rollback Journal 11 步持久化协议** 迎战真正的断电崩溃！本章对应教学标签：`ch20`。

---

## 20.9 思考题与动手练习

1. **显式命名保存点 `SAVEPOINT name` / `RELEASE name` / `ROLLBACK TO name`**：
   目前 `StatementGuard` 只支持单层隐式语句保存点。如果要支持 SQL 标准的嵌套命名保存点（例如 `SAVEPOINT a; ... SAVEPOINT b; ... ROLLBACK TO a;`），你应该把 `WriteTransaction` 里扩展成什么数据结构（提示：`Vec<(String, Savepoint)>` 栈）？当 `ROLLBACK TO a` 执行时，`a` 本身是否应该从栈中弹出？它上面的 `b` 呢？
2. **其他冲突解决策略 `OR IGNORE` / `OR REPLACE`**：
   SQLite 允许写 `INSERT OR IGNORE INTO users VALUES (2, 'Bob'), (1, 'Dup');`。与默认 `ABORT` 不同，`OR IGNORE` 遇到重复主键时跳过冲突行并保留 `Bob(2)`。思考：在 DML 虚拟机中，如果用户指定了 `OR IGNORE`，`StatementGuard` 应该包在整条语句外还是单行循环内？
3. **长事务中的 `original_pages` 内存膨胀**：
   假设一个事务修改了 100 万个不同的页，`WriteTransaction::original_pages` 会把这 100 万个原始页（4GB）全部留在内存里，直到 `COMMIT` 才写入 Rollback Journal。真实 SQLite 是如何在事务执行过程中提前把原始页流式刷入磁盘 Journal 的？这样做对 `StatementGuard` 回滚有什么影响？
4. **未提交连接的自动清理**：
   如果一个持有 `BEGIN` 活跃事务的 `Connection` 在另一个线程中意外 `panic` 退出，请追踪 `Connection` → `ActiveTxHandle` → `WriteTransaction` → `Arc<WalReadSnapshot>` 的完整 `Drop` 链条，确认它是否会泄露任何锁或活跃读者注册表条目。

<!-- measured:20 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
CREATE TABLE t(x INTEGER);
INSERT INTO t VALUES(7);
BEGIN; UPDATE t SET x=9; ROLLBACK;
SELECT x FROM t;
```

```text
x
7
```

<!-- end:20 -->

### 完整性检查应该读哪一版数据

显式事务里的 `PRAGMA integrity_check` 直接使用 `handle.tx`。它和 SELECT 因而共享 BEGIN 时登记的快照，还能看到本事务尚未提交的写集。如果为检查另开快照，就可能误读别的连接稍后提交的 WAL 帧。

## 阶段源码实验

在干净的学习副本内切换到 `ch20`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch20
cargo test --offline --locked --test chapter_20
cargo test --offline --locked
```

下面是 `ch20` 中的 `tests/chapter_20.rs` 全文。

```rust
use mini_sqlite::{
    catalog::Catalog,
    storage::{MemoryStorage, PageReader, PageWriter, Pager},
    transaction::{StatementGuard, WriteTransaction},
};
use std::sync::Arc;
#[test]
fn discarded_statement() {
    let p = Arc::new(Pager::open(Arc::new(MemoryStorage::new())).unwrap());
    let mut tx = WriteTransaction::new(p, Catalog::default());
    {
        let mut g = StatementGuard::begin(&mut tx);
        g.tx_mut().extend_new_page().unwrap();
        assert_eq!(g.tx().page_count(), 2);
    }
    assert_eq!(tx.page_count(), 1);
}

#[test]
fn saved_write_survives_next_statement_rollback() {
    let p = Arc::new(Pager::open(Arc::new(MemoryStorage::new())).unwrap());
    let mut tx = WriteTransaction::new(p, Catalog::default());
    {
        let mut first = StatementGuard::begin(&mut tx);
        first.tx_mut().extend_new_page().unwrap();
        first.commit();
    }
    {
        let mut second = StatementGuard::begin(&mut tx);
        second.tx_mut().extend_new_page().unwrap();
    }
    assert_eq!(tx.page_count(), 2);
    assert!(
        tx.read_page(mini_sqlite::types::PageId::new(3).unwrap())
            .is_err()
    );
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
