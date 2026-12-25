# 第 5 章：Slotted Page 双向布局与页内碎片整理

> **运行版本**　章末独立实验使用 `ch5`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

在第 4 章中，我们已经能够将一行逻辑数据（例如 `(1, "alice", 98.5)`）编码成紧凑的 SQLite Record 字节流，也能用 Varint 压缩无符号与有符号整数。然而，Record 本身只是一段孤立的字节切片——数据库最终必须把成百上千条**变长**的 Record 安全地装进一个个固定 4096 字节的磁盘页里，并支持快速的二分查找、有序插入、原地删除以及崩溃后的一致性校验。

本章我们正式踏入 SQLite 存储引擎的核心容器：**Slotted Page（槽页）**。我们将剖析 B-Tree 页头的 8 字节与 12 字节格式、Page 1 的 100 字节偏移陷阱、相向生长的双向布局、SQLite 鲜为人知的“4 字节最小槽位”硬性规定，并亲手在 `src/storage/slotted.rs` 中实现零拷贝只读视图 `SlottedPageRef<'a>`、防死循环的 Freeblock 链表校验器，以及化繁为简的页内压紧重建函数 `build_compacted_page()`。

---

## 5.1 为什么变长记录需要 Slotted Page？

在直接跳进 SQLite 的磁盘规范之前，不妨先问一个最朴素的问题：**如果让你把若干条按主键有序的变长记录放进一个 4096 字节的 `[u8; 4096]` 数组里，你会怎么排布？**

### 朴素方案的三个致命痛点

最直观的想法是“顺序紧凑排列”：把第 0 条记录放在字节 `0..len0`，第 1 条放在 `len0..len0+len1`，以此类推。只要稍微推演一下数据库最常见的三个操作，这个方案就会立刻崩塌：

1. **无法在页内做二分查找（Binary Search）**：记录是变长的，你根本不知道第 `mid` 条记录的起始字节偏移在哪，只能从字节 0 开始逐条解析长度前缀，把原本 O(log N) 的页内查找退化成 O(N) 的线性扫描。
2. **中间插入触发大面积 `memmove`**：假设页内已有 80 条记录，现在要按主键顺序在第 3 条和第 4 条之间插入一条 60 字节的新记录。顺序紧凑布局必须把后面 77 条记录（超过 3KB 数据）整体向后搬移 60 字节。
3. **外部指针与槽位编号全部失效**：如果在并发事务或页内索引中需要引用页内某条记录的位置，一旦发生搬移，所有基于物理字节偏移的引用都会瞬间悬空。

### 槽页（Slotted Page）的经典解法

数据库学术界与工业界早在 1970 年代的 System R 中就给出了标准答案：**把“逻辑顺序”与“物理位置”解耦**。SQLite 继承并精炼了这一思想，将 4096 字节的 B-Tree 页面划分为四个区段，采用**相向生长（Two-Way Growth）**策略：

[[DIAGRAM:slotted_page]]

从低地址（顶部）到高地址（底部），页面结构依次为：

1. **可选的 100 字节数据库文件头**（仅限 Page 1）：物理字节 `0..100` 归 `DatabaseHeader` 所有，因此 Page 1 上的 B-Tree 页头从偏移 `100` 开始，而非 `0`。
2. **B-Tree 页头（8 字节或 12 字节）**：记录页类型、记录条数、内容区起始偏移、碎片与空闲块链表头；内部页额外携带 4 字节 `right_most_child`。
3. **Cell 指针数组（Cell Pointer Array）**：紧贴 B-Tree 页头之后，向**高地址方向**生长。每个槽位是一个 2 字节大端 `u16`，指向对应 Cell 在页内的物理起始偏移。**关键不变量：指针数组中的条目严格按照主键（或索引键）升序排列**。
4. **未分配空闲区（Unallocated Space）**：位于指针数组末尾与内容区起点之间的连续空白字节，是新记录最廉价的分配来源。
5. **Cell 内容区（Cell Content Area）**：从页尾 `4096` 向**低地址方向**生长。实际的变长 Cell 字节流存放在这里，**物理顺序完全不必有序**。

这种双向布局一举解决了全部三个痛点：

| 操作 | 顺序紧凑布局 | Slotted Page 双向布局 |
| :--- | :--- | :--- |
| 页内二分查找第 `mid` 条记录 | 不可行，只能 O(N) 线性扫 | O(1) 读取 `ptr_array[mid]`，直接跳转物理偏移，整体 O(log N) |
| 中间插入一条 100B 记录 | 搬移后续最多 4KB 记录体 | 仅把 100B 写入内容区顶端，在指针数组中搬移几十个 2B 指针 |
| 删除一条记录 | 搬移后续记录或留空洞难以定位 | 移除 2B 指针；原内容区原地标记为 Freeblock 或计入碎片 |
| 空间耗尽判定 | 单端指针越界 | `ptr_array_end > cell_content_area`（两军相遇即满页） |

> **💡 SQLite 内核揭秘：为什么 `cell_content_area` 允许存储 `0` 来代表 `65536`？**
> SQLite 支持从 512 字节到 65536 字节（64 KiB）的 2 的幂次页大小。当页大小为 65536 字节且页面完全为空时，内容区起始偏移本应是 `65536`——但这恰好超出了 `u16` 的最大值 `65535`！为此 SQLite 规范明确规定：页头偏移 `+5..+7` 处的 `u16` 若为 `0`，在语义上等价于 `65536`。虽然 `mini-sqlite` 固定使用 `PAGE_SIZE = 4096`，解析器了解这一哨兵含义；固定 4096 字节的缓冲区会拒绝该越界位置，不表示支持实际 64 KiB 页。

---

## 5.2 B-Tree 页头二进制格式与 Page 1 偏移

SQLite 的所有 B-Tree 页面（无论是 Table B+Tree 还是 Index B-Tree，无论是叶节点还是内部节点）都共享同一套 Slotted Page 头部布局。区分它们的，仅仅是页头第一个字节的 **Page Type Flag**。

