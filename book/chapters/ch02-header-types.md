# 第 2 章：100 字节文件头与类型安全不变量

> **运行版本**　章末独立实验使用 `ch2`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

上一章我们像用放大镜一样观察了一个真正的 SQLite 文件。现在开始编写读文件的真正程序。我们的目标不是把十六进制打印得更漂亮，而是把散落于字节中的事实提炼成可以被编译器检查、可以被测试证明的类型。

这一步看起来很小，却决定了整本书后续的代码风格。没有可靠的页号、行号和文件头，B-Tree 即使写得再聪明，也不能知道应该在哪里寻找一条记录。没有清晰的错误类型，从底层传来的任意故障都会变成一个含糊的 “打开失败”。

本章结束时，我们希望读者能亲手验证以下四件事：

- 一页只有一个经过检查的 1-based 物理页号，盘上的空指针不混入正常的页号运算。
- 页号与 SQL 表的 rowid 不能无意间互换。
- 100 字节文件头在内存中拥有独立的结构，读写使用大端显式编解码。
- 合法但尚不支持的 SQLite 文件与已知损坏文件得到不同错误，并且两者都不会被擅自“修好”。

## 2.1 先在盘上找到事实：与第一百个字节的约定

SQLite 第一个物理页既包括整个文件的数据库头，也包括 sqlite_schema 的表树根节点。后续所有页不再重复这个数据库头。物理页的编号与文件偏移之间是一条简单但不能写错的公式：

`offset = (page_id - 1) * page_size`。

以 4096 字节页为例，Page 1 的 offset 是 0，Page 2 是 4096，Page 3 是 8192；不是 Page 1 从 4096 开始。SQLite B-Tree 页内部还包含相对于当前物理页的起始偏移，它既不是全文件偏移也不是记录主键。我们可以在纸上画出四种坐标：

| 业务含义 | 示例 | 原点 | 用于什么 |
| --- | --- | --- | --- |
| 物理页号 | 2 | 1 | 定位文件中的块 |
| 全文件字节偏移 | 4096 | 0 | read_at / write_at |
| 页内字节偏移 | 100 | 0 | 找到页头、槽指针、Cell |
| 表的 rowid | -7 | 有符号整数 | 表树搜索、行身份 |

再注意第一物理页上的特殊坐标：虽然 B-Tree 页头从字节 100 开始，但它本身并没有一个新的相对坐标系；存储在页头的指针依旧以本页的字节 0 为基准。后面的槽页实现如果一律把所有指针加上 100，就会读错。

[[DIAGRAM:page1_header]]

这一章把 page_size 的数学定义和当前软件支持范围分开。官方文件格式支持 512 到 65536 的二次幂页大小；为了使后续 `PageBuf = [u8; 4096]` 的管理、页分裂与故障注入可重现，本书实现仅支持 4096。一个正常的 8192 字节页文件并没有损坏，只是超出了我们的支持范围。这一点会贯穿整个工程：不支持不等于坏掉。

### 动手：创建一份最小的外部样本

切换到 `ch24` 后在学习副本的根目录执行本实验。我们使用临时目录，不在已有数据库上实验。

```bash
d=$(mktemp -d)
sqlite3 "$d/header.db" \
  "PRAGMA page_size=4096; CREATE TABLE t(x INTEGER);"
sqlite3 "$d/header.db" \
  "PRAGMA page_size; PRAGMA page_count; PRAGMA encoding;"
cargo run --offline --locked -- "$d/header.db" ".dbinfo"
cargo run --offline --locked -- "$d/header.db" ".hex 1 112"
```

<!-- measured:2 -->

**本机实测**　上面三个 PRAGMA 的输出，以及 Rust 从文件头解出的字段。

```text
4096
2
UTF-8
database page size:  4096
write format:        1
read format:         1
reserved bytes:      0
file change counter: 1
database page count: 2
freelist page count: 0
schema cookie:       1
schema format:       4
text encoding:       1 (utf8)
sqlite version:      3055000
```

<!-- end:2 -->

官方程序的三个 PRAGMA 输出应是 4096、2 和 UTF-8。文件头中第 16、17 个字节（十六进制偏移 0x10 和 0x11）应该依次是 0x10、0x00。这不是 16，也不是 0x0010，而是 4096 的大端表示。字节 100 即十六进制偏移 0x64，对当前样本通常是 `0d`，代表 Table Leaf B-Tree。版本号、变更计数器和 Schema Cookie 具体值与样本生成方式、SQLite 版本相关，不能把某台机器输出的版本号写成一个永恒的断言。

读者现在已经知道正常文件在哪里说出它的页大小，因此不必相信我们的实现就能验证它。

## 2.2 第一层重构：不能让所有整数都是 u32

先试着写一个最朴素的函数签名：

```rust
fn page_offset(page: u32, page_size: u32) -> u64 {
    (u64::from(page) - 1) * u64::from(page_size)
}
```

它可以编译，正常页号也给出正确值。但假设新接手的开发者把一个叫 row 的 `u32` 参数传入，这个函数会欣然计算另一个不相干的地址。若页号是 0，调试构建可能因为无符号减法下溢直接 panic；若使用未开启溢出检查的优化构建，意义更坏：减法可能回绕到一个巨大整数。数据文件恰恰是最不应该让地址意义随优化等级变化的地方。

