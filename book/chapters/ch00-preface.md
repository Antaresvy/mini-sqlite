# 序言：造一个能和官方 `sqlite3` 对话的数据库

> **版本与实验说明**　本书同步至第十一轮整改后的引擎 `0d681cc`。正文二进制实例以本机 SQLite 3.55.0、4096 字节页、指定 SQL 和新建临时数据库逐字节验证；文件历史、建表文本、版本及编译选项变化时，偏移和头部字段可能不同。第 24 章记录了这一版在本机复跑的差分结果；仍有明确的 SQL 子集和优化器执行顺序边界，不能将已有测试通过等同于完整 SQLite 兼容性。

如果你读过 Tokio 官方的 **Mini-Redis** 教程，一定对那种“一边用真实的 `redis-cli` 敲命令验证，一边用 Rust 亲手把 TCP 帧、共享状态和并发任务搭起来”的爽快感印象深刻。这本书想用同样的节奏，带你从零实现一个**真正兼容 SQLite 3 二进制文件格式子集**的关系数据库内核——`mini-sqlite`。

在开始写第一行代码之前，不妨先问自己一个问题：为什么市面上已经有那么多“从零写数据库”的博客、视频和大学课程，我们还要花 24 章的篇幅，用 Rust 去啃 SQLite 3 的真实磁盘格式？

答案很简单：绝大多数教学数据库项目都陷入了两个极端之一。

第一个极端是**纯学院派**——全书充斥着关系代数符号、查询代价模型和形式化并发证明，读完之后依然不知道一行 `INSERT INTO users VALUES (1, 'Alice');` 在磁盘上究竟落下了哪些字节，也不知道为什么同样一个 4096 字节的页，在 Page 1 上要空出前 100 字节而 Page 2 从偏移 0 开始。

第二个极端是**玩具格式派**——为了“教学简化”，作者随手发明一套定长结构体或 JSON 行格式，把数据序列化到 `.mydb` 文件里。前几章看起来跑通了 CRUD，可一旦遇到真实世界里变长记录、页内碎片整理、跨页大字段溢出、B+Tree 分裂再平衡、以及断电时操作系统页缓存与物理介质不一致的残酷现实，那些玩具设计立刻就会分崩离析。更糟糕的是，因为格式是作者自己拍脑袋定的，**没有任何第三方工业工具能充当裁判**——你以为自己写对了，可能只是编解码器的两个 Bug 恰好互相抵消了而已。

`mini-sqlite` 选择了第三条路：**以 SQLite 3 文件格式规范及本机 SQLite 3.55.0 实测作为兼容性裁判**。

你在第 2 章解析出的 100 字节文件头、第 4 章编码出的 1–9 字节大端 Varint 与 Record 载荷、第 6 章串联起来的 Overflow 溢出页链表、第 9 章写出的 `1800/3000/1800` 三叶平衡分裂、第 16 章维护的 Index B-Tree 内部节点，以及第 22 章在 WAL 模式下经历崩溃恢复后 Checkpoint 回写的主库文件，**在受支持的文件格式子集内，可在完整同步并成功交接后用本机官方 `sqlite3` 打开，通过 `dbstat` 和 `PRAGMA integrity_check;` 检查本次实验的磁盘布局与完整性**。

当官方 `sqlite3` 对着你自己用 Rust 写出来的 `.db` 文件吐出那两个朴素的字母 `ok` 时，你会获得任何玩具项目都无法提供的工程确信感。

## 为什么选择 SQLite 与 Rust

在所有开源系统软件中，SQLite 是最适合作为存储引擎蓝本的教科书。它没有复杂的客户端/服务端网络协议，没有分布式共识状态机，整个数据库就是一个自包含的、可随机读写的单文件（外加事务期间的临时日志侧车文件）。更重要的是，SQLite 官方文档对磁盘文件格式的描述精确到了**每一个比特位**，而且自 2004 年 SQLite 3.0 发布以来，这套格式保持了长达二十余年的向后兼容。

而 Rust 则为实现这样一个底层存储引擎提供了近乎量身定制的表达能力：

1. **零开销的类型级不变量**：在 C 语言版的 SQLite 源码中，页号（`Pgno`）只是一个 `u32` 类型别名，调用者必须靠人工记忆和 `assert(pgno != 0)` 来防止把“空页指针 `0`”当成真实页号去计算文件偏移。在 Rust 中，我们只需用 `PageId(NonZeroU32)` 封装，就能在编译期彻底消灭 `PageId(0)`，同时借助编译器的空值指针优化（Niche Optimization）让 `Option<PageId>` 依然只占 4 字节，内存布局与裸 `u32` 分毫不差。
2. **所有权与借用检查器天然守护并发边界**：数据库内核最难调试的 Bug 往往源于“未提交的脏页被提前刷盘”或“两个线程同时修改同一页内存缓冲区”。通过将只读页封装为不可变的 `Arc<PageBuf>`、把所有写操作收敛到独占可变引用的 `PageWriter` 与事务私有写集 `dirty_pages` 中，Rust 编译器会在你犯错的那一刻直接拒绝编译，而不是等到半夜三点的断电压测才随机崩溃。
3. **代数数据类型（Enum）精确建模错误与状态**：无论是区分“文件已损坏”与“遇到未支持特性”，还是在 VDBE 虚拟机、SQL AST、Serial Type 编解码中做穷举匹配，`enum` + `match` 都能保证你不会遗漏任何一个边界分支。
4. **零成本抽象与 trait 解耦**：B-Tree、Overflow 链表和 Catalog 读取器全部面向 `PageReader` 与 `PageWriter` 两个 trait 编程。同一个游标实现既可以直接跑在只读 `Pager` 上，也可以无缝跑在 `InMemoryWriteTx`、`WriteTransaction`（带 Savepoint 回滚能力）甚至多线程并发的 `WalReadSnapshot` 上，共享同一套读写接口；实际分派方式、同步和内存开销仍应以实现及测量为准。

> **💡 SQLite 内核揭秘：全世界部署量最大的软件库**
> 据 SQLite 官方统计，全球活跃的 SQLite 数据库实例数量已经超过一万亿（1 trillion）个——每一部智能手机、每一台现代浏览器、绝大多数操作系统组件、汽车中控甚至航空航天嵌入式设备内部都在运行 SQLite。它不是“轻量级玩具”，而是经过超过 600 倍代码量的测试套件、数十亿次模糊测试与断电模拟锤炼出的工业级存储引擎。读懂它的字节布局与事务机制，你就掌握了不少现代单机关系数据库的关键机制。

## 读者画像与前置知识

这本书面向希望深入数据库内核的 Rust 开发者与系统编程爱好者。你**不需要**事先学过数据库原理课程，也**不需要**读过 SQLite 的 C 语言源码。为了顺畅跟完全书，建议你具备以下基础：

- **Rust 基础语法与所有权模型**：熟悉 `struct`、`enum`、`trait`、`Result`/`Option`、泛型、切片 `&[u8]`、`Arc`、`Mutex` 以及基本的生命周期标注。遇到数据库特有的 Rust 惯用法（例如 `NonZeroU32` 生态位优化、借用检查器与闭包捕获冲突、`parking_lot` 短临界区、RAII `Drop` 守卫）时，我们会在对应章节展开手把手剖析。
- **基本的命令行与二进制常识**：了解十六进制表示法、大端/小端字节序、补码表示以及 Linux/macOS 基本终端命令。
- **基本 SQL 使用经验**：写过 `CREATE TABLE`、`SELECT ... WHERE ... ORDER BY`、`INSERT`/`UPDATE`/`DELETE` 和 `JOIN`。

全书刻意避免堆砌晦涩的学术缩写。每当必须引入专业术语（例如 *Slotted Page*、*Niche Optimization*、*Three-Valued Logic*、*Snapshot Isolation*、*Torn Write*、*Fixed-Point Loop*），我们都会先用具体的字节、反例和代码把现象讲透，再给它贴上名字。

## 全书全景架构与模块分层

在动工之前，让我们先从高空俯瞰 `mini-sqlite` 的完整分层架构。下面这张架构图贯穿了全书六篇 24 章的所有核心模块与数据流向：

[[DIAGRAM:arch_overview]]

你可以在仓库 `src/` 目录中看到与架构图一一对应的代码组织。整个库对外只暴露极简的顶层入口：