### 四种 B-Tree 页类型标签

| 页类型枚举 (`BtreePageType`) | 磁盘标记字节 | 是否叶节点 | 页头长度 | 用途说明 |
| :--- | :---: | :---: | :---: | :--- |
| `IndexInterior` | `0x02` | 否 | 12 字节 | 索引 B-Tree 内部节点，携带真实索引键与 `left_child` |
| `TableInterior` | `0x05` | 否 | 12 字节 | 表 B+Tree 内部节点，仅携带 `rowid` 路由分隔键与 `left_child` |
| `IndexLeaf` | `0x0A` | 是 | 8 字节 | 索引 B-Tree 叶子节点，存储排序后的索引记录 |
| `TableLeaf` | `0x0D` | 是 | 8 字节 | 表 B+Tree 叶子节点，存储完整行数据与 `rowid` |

### B-Tree 页头逐字节规范

设 `base = page_id.btree_header_offset()`（对于 `PageId::ROOT` 即 Page 1，`base = 100`；对于 Page 2 及以后，`base = 0`）。页头各个字段全部采用 **Big-Endian（大端序）** 编码：

| 相对 `base` 偏移 | 长度（字节） | 类型 | 字段含义 |
| :---: | :---: | :---: | :--- |
| `+0` | 1 | `u8` | 页类型标记：`0x02`、`0x05`、`0x0A`、`0x0D` |
| `+1..+3` | 2 | `u16` | `first_freeblock`：页内第一个 Freeblock 的起始偏移；`0` 表示无空闲块 |
| `+3..+5` | 2 | `u16` | `cell_count`：本页当前包含的 Cell 数量（也是指针数组长度） |
| `+5..+7` | 2 | `u16` | `cell_content_area`：Cell 内容区起始偏移；`0` 代表 `65536` |
| `+7` | 1 | `u8` | `fragmented_free_bytes`：散落在内容区中、小于 4 字节的碎片总字节数（最大 60） |
| `+8..+12` | 4（仅内部页） | `u32` | `right_most_child`：最右侧子节点的 1-based 页号（严禁为 0） |

请特别留意 **Page 1 的两个微妙细节**：

1. **可用空间少 100 字节**：普通 4096 字节叶页可用于存放“指针数组 + Cell 内容”的空间为 `4096 - 8 = 4088` 字节；而 Page 1（`sqlite_schema` 的根页）因为前 100 字节被数据库文件头占据，可用空间只有 `4096 - 100 - 8 = 3988` 字节（若是内部页则为 `3984` 字节）。在后续第 9 章分裂与第 10 章合并中，忽视这 100 字节差额会导致 Page 1 溢出或覆盖文件头！
2. **页内偏移仍然是相对于物理页首 `0` 计算的**：虽然 B-Tree 页头在 Page 1 上从偏移 `100` 开始，但页头里的 `first_freeblock`、`cell_content_area` 以及指针数组里的每一个 `u16` 偏移，**全部是相对于物理页起始位置 `0` 的绝对偏移**，而不是相对于 `100` 的偏移。因此 Page 1 上合法的 `cell_content_area` 下界是 `100 + header_size + cell_count * 2`。

```rust
// src/types/page_id.rs
/// Byte offset of the B-Tree page header within this 4096-byte page buffer.
/// Page 1 reserves bytes `0..100` for the SQLite file header.
#[inline]
pub const fn btree_header_offset(self) -> usize {
    if self.is_root_page() { 100 } else { 0 }
}
```

把 `btree_header_offset()` 封装在 `PageId` 上是一个极佳的抽象——整个存储引擎中再也不会散落着容易写漏的 `if page_id == 1 { 100 } else { 0 }` 魔法判断。

---

## 5.3 核心类型：`BtreePageType` 与 `SlottedPageRef<'a>`

现在我们打开 `src/storage/slotted.rs`，看看如何用 Rust 的类型系统把 SQLite 的槽页规范精准表达出来。

### 用 `enum` 杜绝非法页类型字节

首先，我们把四个合法的十六进制标签定义成带底层判别值的枚举 `BtreePageType`，并附上 `const fn` 辅助查询方法：

```rust
// src/storage/slotted.rs
use crate::error::{Error, Result};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::types::PageId;

/// SQLite B-Tree page type tag stored at byte 0 (or byte 100 on Page 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtreePageType {
    IndexInterior = 0x02,
    TableInterior = 0x05,
    IndexLeaf = 0x0A,
    TableLeaf = 0x0D,
}

impl BtreePageType {
    pub fn from_byte(b: u8) -> Result<Self> {
        match b {
            0x02 => Ok(Self::IndexInterior),
            0x05 => Ok(Self::TableInterior),
            0x0A => Ok(Self::IndexLeaf),
            0x0D => Ok(Self::TableLeaf),
            other => Err(Error::Corrupt(format!(
                "unknown B-Tree page type flag {other:#04x}"
            ))),
        }
    }

    #[inline]
    pub const fn is_leaf(self) -> bool {
        matches!(self, Self::TableLeaf | Self::IndexLeaf)
    }

    #[inline]
    pub const fn is_interior(self) -> bool {
        !self.is_leaf()
    }

    #[inline]
    pub const fn is_table(self) -> bool {
        matches!(self, Self::TableLeaf | Self::TableInterior)
    }

    #[inline]
    pub const fn is_index(self) -> bool {
        matches!(self, Self::IndexLeaf | Self::IndexInterior)
    }

    #[inline]
    pub const fn header_size(self) -> usize {
        if self.is_leaf() { 8 } else { 12 }
    }
}
```

### 零拷贝借用视图 `SlottedPageRef<'a>`

当 `Pager::read_page()` 返回一个 `Arc<PageBuf>`（即 `Arc<[u8; 4096]>`）时，我们在其上构造一个轻量级的零拷贝视图 `SlottedPageRef<'a>`：