我们可以在每次调用之前写一次 `assert!(page != 0)`，还可以在每个存储操作中写大量重复的转换，这些都只能解一道局部题。设计好的类型使错误的程序不容易表达，而不是让每个调用者都记得同一条隐蔽规定。

新类型（newtype）使用真正的 struct，不是 `type PageId = u32`。后者是类型别名，编译器仍然认为它就是普通 u32，不能阻止页号与长度混用。下面的最小范例可以保存为 `/tmp/page_newtype.rs`，单独用 rustc 运行，观察编译期约束。

```rust
#[derive(Clone, Copy)]
struct PageId(u32);

#[derive(Clone, Copy)]
struct RowId(i64);

fn offset(page: PageId, size: u64) -> u64 {
    (u64::from(page.0) - 1) * size
}

fn main() {
    assert_eq!(offset(PageId(2), 4096), 4096);
    let row = RowId(9);
    println!("row={}", row.0);
    // 取消下一行注释，rustc 会报告参数类型不匹配。
    // let _ = offset(row, 4096);
}
```

这是一段教学用的独立示例，真实类型还要做到无法构造 PageId(0)。Rust 的 `NonZeroU32` 正好表达这样的非零整数；我们把内部值设为私有，让构造函数成为所有外部调用的入口。

## 2.3 把空指针留在边界：PageId

在一个普通磁盘格式中，不一定需要为空页指针单独存储一个标志位。比如 Freelist 没有头节点时使用数字 0。我们当然可以让整个引擎内部都到处传 0，再由每个函数重复识别。但是这会使每一处页读取都承担空指针风险。我们让“没有”用 `None` 表示，让“有”用 `Some(PageId)` 表示。一个正常的 PageId 永远不为 0。


以下代码取自 `src/types/page_id.rs`（当前配套源码节选）：

```rust
use std::fmt;
use std::num::NonZeroU32;

use crate::error::{Error, Result};

/// SQLite 1-based physical page number.
///
/// Wrapping `NonZeroU32` guarantees at compile time that `PageId(0)` cannot exist.
/// Zero values in the on-disk format (representing null page pointers) are converted
/// into `Option<PageId>::None` at the binary parsing boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(NonZeroU32);

impl PageId {
    /// Page 1 always holds the 100-byte database header followed by the root of `sqlite_schema`.
    pub const ROOT: Self = Self(NonZeroU32::MIN);

    #[inline]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    #[inline]
    pub fn try_from_u32(raw: u32, context: &str) -> Result<Self> {
        Self::new(raw).ok_or_else(|| {
            Error::Corrupt(format!("unexpected zero PageId while reading {context}"))
        })
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    #[inline]
    pub const fn is_root_page(self) -> bool {
        self.0.get() == 1
    }

    /// Byte offset where this page starts inside the main `.db` file.
    #[inline]
    pub const fn file_offset(self, page_size: usize) -> u64 {
        (self.0.get() as u64 - 1) * (page_size as u64)
    }

    /// Byte offset of the B-Tree page header within this 4096-byte page buffer.
    /// Page 1 reserves bytes `0..100` for the SQLite file header.
    #[inline]
    pub const fn btree_header_offset(self) -> usize {
        if self.is_root_page() { 100 } else { 0 }
    }

    #[inline]
    pub fn from_be_bytes_opt(bytes: [u8; 4]) -> Option<Self> {
        Self::new(u32::from_be_bytes(bytes))
    }

    #[inline]
    pub fn opt_to_be_bytes(page: Option<Self>) -> [u8; 4] {
        page.map_or(0u32, Self::get).to_be_bytes()
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Page({})", self.0.get())
    }
}
```


这个模块实现的不是通用数据库文件验证器。new 只能证明数字非零，它无法证明该页存在于当前文件。稍后 `PageReader` 会使用页数上界验证是否可读。这是类型设计中很重要的一条边界：局部不变量在构造函数中完成，依赖实时数据库状态的不变量在操作边界完成。

我们为同一数字提供两种进入方式，因为零的正确解释由语义决定。解析可空的磁盘页指针时调用 `PageId::new` 或 `from_be_bytes_opt`，这样 0 成为 None；解析必须存在的 B-Tree child pointer 时调用 `try_from_u32(raw, context)`，零变成包含上下文的 Corrupt。绝不能把第二种情况偷偷解释成根页或者忽略那个子节点。对应的编码方法 `opt_to_be_bytes` 再将 None 变成四个 0。

示例调用中的 `PageId::ROOT` 代表物理 Page 1，不是“每张表的根”。后续表根页可能是 2 或更大的页号，不能把 `is_root_page()` 用作判断任意一棵树当前是否位于根节点的谓词；它仅判断文件中特殊的 Page 1。这样名称有一点不直观，我们在本书特意说明，以免后面误用。

> **🦀 Rust 惯用法：类型大小不等于磁盘编解码**
> Rust 对 `NonZeroU32` 具有 niche 优化，`Option<NonZeroU32>` 可以利用 0 表示 None，而不增加一个单独判别字段。即使某个新类型的内存布局经过优化，也不代表它可以直接写到磁盘。盘上固定的长度与大端字节序只由 to_be_bytes/from_be_bytes 来保证；不要把任意 Rust struct 做 transmute 后写入文件。

### 宽整数及乘法

