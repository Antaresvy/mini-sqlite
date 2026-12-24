# 第 1 章：十六进制透视与交互式 REPL

写数据库引擎的第一步，往往不是立刻埋头实现 B-Tree 或 SQL 解析器，而是先造一把**能直接看清磁盘字节的显微镜**。

想象一下你在黑暗的机房里修一台精密服务器：如果没有手电筒，你只能凭猜测去拧螺丝。同样，在实现 SQLite 兼容引擎的整个旅程中，最常见的 Bug 既不是算法复杂度太高，也不是高并发死锁，而是**某一个字节写偏了 1 位**——比如把 4096 的大端字节 `0x10 0x00` 写成了小端 `0x00 0x10`，或者把 Page 1 上的 B-Tree 页头错写在了偏移 `0` 而不是偏移 `100`。

本章我们将严格遵循十步渐进式节奏：先用官方 `sqlite3` 3.55 生成一个真实的 `.db` 文件，用十六进制视角逐字节解剖它的第一页；接着深入探讨 SQLite 为何把 **4096 字节定长页** 作为整个世界的最小原子单位；然后用 Rust 亲手打造 `mini-sqlite` 的 CLI 入口、交互式 REPL 与 `.hex` 十六进制转储工具；最后专门拆解初学者最常栽跟头的**字节序陷阱**，并用单元测试和官方 `sqlite3` 完成第一次双向验证。

## 真实场景：用显微镜看一个 SQLite 3.55 文件

让我们先打开终端，用本机官方 `sqlite3` 创建一个只包含一张表、一行数据的最简数据库 `/tmp/ch01.db`：

```bash
rm -f /tmp/ch01.db
sqlite3 /tmp/ch01.db <<'SQL'
CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT);
INSERT INTO items VALUES (1, 'hello-rust');
SQL
ls -l /tmp/ch01.db
```

你会看到 `/tmp/ch01.db` 的大小恰好是 **`8192` 字节**——整整两个 4096 字节的页（Page 1 和 Page 2）。现在我们用系统自带的 `hexdump -C`（或本章马上要实现的 `mini-sqlite /tmp/ch01.db ".hex 1 128"`）查看 Page 1 最前面的 128 个字节：

```text
00000000  53 51 4c 69 74 65 20 66  6f 72 6d 61 74 20 33 00  |SQLite format 3.|
00000010  10 00 01 01 00 40 20 20  00 00 00 02 00 00 00 02  |.....@  ........|
00000020  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 04  |................|
00000030  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 00  |................|
00000040  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
00000050  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 02  |................|
00000060  00 2e 9e 08 0d 00 00 00  01 0f a6 00 0f a6 00 00  |................|
00000070  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
```

别被这 8 行十六进制数字吓到——只要学会“按偏移切块”，它简直比 JSON 还直观！让我们把上面这 128 个字节拆成肉眼可读的真相：

- **`0x0000..0x0010`（16 字节）**：ASCII 字符串 `SQLite format 3\0`（末尾带 NUL 字节 `0x00`）。这是所有 SQLite 3 文件雷打不动的魔数（Magic String）。
- **`0x0010..0x0012`（2 字节）**：`10 00`。按**大端序（Big-Endian）**拼成 16 位无符号整数：`0x1000 = 4096`，这就是数据库页大小。
- **`0x0012..0x0018`（6 字节）**：`01 01 00 40 20 20`。依次代表写格式版本 `1`（Rollback Journal）、读格式版本 `1`、每页末尾保留空间 `0`、以及三个历史遗留但规范强制要求的固定载荷分数 `64 (0x40)`、`32 (0x20)`、`32 (0x20)`。
- **`0x0018..0x0020`（8 字节）**：前 4 字节 `00 00 00 02` 是文件修改计数器（`change_counter = 2`，因为执行了一次 `CREATE TABLE` 和一次 `INSERT`）；后 4 字节 `00 00 00 02` 是数据库总页数（`db_size_pages = 2`）。
- **`0x0028..0x0030`（8 字节）**：`00 00 00 01` 是 `schema_cookie = 1`；`00 00 00 04` 是 `schema_format = 4`（现代 SQLite 标准的 Schema Format 4）。
- **`0x0038..0x003c`（4 字节）**：`00 00 00 01` 表示文本编码为 `1`（UTF-8）。
- **`0x005c..0x0064`（8 字节）**：`00 00 00 02` 是 `version_valid_for = 2`；`00 2e 9e 08` 转成十进制正是 `3_055_000`（即 SQLite `3.55.0` 版本号：`3 * 1_000_000 + 55 * 1_000 + 0`）。
- **`0x0064..0x006c`（8 字节，十进制偏移 `100..108`）**：`0d 00 00 00 01 0f a6 00`！注意这里已经跨过了 100 字节文件头，进入了 **`sqlite_schema` 表的 Table B-Tree Leaf 页头**：
  - `0x0d`：页类型标志，代表 Table B-Tree 叶子页；
  - `00 00`：第一个 Freeblock 偏移为 0（无空洞）；
  - `00 01`：当前页包含 **1 条 Cell（记录）**；
  - `0f a6`：Cell 内容区起始偏移 `0x0fa6 = 4006`；
  - `00`：碎片空闲字节数为 0。
- **`0x006c..0x006e`（2 字节）**：`0f a6`。这是 Cell 指针数组的第 0 项，直接指向 Page 1 尾部的偏移 `0x0fa6`！