```rust
// src/storage/slotted.rs
/// Validated zero-copy read view over a 4096-byte SQLite B-Tree slotted page.
#[derive(Debug, Clone, Copy)]
pub struct SlottedPageRef<'a> {
    page_id: PageId,
    buf: &'a PageBuf,
    base: usize,
    page_type: BtreePageType,
    first_freeblock: u16,
    cell_count: u16,
    cell_content_area: usize,
    fragmented_free_bytes: u8,
    right_most_child: Option<PageId>,
}
```

> **🦀 Rust 惯用法与避坑：为什么 `SlottedPageRef<'a>` 派生 `Copy` 且只借用 `&'a PageBuf`？**
> 1. **零堆分配**：整个结构体仅约 40 字节，完全驻留在栈寄存器或栈帧中，没有任何 `Vec` 或 `String` 分配。
> 2. **一次校验、处处可信（Parse, don't validate）**：`SlottedPageRef` 的所有字段都是私有的，唯一构造入口是 `SlottedPageRef::parse()`。只要你手里拿着一个 `SlottedPageRef<'a>`，就意味着该页的页头、指针数组边界、内部页右孩子指针以及 Freeblock 链表都已经通过了严格校验。
> 3. **为什么不直接持有 `Arc<PageBuf>`？** 如果在游标高频二分查找期间每次构造视图都 `Arc::clone`，会引入多余的原子引用计数递增/递减开销。把 `Arc<PageBuf>` 留在外层 `StackFrame` 中管理生命周期，而在解析阶段传递 `&'a PageBuf`，既零开销又完全符合借用检查器直觉。

---

## 5.4 `SlottedPageRef::parse()`：一次性不变量校验

面对来自外部磁盘的 `.db` 文件（可能是截断文件、磁盘位翻转，甚至是恶意构造的模糊测试输入），存储引擎**绝不能**因为一个越界偏移而发生 `panic!`（Rust 切片越界崩溃）。`SlottedPageRef::parse()` 在构造视图时按顺序执行四道防线：

```rust
// src/storage/slotted.rs
impl<'a> SlottedPageRef<'a> {
    pub fn parse(page_id: PageId, buf: &'a PageBuf) -> Result<Self> {
        let base = page_id.btree_header_offset();
        let page_type = BtreePageType::from_byte(buf[base])?;
        let first_freeblock = u16::from_be_bytes([buf[base + 1], buf[base + 2]]);
        let cell_count = u16::from_be_bytes([buf[base + 3], buf[base + 4]]);
        let raw_content = u16::from_be_bytes([buf[base + 5], buf[base + 6]]);
        let cell_content_area = if raw_content == 0 {
            65536
        } else {
            raw_content as usize
        };
        let fragmented_free_bytes = buf[base + 7];

        let right_most_child = if page_type.is_interior() {
            let raw_child = u32::from_be_bytes([
                buf[base + 8],
                buf[base + 9],
                buf[base + 10],
                buf[base + 11],
            ]);
            Some(PageId::try_from_u32(
                raw_child,
                "B-Tree interior right_most_child",
            )?)
        } else {
            None
        };

        let ptr_array_start = base + page_type.header_size();
        let ptr_array_end = ptr_array_start + (cell_count as usize) * 2;
        if ptr_array_end > PAGE_SIZE || cell_content_area > PAGE_SIZE {
            return Err(Error::Corrupt(format!(
                "corrupt slotted page header on {page_id}: ptr_end={ptr_array_end}, content_start={cell_content_area}"
            )));
        }
        if ptr_array_end > cell_content_area {
            return Err(Error::Corrupt(format!(
                "cell pointer array ({ptr_array_end}) overlaps cell content area ({cell_content_area}) on {page_id}"
            )));
        }

        let view = Self {
            page_id,
            buf,
            base,
            page_type,
            first_freeblock,
            cell_count,
            cell_content_area,
            fragmented_free_bytes,
            right_most_child,
        };

        // Validate every cell pointer offset lies inside `[cell_content_area, PAGE_SIZE)`.
        for idx in 0..cell_count {
            let off = view.cell_offset(idx);
            if off < cell_content_area || off >= PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "cell pointer #{idx} offset {off} out of bounds [{cell_content_area}..{PAGE_SIZE}) on {page_id}"
                )));
            }
        }

        // Validate freeblock linked list against cycles or out-of-bounds offsets.
        view.validate_freeblock_chain(|_, _| {})?;
        Ok(view)
    }
```

让我们逐条审视这四道校验防线：

1. **页头与 `right_most_child` 校验**：
   - `BtreePageType::from_byte(buf[base])?` 拦截任何非 `0x02 / 0x05 / 0x0A / 0x0D` 的损坏页。
   - 若为内部页，调用 `PageId::try_from_u32()` 确保 `right_most_child != 0`。注意这里不会出现 `Option<PageId>` 为 `None` 的情况，因此后续内部页遍历可以放心使用 `view.right_most_child().unwrap()`。
2. **指针数组与内容区边界不重叠校验**：
   - `ptr_array_end = base + header_size + cell_count * 2`。
   - 检查 `ptr_array_end > PAGE_SIZE || cell_content_area > PAGE_SIZE`（这也顺便拦截了 4096 字节页上错误写入 `raw_content == 0` 导致 `cell_content_area == 65536` 的损坏页）。
   - 检查 `ptr_array_end > cell_content_area`，防止指针数组和内容区互相踩踏。
3. **逐项验证 Cell 指针偏移**：
   - 每一项 `off = view.cell_offset(idx)` 必须严格落在 `[cell_content_area, PAGE_SIZE)` 区间内。
   - 有人会问：为什么此时不直接验证每个 Cell 的结束边界？因为 Slotted Page 是**协议无关（payload-agnostic）的容器层**——不同类型的 Cell（`TableLeaf`、`TableInterior`、`IndexLeaf`、`IndexInterior`）各自有自己的自定界（self-delimiting）格式。Slotted Page 只需要保证起点 `off` 合法，然后通过 `cell_slice_from_offset()` 返回 `&self.buf[off..PAGE_SIZE]`，交由第 7 章的 Cell 解析器继续精准截断。
