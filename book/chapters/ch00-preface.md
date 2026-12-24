# 序言：造一个能和官方 `sqlite3` 对话的数据库

如果你读过 Tokio 官方的 **Mini-Redis** 教程，一定对那种“一边用真实的 `redis-cli` 敲命令验证，一边用 Rust 亲手把 TCP 帧、共享状态和并发任务搭起来”的爽快感印象深刻。这本书想用同样的节奏，带你从零实现一个**真正兼容 SQLite 3 二进制文件格式子集**的关系数据库内核——`mini-sqlite`。

本书拒绝两种常见的技术书写法：既不堆砌满屏抽象的关系代数公式，也不为了“教学简化”而发明一套和真实世界毫无关系的 toy 二进制格式。相反，你在第 2 章解析出的文件头、第 6 章读出的溢出页、第 9 章写出的 `1800/3000/1800` 三叶分裂、第 16 章遍历的 Index B-Tree 内部节点，**全部能直接用本机官方 `sqlite3` 命令行工具打开、用 `dbstat` 透视物理页、用 `PRAGMA integrity_check;` 校验完整性**。

## 全书全景架构与兼容性契约

[[DIAGRAM:arch_overview]]

在敲下第一行代码之前，我们先把工程边界说清楚。这既是对读者的诚实，也是编写存储引擎最重要的工程纪律：

| 维度 | `mini-sqlite` Level 2 契约 |
| :--- | :--- |
| **物理格式** | 4096 字节页、Reserved Space = 0、UTF-8、Schema Format 4、Table B+Tree (`0x0D`/`0x05`)、Index B-Tree (`0x0A`/`0x02`)、Overflow Page 链表、Freelist 空闲页 |
| **互操作级别** | **离线双向交替读写**：官方 `sqlite3` 创建并关闭后的 `.db` 可被 `mini-sqlite` 读写；`mini-sqlite` 完成事务提交、Checkpoint 并关闭后，官方 `sqlite3` 打开执行 `PRAGMA integrity_check;` 返回 `ok` |
| **未支持特性** | `WITHOUT ROWID`、`AUTOINCREMENT`、`auto_vacuum`、UTF-16、触发器、视图、外键、表达式/部分索引。遇到时明确返回 `Error::UnsupportedFeature`，绝不误报 `Corrupt` 或静默破坏数据 |
| **并发边界** | 单进程内多读者 + 单写者快照隔离（基于 `parking_lot` 短临界区与 WAL + Snapshot Registry）；跨进程通过 OS `flock` 互斥，并主动拒绝打开遗留外部官方 `-wal/-shm/-journal` 的库 |

> **🦀 Rust 惯用法与避坑：从第一天起区分“损坏”与“不支持”**
> 很多初学者会把所有解析失败都塞进同一个 `Error::InvalidFile`。但在数据库工程里，`Error::Corrupt`（文件违背了 SQLite 规范，绝不能继续解析）与 `Error::UnsupportedFeature`（文件完全合法，只是当前教学引擎还没支持该特性，例如 `WITHOUT ROWID` 或 UTF-16）是截然不同的语义。在 `src/error.rs` 中我们用 `thiserror` 清晰分离了这两类错误边界。

```rust
#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt database file: {0}")]
    Corrupt(String),
    #[error("unsupported SQLite feature: {0}")]
    UnsupportedFeature(String),
    #[error("snapshot is stale and cannot be upgraded to a write transaction (SQLITE_BUSY_SNAPSHOT)")]
    BusySnapshot,
}
```

## 逐章演进与 Git Tag 导航

整本书分为 **六篇 24 章**，与仓库 `/home/krvy/Projects/mini-sqlite/` 中的 Git Tag 一一对应。你可以在任意阶段检出对应标签独立运行测试，或对比两章之间的代码增量：

```bash
git tag -l
git diff ch08-sqlite-schema..ch09-btree-insert
```

全书严格遵循**“10 步渐进式”写作范式**：观察官方 SQLite 物理行为 → 构建最简实现 → 三层拆解设计动机 → 构造暴露缺陷的反例 → 剖析 Rust 类型/借用边界 → 重构并坦诚权衡代价 → 单元测试 → 官方 `sqlite3` 交叉互测 → 总结与延伸思考。准备好了吗？让我们先打开终端，用十六进制视角窥视一个真正的 `.db` 文件。