现在顺着这个指针 `0x0fa6`，跳到 Page 1 的最末尾看看那 90 个字节里藏着什么：

```text
00000fa0  00 00 00 00 00 00 58 01  06 17 15 15 01 79 74 61  |......X......yta|
00000fb0  62 6c 65 69 74 65 6d 73  69 74 65 6d 73 02 43 52  |bleitemsitems.CR|
00000fc0  45 41 54 45 20 54 41 42  4c 45 20 69 74 65 6d 73  |EATE TABLE items|
00000fd0  20 28 69 64 20 49 4e 54  45 47 45 52 20 50 52 49  | (id INTEGER PRI|
00000fe0  4d 41 52 59 20 4b 45 59  2c 20 74 69 74 6c 65 20  |MARY KEY, title |
00000ff0  54 45 58 54 29 00 00 00  00 00 00 00 00 00 00 00  |TEXT)...........|
```

看右侧的 ASCII 列：`tableitemsitems.CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT)`，中间夹着的那个字节 `02` 正是 `rootpage = 2`！

现在再顺着 `rootpage = 2` 跳到文件偏移 `0x1000`（十进制 `4096`），看看 Page 2 的页头和页尾究竟长什么样：

```text
# Page 2 头部（偏移 0x1000..0x1020，没有 100 字节文件头！）
00001000  0d 00 00 00 01 0f f0 00  0f f0 00 00 00 00 00 00  |................|
00001010  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|

# Page 2 尾部（偏移 0x1ff0..0x2000，仅 16 字节就装下了整行数据！）
00001ff0  0e 01 03 00 21 68 65 6c  6c 6f 2d 72 75 73 74 00  |....!hello-rust.|
```

把 Page 2 尾部的这 15 个有效字节（`0x1ff0..0x1fff`）逐一解码，你会惊讶于 SQLite 编码的极致紧凑：

| 字节偏移（页内） | 原始十六进制 | 含义解码（提前剧透第 4–5 章） |
| :--- | :--- | :--- |
| `0x0ff0` | `0e` | 载荷总长度 Varint = `14` 字节 |
| `0x0ff1` | `01` | 行主键 `rowid` Varint = `1`（即 `id = 1`） |
| `0x0ff2` | `03` | Record Header 总长度 = `3` 字节（包含自身） |
| `0x0ff3` | `00` | 第 0 列（`id`）的 Serial Type = `0`（`NULL`！因为 `INTEGER PRIMARY KEY` 已作为 `rowid` 存放在 Cell 头中，记录体不再重复存！） |
| `0x0ff4` | `21` | 第 1 列（`title`）的 Serial Type = `0x21 = 33`（奇数 ≥ 13 代表 UTF-8 TEXT，长度 `(33 - 13) / 2 = 10` 字节） |
| `0x0ff5..0x0ffe` | `68 65 6c 6c 6f 2d 72 75 73 74` | 10 字节 UTF-8 文本 `"hello-rust"` |

把 Page 1 和 Page 2 并排对比，SQLite 最核心的一条布局差异就刻进脑海里了：

| 对比项 | Page 1（`PageId::ROOT`） | Page 2..N（普通页） |
| :--- | :--- | :--- |
| **文件起始字节偏移** | `0`（`0x00000000`） | `(page_id - 1) * 4096`（Page 2 为 `0x00001000`） |
| **前 100 字节用途** | 100 字节 SQLite 数据库文件头 | 无文件头，直接用于 B-Tree 页头与数据 |
| **B-Tree 页头起始偏移** | 页内偏移 `100`（`0x64`） | 页内偏移 `0`（`0x00`） |
| **Cell 指针数组起始偏移** | 叶子页 `108`（`0x6c`），内部页 `112`（`0x70`） | 叶子页 `8`（`0x08`），内部页 `12`（`0x0c`） |
| **Cell 内容区生长方向** | 从页内偏移 `4096` 向低地址生长 | 从页内偏移 `4096` 向低地址生长 |

短短两屏十六进制输出，已经把 SQLite 整个单文件存储引擎的骨架展露无遗：**一切数据都按 4096 字节对齐切分成页，Page 1 独享前 100 字节文件头，页内元数据向后生长、记录内容从页尾向前生长**。

## 为什么是 4096 字节：定长页的底层哲学

在动手写代码之前，我们必须用三层视角彻底搞明白一个根本问题：为什么 SQLite（以及 PostgreSQL、InnoDB、LMDB、RocksDB 的 SSTable Block）不约而同地选择了**定长页（Fixed-Size Page）**，且现代 SQLite 默认把页大小固定在 **4096 字节**？

### 第一层：硬件与操作系统的物理现实

磁盘和操作系统内核从来不是按“1 个字节”来搬运数据的：

1. **操作系统虚拟内存页（OS Page）**：在绝大多数 x86_64 Linux、Windows 以及主流服务器上，操作系统的页缓存（Page Cache）与 MMU 页表粒度正是 **4096 字节（4 KiB）**。当数据库按 4096 字节对齐执行 `pread` / `pwrite` 时，一次数据库页读写精确命中单个操作系统页，不会跨越两个 OS 页造成多余的缺页中断或跨页锁竞争。
2. **现代 NVMe SSD 与高级格式磁盘（4Kn）**：现代固态硬盘的最小物理编程页（NAND Page）通常是 4 KiB、8 KiB 或 16 KiB，传统机械硬盘也早已从 512 字节演进为 4096 字节物理扇区。如果数据库页大小小于 4 KiB（例如早期 SQLite 的 1024 字节默认页），每写一个数据库页，底层 SSD 都必须执行昂贵的 **Read-Modify-Write（读出 4 KiB → 改 1 KiB → 写回 4 KiB）**，引发严重的写放大（Write Amplification）。