4. **Freeblock 链表完整性与防环校验**：由 `validate_freeblock_chain()` 完成，下面单独详述。

### 访问器与安全切片提取

通过校验后，只读访问非常干净高效：

```rust
// src/storage/slotted.rs
    #[inline]
    pub fn cell_offset(&self, index: u16) -> usize {
        debug_assert!(index < self.cell_count);
        let pos = self.base + self.page_type.header_size() + (index as usize) * 2;
        u16::from_be_bytes([self.buf[pos], self.buf[pos + 1]]) as usize
    }

    /// Return the slice from the cell's offset to the end of the page; callers parse
    /// the self-delimiting varint/fixed fields at the start of the slice.
    #[inline]
    pub fn cell_slice_from_offset(&self, index: u16) -> Result<&'a [u8]> {
        if index >= self.cell_count {
            return Err(Error::Corrupt(format!(
                "cell index {index} >= cell_count {} on {}",
                self.cell_count, self.page_id
            )));
        }
        let off = self.cell_offset(index);
        Ok(&self.buf[off..PAGE_SIZE])
    }
```

---

## 5.5 Freeblock 链表、环路防御与 4 字节最小槽位规则

### 为什么删除记录会产生 Freeblock？

当官方 `sqlite3` 在一个已满的叶页中删除一条记录时，出于性能考虑，它不会每次 `DELETE` 都重新拷贝整个 4096 字节页面来消除空洞。相反，SQLite 把刚释放出来的连续空闲字节（只要长度 ≥ 4 字节）原地改造成一个 **Freeblock**：

- 偏移 `cur..cur+2`（2 字节大端 `u16`）：`next`，指向页内下一个更高偏移的 Freeblock；若为 `0`，表示链表结束。
- 偏移 `cur+2..cur+4`（2 字节大端 `u16`）：`size`，该空闲块的总字节数（包含这 4 字节头部本身，因此必定 `size >= 4`）。

而如果某个空洞只有 1、2 或 3 字节（比如分配一个大 Freeblock 时切剩的尾巴），它连 4 字节头部都放不下，SQLite 就把这些零碎字节累加到页头偏移 `+7` 的 `fragmented_free_bytes` 计数器中。合法页的碎片总数不得超过 60。分配连续空间不足或需要防止碎片超限时，SQLite 可以提前执行页内整理（defragment），无需等到计数大于 60。

### 为什么 SQLite 强制规定“最小 4 字节 Cell 槽位”？

现在你就能一眼看透 SQLite 规范里那条看似古怪的规定了：**哪怕一条编码后的 Cell 实际只有 2 字节或 3 字节（具体能否出现这种大小取决于 Cell 类型；例如单个 NULL 列的表叶记录含两个 Varint 和两个 Record Header 字节，实际 Cell 已占 4 字节，不应把 Record 长度当作整个 Cell 长度），它在 Cell 内容区里也必须至少占据 4 字节的物理槽位！**

原因正在于 Freeblock 头部恰好占 4 字节：
- 如果允许一个 2 字节的 Cell 紧挨着下一条 Cell 存放，当它被删除时，原地留下的 2 字节空洞放不下 4 字节的 `[next: u16][size: u16]`，只能被迫归入 `fragmented_free_bytes`。
- 只要强制 `slot_len = max(encoded_len, 4)`，任何一条记录在被删除时都**保证**能原地转换成一个合法的 Freeblock，不会因为大量删除极短记录而迅速耗尽 60 字节的碎片配额。

更关键的是，如果你在写页面时没有遵守这条 4 字节最小槽位规则，官方 `sqlite3` 在执行 `PRAGMA integrity_check` 时虽然对部分紧凑页宽容，但在原地删除或合并相邻 Freeblock 时可能产生越界覆盖。因此 `mini-sqlite` 严格实现了 `cell_slot_footprint`：

```rust
// src/storage/slotted.rs
/// Physical slot size occupied in the cell content area for an encoded cell.
/// SQLite mandates a minimum 4-byte slot per cell so deleted cells can hold a 4-byte freeblock header.
#[inline]
pub const fn cell_slot_footprint(encoded_len: usize) -> usize {
    if encoded_len < 4 { 4 } else { encoded_len }
}
```

### 反例：不校验 Freeblock 链表会发生什么？

假设有人构造了一个恶意损坏的 `.db` 文件，把某个页面的 `first_freeblock` 设为 `4000`，同时把字节 `4000..4002`（即 `next`）也写成 `4000`，形成一个**自引用环**。如果解析器没有环路防御：

```rust
// 反例（不要这样写）：朴素遍历 Freeblock 链表会导致死循环或切片越界 panic！
let mut cur = first_freeblock as usize;
while cur != 0 {
    let next = u16::from_be_bytes([buf[cur], buf[cur + 1]]) as usize; // 若 cur >= 4095 则 panic!
    cur = next; // 若 next == cur 或形成 A -> B -> A，CPU 100% 永不返回！
}
```

SQLite 规范保证了合法页面的 Freeblock 链表必须按物理偏移**严格单调递增**，且相邻 Freeblock **绝不重叠**（实际上官方 SQLite 还会合并紧邻的 Freeblock，因此甚至 `next > cur + size`）。我们利用这两个数学不变量，加上步数上限 `PAGE_SIZE / 4`（一个 4096 字节的页最多容纳 1024 个互不重叠的 4 字节块），写出既无堆分配又滴水不漏的校验函数：