计算 4096 * 页号时，先扩大整数宽度再乘，而不是在 u32 中乘后再扩大。后者会在约 4 GiB 边界以外丢掉高位；SQLite 文件的物理地址理论上大于该范围。以合法最大非零 u32 页号计算最后一页起始地址为例，乘积约为 16 TiB，仍在 u64 范围内。当前 mini-sqlite 固定页大小 4096，因此 `file_offset` 在这个输入合同下安全。若未来将其变为接受任意 usize 大小的工具函数，需检查乘法溢出；不能将现有函数公开合同理解为对所有 usize 都有保证。

## 2.4 RowId：另一个坐标系，另一组规则

RowId 是表树逻辑键，不是物理地址。SQLite 的 rowid 为 64 位有符号整数，允许负值和零；不要把 PageId 非零约束机械地复制过来。


以下代码取自 `src/types/row_id.rs`（当前配套源码节选）：

```rust
use std::fmt;

/// SQLite signed 64-bit table B-Tree row identifier (`rowid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId(pub i64);

impl RowId {
    pub const FIRST: Self = Self(1);

    #[inline]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn get(self) -> i64 {
        self.0
    }

    #[inline]
    pub fn next_after(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for RowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
```


`RowId::FIRST` 为 1，因为一般的自动分配场景从正数开始，但用户显式写出的 rowid 可以为零或负数。next_after 使用 checked_add 而不让最大值回绕。第 9 章开始，行分配策略会利用这个 API；真正的 SQLite 在最大 rowid 后还有寻找其它可用正数的规则，本教学实现不声称已经全面重现该分配器。

RowId 派生的 Ord 使用有符号比较，这一点对于后面 B-Tree 的路由至关重要。若把磁盘上解码出的 varint 直接当 u64 排序，则 -1 会排在普通正数之后，树的路径搜索就会漏行。磁盘字节是编码，运行时类型才决定比较语义。

## 2.5 Value：存储类与声明类型不是同一件事

到这里我们还没有 SQL Parser，但已经能够确定值的最小表示。SQLite 的五种存储类 NULL、INTEGER、REAL、TEXT、BLOB 分别对应 Rust 的枚举分支。列的声明类型和 Affinity 是后续 SQL 层负责的事情；一个 TEXT 类型列可以接受长度不同的字符串，甚至在特定亲和性规则下存储来自数字的转换结果。因此不能在磁盘 Record 解码时仅凭列类型决定读取几个字节。


以下代码取自 `src/types/value.rs`（当前配套源码节选）：

```rust
use std::fmt;

use bytes::Bytes;

/// SQLite fundamental storage classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

/// Dynamic runtime value matching SQLite's five storage classes.
///
/// Note: SQL comparison semantics (three-valued NULL logic, column type affinity,
/// and exact `i64` vs `f64` cross-type ordering) are intentionally NOT implemented via
/// Rust's `PartialEq` or `Ord` traits; see `crate::sql::comparison`.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Bytes),
}

impl Value {
    /// Construct a `Value::Real`, normalizing `NaN` to `Value::Null` per SQLite rules.
    #[inline]
    pub fn from_f64(v: f64) -> Self {
        if v.is_nan() {
            Self::Null
        } else {
            // The sign bit of zero affects NUMERIC/INTEGER storage affinity.
            // SQL comparison and text formatting still treat ±0 as equal.
            Self::Real(v)
        }
    }

