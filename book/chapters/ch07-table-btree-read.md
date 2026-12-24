# 第 7 章：Table B+Tree 查找与显式栈顺序游标

## 7.1 Table B+Tree 的物理结构

SQLite 的数据表默认采用 **Table B+Tree**：
- 内部节点（`0x05`）：每个 Cell 为 `[left_child: u32 BE][separator_rowid: varint_i64]`，末尾 `right_most_child` 指向大于所有分隔键的最右子树。**注意：内部节点不存业务数据**。
- 叶节点（`0x0D`）：每个 Cell 为 `[payload_len: varint][rowid: varint_i64][local_payload][first_overflow?]`，存放 **100%** 的表记录。

## 7.2 为什么用显式栈游标而不是递归迭代器？

如果用 Rust 递归函数遍历 B+Tree，每次想执行 `cursor.advance()` 暂停在下一行（供上层 VDBE `Next` 指令和 `LIMIT` 提前终止），递归调用栈根本无法挂起。在 `src/storage/btree/cursor.rs` 中，我们用显式栈 `Vec<StackFrame>` 保存从根到当前叶节点的完整路径：

```rust
struct StackFrame {
    page_id: PageId,
    buf: Arc<PageBuf>,
    slot_idx: u16,
    cell_count: u16,
    is_leaf: bool,
}
```

每次下探子页前，游标调用 `push_guard(pid)` 检查深度是否超过 `MAX_BTREE_DEPTH (32)` 以及 `pid` 是否已存在于活跃祖先栈或 `visited_pages` 中。即使面对人为构造的“Page 2 的 `right_most_child` 指回 Page 2”的环路损坏文件，也能在微秒内返回 `Error::Corrupt` 而不发生栈溢出。

> **🔬 动手与 sqlite3 互测**
> 单元测试 `read_multilevel_official_sqlite3_table_with_overflow_and_negative_rowids` 用官方 `sqlite3` 生成含负 `rowid (-9999999999)`、`0`、`300` 行宽记录及 `6000B` 溢出文本的多层表，`mini-sqlite` 零错误读出并逐字节吻合。本章对应 Git Tag：`ch07-table-btree-read`。