```rust
// src/storage/slotted.rs
    fn validate_freeblock_chain(&self, mut visit: impl FnMut(usize, usize)) -> Result<()> {
        let mut cur = self.first_freeblock as usize;
        let mut prev_end = self.cell_content_area;
        let mut steps = 0usize;

        while cur != 0 {
            steps += 1;
            if steps > PAGE_SIZE / 4 {
                return Err(Error::Corrupt(format!(
                    "freeblock cycle detected on {}",
                    self.page_id
                )));
            }
            if cur < prev_end || cur + 4 > PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "invalid freeblock offset {cur} on {}",
                    self.page_id
                )));
            }
            let next = u16::from_be_bytes([self.buf[cur], self.buf[cur + 1]]) as usize;
            let size = u16::from_be_bytes([self.buf[cur + 2], self.buf[cur + 3]]) as usize;
            if size < 4 || cur + size > PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "invalid freeblock size {size} at offset {cur} on {}",
                    self.page_id
                )));
            }
            if next != 0 && next < cur + size {
                return Err(Error::Corrupt(format!(
                    "non-monotonic or overlapping freeblock list ({cur}+{size} -> {next}) on {}",
                    self.page_id
                )));
            }
            visit(cur, size);
            prev_end = cur + size;
            cur = next;
        }
        Ok(())
    }
```

这段代码的防御力体现在四个维度：
- **防越界**：`cur < prev_end || cur + 4 > PAGE_SIZE` 确保每个 Freeblock 都落在 `[cell_content_area, PAGE_SIZE - 4]` 之内，读取 `self.buf[cur..cur+4]` 绝对安全。
- **防非法尺寸**：`size < 4 || cur + size > PAGE_SIZE` 杜绝 0 字节空块（会引发原地死循环）和越过页尾的巨型块。
- **防重叠与回指**：`next != 0 && next < cur + size` 强制要求下一个块严格位于当前块之后，从根源上消灭了自引用（`4000 -> 4000`）和双向环（`3900 -> 4000 -> 3900`）。
- **双重保险**：`steps > PAGE_SIZE / 4` 作为防御性上界，保证循环在任何情况下最多迭代 1024 次。

---

## 5.6 写入策略抉择：原地 Freeblock 分配 vs `build_compacted_page()`

读页面时，我们必须兼容官方 `sqlite3` 留下的各种 Freeblock 和碎片；但**轮到我们自己修改页面（插入、更新、删除、分裂、合并）时，是否也要在页内手动维护 Freeblock 链表？**

这是本书最重要的架构权衡之一。让我们把两种方案放到天平上仔细称量：

### 方案 A：官方 SQLite 的原地 Freeblock 分配器

SQLite C 源码 `btree.c` 中的 `allocateSpace()` 和 `dropCell()` 实现了完整的页内堆分配器：
- 插入时遍历 Freeblock 链表（First-Fit），若切剩 1~3 字节则并入 `fragmented_free_bytes`；若找不到合适块则尝试从 `unallocated` 区域切；若仍不够且总碎片可回收，再触发 `defragmentPage()`。
- 删除时把槽位挂回有序 Freeblock 链表，并检查前后是否紧邻其他 Freeblock 以执行合并（coalescing），同时注意若该块正好紧贴 `cell_content_area` 则直接抬高 `cell_content_area`。

这套逻辑在 C 源码里跨越数百行，充满了极易出错的边界条件（例如 `fragmented_free_bytes` 溢出 `u8`、相邻块合并遗漏、`cell_content_area` 指针未回缩等）。

### 方案 B：`mini-sqlite` 的压紧重建（Compacted Page Rebuild）

再看 `mini-sqlite` 的做法：每次修改一个 B-Tree 页面时，我们提取出有序的 Cell 字节切片列表，先用 `cells_fit_in_page()` 精确判定容量，然后调用 `build_compacted_page()` 在栈上分配一个清零的 `[0u8; 4096]`，一次性把所有 Cell 从页尾 `4096` 向上紧密排布，同时把 `first_freeblock = 0`、`fragmented_free_bytes = 0` 写入页头！

```rust
// src/storage/slotted.rs
/// Compute total bytes required on `page_id` to store `cells` (including header + 2B pointers + slots).
pub fn required_page_bytes<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    cells: &[S],
) -> usize {
    let overhead = page_id.btree_header_offset() + page_type.header_size() + cells.len() * 2;
    let payload: usize = cells
        .iter()
        .map(|c| cell_slot_footprint(c.as_ref().len()))
        .sum();
    overhead + payload
}

/// Check whether `cells` fit inside a single 4096-byte page of `(page_id, page_type)`.
#[inline]
pub fn cells_fit_in_page<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    cells: &[S],
) -> bool {
    required_page_bytes(page_id, page_type, cells) <= PAGE_SIZE
}
```

再看 `build_compacted_page()` 的完整实现：

```rust
// src/storage/slotted.rs
/// Pack an ordered slice of encoded cells into a compact, defragmented 4096-byte B-Tree page.
///
/// Preserves bytes `0..100` from `existing_page1_prefix` when building `PageId::ROOT`.
/// Returns `None` if the cells exceed the 4096-byte page capacity (signaling the caller to split).
pub fn build_compacted_page<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    right_most_child: Option<PageId>,
    cells: &[S],
    existing_page1_header: Option<&[u8; 100]>,
) -> Result<Option<PageBuf>> {
    if page_type.is_interior() && right_most_child.is_none() {
        return Err(Error::Corrupt(
            "interior B-Tree page requires right_most_child".into(),
        ));
    }
    if !cells_fit_in_page(page_id, page_type, cells) {
        return Ok(None);
    }

    let mut buf = [0u8; PAGE_SIZE];
    if page_id.is_root_page()
        && let Some(hdr) = existing_page1_header
    {
        buf[..100].copy_from_slice(hdr);
    }

    let base = page_id.btree_header_offset();
    let ptr_base = base + page_type.header_size();
    let mut write_cursor = PAGE_SIZE;

    for (idx, cell) in cells.iter().enumerate() {
        let bytes = cell.as_ref();
        let slot_len = cell_slot_footprint(bytes.len());
        write_cursor -= slot_len;
        buf[write_cursor..write_cursor + bytes.len()].copy_from_slice(bytes);

        let ptr_pos = ptr_base + idx * 2;
        buf[ptr_pos..ptr_pos + 2].copy_from_slice(&(write_cursor as u16).to_be_bytes());
    }

    buf[base] = page_type as u8;
    buf[base + 1..base + 3].copy_from_slice(&0u16.to_be_bytes()); // first_freeblock = 0 (defragmented)
    buf[base + 3..base + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    let content_field = if write_cursor == 65536 {
        0u16
    } else {
        write_cursor as u16
    };
    buf[base + 5..base + 7].copy_from_slice(&content_field.to_be_bytes());
    buf[base + 7] = 0; // fragmented_free_bytes = 0
    if let Some(rmc) = right_most_child {
        buf[base + 8..base + 12].copy_from_slice(&rmc.get().to_be_bytes());
    }

    Ok(Some(buf))
}
```