```rust
// src/lib.rs
pub mod catalog;
pub mod connection;
pub mod database;
pub mod error;
pub mod format;
pub mod integrity;
pub mod planner;
pub mod repl;
pub mod sql;
pub mod storage;
pub mod transaction;
pub mod types;
pub mod vdbe;

pub use connection::Connection;
pub use database::{Database, JournalMode};
pub use error::{Error, Result};
```

从下往上，这 13 个模块构成了清晰的七层数据流，每一层都有严格的职责边界：

| 架构层次 | 对应源码模块 | 核心职责与关键抽象 | 覆盖章节 |
| :--- | :--- | :--- | :--- |
| **1. 基础类型与错误层** | `types/`, `error.rs` | `PageId(NonZeroU32)`、`RowId(i64)`、`Value`、`DataType`、`Error` 12 变体语义分层 | 第 0–2 章 |
| **2. 二进制编解码层** | `format/` | 100 字节 `DatabaseHeader`、1–9 字节大端 `Varint`、`SerialType`、`Record` 编解码与定点头长计算 | 第 2、4 章 |
| **3. 存储与页缓存层** | `storage/{io,cache,pager}` | `Storage` trait、`FileStorage` (`pread`/`pwrite`/`flock`)、`MemoryStorage`、`FaultInjectionStorage`、`MainDbCache`、`WalFrameCache`、`Pager`、`InMemoryWriteTx` | 第 3 章 |
| **4. 页内结构与 B-Tree 层** | `storage/{slotted,overflow,freelist,btree/}` | Slotted Page 槽位与碎片整理、Overflow 溢出页链表、Freelist 空闲页链表、Table B+Tree (`0x0D`/`0x05`)、Index B-Tree (`0x0A`/`0x02`)、节点分裂与再平衡 | 第 5–10、16 章 |
| **5. 系统目录与 SQL 前端** | `catalog/`, `sql/` | `sqlite_schema` 目录加载、手写词法分析器、Pratt 优先级解析器、Binder 名称解析、三值逻辑（3VL）、类型亲和性（Affinity）与排序规则（Collation） | 第 8、11–13 章 |
| **6. 查询规划与 VDBE 引擎** | `planner/`, `vdbe/` | 逻辑/物理计划、索引选择优化器、`EXPLAIN` / `EXPLAIN QUERY PLAN`、寄存器式字节码虚拟机、Nested Loop Join、内存排序与分组聚合 | 第 14–15、17–19 章 |
| **7. 事务、恢复与并发层** | `transaction/`, `database.rs`, `connection.rs`, `integrity/` | RAII `StatementGuard` Savepoint、Rollback Journal、WAL 帧格式与 CRC32 校验、MVCC Snapshot Registry、`PRAGMA integrity_check` | 第 20–24 章 |

为了让你直观感受这七层是如何协同工作的，不妨先追踪一条看似简单的 SQL 语句在 `mini-sqlite` 内部的完整生命周期：

```sql
INSERT INTO users(id, name) VALUES (42, 'Alice');
```

1. **CLI 与会话层（`main.rs` / `repl.rs` / `connection.rs`）**：用户敲下回车后，`repl.rs` 调用 `db.execute(cmd)`（若使用多会话并发 API，则通过 `Connection::execute` 分发）。
2. **SQL 前端（`sql/lexer.rs` → `sql/parser.rs` → `sql/binder.rs`）**：词法器将字符串切分为 `Insert`、`Into`、`Ident("users")`、`Integer(42)`、`String("Alice")` 等 Token；Pratt 解析器构造出 `Statement::Insert(InsertStmt)` AST；执行时根据 `Catalog`（从 Page 1 的 `sqlite_schema` 加载）验证表和列存在，并对值应用列类型亲和性（`apply_affinity`）。
3. **二进制编码层（`format/record.rs`）**：把待写入列值打包成 SQLite Record——头部先算 `header_size` Varint 和每个字段的 `SerialType` Varint，主体按大端编码紧随其后。
4. **B-Tree 与页内布局层（`storage/btree/balance.rs` → `storage/slotted.rs`）**：通过 `PageWriter` 在 Table B+Tree 中按 `rowid = 42` 向下寻址到目标叶子页（`0x0D`）；如果载荷超出本地阈值，先分配 Overflow 页串联溢出链；如果目标叶子页剩余空间不足，先尝试页内碎片整理（Defragment），仍放不下则触发 B+Tree 分裂与父节点再平衡。
5. **事务私有写集（`transaction/statement.rs`）**：上述所有对页缓冲区的修改，**全部暂存在当前事务私有的 `dirty_pages: BTreeMap<PageId, Arc<PageBuf>>` 中**。如果在写入二级索引时触发唯一约束违例（`Error::Constraint`），`StatementGuard` 的 RAII 回滚机制会瞬间撤销本条语句造成的全部页修改，而不会污染任何已提交数据或共享缓存。
6. **持久化提交层（`transaction/journal.rs` 或 `transaction/wal/`）**：
   - 在 Rollback Journal 模式下，先把被修改页的**旧镜像**写入 `-mini-journal` 并同步，再写入并同步有效日志头；之后才写入并同步主 `.db`，最后使日志失效、截断并同步。
   - 在 WAL 模式下，把新页连同帧头和累积校验和追加写到 `-mini-wal` 并同步，再在状态写锁保护下推进 `WalState` 的最新提交帧号；`SnapshotRegistry` 记录活跃读者的位置。读者通过锁协调并发读取各自的新旧快照，并非无锁算法。
7. **离线交接层（`database.rs::close_for_handoff`）**：当 REPL 或单条命令正常退出时，调用可返回错误的 `close_for_handoff()`，在最后所有者状态确认日志屏障成功后才释放句柄。仅凭普通 Rust Drop 无法证明交接成功。

注意这个分层中一条至关重要的依赖铁律：**下层永远不依赖上层**。`format/` 不知道 `Pager` 的存在；`storage/btree/` 只通过 `PageReader` 和 `PageWriter` 两个 trait 读写页面，完全不知道自己背后连的是纯内存测试桩、Rollback Journal 事务还是 WAL MVCC 快照。正是这种解耦，让我们能用同一套 B-Tree 代码从第 7 章一路跑到第 23 章而不推倒重来。

## Level 2 兼容性契约与工程边界

做系统软件最忌讳的一件事，就是含糊其辞地宣称“完全兼容 SQLite”，结果在实际互测时到处踩坑。在敲下第一行代码之前，我们把 `mini-sqlite` 的 **Level 2 兼容性契约** 白纸黑字定下来。这既是对读者的诚实，也是编写存储引擎最重要的工程纪律。

我们先明确业界衡量文件格式兼容性的三个常见级别：

- **Level 1（只读兼容）**：只能读取官方工具生成的文件，不能写回，也不保证写出的文件能被官方工具识别。很多“SQLite reader”库停留在这一层。
- **Level 2（离线双向交替读写兼容）**：官方 `sqlite3` 创建、写入并正常关闭后的 `.db` 文件，可以被 `mini-sqlite` 打开并继续读写；反过来，`mini-sqlite` 完成事务提交、Checkpoint 落盘并关闭后的 `.db` 文件，可以被官方 `sqlite3` 直接打开，执行 `SELECT` 校验数据完全一致，且执行 `PRAGMA integrity_check;` 返回 `ok`。
- **Level 3（跨进程并发热共享）**：`mini-sqlite` 进程与官方 `sqlite3` 进程在同一时刻并发打开同一个 `.db` 文件，共同维护 `-wal`/`-shm` 共享内存索引与字节范围锁协议。

`mini-sqlite` 坚定地瞄准 **Level 2**，并对每一项维度给出明确契约：

