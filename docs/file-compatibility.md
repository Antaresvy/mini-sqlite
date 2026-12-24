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
| 普通二级索引（Index B-Tree `0x0A`/`0x02`） | **支持** | 表达式索引、部分索引（`WHERE`）返回 `Error::UnsupportedFeature` |
| Record 全量 Serial Types (`0..=9`, `>=12`) | **支持**（含 24/48-bit 整数） | 保留类型 `10, 11` 返回 `Error::Corrupt` |
| Payload Overflow Pages 溢出页链表 | **支持**（精确匹配 4061B / 1002B 阈值） | 环路或越界页号返回 `Error::Corrupt` |
| Freelist 空闲页（Trunk & Leaf） | **支持** | `auto_vacuum` / Pointer-Map 库返回 `Error::UnsupportedFeature` |
| 触发器 / 外键 / 视图 / 虚拟表 | **暂不支持** | 检测到相关 Schema 对象时拒绝在该库/表上执行写操作，返回 `Error::UnsupportedFeature` |

## 3. 跨进程文件锁与附属日志保护

- 打开 `<db>` 时对其加 OS 级非阻塞排他 `flock`（仅在多个 `mini-sqlite` 进程之间互斥；**注意**：`flock` 与官方 SQLite 使用的 POSIX 字节范围锁 `fcntl` 不等价，因此 Level 2 离线互操作明确要求由调用方/用户保证 `mini-sqlite` 与官方 `sqlite3` 进程不在同一时刻并发打开同一文件）。
- 打开时检查 `<db>-wal`、`<db>-shm`、`<db>-journal` 是否存在：若存在则拒绝打开并返回 `Error::ExternalJournalPresent`，防止忽略官方 SQLite 尚未合并的日志数据。
- `mini-sqlite` 进程内事务日志使用 `<db>-mini-journal` 与 `<db>-mini-wal`，并在正常关闭（或显式 `prepare_for_sqlite3()`）时完成 `TRUNCATE` Checkpoint 校验（若存在活跃读者阻断回写，返回 `Error::DatabaseLocked` 绝不误报交接成功）。
