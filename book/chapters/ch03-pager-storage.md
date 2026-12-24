# 第 3 章：`Storage` 抽象、干净页缓存与事务读写边界

## 3.1 本章要解决的实际问题：为什么不能把脏页直接放进 LRU？

很多教程在第 2 章写 `Pager` 时，会顺手塞一个 `LruCache<PageId, Page>`，并在缓存满时把脏页刷回主数据库文件，直到第 13 章才引入事务日志。这是一个**致命的架构倒置**：

```text
BEGIN;
  UPDATE accounts SET balance = balance - 100 WHERE id = 1;  -- 修改 Page 10
  UPDATE accounts SET balance = balance + 100 WHERE id = 2;  -- 修改 Page 20
COMMIT;
```

假设 LRU 缓存只能放 1 页：修改 Page 20 时 Page 10 被淘汰写进主数据库，紧接着发生断电——**事务原子性在缓存淘汰那一刻就已经被破坏了**！更糟的是，如果后期引入 WAL 并发读写，单一的 `LruCache<PageId, Page>` 还会让不同快照的读者相互踩踏页面版本。

## 3.2 `trait Storage` 与 `FaultInjectionStorage`

为了在后面能确定性地模拟“写了一半断电”和“操作系统缓存尚未 `fsync` 丢失”，我们在 `src/storage/io.rs` 中将块设备抽象为 `Storage` Trait，并提供三个实现：`FileStorage`（带 OS 排他 `flock` 并拒绝外部官方 `-wal/-shm/-journal`）、`MemoryStorage` 以及 **`FaultInjectionStorage`**。

```rust
pub trait Storage: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;
    fn sync(&self) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn set_len(&self, len: u64) -> Result<()>;
}
```

`FaultInjectionStorage` 在内存中维护两份字节数组：`volatile`（OS 页缓存）与 `durable`（磁盘持久化介质）。唯有调用 `sync()` 时 `volatile` 才会推进到 `durable`；调用 `simulate_power_loss()` 会瞬间丢弃一切未同步写入。

## 3.3 从第 3 章确立三层分离缓存与 `PageReader`/`PageWriter` 边界

在 `src/storage/cache.rs` 与 `src/storage/pager.rs` 中，我们把缓存严格拆成三层：

1. **`MainDbCache`**：`LruCache<PageId, Arc<PageBuf>>`——**铁律：只存已提交落入主库的干净页**。淘汰干净页永远不触发写盘，绝不会破坏原子性。
2. **`WalFrameCache`**：`LruCache<(u64 /* generation */, u64 /* frame_no */), Arc<PageBuf>>`——不可变历史帧缓存，供不同 MVCC 快照读者无冲突共享。
3. **事务私有写集 `dirty_pages`**：`BTreeMap<PageId, Arc<PageBuf>>`——未提交修改永远只存在于当前写事务内部。

> **🦀 Rust 惯用法与避坑：`Arc<PageBuf>` 彻底化解借用冲突**
> 如果 `PageReader::read_page(&self, id: PageId)` 返回 `&[u8]`，你几乎不可能同时打开两个游标或一边读父页一边修改子页（借用检查器会无情报错）。返回 `Arc<PageBuf>`（仅复制 8 字节引用计数指针）既实现了零拷贝页面共享，又彻底解耦了缓存锁与 B-Tree 游标的生命周期！

本章通过 `pager_clean_cache_never_leaks_uncommitted_dirty_pages` 验证了：向 `InMemoryWriteTx` 写入 20 个新页并回滚后，底层存储与干净缓存纹丝不动，依然只有 1 页。对应 Git Tag：`ch03-pager-storage`。