| 维度 | `mini-sqlite` Level 2 契约 |
| :--- | :--- |
| **物理页格式** | 固定 4096 字节页（`SUPPORTED_PAGE_SIZE = 4096`）、`reserved_space = 0`、UTF-8 编码、Schema Format 4、Table B+Tree（`0x0D`/`0x05`）、Index B-Tree（`0x0A`/`0x02`）、Overflow 溢出页链表、Freelist 空闲页链表（Trunk + Leaf） |
| **互操作方式** | **离线双向交替读写**：主 `.db` 文件字节级遵循 SQLite 3 规范；事务侧车文件使用 `-mini-journal` 与 `-mini-wal` 命名空间，成功执行显式交接屏障并关闭所有句柄后，才可让官方 `sqlite3` 访问主 `.db`；`.checkpoint` 或 Drop 本身不保证外部交接成功 |
| **外部日志防护** | 打开 `.db` 时主动检查是否存在官方 SQLite 遗留的 `-wal`、`-shm`、`-journal` 侧车文件。一旦发现，立即拒绝打开并返回 `Error::ExternalJournalPresent`，防止在未 Checkpoint 的半成品主库上盲写导致数据损坏 |
| **未支持特性** | 非 4096 字节页大小、非零 `reserved_space`、`WITHOUT ROWID`、`AUTOINCREMENT`、`auto_vacuum` / Pointer-Map、UTF-16 编码、触发器、视图、外键约束、表达式/部分索引。遇到上述合法但未支持的特性时，**必须明确返回 `Error::UnsupportedFeature`**，绝不误报 `Corrupt`，更绝不静默破坏原文件 |
| **并发边界** | 单进程内支持**多读者并发 + 单写者串行**的 MVCC 快照隔离（基于 `parking_lot` 短临界区与 WAL + Snapshot Registry）；跨进程通过 OS 级 `flock(LOCK_EX | LOCK_NB)` 互斥，拒绝双进程同时打开同一文件 |

### 从“提交成功”到可确认的离线交接

`COMMIT` 表示事务通过当前日志协议的持久化屏障，并不等于在 WAL 模式下已经把最新页写回主库。第四轮审查的后续反例表明，仅仅 `drop(db)` 后直接启动官方 SQLite，可能读到旧主库。

配套最终引擎使用显式的 `Database::close_for_handoff(self) -> Result<()>` 约定。成功意味着最后一个所有者通过恢复状态检查、确认空回滚日志已同步、完成全部 WAL 帧的安全验证和 Truncate Checkpoint、同步主库与父目录，再释放所有相关句柄。存在其他会话、快照、未结束事务或 I/O 错误时拒绝，保留私有日志，由 mini-sqlite 恢复后重试。

```rust
use mini_sqlite::Database;

fn handoff(path: &std::path::Path) -> mini_sqlite::error::Result<()> {
    let db = Database::open(path)?;
    // 在这里执行自己的已提交操作。
    db.close_for_handoff()?;
    Ok(())
}
```

普通文件-backed 库的最后一个所有者析构会尝试 best-effort 清理，不能返回失败；自定义 Storage 则不隐式回写，方便真实模拟断电。特别注意：直接持有的 Storage 克隆亦须释放，任何时候不能同时用官方 SQLite 和 mini-sqlite 修改同一文件。

本书将侧车日志命名为 `-mini-journal` 和 `-mini-wal`，而不是冒充官方 `-journal` 和 `-wal`。SQLite 官方 WAL 与共享内存锁及进程级协调协议绑定，本书的单进程教学日志与这些格式不同。独立命名空间并拦截官方未关闭的侧车文件，避免误读官方日志；反过来，官方 SQLite 不会恢复本书的私有日志，所以必须遵守显式交接契约。


## `Database` 与 `Connection` 的双层会话模型

在进入底层字节之前，我们先快速看一眼最顶层的并发模型，这样你在阅读第 3 章页缓存和第 23 章 MVCC 时，心里始终有一张全局地图。

在 `mini-sqlite` 中，存在两个容易混淆但职责截然不同的顶层句柄：`Database` 与 `Connection`：

```rust
// src/database.rs
#[derive(Clone)]
pub struct Database {
    inner: Arc<DbInner>,
}
```

```rust
// src/connection.rs
/// Independent SQL session handle with its own isolated explicit transaction context.
///
/// Unlike cloning `Database`, two `Connection` instances created via `db.connect()` maintain
/// completely separate `BEGIN`/`COMMIT`/`ROLLBACK` lifecycles while sharing the underlying
/// storage, clean caches, WAL engine, and Snapshot Registry.
pub struct Connection {
    db: Database,
    session_tx: Mutex<Option<ActiveTxHandle>>,
}
```

- `Database` 代表**单个已打开数据库文件的共享内核实例**，内部通过 `Arc<DbInner>` 持有 `main_db`、`journal_storage`、`wal_storage`、`main_cache`、`wal`（包含 `WalFrameCache` 与 `SnapshotRegistry`）以及当前日志模式。它可以被安全地 `Clone` 并跨线程共享。
- `Connection` 代表**一条独立的 SQL 客户端会话**。每个 `Connection` 拥有自己独立的 `session_tx: Mutex<Option<ActiveTxHandle>>`，因此连接 A 开启 `BEGIN` 后写入未提交数据时，连接 B 通过 `begin_read_snapshot()` 或自动提交查询看到的依然是旧快照，完全不会串事务。

这种分离设计直接对应了真实嵌入式数据库的使用模式：整个进程只打开一次 `Database::open(path)`（持有一份 OS `flock` 和一份共享页缓存），然后为每个工作线程派生独立的 `Connection::new(db.clone())`。

## 错误体系设计：`Corrupt` 与 `UnsupportedFeature`

在数据库内核里，错误处理不是事后打补丁的附属品，而是整个系统的第一道契约。很多初学者在写文件解析器时，习惯定义一个笼统的 `Error::InvalidFile(String)`，把所有解析失败一股脑塞进去。

这种偷懒做法在真实工程中会带来灾难性后果。先看一个反例：

```rust
// [反例 / 演进草稿] 不要在数据库内核里这样混为一谈！
enum NaiveError {
    Io(std::io::Error),
    InvalidFile(String), // 魔数错、UTF-16、8KB页、外部WAL残留全混在一起！
}
```

假设用户拿一个用官方 `sqlite3` 创建的、开启了 `PRAGMA page_size = 8192;` 或 `PRAGMA encoding = 'UTF-16le';` 的**完全健康**的数据库交给 `mini-sqlite` 打开。如果你的引擎只返回 `InvalidFile("bad page size")` 或 `Corrupt`，用户会吓出一身冷汗，以为自己的重要数据损坏了；更糟的是，如果上层自动化运维脚本把 `Corrupt` 当成“磁盘损坏，触发删库重建”，一场生产事故就此诞生。

反过来，如果一个文件确实在磁盘上发生了比特翻转（例如魔数不是 `SQLite format 3\0`，或者 Record 头部声明的长度超出了载荷边界），你却把它当成普通运行错误吞掉，就会导致后续游标越界、读出乱码甚至把脏数据写回磁盘，造成不可逆的二次损坏。

因此，从第 0 章开始，我们在 `src/error.rs` 中用 `thiserror` 建立了清晰的 12 变体错误枚举，把**物理损坏**、**特性边界**、**外部日志冲突**、**并发锁冲突**、**快照陈旧**、**SQL 编译期错误**与**执行期错误**彻底正交拆开：

```rust
// src/error.rs
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("corrupt database file: {0}")]
    Corrupt(String),

    #[error("unsupported SQLite feature: {0}")]
    UnsupportedFeature(String),

    #[error("database is locked by another process or transaction")]
    DatabaseLocked,

    #[error("external SQLite journal/WAL file present ({0}); checkpoint or close in sqlite3 first")]
    ExternalJournalPresent(String),

    #[error("snapshot is stale and cannot be upgraded to a write transaction (SQLITE_BUSY_SNAPSHOT)")]
    BusySnapshot,

    #[error("payload too large: {actual} bytes exceeds limit {limit}")]
    PayloadTooLarge { actual: usize, limit: usize },

    #[error("SQL syntax error at line {line}, column {column}: {message}")]
    Syntax {
        line: usize,
        column: usize,
        message: String,
    },

    #[error("schema error: {0}")]
    Schema(String),

    #[error("constraint violation: {0}")]
    Constraint(String),

    #[error("type/execution error: {0}")]
    Execution(String),

    #[error("transaction error: {0}")]
    Transaction(String),
}

pub type Result<T> = std::result::Result<T, Error>;
```

让我们仔细审视这 12 个错误变体在工程上的精确语义分工：