> **🦀 Rust 惯用法与避坑：为什么 `build_compacted_page` 是工程性价比最高的方案？**
> 1. **复制成本有上界**。当前页大小固定为 4096 字节，重排时要复制的字节数有明确上限。具体耗时取决于缓存、设备和同步方式。
> 2. **零碎片带来更高空间利用率**：页面永远处于最优紧致状态，绝不会因为碎片过多而触发不必要的提前分裂。
> 3. **天然契合 COW / 事务脏页缓冲**：在 WAL 和 Rollback Journal 事务中，修改任何页本来就需要把整页 4096 字节写入 `dirty_pages` 映射并刷入日志，原地修改省不下任何磁盘 I/O。
> 4. **泛型参数 `S: AsRef<[u8]>`**：调用方无论是传入 `&[Vec<u8>]`、`&[Bytes]` 还是 `&[&[u8]]`，都能无缝调用，无需先做一次二次收集拷贝。
> 5. **返回值 `Result<Option<PageBuf>>` 的语义分层**：`Err(...)` 表示编程/结构错误（如内部页漏传 `right_most_child`）；`Ok(None)` 则是一个干净的业务信号——“放不下了，请调用方执行 B-Tree 分裂！”

### 为什么 `Page 1` 需要 `existing_page1_header: Option<&[u8; 100]>`？

注意第 289~293 行：当 `page_id.is_root_page()` 为真时，如果我们只是把 `buf` 初始化为全 0，就会把前 100 字节的 `"SQLite format 3\0"` 文件头彻底抹掉！因此 `build_compacted_page()` 要求调用方传入最新的 100 字节头部切片并将其原样拷贝到 `buf[..100]`。在第 9 章的 `write_compacted_with_page1_guard()` 中，我们会把 `tx.header().encode()` 与 `build_compacted_page()` 绑定在一起，确保任何对 Page 1 的写入永远不会丢失或陈旧化文件头。

---

## 5.7 端到端字节级追踪：亲手构造一个 3-Cell 叶页

光看代码还不够直观，我们来手动演算一下 `src/storage/slotted.rs` 单元测试里的真实样例。

假设我们在 `PageId(2)`（非 Page 1，因此 `base = 0`）上构造一个 `TableLeaf`（`0x0D`，`header_size = 8`），放入三条 Cell：
- `cells[0]` = `[0x04, 0x01, 0x02, 0x08]`，长度 4 字节 → `slot_len = 4`
- `cells[1]` = `[0x05, 0x02, 0x02, 0x09, 0x00]`，长度 5 字节 → `slot_len = 5`
- `cells[2]` = `[0x02, 0x03]`，长度 **2 字节**（小于 4！）→ `slot_len = 4`（后 2 字节自动补 0）

现在追踪 `build_compacted_page()` 的每一步写入：

1. **容量检查**：
   - `overhead = 0 + 8 + 3 * 2 = 14` 字节。
   - `payload = 4 + 5 + 4 = 13` 字节。
   - `required_page_bytes = 27 <= 4096`，可以装下！
2. **倒序填充内容区与正序填充指针数组**（`write_cursor` 初始为 `4096`）：
   - `idx = 0`：`write_cursor = 4096 - 4 = 4092`（`0x0FFC`）。写入 `buf[4092..4096]`；指针 `0x0FFC` 写入 `buf[8..10]`。
   - `idx = 1`：`write_cursor = 4092 - 5 = 4087`（`0x0FF7`）。写入 `buf[4087..4092]`；指针 `0x0FF7` 写入 `buf[10..12]`。
   - `idx = 2`：`write_cursor = 4087 - 4 = 4083`（`0x0FF3`）。写入 `buf[4083..4085]`（`buf[4085..4087]` 保持 `0x00` 填充）；指针 `0x0FF3` 写入 `buf[12..14]`。
3. **填写 8 字节 B-Tree 页头**：
   - `buf[0] = 0x0D`（TableLeaf）
   - `buf[1..3] = [0x00, 0x00]`（`first_freeblock = 0`）
   - `buf[3..5] = [0x00, 0x03]`（`cell_count = 3`）
   - `buf[5..7] = [0x0F, 0xF3]`（`cell_content_area = 4083 = 4096 - 13`）
   - `buf[7] = 0x00`（`fragmented_free_bytes = 0`）

最终这页的十六进制快照呈现出清晰的镜像对称美感：

| 物理字节范围 | 十六进制内容 | 逻辑区域 |
| :--- | :--- | :--- |
| `0x000..0x008` | `0D 00 00 00 03 0F F3 00` | 8B `TableLeaf` 页头 |
| `0x008..0x00E` | `0F FC 0F F7 0F F3` | 3 项 Cell 指针（4092, 4087, 4083） |
| `0x00E..0xFF3` | `00 00 ... 00`（共 4069 字节） | 未分配空闲区（Unallocated Space） |
| `0xFF3..0xFF7` | `02 03 00 00` | `cells[2]`（2B 数据 + 2B 最小槽位填充） |
| `0xFF7..0xFFC` | `05 02 02 09 00` | `cells[1]`（5B 数据） |
| `0xFFC..0x1000` | `04 01 02 08` | `cells[0]`（4B 数据） |

---

## 5.8 单元测试与官方 `sqlite3` 字节互测

我们来看 `src/storage/slotted.rs` 中自带的单元测试，它一次性验证了压紧构造、最小 4 字节槽位填充、零拷贝解析，以及自引用 Freeblock 环路攻击拦截：