### 第二层：B+Tree 扇出与树高平衡

数据库的查询延迟几乎完全由**随机 I/O 次数**（也就是 B+Tree 的树高）决定。页大小直接决定了 B+Tree 内部节点能容纳多少个子节点指针（即扇出 Fanout）：

- 在 SQLite 的 Table B-Tree 内部页（`0x05`）中，每个 Cell 仅包含 4 字节左子页号 + 1–9 字节 `rowid` Varint（通常约 6–10 字节），加上 2 字节 Cell 指针，平均每条索引项仅占约 **12 字节**。
- 一页 4096 字节扣除 12 字节页头后可用 4084 字节，单页扇出可达 **340+**。
- 一棵高度仅为 **3 层**的 4096 字节 B+Tree，内部节点扇出为 `340 × 340 ≈ 115,600` 个叶子页；若每个叶子页存 50 行记录，**仅仅 3 次页读取就能定位近 600 万行数据**，4 层更是可以覆盖超过 10 亿行！

如果页太小（比如 512 字节），扇出骤降到 ~40，树高立刻翻倍；如果页太大（比如 65536 字节），虽然扇出更高，但修改区区 20 字节的一行记录时，Rollback Journal 或 WAL 也必须整页拷贝 64 KiB，造成巨大的日志写放大与缓存内存浪费。**4096 字节恰好落在随机读树高、日志写放大与 OS 页对齐三者交汇的黄金甜点区**。

### 第三层：缓存管理与空间复用的系统不变量

把整个 `.db` 文件切分成编号为 `1, 2, 3, ...` 的等长 4096 字节块后，存储引擎立刻获得两个极度优雅的系统不变量：

- **O(1) 物理寻址**：任意页 `PageId(p)` 在主 `.db` 文件中的字节偏移永远是 `(p - 1) * 4096`，无需任何外部“页号→文件偏移”映射表。
- **零外部碎片的页级回收**：当一张表被 `DROP TABLE` 或大量行被 `DELETE` 时，被腾空的 4096 字节页可以直接挂入 Freelist 空闲链表；下次任何其他表需要新页时直接摘下来复用，绝不会像变长堆文件那样产生无法填补的外部碎片空洞。

> **💡 SQLite 内核揭秘：从 1024 字节到 4096 字节的历史跨越**
> 从 2004 年 SQLite 3.0.0 到 2016 年的整整 12 年里，SQLite 的默认页大小其实是 **1024 字节**（为了照顾早期 32 位嵌入式设备的极小内存）。直到 **SQLite 3.12.0（2016 年 3 月）**，开发团队才正式将默认页大小提升至 **4096 字节**，官方基准测试显示这一改动让典型工作负载的 I/O 性能提升了 30%–50%。另外，在 100 字节文件头中，页大小字段只占 2 字节（`u16`），最大只能存 `65535`，于是 SQLite 规定了一个著名特例：**当这两字节的值为 `1` 时，实际含义代表 `65536` 字节**！我们在第 2 章的 `DatabaseHeader::parse` 中会精确处理这一特例。

## 最简可行方案：先造一个 `.hex` 工具的初版思路

明确了物理页布局之后，我们的第一个编码目标是构建可交互的 `mini-sqlite` CLI 与 REPL，并内置 `.hex [page] [n]` 和 `.dbinfo` 两个诊断元命令。

如果只求“最快跑通”，初学者可能会写出下面这样一段 20 行的粗糙代码：

```rust
// [反例 / 演进草稿] 粗糙的十六进制打印器：存在多个工程隐患
fn naive_hex_dump(path: &str, page_no: u32) {
    let data = std::fs::read(path).unwrap(); // 隐患 1：把整个几 GB 的库一次性读进内存！
    let start = (page_no as usize) * 4096;   // 隐患 2：忘了 SQLite 页号是 1-based，这里偏了一整页！
    for chunk in data[start..start + 128].chunks(16) { // 隐患 3：文件不足 128 字节或页号越界直接 panic！
        for b in chunk {
            print!("{:02x} ", b);
        }
        println!(); // 隐患 4：缺少偏移地址和 ASCII 视图，肉眼根本看不出 SQLite magic！
    }
}
```

哪怕是一个看似不起眼的十六进制打印函数，这个初版草稿里竟然藏着 **4 个真实工程坑**：

1. **内存爆炸**：`std::fs::read` 会把整个 `.db` 文件全量加载到堆内存中，遇到 2 GiB 的数据库直接 OOM。正确做法是打开 `File`，用 `Seek::seek(SeekFrom::Start(offset))` 精准定位，只读所需的 `limit.min(4096)` 字节。
2. **1-based 与 0-based 偏移混淆**：SQLite 的页号从 **1** 开始（Page 1 位于字节偏移 `0`），而不是从 0 开始！如果直接拿 `page_no * 4096` 算偏移，查 Page 1 实际看到的是 Page 2，查 Page 0 反而看到了 Page 1。在第 2 章我们会用 `PageId(NonZeroU32)` 从类型系统彻底消灭这类 off-by-one 错误。
3. **截断文件与越界 `panic!`**：当用户指定 `.hex 1 256` 查看一个只有 100 字节的损坏文件，或者最后一行不足 16 字节时，直接硬切片 `data[start..start + 128]` 会直接触发数组越界 panic；而且最后一行若不补齐空格，右侧的 ASCII 栏 `|...|` 就会歪掉。
4. **不可测试的直接 `println!`**：把格式化逻辑和标准输出耦合在一起，导致单元测试无法直接断言输出字符串。把格式化抽成纯函数 `pub fn format_hex_dump(bytes: &[u8], base_offset: usize) -> String`，既可复用又极易单测。