| 错误变体 | 典型触发场景 | 调用方应采取的语义动作 |
| :--- | :--- | :--- |
| `Error::Io` | 底层 `pread`/`pwrite`/`fsync`/文件截断失败，或 `FaultInjectionStorage` 注入的模拟断电错误 | 触发事务中止或进入恢复路径，不得假定写入已落盘 |
| `Error::Corrupt` | 文件违反 SQLite 3 规范（魔数错误、截断页、非 2 的幂页大小、保留字段 72..92 非零、Varint 截断、保留 Serial Type 10/11、B-Tree 指针越界） | 立即中止解析或操作，绝不尝试盲修或继续写入；提示用户检查磁盘或从备份恢复 |
| `Error::UnsupportedFeature` | 文件完全符合 SQLite 3 规范，但使用了 Level 2 之外的特性（如 8192 字节页、UTF-16、`auto_vacuum`、`WITHOUT ROWID`） | 明确告知用户该库健康无损，仅因特性超出当前引擎支持范围而拒绝打开 |
| `Error::ExternalJournalPresent` | 检测到同目录下存在官方 SQLite 留下的 `-wal`、`-shm` 或 `-journal` 文件 | 提示用户先在官方 `sqlite3` 中执行 Checkpoint 并正常关闭，再交由 `mini-sqlite` 打开 |
| `Error::DatabaseLocked` | `flock` 非阻塞排他锁冲突，或仍有活跃读快照阻碍 Truncate Checkpoint | 稍后重试或返回忙状态，不影响已有事务一致性 |
| `Error::BusySnapshot` | 持有旧快照的读事务尝试升级为写事务，但期间已有新提交推进了 WAL 水位（对应 SQLite 的 `SQLITE_BUSY_SNAPSHOT`） | 必须先回滚当前事务、开启新快照再重试写入，防止破坏快照隔离（SI） |
| `Error::PayloadTooLarge` | 单条记录或字段超过页/引擎允许的安全上限 | 拒绝本次写入并回滚当前语句，不影响已有数据 |
| `Error::Syntax` | 词法或 Pratt 语法解析失败，精确携带 `line` 与 `column` 行列号 | 直接反馈给用户修正 SQL，不触碰存储层 |
| `Error::Schema` | 表不存在、列不存在、重复建表等目录语义错误 | 中止当前语句编译，不触碰存储层 |
| `Error::Constraint` | 主键/唯一键重复、`NOT NULL` 违例等逻辑约束失败 | 触发语句级 Savepoint 回滚（`ABORT` 语义），保留同一显式事务内此前已成功的语句 |
| `Error::Execution` | 算术溢出、类型转换非法、长度溢出等执行期错误 | 中止并回滚当前语句 |
| `Error::Transaction` | 嵌套 `BEGIN`、无活跃事务时 `COMMIT`/`ROLLBACK` 等状态机误用 | 报告会话状态错误，保持现有事务状态不变 |

> **🦀 Rust 惯用法与避坑：`thiserror` 给库用，`anyhow` 给二进制用**
> 观察 `Cargo.toml` 你会发现，我们同时引入了 `thiserror` 和 `anyhow`，但二者的职责边界泾渭分明：库内部（`src/lib.rs` 下的所有模块）一律返回强类型的 `crate::error::Result<T>`，让单元测试和上层调用者可以用 `matches!(res, Err(Error::Corrupt(_)))` 或 `matches!(res, Err(Error::UnsupportedFeature(_)))` 精确断言错误种类；只有在最外层的 CLI 入口 `src/main.rs` 和交互式 `src/repl.rs` 中，才使用 `anyhow::Result<()>` 将各类错误统一格式化打印给终端用户。不要在核心存储引擎库里滥用 `anyhow::Error`，否则你将丧失编译期穷举错误分支的能力。

## 依赖选型与极简主义原则

编写教学型数据库内核时，依赖管理本身就是一门艺术。如果引入几十个重型 crate（比如现成的 SQL 解析器生成器、ORM 框架或庞大的异步运行时），读者就会迷失在宏展开和黑盒依赖里；但如果连字节缓冲区、LRU 缓存、CRC32 校验和命令行参数都手搓一遍，核心章节又会被大量样板代码稀释。

来看 `mini-sqlite` 的 `Cargo.toml`，整个项目只有 **8 个运行时依赖** 和 **2 个测试依赖**，且全面采用最新的 Rust 2024 Edition：

```toml
# Cargo.toml
[package]
name = "mini-sqlite"
version = "0.1.0"
edition = "2024"
description = "An educational SQLite-compatible relational database engine in Rust (Tokio Mini-Redis style)"
license = "MIT"

[dependencies]
anyhow = "1.0"
bytes = "1.11"
clap = { version = "4.6", default-features = false, features = ["std", "help", "usage", "error-context"] }
crc32fast = "1.5"
libc = "0.2"
lru = "0.18"
parking_lot = "0.12"
thiserror = "2.0"

[dev-dependencies]
rand = "0.8"
tempfile = "3.27"
```

每一个依赖都承担着不可替代的精准职责：

- **`bytes`**：提供引用计数零拷贝切片 `Bytes` 与可增长缓冲区 `BytesMut`，在 Record 编码、Overflow 载荷拼接和 `Value::Blob` 存储中避免无谓的内存拷贝。
- **`clap`（精简特性）**：显式关闭 `default-features`（即关闭 `derive` 过程宏与额外着色依赖），显著加快冷编译速度，用干净的 Builder API 构建 `mini-sqlite [db] [cmd]` CLI 入口。
- **`crc32fast`**：用于 Rollback Journal 和 WAL 帧校验和计算，借助 SIMD 硬件加速确保大规模故障注入测试高速运行。
- **`libc`**：仅用于一处极小的系统调用边界——对主 `.db` 文件描述符调用 `flock(LOCK_EX | LOCK_NB)` 与 `flock(LOCK_UN)`，实现跨进程文件互斥锁。全库 `unsafe` 代码几乎全部收敛于这一处。
- **`lru`**：提供 O(1) 的哈希+双向链表 LRU 容器，作为 `MainDbCache` 与 `WalFrameCache` 的底层数据结构（我们在第 3 章会重点剖析为什么只缓存干净页）。
- **`parking_lot`**：比标准库 `std::sync::Mutex` 占用内存更小（1 字节锁字）、在无竞争路径上更快，且没有 `.lock().unwrap()` 毒化（Poisoning）样板代码，非常适合数据库页缓存与 Snapshot Registry 的微秒级短临界区。
- **`thiserror` / `anyhow`**：库边界强类型错误定义与 CLI 顶层错误聚合。
- **`rand` / `tempfile`（仅测试）**：用于大规模随机插入/删除压力测试、B-Tree 模糊测试，以及自动清理的临时 `.db` 文件隔离测试。

注意这里刻意**没有**引入 `tokio`、`serde`、`nom` 或 `pest`：词法分析器、Pratt 语法解析器、二进制编解码器、B-Tree、VDBE 虚拟机和 WAL 引擎全部手写，没有任何魔法黑盒。你读到的每一行代码，都在你的掌控之中。

## 六大里程碑与 24 章演进路线图

把一个完整的关系数据库塞进一本书里，如果缺乏清晰的里程碑切分，读者很容易在连续十章写完“底层零件”后依然看不到一句 SQL 跑起来而失去耐心。

全书 24 章被划分为**六大工程里程碑**。每一个里程碑结束时，你手里都会拥有一个**可独立编译、可运行、且能与官方 `sqlite3` 真实交互验证**的阶段性成果：