    #[inline]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Integer(_) => DataType::Integer,
            Self::Real(_) => DataType::Real,
            Self::Text(_) => DataType::Text,
            Self::Blob(_) => DataType::Blob,
        }
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Exact structural representation check used only by unit tests / physical codecs
    /// (for instance, verifying `Null` vs `Null` round-trips in `Record` decoding).
    pub fn bit_identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Real(a), Self::Real(b)) => a.to_bits() == b.to_bits(),
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Blob(a), Self::Blob(b)) => a == b,
            _ => false,
        }
    }

    /// Format value in `sqlite3 -list -nullvalue NULL` compatible text representation.
    pub fn format_sqlite_text(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => super::real_text::format_real(*f),
            Self::Text(s) => s.clone(),
            Self::Blob(b) => {
                let mut out = String::with_capacity(b.len() * 2 + 3);
                out.push_str("X'");
                for byte in b.iter() {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "{byte:02X}");
                }
                out.push('\'');
                out
            }
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_sqlite_text())
    }
}
```


`Value::from_f64` 将 NaN 归一为 NULL，但保留负零符号位。对盘上浮点数据解码时也会走这个函数。负零与正零数值上相等，却可能在 NUMERIC/INTEGER 存储亲和性上产生不同存储类；SQLite 将负零 REAL 保持为 REAL，而正零可以转成 INTEGER 0。bit_identical 比较物理表示的位模式，不能代替 SQL 等号。NaN 被规范化为 NULL，所以不保证任意 IEEE-754 NaN payload 原样往返。

`bit_identical` 和 SQL 中的等号是两个不同的合同。两个 NULL 在 codec 的 round-trip 测试里确实应该被视为相同表示；然而在 SQL 中 `NULL = NULL` 返回未知（NULL），不会在 WHERE 中被当作真。再如 INTEGER 1 与 REAL 1.0 的表示不同，但在数值比较中可能相等。我们不对 Value 直接 derive PartialEq/Eq/Ord，这是为了让使用者必须选择适合场景的比较器。第 13 章会构建三值逻辑和数值语义。

TEXT 使用拥有所有权的 String，BLOB 使用 bytes::Bytes。前者必须为有效 UTF-8；后者允许 `00 ff` 之类任何字节。不能用 String 存储任意 BLOB，也不能以是否含 NUL 判断文本是否完整。我们的记录格式以字节长度提供边界，不依赖 C 风格终止符。

### 物理检查与 SQL 检查的分层

为了帮助读者在排查错误时快速归因，可以考虑同一个输入经过三个层次：

| 层 | 问题 | 示例 |
| --- | --- | --- |
| 文件格式 | 页是合法的数据吗？ | Record 中出现保留 serial type 10 |
| 值表示 | 字节表示怎样的运行时值？ | 0xFE 解成整数 -2 |
| SQL 语义 | 这些值如何比较或转换？ | INTEGER 1 与 TEXT "01" 的比较 |

如果第一层出错，返回 Corrupt；第二层出错，记录的解码必须失败；第三层的行为取决于列与表达式亲和性。SQL 比较规则再复杂也不能修改物理值的解码方式。

## 2.6 文件头字段：不要用 repr(C) 读取数据库

磁盘布局是 SQLite 约定的协议，而 Rust struct 布局是编译目标与表示约定决定的内存结构。就算我们对字段施加 repr(C)，也可能遇到对齐填充、端序、Option 布局、bool 与枚举判别值问题。把 &[u8] 指针强制解释成 &DatabaseHeader 更是危险：引用要求满足对齐、有效值和生命周期约束；而外部文件是完全不可信的随机字节。

因而这里选择笨办法：按固定偏移逐一读取。SQLite 3 文件头的所有 16/32 位整数都使用大端。100 字节文件头表格是我们的实现合同，而非 Rust 结构的内存映射。

| 盘上偏移（十进制） | 大小 | 字段 | 实现读取与校验 |
| --- | --- | --- | --- |
| 0–15 | 16 | Magic | 精确字节串 SQLite format 3\0 |
| 16–17 | 2 | page_size | u16 大端，1 特指 65536 |
| 18 | 1 | write_version | 仅识别 1、2 |
| 19 | 1 | read_version | 仅识别 1、2 |
| 20 | 1 | reserved_space | 本实现仅接受 0 |
| 21 | 1 | max payload fraction | 64 |
| 22 | 1 | min payload fraction | 32 |
| 23 | 1 | leaf payload fraction | 32 |
| 24–27 | 4 | change_counter | 文件变更计数 |
| 28–31 | 4 | db_size_pages | 主数据库页数提示 |
| 32–35 | 4 | first_freelist_trunk | Option<PageId> |
| 36–39 | 4 | total_freelist_pages | Freelist 总页数 |
| 40–43 | 4 | schema_cookie | Schema 变化标记 |
| 44–47 | 4 | schema_format | 0 或 4 |
| 48–51 | 4 | default_cache_size | 原样解析 |
| 52–55 | 4 | largest_root_btree_page | auto-vacuum 指示，须为 0 |
| 56–59 | 4 | text_encoding | 0 当作 UTF-8；1 为 UTF-8 |
| 60–63 | 4 | user_version | 应用自定义版本 |
| 64–67 | 4 | incremental_vacuum_mode | 须为 0 |
| 68–71 | 4 | application_id | 应用标记 |
| 72–91 | 20 | reserved | 全部为 0 |
| 92–95 | 4 | version_valid_for | 与 change_counter 对照 |
| 96–99 | 4 | sqlite_version_number | SQLite 整数版本编号 |

读到 `write_version=2` 并不代表本程序能读取官方 SQLite 尚未 checkpoint 的 WAL。文件头和外部日志的兼容性是两个不同层级。第 3 章的 FileStorage 会拒绝带有外部官方 WAL、SHM 或热日志的数据库。读取以后的 `prepare_for_sqlite3` 也需要完成正确的交接，而不能仅改文件头的两个字节。允许识别一个版本码与实现它对应的跨进程协议之间，还有整整几章需要完成。

SQLite 规范中，头部的页数值只有在非零且 change counter 与 version-valid-for 相等时才可靠；否则使用实际文件长度推导。当前 Pager 通过 `has_valid_db_size()` 同时处理缺失和过时页数；仅在声明有效而超过实际页数时报告损坏。WAL 恢复仍需在提交视图内验证逻辑大小，见第 22–23 章。

## 2.7 建立有默认值的 DatabaseHeader

先确定常量、Encoding 枚举和结构体，然后提供一个可预测的初始头部：

以下代码取自 `src/format/header.rs`（当前配套源码节选）：

```rust
use crate::error::{Error, Result};
use crate::types::PageId;

pub const HEADER_SIZE: usize = 100;
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
pub const SUPPORTED_PAGE_SIZE: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8 = 1,
    Utf16Le = 2,
    Utf16Be = 3,
}

impl TextEncoding {
    pub fn from_raw(raw: u32) -> Result<Self> {
        match raw {
            // A brand-new uninitialized header may temporarily have 0 before first write; treat 1 as UTF-8.
            0 | 1 => Ok(Self::Utf8),
            2 => Ok(Self::Utf16Le),
            3 => Ok(Self::Utf16Be),
            other => Err(Error::Corrupt(format!(
                "invalid text encoding code {other}"
            ))),
        }
    }
}

