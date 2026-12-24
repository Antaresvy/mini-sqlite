# 第 24 章：差分测试、损坏文件防御与通往工业级内核之路

## 24.1 为什么“能跑通几个例子”远远不够？

数据库引擎最可怕的失败模式不是崩溃，而是**安静地返回错误的结果或损坏文件**。在 `mini-sqlite` 中，我们构建了六道自动化测试防线：

| 测试套件 | 测试文件 | 核心验证目标 |
| :--- | :--- | :--- |
| 审核参考基准 | `tests/review_reference_cases.rs` | 1200B 索引溢出、1000 行索引内部键、SQL 5 项对比边界、WAL 旧读者阻断 Checkpoint |
| B+Tree 属性模型 | `tests/btree_proptest.rs` | `1800/3000/1800` 3-Way 分裂 + 对标 `BTreeMap`（**强制 `height >= 3`**）+ 根收缩与 Freelist |
| SQL 双引擎差分 | `tests/differential.rs` | 有序精确比对 + 无序**保留重复计数多重集**比对官方 `sqlite3`、两阶段 `UPDATE` |
| 崩溃恢复矩阵 | `tests/crash_recovery.rs` | `StatementGuard` 部分撤销、Hot-Journal 恢复、撕裂日志头、WAL 截断尾帧 |
| 确定性并发 | `tests/concurrency.rs` | `Barrier` 编排多读者快照隔离、`BusySnapshot` 升级冲突、RAII 注销与 Checkpoint |
| 损坏文件防御 | `tests/corruption.rs` | 魔数/截断/畸形 Varint/保留 Serial Type/越界 Cell/环路 B-Tree/外部 `-wal` 拒绝 |

```bash
cargo test --offline
# 运行全部 10 个单元测试 + 6 大集成测试套件 (全部通过，0 警告！)
```

## 24.2 `mini-sqlite` 与 30 万行官方 SQLite 的差距与进阶路线

当你亲手跑完 `cargo test` 并用系统 `sqlite3` 打开自己引擎生成的数据库时，你已经彻底打破了对关系数据库内核的神秘感。如果你想继续向工业级深入，下面这五道挑战题正等着你：

1. **跨进程并发协议**：完整实现 SQLite 字节范围文件锁状态机（`UNLOCKED → SHARED → RESERVED → PENDING → EXCLUSIVE`）与 `-shm` 共享内存索引，从 Level 2 迈向 Level 3 实时多进程共享。
2. **完整 SQL 特性扩展**：补充 `AUTOINCREMENT`、`UNIQUE` 隐式 `autoindex`、视图（`VIEW`）、子查询、`NOCASE` Collation 与外部归并排序（External Merge Sort）。
3. **基于成本的查询优化器（CBO）**：采集直方图与表行数统计，用真实成本模型权衡 `IndexScan` 回表开销 vs 顺序 `TableScan`。
4. **模糊测试（`cargo-fuzz`）**：把 `DatabaseHeader::parse`、`decode_varint`、`decode_record`、`SlottedPageRef::parse` 喂给覆盖率引导 Fuzzer 跑上亿次随机字节输入。
5. **性能剖析与零拷贝升级**：使用 `perf` / `flamegraph` 定位 B-Tree 分裂重写与记录编解码热点，尝试基于 `bytemuck`/`zerocopy` 减少热点路径上的堆分配。

> **💡 最后一句寄语**
> 造轮子的意义从来不是取代 SQLite——SQLite 是计算机工程史上的奇迹。造轮子的意义在于：从此以后，当你再写下一条 `SELECT ... LEFT JOIN ... GROUP BY` 或打开一个 `WAL` 事务时，你脑海里浮现的不再是模糊的黑盒名词，而是一页页真实、精密、清晰运转的 4096 字节。

全书完。最终完整代码对应 Git Tag：`ch24-final`。
