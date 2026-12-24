# 第 6 章：Payload Overflow Page 与跨页大记录读写

## 6.1 破除误区：什么时候真正触发溢出页？

初学者常以为“只有单条记录超过 4096 字节才会产生 Overflow Page”。其实不然！SQLite 判断是否溢出，依据的是**文件格式硬编码的本地 Payload 阈值公式**（设可用页大小 `U = 4096`）：

- **Table Leaf (`0x0D`)**：`X = U - 35 = 4061` 字节
- **Index Leaf (`0x0A`) 与 Index Interior (`0x02`)**：`X = floor((U - 12) × 64 / 255) - 23 = 1002` 字节
- **最小本地保留阈值**：`M = floor((U - 12) × 32 / 255) - 23 = 489` 字节

[[DIAGRAM:overflow_layout]]

> **🔬 动手与 sqlite3 互测：1200 字节文本建索引就会溢出！**
> 在官方 `sqlite3` 中执行：
> `CREATE TABLE a(v TEXT); INSERT INTO a VALUES(printf('%01200d', 0)); CREATE INDEX ix_a ON a(v);`
> 用 `dbstat` 查看物理页，主表 `a` 没有溢出（1203B ≤ 4061B），但二级索引 `ix_a`（Payload 1204B > 1002B）立刻产生了 **489B 本地 + 715B Overflow 页**！

## 6.2 精确切分公式与防 OOM / 防环路读取

```rust
pub const fn compute_local_payload_len(
    total_payload_len: usize,
    page_type: BtreePageType,
) -> (usize, bool) {
    let max_local = max_local_payload(page_type);
    if total_payload_len <= max_local {
        return (total_payload_len, false);
    }
    let surplus = MIN_LOCAL_PAYLOAD
        + ((total_payload_len - MIN_LOCAL_PAYLOAD) % OVERFLOW_CHUNK_CAPACITY);
    let local = if surplus <= max_local { surplus } else { MIN_LOCAL_PAYLOAD };
    (local, true)
}
```

读取恶意损坏的 `.db` 文件时，如果 Cell 头里把 `payload_len` 篡改成 `4 GB`，直接 `Vec::with_capacity(total_len)` 会瞬间触发 OOM 崩溃。在 `src/storage/overflow.rs` 的 `read_payload()` 中，我们增加了三重防御：

1. **物理容量上界校验**：`total_len <= local.len() + db_page_count * 4092`，否则直接拒绝分配；
2. **循环引用检测**：用 `HashSet<PageId>` 与步数上限拦截任何成环或指向 Page 1 的溢出链；
3. **尾部一致性校验**：拼完 `total_len` 字节后必须恰好遇到 `next == 0`，多余或提前断开都返回 `Error::Corrupt`。

本章同时实现了 SQLite 标准 Trunk/Leaf **Freelist 空闲页管理器（`src/storage/freelist.rs`）**，删除大记录时 `free_overflow_chain()` 自动将整条溢出链回收至 Freelist 供后续写入复用。对应 Git Tag：`ch06-overflow-page`。