/// Parsed representation of the 100-byte SQLite 3 database file header on Page 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseHeader {
    pub page_size: u32,
    pub write_version: u8,
    pub read_version: u8,
    pub reserved_space: u8,
    pub change_counter: u32,
    pub db_size_pages: u32,
    pub first_freelist_trunk: Option<PageId>,
    pub total_freelist_pages: u32,
    pub schema_cookie: u32,
    pub schema_format: u32,
    pub default_cache_size: u32,
    pub largest_root_btree_page: u32,
    pub text_encoding: TextEncoding,
    pub user_version: u32,
    pub incremental_vacuum_mode: u32,
    pub application_id: u32,
    pub version_valid_for: u32,
    pub sqlite_version_number: u32,
}

impl DatabaseHeader {
    /// SQLite trusts the stored page count only when it is nonzero and its
    /// version-valid-for field equals the file change counter.
    pub fn has_valid_db_size(&self) -> bool {
        self.db_size_pages != 0 && self.version_valid_for == self.change_counter
    }

    pub fn new_default(db_size_pages: u32) -> Self {
        Self {
            page_size: SUPPORTED_PAGE_SIZE,
            write_version: 1,
            read_version: 1,
            reserved_space: 0,
            change_counter: 1,
            db_size_pages,
            first_freelist_trunk: None,
            total_freelist_pages: 0,
            schema_cookie: 0,
            schema_format: 4,
            default_cache_size: 0,
            largest_root_btree_page: 0,
            text_encoding: TextEncoding::Utf8,
            user_version: 0,
            incremental_vacuum_mode: 0,
            application_id: 0,
            version_valid_for: 1,
            sqlite_version_number: 3_055_000,
        }
    }

```


代码中写入的 `sqlite_version_number` 是目标格式对应的常量；它不是运行时向某个 libsqlite3 查询得到的实测版本，更不表示我们的引擎实现了该版本全部功能。原版 SQLite 的版本编号规则可用 3_055_000 表示 3.55.0，这个字段主要用于数据库文件头。真实运行的 SQLite CLI 版本可以通过 `sqlite3 --version` 确认。

构造默认值时，页数取参数，而不是硬编码。Pager 创建新库时使用 1 页，后续页扩容和收缩会调整这个字段。在一个真实数据库文件中，文件头只是第一物理页的局部；new_default 生成结构体并不创建完整文件。文件是否可由官方 sqlite3 打开，还需要在字节 100 初始化有效的 B-Tree 页头和同步文件长度。

这也解释了为什么 DatabaseHeader::new_default 不会依赖 FileStorage：保持格式层为纯数据算法，才能让我们对一个 100 字节内存数组做毫秒级的测试，而不是每次改变一个验证条件就写一份临时文件。

## 2.8 安全解码：先建立切片边界，再读取字段

下面是配套实现的完整 parse。留意函数开始的两个守卫，它们保证后面的固定索引都位于输入之内。

以下代码取自 `src/format/header.rs`（当前配套源码节选）：

```rust
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < HEADER_SIZE {
            return Err(Error::Corrupt(format!(
                "database header truncated: expected at least {HEADER_SIZE} bytes, got {}",
                buf.len()
            )));
        }
        if &buf[0..16] != SQLITE_MAGIC {
            return Err(Error::Corrupt(
                "invalid SQLite magic header (expected 'SQLite format 3\\0')".into(),
            ));
        }

        let raw_page_size = u16::from_be_bytes([buf[16], buf[17]]);
        let page_size = if raw_page_size == 1 {
            65536
        } else {
            raw_page_size as u32
        };

        if !page_size.is_power_of_two() || !(512..=65536).contains(&page_size) {
            return Err(Error::Corrupt(format!(
                "invalid SQLite page size: {page_size}"
            )));
        }

        let write_version = buf[18];
        let read_version = buf[19];
        let reserved_space = buf[20];
        let max_frac = buf[21];
        let min_frac = buf[22];
        let leaf_frac = buf[23];
        if (max_frac, min_frac, leaf_frac) != (64, 32, 32) {
            return Err(Error::Corrupt(format!(
                "invalid payload fraction bytes ({max_frac}, {min_frac}, {leaf_frac}); SQLite requires (64, 32, 32)"
            )));
        }

        if buf[72..92].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt(
                "reserved header bytes 72..92 must all be zero".into(),
            ));
        }

        let read_u32 = |offset: usize| -> u32 {
            u32::from_be_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ])
        };

        let header = Self {
            page_size,
            write_version,
            read_version,
            reserved_space,
            change_counter: read_u32(24),
            db_size_pages: read_u32(28),
            first_freelist_trunk: PageId::new(read_u32(32)),
            total_freelist_pages: read_u32(36),
            schema_cookie: read_u32(40),
            schema_format: read_u32(44),
            default_cache_size: read_u32(48),
            largest_root_btree_page: read_u32(52),
            text_encoding: TextEncoding::from_raw(read_u32(56))?,
            user_version: read_u32(60),
            incremental_vacuum_mode: read_u32(64),
            application_id: read_u32(68),
            version_valid_for: read_u32(92),
            sqlite_version_number: read_u32(96),
        };

        header.validate_supported()?;
        Ok(header)
    }

