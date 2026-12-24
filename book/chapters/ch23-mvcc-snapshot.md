# 第 23 章：MVCC 快照隔离、活跃读者注册表与安全 Checkpoint

## 23.1 全书最隐蔽的并发漏洞：Checkpoint 踩踏旧读者

很多自研 WAL 实现只维护 `PageId -> Vec<(FrameNo, Offset)>` 和一个读水位 `read_mark: u64`，读取时找 `frame_no <= read_mark` 的最新帧，找不到就回退主 `.db`。**这在并发 Checkpoint 下会彻底击穿快照隔离！**

假设主库 `Page 5 = A`：
1. 读事务 R 开启快照，记录 `read_mark = 0`（尚未读 `Page 5`）；
2. 写事务 W 修改 `Page 5 = B` 并提交到 `Frame 1`；
3. Checkpoint 把 `Frame 1 (B)` 回写覆写进了主库 `Page 5`；
4. R 首次读取 `Page 5`：查 WAL `frame_no <= 0` 找不到 → 回退主库 → **读到了未来的 `B`！**

[[DIAGRAM:wal_mvcc_timeline]]

## 23.2 用 RAII `Snapshot Registry` 彻底封堵漏洞

在 `src/transaction/wal/state.rs` 与 `engine.rs` 中，我们引入活跃读者注册表并在**同一把写锁临界区内原子捕获 `read_mark` 并登记**：

```rust
pub struct WalState {
    pub committed_frame: FrameNo,
    pub checkpointed_frame: FrameNo,
    /// 活跃读事务注册表：Checkpoint 绝不越过 min(readers.values())！
    pub readers: BTreeMap<SnapshotId, FrameNo>,
    pub index: BTreeMap<PageId, Vec<FrameEntry>>,
}

impl Drop for WalReadSnapshot {
    fn drop(&mut self) {
        self.state.write().unregister_reader(self.snapshot_id);
    }
}
```

- **安全 Checkpoint 水位**：`safe_limit = readers.values().copied().min().unwrap_or(committed_frame)`。若存在 `read_mark = 0` 的旧读者，Checkpoint 停驻返回 `busy = true`，绝不覆盖主库里旧读者仍需回退读取的原始页！
- **写升级冲突检测**：若某连接持有旧读快照（`read_mark < committed_frame`）尝试升级为写事务，返回 `Error::BusySnapshot`（对应 `SQLITE_BUSY_SNAPSHOT`）。
- **准确并发语义声明**：本实现采用 `parking_lot::RwLock` 的短临界区协调单进程内多读者与单写者快照隔离，**不等同于**学术意义上的无锁（Lock-Free）/无等待（Wait-Free）算法；跨进程仍通过 OS `flock` 保护独占访问。

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test concurrency`（使用 `std::sync::Barrier` 确定性控制 3 线程交错，**零 `thread::sleep`**）与 `cargo test --test review_reference_cases review_case_4`，完整复现旧读者读 `1`、新读者读 `2`、旧读者 `Drop` 后 `TRUNCATE` Checkpoint 清零的完美并发时序！本章对应 Git Tag：`ch23-mvcc-snapshot`。