| 里程碑 | 篇章与章节 | 阶段性交付物与可验证能力 |
| :--- | :--- | :--- |
| **里程碑一：字节与页基石** | **第一篇（第 0–4 章）**<br>序言、十六进制与 REPL、文件头与类型、Pager 与存储、Varint 与 Record | 跑起 `mini-sqlite` REPL；用 `.hex` 与 `.dbinfo` 解剖官方 `sqlite3` 生成的 `.db`；建立 `FaultInjectionStorage` 断电模拟器；实现 100% 字节精确的 Varint 与 Record 编解码 |
| **里程碑二：只读与可写表引擎** | **第二篇（第 5–10 章）**<br>Slotted Page、Overflow 溢出页、Table B-Tree 只读扫描、`sqlite_schema` 目录、B-Tree 插入与分裂、B-Tree 删除与 Freelist | 直接读取官方 `sqlite3` 建好的多表库与超长文本溢出链；实现 B+Tree 插入、三叶平衡分裂、删除回收与 Freelist 复用；写出的表通过官方 `PRAGMA integrity_check;` |
| **里程碑三：SQL 前端与字节码执行** | **第三篇（第 11–15 章）**<br>手写词法器、Pratt 语法解析器、Binder 与三值逻辑、VDBE 寄存器虚拟机、CRUD 编译器 | 告别硬编码 API，在 REPL 里直接敲 `CREATE TABLE`、`INSERT`、`SELECT ... WHERE`、`UPDATE`、`DELETE`，完整支持 SQLite 三值 NULL 逻辑与类型亲和性 |
| **里程碑四：二级索引、优化器与复杂查询** | **第四篇（第 16–19 章）**<br>Index B-Tree、查询优化器与 `EXPLAIN`、多表 JOIN、内存排序与分组聚合 | 支持 `CREATE INDEX` 与索引范围扫描；用 `EXPLAIN QUERY PLAN` 观察走索引还是全表扫描；实现 `INNER/LEFT JOIN`、`ORDER BY`、`GROUP BY`、`HAVING` 与聚合函数 |
| **里程碑五：崩溃恢复与并发事务** | **第五篇（第 20–23 章）**<br>语句级 Savepoint、Rollback Journal、WAL 日志格式与恢复、MVCC 快照隔离与 Checkpoint | 实现显式 `BEGIN / COMMIT / ROLLBACK`；在 `FaultInjectionStorage` 设定的断电、写入与同步失败、部分字节落盘等故障模型下验证恢复及明确拒绝路径；在 WAL 模式下跑通多线程并发读 + 单写者快照隔离 |
| **里程碑六：工程闭环与超越** | **第六篇（第 24 章）**<br>一致性校验、模糊测试与迈向生产 | 实现内置 `PRAGMA integrity_check`、随机化差分测试（与官方 `sqlite3` 逐行对拍），并探讨迈向 Level 3 跨进程共享与现代存储引擎演进之路 |

为了方便你在整个学习过程中快速定位任意技术主题对应的章节与源码文件，下面列出完整的 24 章技术索引表：

| 章节 | 标题主题 | 核心源码文件 | 关键技术与验证焦点 |
| :--- | :--- | :--- | :--- |
| 第 0 章 | 序言与架构契约 | `lib.rs`, `error.rs`, `Cargo.toml` | Level 2 契约、7 层架构、`Corrupt` vs `UnsupportedFeature` |
| 第 1 章 | 十六进制透视与 REPL | `main.rs`, `hex.rs` | `ch1` 读页与十六进制转储，`ch24` 对照完整 REPL |
| 第 2 章 | 文件头与强类型基石 | `types/{page_id,row_id,value}.rs`, `format/header.rs` | `PageId(NonZeroU32)` 生态位优化、100B 文件头、闭包借用修复 |
| 第 3 章 | 存储抽象与页缓存 | `storage/{io,cache,pager}.rs` | `Storage` trait、`pread`/`pwrite`/`flock`、`FaultInjectionStorage`、干净页 LRU |
| 第 4 章 | Varint 与 Record 编解码 | `format/{varint,serial_type,record}.rs` | 1–9B 大端 Varint、Serial Type、24/48 位算术右移、127→129 定点循环 |
| 第 5 章 | Slotted Page 页内布局 | `storage/slotted.rs` | Cell 指针数组、双向生长、Freeblock 链表、页内碎片整理 |
| 第 6 章 | Overflow 溢出页链表 | `storage/overflow.rs` | 本地载荷阈值公式 `X/M/K`、溢出链表分配、读取与回收 |
| 第 7 章 | Table B-Tree 只读遍历 | `storage/btree/{page,cell,cursor,table}.rs` | 叶子 `0x0D` 与内部 `0x05`、二分查找、栈式游标 |
| 第 8 章 | `sqlite_schema` 系统目录 | `catalog/{mod,schema,table,index}.rs` | Page 1 自举、系统表解析、DDL 还原为内存目录 |
| 第 9 章 | Table B-Tree 插入与分裂 | `storage/btree/balance.rs` | 根节点分裂、`1800/3000/1800` 三叶平衡、右偏递增优化 |
| 第 10 章 | B-Tree 删除与 Freelist | `storage/freelist.rs`, `btree/balance.rs` | 下溢借键与合并、Freelist Trunk/Leaf 回收与复用 |
| 第 11 章 | 手写 SQL 词法分析器 | `sql/lexer.rs` | 单遍扫描、行列号追踪、单双引号转义、十六进制 Blob 字面量 |
| 第 12 章 | Pratt 语法解析器 | `sql/ast.rs`, `sql/parser.rs` | 绑定力（Binding Power）、表达式优先级、完整 DDL/DML AST |
| 第 13 章 | Binder、亲和性与三值逻辑 | `sql/{binder,affinity,collation,comparison,truth}.rs` | SQLite 3VL 真值表、`i64` vs `f64` 精确跨类型比较、类型亲和性 |
| 第 14 章 | VDBE 寄存器虚拟机 | `vdbe/{opcode,registers,expr_eval,vm}.rs` | 寄存器数组、指令分发循环、游标寄存器与表达式求值 |
| 第 15 章 | CRUD 编译器与端到端执行 | `vdbe/compiler.rs`, `database.rs` | 将 `INSERT`/`SELECT`/`UPDATE`/`DELETE` 编译并落盘 |
| 第 16 章 | Index B-Tree 二级索引 | `storage/btree/index.rs` | `0x0A`/`0x02` 索引页、无载荷键记录、回表查询与索引维护 |
| 第 17 章 | 查询优化器与 `EXPLAIN` | `planner/{logical,physical,optimizer}.rs` | 谓词下推、等值/范围索引选择、覆盖索引与 `EXPLAIN QUERY PLAN` |
| 第 18 章 | 多表连接（JOIN） | `planner/physical.rs`, `vdbe/vm.rs` | `INNER JOIN`、`LEFT OUTER JOIN`、驱动表选择与作用域绑定 |
| 第 19 章 | 排序与分组聚合 | `vdbe/{sorter,aggregate}.rs` | `ORDER BY` 多键排序、`GROUP BY`、`HAVING`、`COUNT/SUM/AVG/MIN/MAX` |
| 第 20 章 | 语句级 Savepoint 与回滚 | `transaction/statement.rs` | RAII `StatementGuard`、`ABORT` 冲突语义、多行写入原子回滚 |
| 第 21 章 | Rollback Journal 崩溃恢复 | `transaction/journal.rs` | Hot Journal 检测、旧页镜像、CRC 校验与 `FaultInjectionStorage` 断电恢复 |
| 第 22 章 | WAL 日志格式与崩溃恢复 | `transaction/wal/{format,index,recovery}.rs` | WAL 文件头、帧头与累积校验、盐值代际切换、截断与撕裂帧恢复 |
| 第 23 章 | MVCC 快照隔离与 Checkpoint | `transaction/wal/{state,snapshot,engine,checkpoint}.rs` | `SnapshotRegistry`、`read_mark` 水位线、`BusySnapshot`、Passive/Truncate Checkpoint |
| 第 24 章 | 完整性校验与模糊测试 | `integrity/mod.rs`, `tests/` | 自检引擎 `PRAGMA integrity_check`、与官方 `sqlite3` 随机差分对拍 |

> **🔬 动手与 sqlite3 互测：现在就验证你的实验环境**
> 在进入第 1 章之前，请打开终端确认本机同时具备 Rust 工具链与官方 `sqlite3` 命令行工具，并运行一次项目测试基线：
> ```bash
> rustc --version
> cargo --version
> sqlite3 --version
> # 在学习副本的仓库根目录执行
> cargo test --offline --locked --lib format::
> ```
> 请在 `main` 或 `ch24` 运行这组命令，并预先缓存 Cargo 依赖。Rust 工具链须支持 Edition 2024；本书实测使用 SQLite 3.55.0。其他版本可用于探索支持范围内的文件格式与 SQL，但输出、版本号字节及行为可能不同，不能保证完全互测。

## 全书的“十步渐进式”写作范式

为了让每一章既有教科书的系统深度，又有 Pair Programming 般的实战手感，全书从第 1 章到第 24 章严格遵循一套固定的**十步渐进式教学法**：

