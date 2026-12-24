# 第 2 章：100 字节文件头与类型安全不变量

## 2.1 本章要解决的实际问题

从磁盘读出的字节数组 `[u8; 100]` 没有任何语义。如果我们随手把页号、行号和文件偏移都声明成 `u32`，编译器会完全放行各种致命的参数错位。本章我们要解析 SQLite 3 的 **100 字节数据库文件头**，同时通过一个经典的 **三层递进重构**，让 Rust 的类型系统替我们守住数据库最基础的页号不变量。

[[DIAGRAM:page1_header]]

## 2.2 三层递进：为什么 `PageId` 要这样设计？

### 第一层：朴素的 `u32` 会引发什么灾难？

```rust
fn read_page(page_id: u32) -> Result<PageBuf> { /* ... */ }
let page_id = 5_u32;
let row_id = 10_u32;
let offset = 4096_u32;
read_page(row_id)?;  // 编译器毫无察觉！
read_page(offset)?;  // 直接越界读取 16MB 之外！
```

三个业务含义完全不同的整数在编译器眼里都是 `u32`。在几千行存储引擎代码里，一次随手的参数对调就可能悄无声息地写坏磁盘页。

### 第二层：引入 Newtype 类型隔离

```rust
pub struct PageId(u32);
pub struct RowId(i64);
```

此时若把 `RowId` 或 `u64` 偏移传给 `read_page(PageId)`，编译期立刻报错拦截，零运行时开销。

### 第三层：私有字段 + `NonZeroU32` 守护“页号从 1 开始”

SQLite 的有效页号从 `1` 开始，磁盘格式中的 `0` 表示“空页指针”（例如空 Freelist 链表头）。如果写成 `pub struct PageId(pub u32)`，调用方仍能构造 `PageId(0)`。在 `src/types/page_id.rs` 中，我们进一步收紧为：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(NonZeroU32);

impl PageId {
    pub const ROOT: Self = Self(NonZeroU32::MIN);

    #[inline]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    #[inline]
    pub const fn file_offset(self, page_size: usize) -> u64 {
        (self.0.get() as u64 - 1) * (page_size as u64)
    }

    #[inline]
    pub const fn btree_header_offset(self) -> usize {
        if self.is_root_page() { 100 } else { 0 }
    }
}
```

> **🦀 Rust 惯用法与避坑：把“空指针”留在解析边界**
> `Option<PageId>` 在 Rust 内存布局中触发空指针优化（Niche Optimization），大小依然只有 **4 字节**！在文件头里读取 `first_freelist_trunk` 时，`0` 在解析边界立即转换为 `None`，非零值转换为 `Some(PageId)`。内部所有核心函数从此彻底告别 `if page_id == 0` 的重复防御。

## 2.3 解析 100 字节文件头与 `UnsupportedFeature` 守卫

`DatabaseHeader::parse` 严格校验 `"SQLite format 3\0"` 魔数、大端 `page_size`（注意 SQLite 规定 raw 值 `1` 表示 `65536` 字节！）、Payload 比例三元组 `(64, 32, 32)` 以及保留字节 `72..92` 全为 0。随后调用 `validate_supported()`：遇到 `8192` 页大小、`UTF-16` 编码或 `auto_vacuum` 库时，明确返回 `Error::UnsupportedFeature`。

| 字节偏移 | 长度 | 字段含义 | `mini-sqlite` 支持值 |
| :--- | :--- | :--- | :--- |
| `0..16` | 16B | 文件魔数 `"SQLite format 3\0"` | 精确匹配 |
| `16..18` | 2B | 页大小（大端；`1` 表示 `65536`） | `4096` |
| `20` | 1B | 每页末尾保留字节 `reserved_space` | `0` |
| `24..28` | 4B | `change_counter` 文件变更计数器 | 每次提交递增 |
| `28..32` | 4B | `db_size_pages` 数据库总页数 | 与物理文件长度校验 |
| `32..40` | 8B | Freelist 首 Trunk 页号与总空闲页数 | `Option<PageId>` + `u32` |
| `44..48` | 4B | `schema_format` | `0` 或 `4` |
| `56..60` | 4B | `text_encoding` | `1`（UTF-8） |

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo run -- demo.db ".dbinfo"`，对照官方 `sqlite3 demo.db "PRAGMA page_size; PRAGMA page_count; PRAGMA encoding;"`，每一项字段完全吻合。本章对应 Git Tag：`ch02-header-types`。
