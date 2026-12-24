# 第 5 章：Slotted Page 双向布局与页内碎片整理

## 5.1 为什么变长记录需要 Slotted Page？

如果把变长行记录按主键顺序紧紧排在 4096 字节数组里，每次在中间插入一行都要把后面的几 KB 数据整体 `memmove`，还要不断修补所有内部偏移。SQLite 采用经典的 **Slotted Page（槽页）** 设计，让指针数组与记录内容相向生长：

[[DIAGRAM:slotted_page]]

- **B-Tree 页头**（位于 `page_id.btree_header_offset()`，即 Page 1 为 `100`，其余页为 `0`）：
  - 叶页 `0x0D`/`0x0A` 占 **8 字节**；内部页 `0x05`/`0x02` 多出末尾 4 字节 `right_most_child`，共 **12 字节**。
- **Cell 指针数组**：紧跟页头向下生长，每项 2 字节大端 `u16`，严格按键有序。
- **Cell 内容区**：从页尾 `4096` 向上生长，允许任意顺序摆放，**最小槽位占用 4 字节**（这样删除一条小记录时，原地足够放下 `[next: u16][size: u16]` 4 字节 Freeblock 头）。

## 5.2 在 `&PageBuf` 上构建零拷贝安全视图与环路防御

在 `src/storage/slotted.rs` 中，`SlottedPageRef<'a>` 借用 4096 字节缓冲区并在 `parse()` 时一次性校验四条不变量：

1. 页类型字节必须是 `0x02 / 0x05 / 0x0A / 0x0D` 之一；
2. 内部页 `right_most_child` 必须非零；
3. Cell 指针数组末尾不得与 `cell_content_area` 重叠；
4. **Freeblock 链表严格单调递增且无环**：我们用 `prev_end` 与 `steps` 双重守卫，遇到自引用或重叠 Freeblock 立即返回 `Error::Corrupt`，杜绝损坏数据库触发死循环。

```rust
pub const fn cell_slot_footprint(encoded_len: usize) -> usize {
    if encoded_len < 4 { 4 } else { encoded_len }
}
```

> **🦀 Rust 惯用法与避坑：借用视图 vs 重建压紧（Compaction）**
> `SlottedPageRef<'a>` 只读零拷贝，非常适合高频二分查找；修改页面时我们提取有序 Cell 切片并调用 `build_compacted_page()` 一次性重写为零碎片页面（`first_freeblock = 0`、`fragmented_free_bytes = 0`）。虽然单页重写多复制了最多 4KB 内存，但彻底消灭了原地插入时复杂的 Freeblock 合并、碎片整理和边界 off-by-one Bug，而且 4KB 拷贝在现代 CPU L1 缓存中仅耗时数十纳秒！

本章对应 Git Tag：`ch05-slotted-page`。
