# 第 22 章：WAL 预写日志格式、提交边界帧与崩溃索引重建

## 22.1 为什么 Rollback Journal 会拖慢写吞吐并阻塞读？

Rollback Journal 模式每次提交都要经历“写日志 → `sync` → 写主库 → `sync` → 清日志 → `sync`”三次刷盘和随机写，而且写主库期间所有读事务必须让路。**Write-Ahead Logging (WAL)** 把思路彻底反转过来：**永远只往 `-mini-wal` 文件末尾顺序追加修改页帧（Frame），主 `.db` 文件在提交时刻纹丝不动！**

## 22.2 WAL 文件头、提交边界帧与累积校验和

在 `src/transaction/wal/format.rs` 中：
- **32 字节 WAL Header**：`MSWAL001` 魔数、`generation: u64`、`page_size: u32`、`salt1/salt2: u32` 与头部 CRC32。
- **24 字节 Frame Header + 4096 字节 Page**：
  - `page_id: PageId`
  - **`db_pages_on_commit: u32`** —— 核心字段！事务中间帧固定填 `0`，**唯有事务最后一帧填新数据库总页数（`> 0`）**，用来精确标定原子提交边界。
  - `salt1/salt2` —— 防止把上一轮 `generation` 遗留的旧垃圾帧误认作本轮有效帧。
  - `cumulative_crc: u32` —— 从第一帧连续累积计算 CRC32。

## 22.3 崩溃重启：丢弃未提交与撕裂尾帧

`WalEngine::open()` 顺序扫描 `-mini-wal`：把帧暂存进 `pending` 缓冲区，**唯有遇到 `db_pages_on_commit > 0` 且累积 CRC32 与 `salt` 均吻合的帧时**，才将这整批 `pending` 发布到内存 `WalState::index` 并推进 `committed_frame`。任何未见到提交尾帧的悬空帧或半截撕裂尾帧，一律在末尾截断丢弃！

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test crash_recovery wal_recovery_truncates_uncommitted_and_torn_trailing_frames`：向 `-mini-wal` 尾部人为追加半帧 `0xDE` 垃圾字节，重启后精确读回 `'committed'` 且 `integrity_check` 为 `ok`。本章对应 Git Tag：`ch22-wal-format`。