```rust
// src/storage/slotted.rs
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slotted_page_build_parse_and_detect_corrupt_freeblock_cycle() {
        let cells: Vec<Vec<u8>> = vec![
            vec![0x04, 0x01, 0x02, 0x08],
            vec![0x05, 0x02, 0x02, 0x09, 0x00],
            vec![0x02, 0x03], // < 4 bytes: must be padded to 4-byte slot!
        ];
        let pid = PageId::new(2).unwrap();
        let page = build_compacted_page(pid, BtreePageType::TableLeaf, None, &cells, None)
            .unwrap()
            .unwrap();

        let view = SlottedPageRef::parse(pid, &page).unwrap();
        assert_eq!(view.page_type(), BtreePageType::TableLeaf);
        assert_eq!(view.cell_count(), 3);
        assert_eq!(view.cell_content_area(), PAGE_SIZE - (4 + 5 + 4));
        assert_eq!(&view.cell_slice_from_offset(0).unwrap()[..4], &cells[0][..]);
        assert_eq!(&view.cell_slice_from_offset(1).unwrap()[..5], &cells[1][..]);
        assert_eq!(&view.cell_slice_from_offset(2).unwrap()[..2], &cells[2][..]);

        // Inject a self-referencing freeblock cycle and verify Corrupt error (no infinite loop!)
        let mut corrupt = page;
        corrupt[1..3].copy_from_slice(&4000u16.to_be_bytes());
        corrupt[4000..4002].copy_from_slice(&4000u16.to_be_bytes()); // points to itself!
        corrupt[4002..4004].copy_from_slice(&8u16.to_be_bytes());
        assert!(matches!(
            SlottedPageRef::parse(pid, &corrupt),
            Err(Error::Corrupt(_))
        ));
    }
}
```

运行测试：

```bash
cargo test storage::slotted::tests
```

> **🔬 动手与 sqlite3 互测：亲眼观察官方 `sqlite3` 生成的 Freeblock 与页头**
> 我们可以用官方 `sqlite3` 创建一张表，插入 5 行后删掉中间 2 行，再用 `od` 直接窥视 Page 2（字节偏移 `4096 = 0x1000`）的 Slotted Page 页头变化：
>
> ```bash
> lab=$(mktemp -d)
> db="$lab/slot_demo.db"
> sqlite3 "$db" "
>   PRAGMA page_size=4096;
>   CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT);
>   INSERT INTO t VALUES (1, printf('%0200d', 1));
>   INSERT INTO t VALUES (2, printf('%0200d', 2));
>   INSERT INTO t VALUES (3, printf('%0200d', 3));
>   INSERT INTO t VALUES (4, printf('%0200d', 4));
>   INSERT INTO t VALUES (5, printf('%0200d', 5));
> "
> # 观察删除前的 Page 2 页头（前 32 字节）
> od -An -v -tx1 -j 4096 -N 32 "$db"
>
> # 删除 id=2 和 id=4，制造页内空洞（Freeblock）
> sqlite3 "$db" "DELETE FROM t WHERE id IN (2, 4);"
> od -An -v -tx1 -j 4096 -N 32 "$db"
> ```
>
> 同一个 Bash 终端中运行两次 od；以下字节为 SQLite 3.55.0 的测量结果。对比它们：
> 1. 删除前：`0d 00 00 00 05 ...`（`first_freeblock = 0`，`cell_count = 5`）。
> 2. 删除后：`first_freeblock` 不再是 `00 00`，而是指向 `id=4` 原来所在的偏移；`cell_count` 降为 `00 03`；而 `cell_content_area` 保持不变！如果你把 `od` 定位到那个 `first_freeblock` 偏移处，还能亲眼看到 `[next_u16][size_u16]` 两个大端 16 位整数串起 `id=4` 与 `id=2` 留下的两个空闲块。
> 3. 再用 `mini-sqlite` 的 `SlottedPageRef::parse()` 解析这个包含真实 Freeblock 链表的 Page 2，它会顺利通过 `validate_freeblock_chain()` 校验并准确读出剩余的 3 条记录。

---

<!-- measured:5 -->

**本机实测**　Page 2 的前 32 字节。先读删除前的两行，再读删除后的两行。

```text
0d 00 00 00 05 0b f5 00 0f 31 0e 62 0d 93 0c c4
0b f5 00 00 00 00 00 00 00 00 00 00 00 00 00 00
0d 0c c4 00 03 0b f5 00 0f 31 0d 93 0b f5 0b f5
0b f5 00 00 00 00 00 00 00 00 00 00 00 00 00 00
```

<!-- end:5 -->

## 5.9 工程权衡、边界陷阱与常见误区

在实现 Slotted Page 时，新手最容易踩到以下四个隐蔽陷阱：

1. **忘记 Page 1 的 100 字节前缀**：
   - 错误症状：在 Page 1 上从偏移 `0` 读取页类型，读到 ASCII `'S'`（`0x53`），立刻报 `unknown B-Tree page type flag 0x53`。
   - 根治方案：所有页头与指针数组计算一律以 `let base = page_id.btree_header_offset();` 为基准。
2. **混淆 `cell_content_area` 的逻辑下界**：
   - 错误症状：把 `cell_content_area == 0` 当成“内容区从字节 0 开始”，导致后续计算 `ptr_array_end > cell_content_area` 误报，或在 64KB 页上计算错误。
   - 根治方案：解析时立刻将 `0` 归一化为 `65536`，写入时将 `65536` 编码回 `0`。
3. **仅靠 `cell_offset < PAGE_SIZE` 放行损坏指针**：
   - 错误症状：如果一个损坏指针指向了 `base + 4`（落在了页头或指针数组内部），只检查 `< PAGE_SIZE` 会放它过关，后续解析出垃圾数据。
   - 根治方案：严格检查 `off >= cell_content_area && off < PAGE_SIZE`，把 Cell 指针死死限制在内容区内。