```


最前面检查 buf.len 至少为 100，而不是必须恰好为 100，使调用者既可传入文件头，也可传入更长的 PageBuf。我们不会读取完整页的后 3996 字节。读取固定偏移也不需要维护一个复杂的游标，因为文件头不是可变长的 TLV 格式。

魔数检查通过后，有效的页大小还必须满足二次幂范围。值 1 要先解释为 65536，才检查范围。反例：若直接把原始 u16 转为 usize，1 会被误判为不合法；若把真实 65536 强制 cast 为 u16 写回，就得到 0。正确的 decode/encode 必须相互理解这个特殊标记。

`header.validate_supported` 在 parse 的末尾调用，意味着这个公开 API 返回的是“已被当前引擎支持的头部”，而不是完整的通用 SQLite 头部抽象。将来如果编写能显示所有 SQLite 文件信息、但不能修改的工具，可进一步拆成 parse_raw 与 validate_supported；当前教学代码保留单一入口。

## 2.9 明确失败，不要猜测格式


以下代码取自 `src/format/header.rs`（当前配套源码节选）：

```rust
    /// Enforce Level-2 compatibility boundaries, distinguishing `UnsupportedFeature` from `Corrupt`.
    pub fn validate_supported(&self) -> Result<()> {
        if self.page_size != SUPPORTED_PAGE_SIZE {
            return Err(Error::UnsupportedFeature(format!(
                "page size {} is not supported (mini-sqlite requires 4096-byte pages)",
                self.page_size
            )));
        }
        if self.reserved_space != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "non-zero page reserved space ({}) is not supported",
                self.reserved_space
            )));
        }
        if !matches!(self.read_version, 1 | 2) || !matches!(self.write_version, 1 | 2) {
            return Err(Error::UnsupportedFeature(format!(
                "unsupported file format read/write versions ({}/{})",
                self.read_version, self.write_version
            )));
        }
        if self.text_encoding != TextEncoding::Utf8 {
            return Err(Error::UnsupportedFeature(format!(
                "text encoding {:?} is not supported (UTF-8 only)",
                self.text_encoding
            )));
        }
        if !matches!(self.schema_format, 0 | 4) {
            return Err(Error::UnsupportedFeature(format!(
                "schema format {} is not supported (expected format 4)",
                self.schema_format
            )));
        }
        if self.largest_root_btree_page != 0 || self.incremental_vacuum_mode != 0 {
            return Err(Error::UnsupportedFeature(
                "auto_vacuum / pointer-map databases are not supported".into(),
            ));
        }
        Ok(())
    }

    pub fn usable_size(&self) -> usize {
        (self.page_size as usize) - (self.reserved_space as usize)
    }

```


例如一个正常 UTF-16LE 库如果被解释为 UTF-8，可能在某些只含 ASCII 的数据上“运行正常”，直到遇到汉字才出现乱码或错误。遇到合法不支持的编码就直接拒绝，远比根据样本看起来像 ASCII 而偷偷猜测更可靠。页尾保留字节也一样：若 reserved_space 非零、仍把全部 4096 字节当可用空间，在 Cell 写入时就可能覆盖扩展的保留数据。

另一个不应“部分支持”的功能是 auto_vacuum。它在主文件中插入 pointer-map 页，后续空间回收需要同时维护指针映射。假如只实现 Freelist 而忽略此布局，就可能把指针映射页看成树页或空闲页。我们在入口拒绝这类文件，使后续章节专注于一个可以逐层验证的子集。

现代代码使用 `thiserror` 将错误类别映射到清晰的显示文本。实验时要区分 `Io`、`Corrupt`、`UnsupportedFeature`：读盘得到临时 I/O 失败，不意味着文件坏了；确定某个偏移内容违反规范，才可以报告损坏。在事务恢复阶段，更不能在 I/O 失败后把日志尾部当坏数据截断。第 21、22 章会再次使用这条原则。

## 2.10 将内存结构重新编码回盘上


以下代码取自 `src/format/header.rs`（当前配套源码节选）：

```rust
    pub fn encode(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < HEADER_SIZE {
            return Err(Error::Corrupt(
                "buffer too small to encode DatabaseHeader".into(),
            ));
        }
        self.validate_supported()?;

        out[0..16].copy_from_slice(SQLITE_MAGIC);
        let raw_ps: u16 = if self.page_size == 65536 {
            1
        } else {
            self.page_size as u16
        };
        out[16..18].copy_from_slice(&raw_ps.to_be_bytes());
        out[18] = self.write_version;
        out[19] = self.read_version;
        out[20] = self.reserved_space;
        out[21] = 64;
        out[22] = 32;
        out[23] = 32;

        fn write_u32(out: &mut [u8], offset: usize, val: u32) {
            out[offset..offset + 4].copy_from_slice(&val.to_be_bytes());
        }
        out[72..92].fill(0);
        write_u32(out, 24, self.change_counter);
        write_u32(out, 28, self.db_size_pages);
        write_u32(out, 32, self.first_freelist_trunk.map_or(0, PageId::get));
        write_u32(out, 36, self.total_freelist_pages);
        write_u32(out, 40, self.schema_cookie);
        write_u32(out, 44, self.schema_format);
        write_u32(out, 48, self.default_cache_size);
        write_u32(out, 52, self.largest_root_btree_page);
        write_u32(out, 56, self.text_encoding as u32);
        write_u32(out, 60, self.user_version);
        write_u32(out, 64, self.incremental_vacuum_mode);
        write_u32(out, 68, self.application_id);
        write_u32(out, 92, self.version_valid_for);
        write_u32(out, 96, self.sqlite_version_number);
        Ok(())
    }
}