1. **真实场景与官方 SQLite 行为观察**：绝不凭空抛出定义，而是先用官方 `sqlite3` 制造一个具体现象（例如一段十六进制转储、一次页分裂、一次断电或一条 SQL 查询），让你亲眼看见问题长什么样。
2. **最简可行方案（MVP）**：先给出一个直观但有局限的初版思路，建立核心直觉。
3. **三层深度拆解**：从**物理格式规范 → 算法与数据结构 → 系统级不变量**三个层次剖析为什么 SQLite 要这样设计，而不是凭感觉随便定。
4. **反例构造与边界爆破**：主动构造一个让朴素实现彻底翻车的反例（比如 127→129 字节的 Record Header 自指边界、LRU 淘汰脏页破坏原子性、24 位负整数符号扩展缺失），让你牢牢记住“为什么必须这样做”。
5. **Rust 类型与所有权边界剖析**：展示如何把数据库不变量编码进 Rust 类型系统，并坦诚还原编写真实代码时踩过的借用检查器或生命周期坑。
6. **对照可运行源码**。讲解片段聚焦当前问题，完整实现以对应标签为准。章末测试全文会同标签文件逐字核对。
7. **设计权衡与代价剖析**：诚实讨论我们在时间复杂度、内存占用、代码简洁度与 Level 2 兼容性之间做出的取舍。
8. **自动化单元测试**：给出覆盖边界条件、异常注入与回归用例的 `#[test]`，用代码锁定不变量。
9. **与官方 `sqlite3` 双向交叉互测**：提供可复制执行的 Bash / SQL 实验步骤，用官方 `sqlite3` 检验我们的实现。
10. **本章总结与延伸思考题**：凝练核心知识清单，并留下 2–3 道具有挑战性的工程思考题，引导你向更深处探索。

同时，全书贯穿三种统一风格的提示框，帮助你快速抓取不同维度的精华信息：

- **💡 SQLite 内核揭秘**：揭示官方 SQLite C 源码中的历史演进、设计巧思或冷门规范细节。
- **🦀 Rust 惯用法与避坑**：总结系统编程中的 Rust 习惯写法、零开销技巧以及真实踩过的借用/类型陷阱。
- **🔬 动手与 sqlite3 互测**：可直接复制到终端运行的实操实验，用官方 `sqlite3` 做客观验证。

此外，为了区分逐步教学中的示意代码、源码节选与可运行实验，我们采用以下标记约定：

- 顶部带有真实路径注释（例如 `// src/format/header.rs`）的代码块用于定位对应模块。章节为了分步推导可能节选局部函数或展示尚未重构的接口，并不承诺可以单独复制编译；完整实现以该版 Git 标签中的文件为准。
- 顶部带有 `// [反例 / 演进草稿]` 或 `// [示例]` 标记的代码块，用于展示错误设计、借用检查器报错场景或调用方示例，刻意与生产代码区分开，避免误复制。
- 完整工具（`ch24`）及附录的文件头转储使用每行 16 字节、文件绝对偏移、两组十六进制字节与 ASCII 栏的形式；`ch1` 的早期工具使用相对起点，不提供 ASCII 栏。其他命令如 `xxd`、`od` 也可能采用不同的分组和显示格式。
- 涉及二进制位运算与字节偏移时，统一使用 `0x` 前缀表示十六进制、使用 `0b` 前缀表示二进制，并严格注明是大端（Big-Endian）还是本机字节序（Native-Endian）。

## 如何使用本书与配套仓库

为了获得最佳学习体验，建议你采用**双窗口对照法**：左侧阅读本书章节，右侧打开 `mini-sqlite` 仓库与终端。

本版的教学分支是 `chapters`，提供 `ch1` 至 `ch24` 共 24 个真实的章节代码版本；历次修订保留在审查记录与本地历史备份中。每章末尾的“阶段源码实验”对应阶段源码；后文引用的完整 SQL、日志、审核回归等综合实验在最终版本运行。不要把后续阶段的 API 强加到提前的标签。

在主仓库根目录执行下面的命令。另建学习副本可以保留手头的工作，也能直接取得本地修订的标签。

书中标记为 `bash` 的命令使用 Bash 语法（包含 `<<'SQL'` 形式的 Here Document）。若默认终端是 Fish，请先运行 `bash`，再粘贴整段命令。实际字节转储还受 SQLite 版本、建库语句的原文及事务次数影响；应使用实验指定的新库，不要复用先前的临时数据库。

```bash
git clone -b main . ../mini-sqlite-study
cd ../mini-sqlite-study
git switch --detach ch1
cargo test --offline --locked --test chapter_01
# 读完第一章再进入第二章
git switch --detach ch2
cargo test --offline --locked --test chapter_02
# 最终完整引擎及综合实验
git switch --detach ch24
```

章节实验用对应的 `chN`。正文的 SQL、完整命令行和综合测试统一用 `ch24`，书稿工具和附录 A 的编码示例用 `main`。切换前先保存个人改动。静态结构图和手算推导用于解释算法，本机实测块可以在主线运行 `python3 book/verify_book.py --run` 重放。

下面是 `ch24` 的常用命令。

```bash
# 查看仓库中的所有章节标签与提交历史
git tag -l
git log --oneline -n 20

# 运行特定模块的单元测试
cargo test --lib format::header
cargo test --lib storage::pager
cargo test --lib format::record

# 在新建临时目录中启动交互式 REPL（输入 .quit 退出）
demo_lab=$(mktemp -d)
cargo run --offline --locked -- "$demo_lab/demo.db"

# 单条命令模式：执行一条 SQL 或元命令后确认交接并退出
cargo run --offline --locked -- "$demo_lab/demo.db" ".dbinfo"
```

如果在阅读过程中你发现某一段代码的行为与直觉不符，不要只靠眼睛“人肉模拟”——请立刻写一个 10 行的小测试跑一遍，或者用官方 `sqlite3` 生成一个对比样本，用第 1 章马上就要写的 `.hex` 命令把字节打印出来。在存储引擎的世界里，**磁盘上的字节从不说谎**。

## 官方 SQLite 与 `mini-sqlite` 的架构对照

很多读者在学习自制数据库时，常会产生一个困惑：“我们用 Rust 写的 `mini-sqlite` 到底有多少地方和官方 SQLite 一致，又有哪些地方是为了可读性与 Rust 安全性做了重新设计？”

把这件事在序言里摊开讲清楚，能帮你建立准确的心理模型——**支持子集内的主库数据格式遵循官方规范，而日志、并发、缓存与错误处理是本书的教学实现**。

| 架构维度 | 官方 C 语言 SQLite 3.55 | Rust `mini-sqlite` | 差异背后的工程理由 |
| :--- | :--- | :--- | :--- |
| **磁盘主库格式** | 100 字节文件头 + 4096B 页 + Big-Endian Varint + Slotted Page + Table/Index B-Tree + Overflow + Freelist | **明确兼容子集**（4096B 页、Schema Format 4、UTF-8） | 保证 Level 2 离线双向互操作，官方 `sqlite3` 随时充当裁判 |
| **页号类型表示** | `typedef u32 Pgno;` 裸整型，靠 `assert(pgno > 0)` 运行期防错 | `pub struct PageId(NonZeroU32);` 编译期消灭 `0` 页号 | 零开销且 `Option<PageId>` 仅占 4 字节，编译期彻底杜绝 `pgno - 1` 下溢 |
| **页缓存（PCache）** | 全局页缓存同时存放干净页与未提交脏页；内存紧张时可将脏页提前 spill（落盘前写 Journal） | `MainDbCache` 与 `WalFrameCache` **只存已提交干净页**；未提交脏页严格隔离在事务私有 `BTreeMap` | 彻底消除“LRU 淘汰脏页破坏原子性”这一类极隐蔽 Bug，大幅简化并发与恢复模型 |
| **跨进程文件锁** | 复杂的五态字节范围锁（`UNLOCKED → SHARED → RESERVED → PENDING → EXCLUSIVE`，锚定 1GB 偏移） | 主库打开时单次 `flock(LOCK_EX \| LOCK_NB)` 独占 + 拒绝外部 `-wal/-shm/-journal` | 瞄准 Level 2 契约，避免跨平台 POSIX `fcntl` 锁在同进程关闭任一 fd 即释放全部锁的臭名昭著陷阱 |
| **并发与 MVCC** | `-shm` 共享内存哈希表 + 跨进程 WAL-index | 进程内 `parking_lot` 短临界区 + `WalEngine` + `SnapshotRegistry` | 单进程内完整实现多读者并发 + 单写者快照隔离与 `SQLITE_BUSY_SNAPSHOT`，代码清晰可读 |
| **语法解析器** | Lemon 自动生成的 LALR(1) 解析器（`parse.y`） | 手写单遍词法器 + 手写 Pratt 优先级递归下降解析器 | 无外部代码生成工具黑盒，报错行列号精确，几十行代码即可直观掌控运算符优先级 |
| **语句原子性** | VDBE 内部维护 Statement Journal（文件或内存） | RAII `StatementGuard` 对 `dirty_pages` 做增量快照与 `Drop` 自动回滚 | 利用 Rust 析构确定性，即使提前 `?` 返回错误也绝不漏回滚 |
| **内存与缓冲区** | 手工 `sqlite3Malloc` / 引用计数 / 指针算术 | `Arc<PageBuf>` 不可变共享 + `Bytes`/`BytesMut` 零拷贝切片 | 借用检查器静态保证无数据竞争、无悬垂指针、无缓冲区溢出 |