## 反例剖析：字节序（Endianness）的隐蔽杀手

在进入正式代码之前，还有一个几乎所有在 x86_64 或 Apple Silicon（ARM64）机器上写存储引擎的程序员都会踩一次的坑：**字节序混淆**。

当今市面上几乎所有个人电脑和主流服务器 CPU（x86_64、ARM64）在内存中都是**小端序（Little-Endian）**——最低有效字节放在低地址。而 SQLite 3 的磁盘文件格式（文件头、B-Tree 页头、Cell 指针、Varint、定长整数载荷、WAL 帧头）**几乎全盘采用大端序（Big-Endian，即网络字节序）**！

来看看如果不慎把 `from_be_bytes` 写成了 `from_ne_bytes`（或 `from_le_bytes`），解析上面 `/tmp/ch01.db` 文件头偏移 `16..18` 的字节 `[0x10, 0x00]` 会发生什么：

```rust
// [反例 / 演进草稿] 字节序用错导致的灾难性误判
let raw_bytes: [u8; 2] = [0x10, 0x00]; // 真实 SQLite 文件头中的 4096 字节页大小

// 错误：按小端/本机字节序解析
let wrong_le = u16::from_le_bytes(raw_bytes);
assert_eq!(wrong_le, 16); // 灾难！把 4096 读成了 16，触发莫名其妙的 invalid page size！

// 正确：严格按 SQLite 规范使用大端序解析
let right_be = u16::from_be_bytes(raw_bytes);
assert_eq!(right_be, 4096);
```

更隐蔽的灾难发生在写入端。假如你在小端机器上写出了 `4096u16.to_ne_bytes()`（落盘为 `00 10`），又在自己的读取端同样写错了 `u16::from_ne_bytes()`——**你自己的单元测试竟然会全部通过！** 直到某一天你把生成的 `.db` 交给官方 `sqlite3` 打开，才会收到冷冰冰的报错：

```text
Error: file is not a database
```

这也是序言中强调“必须以官方 `sqlite3` 为唯一裁判”的根本原因：自测很容易让读写两端的对称 Bug 互相掩护，而跨引擎互测会瞬间把字节序错误暴露无遗。

> **💡 SQLite 内核揭秘：为什么 SQLite 宁愿在 x86 上多做一次字节翻转，也要坚持大端序？**
> 一方面，大端序让任何十六进制转储工具（如 `hexdump` 或 `.hex`）里的数字从左到右直接符合人类阅读习惯——看到 `00 00 00 02` 一眼就知道是 `2`，看到 `10 00` 一眼就知道是 `4096`，无需在大脑里倒序重排字节；另一方面，更重要的是**跨平台文件可移植性**——你在 ARM64 手机上生成的 SQLite `.db` 文件，拷贝到大端序的 PowerPC/s390x 服务器或 x86_64 笔记本上，无需任何转换就能直接打开。此外，在现代 CPU 上，大端转换仅对应一条单周期指令（x86 的 `bswap` / ARM 的 `rev`），开销几乎为零。

## 生产级实现一：`format_hex_dump` 纯函数

现在来看 `mini-sqlite` 中真正用于 `.hex` 命令的格式化函数，它位于 `src/format/header.rs` 的末尾。注意它如何优雅地处理**任意非 16 字节对齐的尾行**、**第 8 字节后的视觉分组空格**以及**可打印 ASCII 过滤**：

```rust
// src/format/header.rs
/// Format a byte slice into a classic 16-byte-per-row hex + ASCII view (Chapter 1 `.hex` tool).
pub fn format_hex_dump(bytes: &[u8], base_offset: usize) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (idx, chunk) in bytes.chunks(16).enumerate() {
        let addr = base_offset + idx * 16;
        let _ = write!(&mut out, "{addr:08x}  ");
        for i in 0..16 {
            if i < chunk.len() {
                let _ = write!(&mut out, "{:02x} ", chunk[i]);
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    out
}
```

拆解这段仅 29 行的代码里蕴含的 Rust 工程细节：

1. **`std::fmt::Write` 写入 `String` 零额外分配**：与循环中不断 `format!(...)` 产生临时 `String` 再拼接不同，`write!(&mut out, ...)` 直接把格式化字符追加到同一个 `String` 缓冲区。由于 `String` 的 `fmt::Write` 实现在内存充足时永不失败，用 `let _ = write!(...)` 既消除了未处理 `Result` 的警告，又避免了冗余的 `.unwrap()`。
2. **固定 16 列宽度对齐**：循环 `for i in 0..16` 确保即便最后一块 `chunk.len() < 16`（例如只转储 100 字节文件头，最后一行只有 4 字节），缺少的 12 个字节也会用 `"   "`（3 个空格，与 `"{:02x} "` 等宽）补齐，让右侧的 `|...|` 竖线永远垂直对齐。
3. **严格的可打印 ASCII 区间 `0x20..=0x7e`**：从空格 `0x20` 到波浪号 `0x7e` 是标准可打印 ASCII；控制字符（如 `0x00` NUL、`0x0a` 换行、`0x0d` 回车、`0x1b` ESC 转义序列）以及高位字节 `0x80..=0xff` 一律显示为 `.`，防止原始二进制文件里的终端控制符把用户的终端屏幕搞花。