```


对称编码做两次关键校验：输出缓冲区至少 100 字节，内部结构仍然满足支持约束。头部字段全部在确定偏移写回，保留区填 0，但输出缓冲区的后续内容不动。这一条不变量允许 Page 1 既包含 DatabaseHeader 又包含 sqlite_schema 的 B-Tree。若把整个页清零再写 header，每次更新变更计数器都会丢失表定义。

注意文件头改变何时可写回，和改变怎么写回，是两个不同职责。编码函数只处理字节；它不调用 sync、不递增事务编号、不写日志、不判断提交状态。事务层才拥有这些职责。这样的设计让 `encode` 仍然是一个局部确定性函数，能安全地在尚未提交的事务写集中调用，而不触碰实际文件。

### 代码审查的一条捷径：表格与两端实现逐项对照

读者可对照第 2.6 节的表逐项核查 parse 和 encode。特别检查偏移 32 对空指针的转换、72..92 保留区以及 100 字节边界。一类典型 bug 是 parse 添加了新字段而 encode 忘记写；单独解释 parse 的测试也不能发现这样的 bug。把已知非零字段填入结构体后做 round-trip，是很有价值的互锁检查。

## 2.11 从正确性到证据：最小单元测试


以下代码取自 `src/format/header.rs`（当前配套源码节选）：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_default_header_and_reject_unsupported() {
        let hdr = DatabaseHeader::new_default(4);
        let mut buf = [0u8; 100];
        hdr.encode(&mut buf).unwrap();
        let parsed = DatabaseHeader::parse(&buf).unwrap();
        assert_eq!(parsed, hdr);

        // Corrupt magic
        let mut bad_magic = buf;
        bad_magic[0] = b'X';
        assert!(matches!(
            DatabaseHeader::parse(&bad_magic),
            Err(Error::Corrupt(_))
        ));

        // Valid SQLite UTF-16LE header must return UnsupportedFeature, NOT Corrupt!
        let mut utf16 = buf;
        utf16[56..60].copy_from_slice(&2u32.to_be_bytes());
        assert!(matches!(
            DatabaseHeader::parse(&utf16),
            Err(Error::UnsupportedFeature(_))
        ));

        // Valid SQLite 8192 page size must return UnsupportedFeature, NOT Corrupt!
        let mut ps8k = buf;
        ps8k[16..18].copy_from_slice(&8192u16.to_be_bytes());
        assert!(matches!(
            DatabaseHeader::parse(&ps8k),
            Err(Error::UnsupportedFeature(_))
        ));
    }
}
```


运行：

```bash
cargo test --offline --locked roundtrip_default_header_and_reject_unsupported
```

此命令在当前配套版本中会运行这一单元测试，并对其它测试目标应用过滤器。我们刻意使用具体测试名，而不是凭空发明 `test_header` 这样的命令。成功时该测试 target 的输出有 1 passed、0 failed。当前工程如果另有同名测试，会显示相应的多个目标，不能用过滤命令的成功代替整套回归的成功。

这里使用 `matches!` 而不是比较显示文本，使测试聚焦于类别，不被错误文字润色影响。它至少覆盖默认值往返、错误魔数、合法但不支持的页大小、合法但不支持的 UTF-16LE 四种情况。它并没有覆盖所有字段非法组合；读者应从表格继续加入更多反例。

### 更深入的独立实验：损坏一个字节对照错误类别

仅在临时目录构造样本，绝不对真实工作数据库执行下面的修改。

```bash
d=$(mktemp -d)
sqlite3 "$d/ok.db" \
  'PRAGMA page_size=4096; CREATE TABLE t(x INTEGER);'
python3 - "$d" <<'PY_TEST'
import pathlib, sys
d = pathlib.Path(sys.argv[1])
p = (d / "ok.db").read_bytes()
bad = bytearray(p)
bad[0] = 0x58
(d / "bad-magic.db").write_bytes(bad)
bad = bytearray(p)
bad[21] = 0
(d / "bad-fraction.db").write_bytes(bad)
PY_TEST
cargo run --offline --locked -- "$d/ok.db" ".dbinfo"
cargo run --offline --locked -- "$d/bad-magic.db" ".dbinfo"
cargo run --offline --locked -- "$d/bad-fraction.db" ".dbinfo"
```

第一条读取成功；第二条和第三条失败，错误类别均为 Corrupt，并指出 magic 或 payload fraction。这里使用真实文件做故障输入不同于篡改一个良好编码结果再回读，因为它还需经历打开数据库、读取首页及错误传播的完整路径。正式的支持边界实验，应该由官方 CLI 创建一个真正的不同页大小文件，而不只是修改原字段：

```bash
sqlite3 "$d/large-page.db" \
  'PRAGMA page_size=8192; CREATE TABLE t(x INTEGER);'
cargo run --offline --locked -- "$d/large-page.db" ".dbinfo"
```

对于有效的正常 8192 字节数据库，当前实现应清楚说明不支持该页大小。注意将文件头的页大小字节从 4096 改成 8192 得到的文件本身并不是真正的合法 8192 格式，不要用这种伪造样本证明兼容边界。

## 2.12 迭代练习与边界

练习 1：从最大页号推导偏移，写断言确认 `PageId::new(0)` 返回 None，`PageId::try_from_u32(0, "...")` 返回错误，`PageId::ROOT.file_offset(4096)` 返回 0；用 `std::mem::size_of::<Option<PageId>>()` 在你的编译目标实际查看类型大小，不把这个结果用来做文件序列化。