> **💡 SQLite 内核揭秘：为什么 POSIX `fcntl` 字节范围锁让 SQLite 源码多出了上千行？**
> 在 Linux/Unix 上，POSIX 规范规定了一个反直觉的行为：如果同一个进程先后两次 `open()` 同一个文件得到 `fd1` 和 `fd2`，只要你 `close(fd2)`，内核就会把该进程通过 `fd1` 持有的**所有 `fcntl` 字节范围锁全部静默释放**！官方 SQLite 为了绕开这个操作系统历史坑，不得不在 `os_unix.c` 里维护全局 inode 哈希表与延迟关闭链表。而 `flock` 绑定在打开文件描述（Open File Description）上，语义干净得多，这正是 `mini-sqlite` 在 Level 2 边界内果断选用 `flock` 的深层原因。

## 为什么错误语义决定系统可靠性：一个反例演练

前面我们列出了 `src/error.rs` 中的 12 个错误变体。为了让你真切体会“把错误类型设计对”有多重要，不妨看一个在真实存储引擎开发中高频出现的场景：**打开一个未知来源的 `.db` 文件**。

假设你的上层应用写了一段启动逻辑，试图打开用户指定的数据库文件。如果底层引擎把所有解析失败都归结为同一个 `InvalidFile`，你的应用根本无法做出正确决策；而在 `mini-sqlite` 的错误体系下，调用方可以写出极其精确的分支处理：

```rust
// [示例] 上层调用方基于 mini-sqlite 强类型 Error 的精准恢复决策
use mini_sqlite::{Database, Error};

fn open_user_db(path: &str) {
    match Database::open(path) {
        Ok(_db) => println!("数据库打开成功"),
        Err(Error::ExternalJournalPresent(sidecar)) => {
            // 绝不能删掉 sidecar！引导用户先在官方 sqlite3 中正常关闭/Checkpoint
            eprintln!("检测到官方 SQLite 活动日志 {sidecar}，请先在 sqlite3 中完成 Checkpoint。");
        }
        Err(Error::UnsupportedFeature(detail)) => {
            // 文件本身完全健康，只是超出了 Level 2 子集
            eprintln!("该 SQLite 文件完好，但使用了当前引擎暂不支持的特性：{detail}");
        }
        Err(Error::Corrupt(detail)) => {
            // 真正的字节级损坏：立刻停止一切写入并告警
            eprintln!("严重告警：数据库文件已损坏（{detail}），请从备份恢复！");
        }
        Err(Error::DatabaseLocked) => {
            // 另一个进程正在使用该文件，可退避重试
            eprintln!("数据库正被其他进程占用，请稍后重试。");
        }
        Err(other) => {
            eprintln!("打开失败：{other}");
        }
    }
}
```

请注意上面四个分支的不可互换性：

- 把 `UnsupportedFeature` 误报成 `Corrupt`，会导致运维误判数据损坏。
- 把 `ExternalJournalPresent` 静默忽略，会导致引擎绕过未 Checkpoint 的官方 WAL 直接覆盖主库，造成**静默丢数据**。
- 把 `Corrupt` 当成 `Io` 自动重试，只会在死循环里反复读取坏块，拖垮整个服务。

在接下来的每一章单元测试中，你都会看到我们专门为 `Error::Corrupt` 和 `Error::UnsupportedFeature` 编写成对的负面断言测试——**优秀的存储引擎不仅要证明自己在合法输入下是对的，更要证明自己在恶意或损坏字节面前绝不 `panic!`**。

## 全书贯穿的五条 Rust 系统编程铁律

在正式写代码之前，把下面五条贯穿全书 24 章的 Rust 工程铁律记在心里。它们不是教条，而是我们在编写和调试 `mini-sqlite` 过程中反复验证过的血泪总结：

1. **绝不对不可信磁盘字节使用 `.unwrap()` 或裸下标切片（除非已先校验边界）**：磁盘文件可能被截断、被外部程序修改或遭遇比特翻转。所有读取偏移、变长整数长度、字段切片边界都必须先做 `checked_add` 与长度检查，失败时返回 `Err(Error::Corrupt(...))`，绝不允许程序 `panic!` 崩溃。
2. **用 NewType 在边界完成一次校验，内部永远信任类型**：在解析磁盘字节的那一行代码把 `u32` 转换成 `PageId` 或 `Option<PageId>`；一旦进入内核内部，所有函数签名都接收 `PageId`，从此再也不需要在几十个函数里反复写 `if page_no == 0 { return Err(...); }`。
3. **只读数据共享用 `Arc<PageBuf>`，写入修改走写时复制（Copy-on-Write）**：共享页缓存里的 4096 字节数组永远是不可变的 `Arc<PageBuf>`。任何写事务要修改某页时，先克隆一份私有 `PageBuf` 到自己的 `dirty_pages` 中修改，完全避免在缓存页上加读写锁带来的死锁风险。
4. **用 RAII `Drop` 守卫绑定资源释放与事务清理**：文件级 `flock` 在 `FileStorage::drop` 中自动解锁；语句级 Savepoint 在 `StatementGuard::drop` 中检查是否已调用 `commit()`，若因 `?` 提前返回则自动回滚脏页；MVCC 读快照在 `WalReadSnapshot::drop` 中自动从 `SnapshotRegistry` 注销 `read_mark`。**让编译器替你记住清理动作，永远比人肉写 `cleanup()` 可靠**。
5. **尽量缩短缓存与状态锁的临界区**：多数读页路径先加锁获取必要的元数据或 `Arc`，再释放状态锁进行磁盘读写。不过 WAL 写者和 Checkpoint 仍须持有相应协调锁，最终 Truncate 等边界必须同步保护状态。因此不能把短临界区原则误解为所有 I/O 都无锁执行，也不能承诺一个慢 I/O 永不阻塞其他线程。

> **🦀 Rust 惯用法与避坑：为什么 `Value` 故意不实现 `PartialEq` 和 `Ord`？**
> 在第 2 章定义核心类型 `src/types/value.rs` 时，你会惊讶地发现 `Value` 枚举头上只有 `#[derive(Debug, Clone)]`，而刻意没有派生 `PartialEq` 或 `Ord`。原因在于 SQL 的比较语义与 Rust 的等价关系存在根本冲突：在 SQL 中 `NULL == NULL` 的结果不是 `true` 而是 `UNKNOWN`（三值逻辑），而整数 `1` 和浮点数 `1.0` 在 SQL 比较中相等、且超大 `i64` 转 `f64` 会丢精度！如果我们草率地 `#[derive(PartialEq)]`，迟早有人在 `WHERE` 或 `ORDER BY` 里不小心写下 `a == b`，埋下极难察觉的语义 Bug。把“容易误用的 trait”直接从类型上拿掉，迫使所有 SQL 比较走专门的 `crate::sql::comparison` 模块，正是 Rust“让错误代码无法通过编译”哲学的最佳体现。

## 实战预热：用官方 `sqlite3` 制作第一份体检样本

在合上序言进入第 1 章之前，让我们立刻动手在 `/tmp` 下用官方 `sqlite3` 造一个极简的测试库，看看官方工具本身自带了哪些强大的“透视镜”。这些命令会在全书 24 章的互测环节中被反复使用。

在 Bash 中执行以下命令。后续两段命令在同一个终端内使用新的临时目录：