4. **忽略 `cell_slot_footprint` 导致的容量低估**：
   - 错误症状：在 `cells_fit_in_page()` 中直接对 `c.len()` 求和，却在 `build_compacted_page()` 中按至少 4 字节的槽位填充（不是向上对齐到 4 的倍数），结果在满页边缘发生 `write_cursor` 下溢（underflow）或覆盖指针数组。
   - 根治方案：让 `required_page_bytes()`、`cells_fit_in_page()` 和 `build_compacted_page()` 三处**共同调用**同一个 `cell_slot_footprint()` 函数，彻底消除计算口径分歧。

> **💡 SQLite 内核揭秘：`usable_size` 与页尾保留字节**
> 在完整的 SQLite 规范中，文件头偏移 `20` 处有一个 `reserved_bytes_per_page` 字段（通常用于加密扩展如 SEE 存放每页的 HMAC 校验码或 IV），每页实际可用大小为 `U = page_size - reserved_bytes`。在标准开源 SQLite 中该字段默认为 `0`，因此 `U = 4096`。`mini-sqlite` 在第 2 章解析文件头时已校验 `reserved_bytes == 0`，使本章的 `PAGE_SIZE` 直接等同于 `U`，并在第 6 章的 Overflow 公式中直接沿用这一前提。

---

## 5.10 本章小结与动手练习

本章我们完成了从“孤立 Record 字节流”到“页内有序变长容器”的跨越：
- 理解了 Slotted Page 相向生长（指针数组向下、Cell 内容区向上）如何兼顾 O(log N) 页内二分查找与变长记录存储。
- 掌握了 8 字节叶页头、12 字节内部页头以及 Page 1 偏移 100 字节的精确二进制布局。
- 实现了零拷贝安全视图 `SlottedPageRef<'a>`，通过四道不变量校验与单调递增 Freeblock 链表守卫抵御损坏文件攻击。
- 权衡并实现了零碎片压紧构造器 `build_compacted_page()`，并严格落实了 SQLite 的 4 字节最小槽位规范。

**本章对应教学标签：`ch5`**。

### 动手练习

1. **边界破坏测试（单测扩展）**：
   在 `src/storage/slotted.rs` 的 `tests` 模块中补充三个负向测试，分别验证 `SlottedPageRef::parse()` 能正确返回 `Err(Error::Corrupt(_))` 而不发生 `panic`：
   - 两个 Freeblock 相互交叉重叠（例如块 A 位于 `4000`、大小 `20`，块 B 位于 `4010`、大小 `12`）；
   - 某条 Cell 指针指向了 `cell_content_area - 1`；
   - 一个 `TableInterior` (`0x05`) 页面的 `right_most_child` 字节被篡改为全 0。
2. **Page 1 精确满载测试**：
   编写一个测试，在 `PageId::ROOT`（`Page 1`）上构造一个刚好占满 `3988` 字节（100B 文件头 + 8B 叶页头 + 2B 指针 + 3986B Cell，共 4096B）的单 Cell 页面，验证 `cells_fit_in_page()` 返回 `true` 且前 100 字节文件头完好无损；再把该 Cell 增加 1 字节，验证 `build_compacted_page()` 返回 `Ok(None)`。
3. **计算页内碎片率统计函数**：
   为 `SlottedPageRef<'a>` 添加一个只读诊断方法 `pub fn free_bytes_summary(&self) -> (usize, usize, usize)`，分别返回 `(未分配连续空闲区字节数, Freeblock 链表总字节数, fragmented_free_bytes)`。在上面的 `sqlite3` 删除实验文件上运行它，核对三者之和加上页头、指针数组与有效 Cell 长度是否正好等于 `4096`。
4. **思考题：如果单条 Cell 超出页内实际容量怎么办？**
   仔细观察 `cells_fit_in_page()`：哪怕一个页里只放 1 条记录，扣除 8 字节叶页头和 2 字节 Cell 指针，普通叶页对单个 Cell 的空间上限为 `4086` 字节（Page 1 为 `3986` 字节）；实际 Record 本地载荷还受 Cell 自身头部和第 6 章阈值约束。当用户执行 `INSERT INTO articles VALUES (1, '<10KB 长文章>')` 时，Slotted Page 本身已经无能为力。这正是我们下一章要解决的问题——**Overflow Page（溢出页链）**！

### 为什么还要核对页内空间

一条空闲块链即使按偏移递增，也可能穿过仍在使用的记录。第 5 章先验证指针和链表边界。完整引擎在 `integrity_check` 遍历四种树页时取得每个 Cell 的编码长度，按至少 4 字节计算实际占用，再和空闲块一起按物理偏移排序。这样，两个区间只要重叠，就会在扫描时被发现。槽位数组与内容区之间的未分配空间不计入碎片，内容区内未占用的字节总数必须与页头一致且不超过 60。

## 阶段源码实验

在干净的学习副本内切换到 `ch5`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch5
cargo test --offline --locked --test chapter_05
cargo test --offline --locked
```

下面是 `ch5` 中的 `tests/chapter_05.rs` 全文。

```rust
use mini_sqlite::{
    storage::{BtreePageType, MemoryStorage, PageReader, Pager, SlottedPageRef},
    types::PageId,
};
use std::sync::Arc;
#[test]
fn empty_root() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let b = p.read_page(PageId::ROOT).unwrap();
    let view = SlottedPageRef::parse(PageId::ROOT, &b).unwrap();
    assert_eq!(view.page_type(), BtreePageType::TableLeaf);
    assert_eq!(view.cell_count(), 0);
}

#[test]
fn page_one_capacity_excludes_database_header() {
    use mini_sqlite::storage::slotted::cells_fit_in_page;
    let cells = [vec![1; 4000]];
    assert!(!cells_fit_in_page(
        PageId::ROOT,
        BtreePageType::TableLeaf,
        &cells
    ));
    assert!(cells_fit_in_page(
        PageId::new(2).unwrap(),
        BtreePageType::TableLeaf,
        &cells
    ));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
