# 第 21 章：Rollback Journal 11 步持久化协议与断电崩溃恢复

## 21.1 区分 `write_at()` 与 `sync()`：断电时的真实世界

调用 `file.write_all(&data)?` 仅表示字节进入了操作系统页缓存。如果此时突然拔掉电源，OS 缓存里尚未 `fsync` 的数据可能全部丢失，甚至出现只有半页写入的 **撕裂写（Torn Write）**。

在 `src/transaction/journal.rs` 中，我们使用独立扩展名 `<db>-mini-journal`（避免官方 SQLite 误识别自定义日志头），严格执行 **写前备份 + 双重 `sync` 屏障** 协议：

1. 将日志头清零占位（此时即使崩溃也不会误恢复半截日志），依次追加每个既有页**首次修改前**的原始 4096B 镜像与 `CRC32` 校验和；
2. **`journal.sync()`** —— 保证全部原始备份落盘；
3. 写入正式 `MSJRN001` 魔数头（含 `page_count`、`orig_db_pages` 与头部 CRC32）；
4. **`journal.sync()`** —— 跨过 **Hot-Journal 点**，此刻起任何崩溃都保证能无损回滚至事务前状态；
5. 将写集所有脏页写入主 `.db` 并按新页数调整文件长度；
6. **`main_db.sync()`** —— 保证新状态完全落盘；
7. 将日志头清零并截断为 0 + **`journal.sync()`** —— 事务正式持久提交。

## 21.2 幂等恢复与故障注入验证

恢复函数 `recover_hot_journal()` 在修改主 `.db` 之前，先完整校验头部魔数、文件长度和**每一条备份记录的 CRC32**。哪怕在回放恢复途中再次发生第二次断电，因为日志文件尚未在第 7 步清零，下次重启依然能完整重放恢复，达到**完全幂等**。

> **🔬 动手与 sqlite3 互测**
> `tests/crash_recovery.rs` 通过 `FaultInjectionStorage` 在 Hot-Journal 落盘后强制注入 `main_db` 第一次 `write_at` 失败并调用 `simulate_power_loss()`，重新打开后余额精确恢复为 `1|100` 与 `2|200`！本章对应 Git Tag：`ch21-rollback-journal`。