> **🦀 Rust 惯用法与避坑：`std::fmt::Write` 与 `std::io::Write` 的命名冲突**
> Rust 标准库里有两个同名 trait：`std::fmt::Write`（用于往 `String` 等 UTF-8 文本缓冲写格式化字符）和 `std::io::Write`（用于往 `File`、`Stdout`、`Vec<u8>` 等字节流写原始字节）。如果在一个文件顶部同时 `use` 它们，编译器会报 trait 名称冲突。在 `format_hex_dump` 中我们把 `use std::fmt::Write;` 局部引入到函数体内部，既保持模块顶层命名空间干净，又不会和文件其他地方的 `io::Write` 打架。

## 生产级实现二：`clap` CLI 入口 (`src/main.rs`)

接下来我们构建命令行入口 `src/main.rs`。为了同时支持两种高频工作流——**交互式探索（REPL）**和**脚本化单条命令批处理（适合和官方 `sqlite3` 做自动化对比测试）**——我们设计了两个可选位置参数：`[db]` 与 `[cmd]`：

- `mini-sqlite`：不传参数，直接打开纯内存库 `:memory:` 并进入交互式 REPL。
- `mini-sqlite /tmp/demo.db`：打开或创建指定文件库并进入交互式 REPL。
- `mini-sqlite /tmp/demo.db ".hex 1 128"` 或 `mini-sqlite /tmp/demo.db "SELECT * FROM users;"`：执行单条元命令或 SQL，在成功执行后由 `main` 调用可返回错误的 `close_for_handoff()`，确认交接屏障再退出。

来看 `src/main.rs` 的完整真实源码：

```rust
// src/main.rs
use std::path::PathBuf;

use clap::{Arg, Command};
use mini_sqlite::database::Database;
use mini_sqlite::repl::{execute_repl_command, run_repl};

fn main() -> anyhow::Result<()> {
    let matches = Command::new("mini-sqlite")
        .version("0.1.0")
        .about("Educational SQLite-compatible relational database engine in Rust")
        .arg(
            Arg::new("db")
                .help("Path to SQLite database file (defaults to :memory:)")
                .required(false)
                .index(1),
        )
        .arg(
            Arg::new("cmd")
                .help("Optional SQL statement or meta-command to execute immediately")
                .required(false)
                .index(2),
        )
        .get_matches();

    let db_path = matches
        .get_one::<String>("db")
        .filter(|path| path.as_str() != ":memory:")
        .map(PathBuf::from);
    let db = match &db_path {
        Some(p) => Database::open(p)?,
        None => Database::open_in_memory()?,
    };

    if let Some(cmd) = matches.get_one::<String>("cmd") {
        execute_repl_command(&db, db_path.as_ref(), cmd)?;
        db.close_for_handoff()?;
        return Ok(());
    }

    run_repl(&db, db_path.as_ref())?;
    db.close_for_handoff()?;
    Ok(())
}
```

这里有两处看似细小却极具工程考量之处：

1. **刻意使用 Builder API 而非 `#[derive(Parser)]`**：回顾序言中的 `Cargo.toml`，我们显式禁用了 `clap` 的默认 `derive` 特性（不需要编译 `syn`、`quote`、`proc-macro2` 和 `clap_derive`）。对于只有两个参数的 CLI，15 行 Builder 代码换来了更快的增量编译速度和更干净的依赖树。
2. **由 CLI 所有者检查关闭结果**：双路径都调用 `db.close_for_handoff()?`。它消费最后一个数据库所有者，拒绝未释放的连接、读快照与未结束事务，确保持久化屏障成功才以成功状态退出。失败意味着不能把主库交给官方 SQLite。普通 Rust Drop 无法返回错误，文件-backed 最终所有者析构仅作 best-effort 清理；不能把析构等同于交接确认。详见第 23 章。

早期第 1 章阶段源码仅实现原始页的十六进制工具，不含此处最终工程的 SQL 和事务。这里展示最终 CLI 的演进方向。

## 生产级实现三：交互式 REPL 与元命令分发 (`src/repl.rs`)

现在来看 `src/repl.rs` 的完整实现。它把以点号 `.` 开头的诊断元命令（`.help`、`.dbinfo`、`.tables`、`.schema`、`.hex`、`.checkpoint`、`.quit`）和普通 SQL 语句统一纳入 `execute_repl_command` 调度：

