# SQLite 3 文件格式兼容性规范（Level 2）

## 1. 兼容性定位

`mini-sqlite` 实现 **SQLite 3 文件格式明确子集**，目标为 **Level 2 离线双向交替读写**：
- 官方 `sqlite3` 创建并关闭后的 `.db` 文件（在支持子集内），可由 `mini-sqlite` 直接打开、查询、修改并写回；
- `mini-sqlite` 完成事务提交、WAL Checkpoint、主库同步并关闭连接后的 `.db` 文件，可由官方 `sqlite3` 直接打开并通过 `PRAGMA integrity_check;`（返回 `ok`）及后续读写。

## 2. 支持与拒绝矩阵

| 格式特性 | 支持状态 | 遇到不兼容输入时的行为 |
| :--- | :--- | :--- |
| 页大小 `4096` Bytes / Reserved `0` | **支持**（默认与标准值） | 非 4096 或 `reserved != 0` 返回 `Error::UnsupportedFeature` |
| 文本编码 UTF-8 (`1`) | **支持** | UTF-16LE(`2`)/UTF-16BE(`3`) 返回 `Error::UnsupportedFeature` |
| Schema Format `4`（或空库 `0`） | **支持** | Format 1/2/3 返回 `Error::UnsupportedFeature` |
| 普通 Rowid 表与 `INTEGER PRIMARY KEY` | **支持** | `WITHOUT ROWID` 或 `AUTOINCREMENT` 返回 `Error::UnsupportedFeature` |
| Schema 标识符与关键字 | **显式子集** | 所有上游 SQLite 关键字用作名称时必须引用；支持双引号/反引号/方括号及双写引号转义，外部未支持的关键字回退拒绝写入；DDL 和 Catalog 共享解析器校验原始 SQL 与解码名称一致性 |
| 普通二级索引（Index B-Tree `0x0A`/`0x02`） | **支持** | 表达式索引、部分索引（`WHERE`）返回 `Error::UnsupportedFeature` |
| Record 全量 Serial Types (`0..=9`, `>=12`) | **支持**（含 24/48-bit 整数） | 保留类型 `10, 11` 返回 `Error::Corrupt` |
| Payload Overflow Pages 溢出页链表 | **支持**（精确匹配 4061B / 1002B 阈值） | 环路或越界页号返回 `Error::Corrupt` |
| Freelist 空闲页（Trunk & Leaf） | **支持** | `auto_vacuum` / Pointer-Map 库返回 `Error::UnsupportedFeature` |
| 触发器 / 外键 / 视图 / 虚拟表 | **暂不支持** | 检测到相关 Schema 对象时拒绝在该库/表上执行写操作，返回 `Error::UnsupportedFeature` |

## 3. 跨进程文件锁与附属日志保护

- 打开 `<db>` 与两个私有侧车时分别取得 OS 级非阻塞排他 `flock`（仅在多个 `mini-sqlite` 进程之间互斥；**注意**：`flock` 与官方 SQLite 使用的 POSIX 字节范围锁 `fcntl` 不等价，因此 Level 2 离线互操作明确要求由调用方/用户保证 `mini-sqlite` 与官方 `sqlite3` 进程不在同一时刻并发打开同一文件）。
- 打开时检查 `<db>-wal`、`<db>-shm`、`<db>-journal` 是否存在：若存在则拒绝打开并返回 `Error::ExternalJournalPresent`，防止忽略官方 SQLite 尚未合并的日志数据。
- `mini-sqlite` 的私有日志为 `<db>-mini-journal` 与 `<db>-mini-wal`。**可靠交接必须调用并检查 `Database::close_for_handoff(self) -> Result<()>` 的成功结果**，或成功执行 `prepare_for_sqlite3()` 后释放全部数据库、连接、快照及直接持有的存储句柄，期间不得再写入。普通 Rust Drop 不能返回 I/O 错误，不构成已确认交接凭据。


## 4. 关闭与跨引擎交接的明确契约

| 操作 | 成功意味着什么 |
|---|---|
| `COMMIT` | 事务已按当前私有日志协议确认持久化；WAL 模式下不保证主库文件已含新页 |
| `prepare_for_sqlite3(&self)` | 在写者闸门下拒绝恢复未决、活跃读写者和非空回滚日志；同步空回滚日志，完成经复核的 Truncate Checkpoint，检查无 busy、无剩余帧，sync 主库及父目录。这只是准备屏障，不释放调用者仍持有的句柄 |
| `close_for_handoff(self)` | 消费最后一个 Database 所有者，拒绝其他连接/克隆、活跃快照及未结束的默认事务；成功后释放文件句柄，方可交给官方 SQLite |
| 普通 `drop(db)` | 只有最后一个文件-backed 所有者析构时尝试 best-effort 交接，并回滚未提交默认事务；失败无法从 Drop 返回。自定义 Storage/故障注入模式不自动 Checkpoint。不要用 Drop 代替可检查的 close |

正常 CLI 单条命令或 REPL 退出均由 `main` 调用可返回错误的 `close_for_handoff()`。如果返回错误，禁止将主库单独交给官方 SQLite；保留私有日志并重新由 mini-sqlite 打开/检查。不允许通过文件拷贝、删除侧车、强行换日志模式来绕开恢复状态。

```rust
use mini_sqlite::{Database, JournalMode};

fn update_and_handoff(path: &std::path::Path) -> mini_sqlite::error::Result<()> {
    let db = Database::open(path)?;
    db.set_journal_mode(JournalMode::Wal)?;
    db.execute("UPDATE t SET v=2")?;
    db.close_for_handoff()?;
    // 此处才能由调用方启动官方 sqlite3（额外持有的 Storage 也须释放）。
    Ok(())
}
```

真实非正常退出（例如进程直接 exit）不运行 Rust 析构；WAL 的持久性测试必须覆盖这种路径。参见 `tests/close_handoff_v4.rs`，其中由子进程绕过 Drop 后重新打开并交接 SQLite。

## 主库与侧车文件的路径

锁定文件后对照打开的文件和规范路径的设备号与 inode，再使用规范路径创建日志。符号链接的名称本身不再决定日志名。通过原有符号链接打开时，若其旁边仍有非空的旧版私有日志，返回错误并保留日志。引擎无法从真实路径枚举历史上所有符号链接，请在升级前核对使用过的别名。主库及私有侧车必须是普通文件且只有一个硬链接；侧车以 O_NOFOLLOW 打开，不得跟随符号链接，已打开的任一侧车不能同时作为另一数据库主库或日志。先锁定已存在侧车，再创建缺失文件。关键写入、Checkpoint 和交接前再次核验文件身份。持有连接期间不得重命名主库、改变链接关系或移走侧车。flock 是建议锁，不保证抵御任意不遵守协议的外部并发路径替换。