```bash
hello_lab=$(mktemp -d)
hello_db="$hello_lab/hello.db"
sqlite3 -init /dev/null "$hello_db" <<'SQL'
PRAGMA page_size=4096;
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    score REAL
);
INSERT INTO users VALUES (1, 'Alice', 98.5);
INSERT INTO users VALUES (2, 'Bob', 87.0);
SQL
```

现在用官方 `sqlite3` 的内置诊断工具给 `$hello_db` 做一次“全身 CT”：

```bash
# 1. 查看文件物理大小（字节）
ls -l "$hello_db"

# 2. 导出 100 字节文件头解析摘要
sqlite3 -init /dev/null "$hello_db" ".dbinfo"

# 3. 校验整个数据库 B-Tree 与页内结构完整性
sqlite3 -init /dev/null "$hello_db" "PRAGMA integrity_check;"

# 4. 查看隐藏的系统目录表 sqlite_schema
sqlite3 -init /dev/null "$hello_db" "SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema;"
```

在标准 SQLite 3.55.x 环境下，你会观察到几个极其关键的物理事实：

1. **文件大小精确等于 `8192` 字节（2 个 4096 字节页）**：Page 1 存放 100 字节文件头 + `sqlite_schema` 系统表的根节点；Page 2 存放用户表 `users` 的 B+Tree 根节点（`rootpage = 2`）。哪怕表里只插了两行数据，SQLite 也会按整页（4096 字节）向操作系统申请空间。
2. **`.dbinfo` 的文件头字段来自前 100 字节**：`database page size: 4096`、`write format: 1`、`read format: 1`、`schema format: 4`、`text encoding: 1 (utf8)`、`database page count: 2`。第 2 章我们将亲手用 Rust 解析并核对这些关键字段。
3. **`sqlite_schema` 本身就是一张普通表**：它没有任何特殊的存储格式，只是根页号硬编码为 `PageId::ROOT`（即 Page 1）。你在第 7 章写完通用的 Table B+Tree 只读扫描器之后，第 8 章只需要往 Page 1 一指，整个数据库的 Schema 元数据就自动浮现出来了。

再看一个更有意思的检查：在同一个临时目录中另建 8192 字节页的测试库，然后尝试用 `ch24`（或 `main`）的完整 `mini-sqlite` 打开它：

```bash
large_db="$hello_lab/hello8k.db"
sqlite3 -init /dev/null "$large_db" "PRAGMA page_size = 8192; CREATE TABLE t(x INT);"
# 在学习副本的仓库根目录执行
cargo run --offline --locked --quiet -- "$large_db" ".dbinfo"
```

你会看到 `mini-sqlite` 优雅地报错并退出：

```text
Error: unsupported SQLite feature: page size 8192 is not supported (mini-sqlite requires 4096-byte pages)
```

它既没有崩溃，也没有误报 `corrupt database file`，而且本次实验的主库 `$large_db` 字节保持不变——这就是我们在序言中定下的 Level 2 契约与错误边界在真实运行时的样子。

## 全书测试分层与质量防线

在接下来的 24 章中，你不仅会写引擎代码，还会同步构建四层自动化测试防线。理解这四层测试的定位，有助于你在修改代码后快速定位问题：

| 测试层级 | 运行命令示例 | 测试目标与验证手段 |
| :--- | :--- | :--- |
| **1. 模块内单元测试** | `cargo test --lib format::varint` | 锁定底层编解码、边界值（0、127、128、`i64::MIN`、24/48 位负数、截断输入）与不变量 |
| **2. 故障注入测试** | `cargo test --lib storage::pager` | 基于 `FaultInjectionStorage` 模拟第 N 次写入失败、第 N 次 `fsync` 失败与指定字节范围撕裂（Torn Write） |
| **3. 并发与快照隔离测试** | `cargo test --test concurrency` | 多线程并发开启 `WalReadSnapshot` 与写入事务，断言旧快照不可见新提交且升级触发 `BusySnapshot` |
| **4. 官方 `sqlite3` 双向互测** | `cargo test --tests` | 启动本机真实 `sqlite3` 进程交叉读写，运行 `PRAGMA integrity_check;` 并逐行比对查询输出 |

> **🔬 动手与 sqlite3 互测：用一条命令跑通全套互测基线**
> 如果你想在阅读正文之前先确认仓库当前的完整健康状态，可以运行完整测试套件（包含单元测试与与官方 `sqlite3` 的集成测试）：
> ```bash
> # 在学习副本的仓库根目录执行
> cargo test
> ```
> 记住这个命令——每当你学完一章、或者自己动手做完章末扩展练习后，跑一遍 `cargo test` 就是最可靠的回归保险。

## 本章总结与延伸思考题

在这一章序言里，我们没有急着堆砌代码，而是先把整个工程的地基打牢：

- 确立了 **Level 2 离线双向交替读写兼容**契约，以官方 `sqlite3` 与 `PRAGMA integrity_check;` 作为全书唯一客观裁判。
- 划定了 13 个模块、7 层自底向上的清晰架构，并用 `PageReader` / `PageWriter` 解耦数据结构与事务持久化层。
- 厘清了 `Database`（共享内核与缓存）与 `Connection`（独立会话与事务上下文）的双层句柄模型。
- 在 `src/error.rs` 中建立了 12 变体强类型错误体系，从第一天起严格分离 `Error::Corrupt`、`Error::UnsupportedFeature` 与 `Error::ExternalJournalPresent`。
- 明确了极简 8 依赖原则、五条 Rust 系统编程铁律，以及六大里程碑 24 章的渐进演进路径。

在正式翻开第 1 章之前，先带着下面三道工程思考题进入实战：

1. **思考题 1**：如果一个数据库引擎只提供“单文件 + `write()` 覆盖写”而没有任何日志侧车文件，假设你在更新一个表时既需要修改 Page 2（叶子页）又需要修改 Page 1（更新页数与修改计数器），操作系统在写完 Page 2 之后、写 Page 1 之前突然断电，数据库会发生什么？
   - *提示*：不仅要考虑“两页之间只落盘了一页”导致的文件头与实际页数不一致，还要考虑操作系统页缓存（Page Cache）乱序刷盘以及单页 4096 字节在 512 字节物理扇区上发生的“撕裂写（Torn Write）”。我们会在第 3 章用 `FaultInjectionStorage` 亲手重现这一灾难。
2. **思考题 2**：为什么 `mini-sqlite` 在 `Error` 枚举中要单独设立 `Error::ExternalJournalPresent`，而不是在检测到 `-wal` 文件存在时自动把 `-wal` 删掉再打开主库？如果贸然删除官方 SQLite 留下的 `-wal` 文件，会对用户数据造成什么后果？
   - *提示*：在 WAL 模式下，所有已提交但尚未 Checkpoint 的事务变更都只存在于 `-wal` 文件中，主 `.db` 文件里保存的是更早期的历史状态。删除 `-wal` 等价于静默丢弃用户已经收到“提交成功”确认的全部最新事务！
3. **思考题 3**：我们在架构中规定了 `PageReader` 和 `PageWriter` 两个 trait 来隔离 B-Tree 与底层存储。想一想：如果 B-Tree 直接持有 `&mut File`，在后续引入 LRU 页缓存、Rollback Journal 和 WAL MVCC 快照时，整个代码库会面临怎样的重构灾难？
   - *提示*：直接持有 `&mut File` 意味着每次 `BTree::get()` 都需要独占可变引用（因为 `File::seek` 会修改内核文件偏移量），这会直接扼杀多线程并发读；更糟的是，所有 B-Tree 函数都将被迫重写以区分“读主库”、“读 WAL 帧”还是“读事务私有脏页”。

> **💡 SQLite 内核揭秘：为什么很多资深工程师建议先读文件格式再读源码？**
> SQLite 的 C 源码以高度优化著称，合并后的 `sqlite3.c` 超过 25 万行。如果直接扎进代码，很容易迷失在宏定义、平台适配和状态机跳转里。相反，当你先彻底看懂了磁盘上那 4096 字节的页结构、100 字节的文件头、Varint 与 Record，再回头看任何数据库内核代码，所有复杂的函数都会瞬间退化成“为了维护那几个字节不变量而写的辅助逻辑”。

准备好了吗？让我们打开终端，进入第 1 章，用十六进制的显微镜窥视一个真正的 SQLite 3 `.db` 文件。