```rust
// src/repl.rs
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::catalog::Catalog;
use crate::database::Database;
use crate::format::header::{DatabaseHeader, HEADER_SIZE, SUPPORTED_PAGE_SIZE, format_hex_dump};
use crate::transaction::CheckpointMode;
use crate::types::PageId;

/// Interactive REPL loop for `mini-sqlite`. The caller owns the database
/// and must perform a checked close_for_handoff after the loop if needed.
pub fn run_repl(db: &Database, db_path: Option<&PathBuf>) -> anyhow::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    println!("mini-sqlite v0.1.0 (enter .help for usage, .quit to exit)");
    for line in stdin.lock().lines() {
        print!("mini-sqlite> ");
        stdout.flush()?;
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, ".quit" | ".exit") {
            break;
        }
        if let Err(err) = execute_repl_command(db, db_path, trimmed) {
            eprintln!("Error: {err}");
        }
    }
    Ok(())
}

pub fn execute_repl_command(
    db: &Database,
    db_path: Option<&PathBuf>,
    cmd: &str,
) -> anyhow::Result<()> {
    match cmd {
        ".help" => {
            println!(".dbinfo          Show parsed 100-byte SQLite file header");
            println!(".tables          List user tables in sqlite_schema");
            println!(".schema          Print CREATE DDL statements from sqlite_schema");
            println!(".hex [page] [n]  Hex-dump first n bytes (default 128) of 1-based page");
            println!(".checkpoint      Flush committed WAL frames to main .db");
            println!(".quit            Checkpoint and exit REPL");
            return Ok(());
        }
        ".tables" => {
            let snap = db.begin_read_snapshot()?;
            let cat = Catalog::load(&snap)?;
            let names: Vec<&str> = cat.tables.iter().map(|t| t.name.as_str()).collect();
            if !names.is_empty() {
                println!("{}", names.join("  "));
            }
            return Ok(());
        }
        ".schema" => {
            let snap = db.begin_read_snapshot()?;
            let cat = Catalog::load(&snap)?;
            for entry in &cat.raw_entries {
                if let Some(sql) = &entry.sql {
                    println!("{sql};");
                }
            }
            return Ok(());
        }
        ".checkpoint" => {
            let res = db.wal_checkpoint(CheckpointMode::Truncate)?;
            println!(
                "busy={} log={} checkpointed={}",
                res.busy as u8, res.log_frames, res.checkpointed_frames
            );
            return Ok(());
        }
        ".dbinfo" => {
            let path = db_path.ok_or_else(|| anyhow::anyhow!("no file-backed database opened"))?;
            let mut file = File::open(path)?;
            let mut buf = [0u8; HEADER_SIZE];
            file.read_exact(&mut buf)?;
            let hdr = DatabaseHeader::parse(&buf)?;
            println!("database page size:  {}", hdr.page_size);
            println!("write format:        {}", hdr.write_version);
            println!("read format:         {}", hdr.read_version);
            println!("reserved bytes:      {}", hdr.reserved_space);
            println!("file change counter: {}", hdr.change_counter);
            println!("database page count: {}", hdr.db_size_pages);
            println!("freelist page count: {}", hdr.total_freelist_pages);
            println!("schema cookie:       {}", hdr.schema_cookie);
            println!("schema format:       {}", hdr.schema_format);
            println!("text encoding:       1 (utf8)");
            println!("sqlite version:      {}", hdr.sqlite_version_number);
            return Ok(());
        }
        _ => {}
    }

    if let Some(rest) = cmd.strip_prefix(".hex") {
        let path = db_path.ok_or_else(|| anyhow::anyhow!("no file-backed database opened"))?;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let raw_page: u32 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(1);
        let limit: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(128);
        let page_id = PageId::try_from_u32(raw_page, ".hex command")?;
        let offset = page_id.file_offset(SUPPORTED_PAGE_SIZE as usize);
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; limit.min(SUPPORTED_PAGE_SIZE as usize)];
        let n = file.read(&mut buf)?;
        print!("{}", format_hex_dump(&buf[..n], offset as usize));
        return Ok(());
    }

    let res = db.execute(cmd)?;
    if !res.columns.is_empty() {
        println!("{}", res.columns.join("|"));
    }
    let body = res.to_sqlite_list();
    if !body.is_empty() {
        println!("{body}");
    }
    Ok(())
}
```

细看 `.hex` 分支的这几行代码，它把我们前面总结的所有防御性细节全部落地了：

1. **合法性在边界拦截**：`PageId::try_from_u32(raw_page, ".hex command")?` 如果用户输入 `.hex 0`，立刻返回 `Error::Corrupt("unexpected zero PageId while reading .hex command")`，绝不会发生 `0 - 1` 的整数下溢。
2. **精确计算 1-based 页偏移**：`page_id.file_offset(SUPPORTED_PAGE_SIZE as usize)` 严格执行 `(page_id - 1) * 4096`。输入 `.hex 1` 从偏移 `0x00000000` 开始，输入 `.hex 2` 从偏移 `0x00001000` 开始。
3. **封顶读取长度与截断安全**：`limit.min(SUPPORTED_PAGE_SIZE as usize)` 防止用户误敲 `.hex 1 999999999` 触发巨额内存分配；同时用 `file.read(&mut buf)?` 返回实际读到的字节数 `n`，再把 `&buf[..n]` 传给 `format_hex_dump`，即便文件被截断也能安全输出已存在的部分，绝不 panic。
4. **REPL 循环的错误隔离**：在 `run_repl` 中，单条命令失败只通过 `eprintln!("Error: {err}");` 打印错误并继续等待下一条输入，绝不因为用户敲错一条 SQL 就把整个交互会话踢出去。