练习 2：从一个填充了 0xAA 的 4096 字节缓冲区开始，把默认头编码到 `&mut page[..100]`，验证 `page[100..]` 原样保留。这个测试直指我们最担心的 Page 1 B-Tree 页面前缀覆盖错误。

练习 3：生成 schema 在一页中和跨多页的两个官方样本，比较文件的 page_count，不要求两个版本的 schema_cookie 或 SQLite 版本号相同。观察随着创建或删除表，哪些字段会变化；把观察到的文件格式事实与应用对这些字段的猜测分开。

练习 4：检查 SQLite 官方公开的文件格式规范，定位 `in-header database size` 与计数器一致性的条件。设计一个只使用临时文件的历史数据库兼容测试，并写下现有 Pager 的限制。对照 `has_valid_db_size` 及第 3 章 Pager 打开/重载路径，运行主线 `cargo test --offline --locked --test v7_page_count`，确认旧页数字段不会截断仍存在的物理页。

### 小结：本章完成了什么？

我们从一份外部数据库文件取出第一百个字节之前的整个结构，掌握了“按协议写，而不是把结构体内存写出去”的模式。更重要的是，给了物理页号、逻辑行号和不同值表示独立类型：这一点会使后面的页缓存、B-Tree、SQL 语义都变得更容易审查。

本章对应当前教学标签 `ch2`。查阅该阶段的源码时，可用 `git show ch2:src/format/header.rs`；它对应本章实验，不替代最终版本的整库回归测试。下一章会把 100 字节的解释推广到 4096 字节的物理页管理：这意味着我们不再只有读文件头的一个函数，还需要持久化同步、页缓存，及提前建立的事务边界。

### 负零与数值存储类

用本机 sqlite3 建立临时数据库并插入两种零，再分别读取和执行 `UPDATE t SET n=n`。SQLite 的 `typeof` 是外部预言机；当前教学 SQL 子集无需实现它。

```bash
lab=$(mktemp -d)
db="$lab/zero.db"
sqlite3 -init /dev/null "$db" "CREATE TABLE t(n NUMERIC); INSERT INTO t VALUES(-0.0),(0.0); SELECT typeof(n),quote(n) FROM t ORDER BY rowid;"
cargo run --offline --locked -q -- "$db" "UPDATE t SET n=n;"
sqlite3 -init /dev/null "$db" "SELECT typeof(n),quote(n) FROM t ORDER BY rowid; PRAGMA integrity_check;"
```

第一次结果为 `real|0.0`、`integer|0`；更新后的结果仍为相同两行，完整性检查为 `ok`。这是实际持久化类型的区别，不是文本格式的区别。

### 一个小数点如何影响唯一约束

试着把 `1e20` 存进 TEXT 列，再存入字符串 `'1.0e+20'`。在 SQLite 3.55 中，两次转换得到相同的文本。若该列有唯一索引，第二次写入就应失败。直接调用 Rust 默认格式化会得到一长串十进制数字，索引将接受两行。

`src/types/real_text.rs` 先用二进制尾数与十进制幂的定点乘积生成保护位，再按目标格式舍入。通常保留 17 位有效数字，遇到特定连续零或九时先检查缩短后的文本能否读回同一个浮点数。十进制指数从 −4 到 16 时使用普通记法，范围外使用带符号的科学记法。你可以从下方实验的三个临界值开始，在 SQLite 中用 `CAST(值 AS TEXT)` 对照。

## 阶段源码实验

在干净的学习副本内切换到 `ch2`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch2
cargo test --offline --locked --test chapter_02
cargo test --offline --locked
```

下面是 `ch2` 中的 `tests/chapter_02.rs` 全文。

```rust
use mini_sqlite::{format::DatabaseHeader, types::PageId};
#[test]
fn header_and_page_id() {
    let h = DatabaseHeader::new_default(3);
    let mut a = [0u8; 100];
    h.encode(&mut a).unwrap();
    let d = DatabaseHeader::parse(&a).unwrap();
    assert_eq!(d.db_size_pages, 3);
    assert_eq!(PageId::new(3).unwrap().file_offset(4096), 8192);
    a[0] = 0;
    assert!(DatabaseHeader::parse(&a).is_err());
}

#[test]
fn real_text_affinity_boundaries() {
    use mini_sqlite::types::Value;
    for (value, expected) in [
        (1e-5, "1.0e-05"),
        (1e16, "10000000000000000.0"),
        (1e17, "1.0e+17"),
    ] {
        assert_eq!(Value::from_f64(value).format_sqlite_text(), expected);
    }
}

#[test]
fn header_count_validity_and_signed_zero_representation() {
    use mini_sqlite::types::Value;
    let mut h = DatabaseHeader::new_default(3);
    assert!(h.has_valid_db_size());
    h.version_valid_for = h.change_counter.wrapping_add(1);
    assert!(!h.has_valid_db_size());
    h.version_valid_for = h.change_counter;
    h.db_size_pages = 0;
    assert!(!h.has_valid_db_size());
    assert!(Value::from_f64(-0.0).bit_identical(&Value::Real(-0.0)));
    assert!(!Value::from_f64(-0.0).bit_identical(&Value::Real(0.0)));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