> **🦀 Rust 惯用法与避坑：为什么 `print!("mini-sqlite> ")` 后面必须 `stdout.flush()?`？**
> 在 Unix/Linux 与 macOS 上，标准输出 `stdout` 默认采用**行缓冲（Line-Buffered）**模式：只有遇到换行符 `\n` 时内核才会把缓冲区刷新到终端。`print!("mini-sqlite> ")` 没有换行符，如果不紧跟 `stdout.flush()?`，提示符会卡在缓冲区里，直到用户盲打完命令按下回车才会突然弹出来。另外，通过 `stdin.lock().lines()` 只加锁一次标准输入并在迭代结束（EOF / Ctrl-D）时自然退出循环，也是 Rust CLI 编程的标准写法。

## 设计权衡与工程取舍

回顾本章的 REPL 与 `.hex` 实现，我们有意识地做出了几项克制的权衡：

| 设计点 | 本章选择 | 未选方案与权衡理由 |
| :--- | :--- | :--- |
| **行编辑体验** | 标准库 `io::stdin().lock().lines()` | 未引入 `rustyline` / `reedline`（虽然支持方向键历史记录，但会引入大量终端控制依赖，偏离“8 依赖极简内核”原则） |
| **输出格式** | 与 `sqlite3 -list -nullvalue NULL` 一致的竖线 `\|` 分隔格式 | 方便在自动化集成测试里直接把 `mini-sqlite` 和官方 `sqlite3` 的 stdout 做逐字节 `assert_eq!` 字符串比对 |
| **`.hex` 读取通道** | 直接 `File::open(path)` 读取主 `.db` 磁盘字节 | 让 `.hex` 成为客观的“磁盘照妖镜”——你能清楚看到未 Checkpoint 前主 `.db` 尚未变化、执行 `.checkpoint` 后主 `.db` 字节立刻更新的真实物理过程 |
| **单行语句输入** | REPL 按行提交 | 保持 `repl.rs` 精炼在 120 行左右；多行脚本可通过 `mini-sqlite db.db "SQL1; SQL2;"` 或管道传入 |

## 单元测试：锁死 `format_hex_dump` 与边界行为

虽然 `format_hex_dump` 只有不到 30 行，但写出覆盖典型场景（16 字节对齐、非对齐尾行、非零基址、不可打印控制字符）的单元测试，能确保这把显微镜永远精准：

```rust
// [单元测试示例] 可放在 src/format/header.rs 的 mod tests 中验证
#[test]
fn format_hex_dump_alignment_and_ascii_sanitization() {
    // 1. 完整 16 字节 SQLite 魔数，偏移 0
    let magic = b"SQLite format 3\0";
    let dump = format_hex_dump(magic, 0);
    assert_eq!(
        dump,
        "00000000  53 51 4c 69 74 65 20 66  6f 72 6d 61 74 20 33 00  |SQLite format 3.|\n"
    );

    // 2. 非 16 字节对齐尾行（仅 4 字节）+ 非零基址（Page 2 偏移 0x1000）+ 含不可打印字节
    let tail = [0x0d, 0x00, b'A', 0xfe];
    let dump_tail = format_hex_dump(&tail, 0x1000);
    assert_eq!(
        dump_tail,
        "00001000  0d 00 41 fe                                       |..A.|\n"
    );

    // 3. 空切片返回空字符串，绝不 panic
    assert_eq!(format_hex_dump(&[], 0), "");
}
```

请仔细观察第二个断言中 `0d 00 41 fe` 后面那一长串精确的空格：前 8 字节空了 4 个位置（`4 * 3 = 12` 空格），加上第 7 与第 8 字节之间的分组空格（`1` 空格），加上后 8 字节的 8 个空位（`8 * 3 = 24` 空格），再加上 ` |` 前的 `1` 空格，总计 38 个空格，正好让 `|..A.|` 的左竖线与第一行的 `|SQLite format 3.|` 完美上下对齐！

## 动手实验：与官方 `sqlite3` 进行第一次物理互测

现在打开终端，亲手用你刚刚读懂的 `mini-sqlite` 去解剖官方 `sqlite3` 生成的真实数据库文件，并反过来用官方 `sqlite3` 验证 `mini-sqlite` 创建的新库！

> **🔬 动手与 sqlite3 互测：双向透视 Page 1 与 Page 2**
> 1. **用官方 `sqlite3` 建库，再用 `mini-sqlite` 的 `.hex` 和 `.dbinfo` 透视它**：
> ```bash
> rm -f /tmp/lab1.db
> sqlite3 /tmp/lab1.db <<'SQL'
> CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
> INSERT INTO notes VALUES (1, 'first-page-check');
> SQL
>
> cd /home/krvy/Projects/mini-sqlite
> cargo run -- /tmp/lab1.db ".dbinfo"
> cargo run -- /tmp/lab1.db ".hex 1 128"
> cargo run -- /tmp/lab1.db ".hex 2 64"
> ```
> 观察输出：
> - `.dbinfo` 中的 `database page count` 应为 `2`，`database page size` 为 `4096`。
> - `.hex 1 128` 偏移 `00000000` 处清晰打印出 `|SQLite format 3.|`，偏移 `00000064`（十进制 100）处首个字节为 `0d`（Table Leaf）。
> - `.hex 2 64` 偏移 `00001000`（十进制 4096）处首个字节同样为 `0d`——因为 Page 2 不需要 100 字节文件头，B-Tree 页头直接从偏移 `0` 开始！
>
> 2. **用 `mini-sqlite` 建库写数据，再用官方 `sqlite3` 校验**：
> ```bash
> rm -f /tmp/lab1_rust.db
> cargo run -- /tmp/lab1_rust.db "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT); INSERT INTO books VALUES (1, 'Mini-SQLite in Rust');"
> sqlite3 /tmp/lab1_rust.db "PRAGMA integrity_check;"
> sqlite3 /tmp/lab1_rust.db "SELECT * FROM books;"
> ```
> 预期官方 `sqlite3` 输出：
> ```text
> ok
> 1|Mini-SQLite in Rust
> ```
> 如果你想亲眼看看 `.hex 0` 的防御效果，还可以试着运行 `cargo run -- /tmp/lab1.db ".hex 0"`，验证它是否安全报错而非崩溃。

## 常见排错清单

在完成本章实验时，如果你遇到异常输出，可以按下面这张对照表快速排查：

| 现象 | 常见原因 | 排查与解决方法 |
| :--- | :--- | :--- |
| `.hex 1` 看到的全是 `00` | 文件刚被 `touch` 创建为空文件（0 字节），或尚未执行任何建表语句 | 官方 `sqlite3` 在空库执行第一条 DDL 前不会写入 Page 1；先执行一条 `CREATE TABLE` |
| 打开官方建好的库报 `ExternalJournalPresent` | 官方 `sqlite3` 在 WAL 模式下仍开着连接，或者异常退出留下了 `-wal`/`-shm` 文件 | 先用 `sqlite3 /tmp/x.db "PRAGMA wal_checkpoint(TRUNCATE);"` 并正常退出 |
| `.dbinfo` 显示 `page size` 报错 `UnsupportedFeature` | 目标库由特殊工具或 `PRAGMA page_size = 1024/8192` 创建 | 这是 Level 2 契约的正常保护行为；用 `PRAGMA page_size = 4096; VACUUM;` 重建即可 |
| REPL 中看不到 `mini-sqlite>` 提示符 | 管道非交互输入时 `stdout` 缓冲或未调用 `stdout.flush()` | 确认 `run_repl` 中紧跟 `print!` 后调用了 `stdout.flush()?` |

## 本章总结与延伸思考题

通过这一章的实战，你已经拥有了第一件趁手的底层工具，并建立起对 SQLite 磁盘世界的直观手感：

- 亲眼在十六进制转储中定位了 SQLite 3.55 文件的魔数、页大小（`0x1000 = 4096`）、版本号、Page 1 偏移 100 处的 `sqlite_schema` B-Tree 页头，以及页尾逆向生长的记录载荷。
- 从 OS 页对齐、SSD 写放大、B+Tree 扇出与 Freelist 零碎片复用三个层次，理解了为什么 4096 字节定长页是现代单机数据库的核心抽象。
- 掌握了大端序（Big-Endian）与小端 CPU 之间的常见陷阱，明白了跨引擎互测为何不可替代。
- 完整阅读并验证了 `src/main.rs`、`src/repl.rs` 与 `format_hex_dump` 的真实实现。

合上本章之前，不妨思考下面三道延伸问题：

1. **思考题 1**：如果一个 `.db` 文件总共有 2 页（8192 字节），你在 REPL 中输入 `.hex 1 4096` 查看整个 Page 1，为什么中间从偏移 `0x0070` 到 `0x0fa0` 之间几乎全是大片连续的 `00`？随着你不断执行 `CREATE TABLE` 往 `sqlite_schema` 里新增表，这片空白区域会从哪一端向哪一端收缩？
2. **思考题 2**：我们在 `repl.rs` 的 `.hex` 命令中看到，它先用 `file.seek(SeekFrom::Start(offset))` 再 `file.read(&mut buf)`。如果将来我们要在多线程环境中并发读取同一个 `File` 的不同页，这种 `seek + read` 组合会出现什么严重的并发 Bug？（提示：这正是第 3 章引入 `pread`/`pwrite` 的直接导火索！）
3. **思考题 3**：尝试扩展 `.hex` 命令，支持在终端中把 Page 1 的前 100 字节文件头区域与后面的 B-Tree 页头区域用空行隔开标注，方便肉眼一眼区分边界。

下一章，我们将正式把显微镜对准 Page 1 最前面的 100 个字节，用 Rust 强类型系统把 `PageId(NonZeroU32)`、`RowId`、`Value` 与 `DatabaseHeader` 锻造成坚不可摧的类型基石。

## 阶段源码实验（v5）

以下是从**独立教学标签 `v5-ch01-hex-repl`** 读取的完整阶段测试。保留 v1–v4 历史，使用 v5 教学分支。本章较晚出现的完整 SQL 或整库审核实验在 `v5-ch24-final` 运行。请在学习副本切换标签，勿切换有未提交修改的工作区。

```bash
git switch --detach v5-ch01-hex-repl
cargo test --offline --locked --test chapter_01
```

文件 `tests/chapter_01.rs`：

```rust
use mini_sqlite::hex::{dump, read_page_prefix};
#[test]
fn read_second_page_and_reject_zero() {
    let mut b = std::io::Cursor::new(vec![0; 8192]);
    b.get_mut()[4096] = 0xab;
    let p = read_page_prefix(&mut b, 2, 3).unwrap();
    assert_eq!(p, vec![0xab, 0, 0]);
    assert!(dump(&p).contains("ab 00 00"));
    assert!(read_page_prefix(&mut b, 0, 1).is_err());
}
```

阶段全部测试：`cargo test --offline --locked`。全书阶段复核：`python3 book/verify_chapter_versions.py --edition v5`。
