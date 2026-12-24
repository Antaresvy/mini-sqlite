# 第 1 章：十六进制透视与交互式 REPL

要找到刚插入的 `hello-rust`，你可以先问数据库，也可以只读磁盘字节。后一种方法能帮我们检查自己写的引擎。比如页号少减了 1，读到的仍可能是合法的表页，只是那张表里的记录全都对不上。

本章先用 SQLite 3.55.0 建库，沿着文件头、页头和 Cell 指针走到字符串，再用 Rust 实现十六进制转储和交互式命令行。最后把 Rust 写出的库交给 SQLite 检查。

## 真实场景：用显微镜看一个 SQLite 3.55 文件

**建库实验（`ch1`、`ch24` 均可）**。在仓库根目录下打开 Bash，确认 `sqlite3 -version` 的首项是 `3.55.0`。建库用独立临时目录，避免重复运行时混入上一次的表。后面的实验在同一个终端里沿用 `$lab` 和 `$db`。`-init /dev/null` 跳过个人启动设置，显式选用 4096 字节页，以便逐字节对照。请保留建表语句中的空格，因为表定义本身也要占用页尾空间。

```bash
lab=$(mktemp -d)
db="$lab/ch01.db"
sqlite3 -init /dev/null "$db" <<'SQL'
PRAGMA page_size = 4096;
CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT);
INSERT INTO items VALUES (1, 'hello-rust');
SQL
wc -c < "$db"
```

```text
8192
```

文件恰好占两页。下面四段带 ASCII 栏的转储都用 `ch24` 的完整工具生成。先用学到第 1 章时的代码动手也可以，章末有单独的 `ch1` 命令。

**读文件头与 Page 1 页头（`ch24`）**。我们要跨过 100 字节的文件头，看到后面紧接着的页头和第一个指针，所以先取 128 字节。

```bash
cargo run --offline --locked -q -- "$db" ".hex 1 128"
```

```text
00000000  53 51 4c 69 74 65 20 66  6f 72 6d 61 74 20 33 00  |SQLite format 3.|
00000010  10 00 01 01 00 40 20 20  00 00 00 02 00 00 00 02  |.....@  ........|
00000020  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 04  |................|
00000030  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 00  |................|
00000040  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
00000050  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 02  |................|
00000060  00 2e 9d 98 0d 00 00 00  01 0f b1 00 0f b1 00 00  |................|
00000070  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
```

为了分清文件头和页头，下面所有区间都含起点、不含终点。先从地址栏读出行首偏移，再加上行内从零开始的列号。

| 文件偏移 | 字节 | 含义 |
| :--- | :--- | :--- |
| `0x0000..0x0010` | `SQLite format 3\0` | 16 字节魔数，含结尾的 NUL |
| `0x0010..0x0012` | `10 00` | 页大小按大端序读出 `0x1000 = 4096` |
| `0x0012..0x0018` | `01 01 00 40 20 20` | 读写版本均为 1，每页保留 0 字节，三个载荷分数为 64、32、32 |
| `0x0018..0x0020` | `00 00 00 02 00 00 00 02` | 建表、插入分别提交，`change_counter = 2`，`db_size_pages = 2` |
| `0x0028..0x0030` | `00 00 00 01 00 00 00 04` | `schema_cookie = 1`，`schema_format = 4` |
| `0x0038..0x003c` | `00 00 00 01` | UTF-8 编码 |
| `0x005c..0x0060` | `00 00 00 02` | `version_valid_for = 2`，与修改计数器相等 |
| `0x0060..0x0064` | `00 2e 9d 98` | `0x002e9d98 = 3_055_000`，即 SQLite 3.55.0 |
| `0x0064..0x006c` | `0d 00 00 00 01 0f b1 00` | 表叶页，首个空闲块偏移为 0，1 条 Cell，内容区从 `0x0fb1` 开始，碎片为 0 字节 |
| `0x006c..0x006e` | `0f b1` | 第一个 Cell 指针指向页内 `0x0fb1 = 4017` |

**读 Page 1 页尾（`ch24`）**。这页只有一条记录，内容区起点与第一个指针恰好相等。记录占 `4096 - 4017 = 79` 字节，因此取最后五行，一共 80 字节。第一行开头的 `00` 仍在记录外。

```bash
cargo run --offline --locked -q -- "$db" ".hex 1 4096" | tail -n 5
```

```text
00000fb0  00 4d 01 06 17 17 17 01  7b 74 61 62 6c 65 69 74  |.M......{tableit|
00000fc0  65 6d 73 69 74 65 6d 73  02 43 52 45 41 54 45 20  |emsitems.CREATE |
00000fd0  54 41 42 4c 45 20 69 74  65 6d 73 20 28 69 64 20  |TABLE items (id |
00000fe0  49 4e 54 45 47 45 52 20  50 52 49 4d 41 52 59 20  |INTEGER PRIMARY |
00000ff0  4b 45 59 2c 20 74 69 74  6c 65 20 54 45 58 54 29  |KEY, title TEXT)|
```

从 `0x0fb1` 往后读，`4d 01` 给出 77 字节载荷和 `rowid = 1`。这两个 Varint 都只占一个字节，因为最高位是 0。紧随其后的 `06` 说明记录头共 6 字节，包含这个长度字节本身。其余五个字节 `17 17 17 01 7b` 是 `sqlite_schema` 五列的 Serial Type。

| 文件偏移 | Serial Type | 列值与长度 |
| :--- | :--- | :--- |
| `0x0fb9..0x0fbe` | `17` | `type` 为 `table`，5 字节 |
| `0x0fbe..0x0fc3` | `17` | `name` 为 `items`，5 字节 |
| `0x0fc3..0x0fc8` | `17` | `tbl_name` 也为 `items`，5 字节 |
| `0x0fc8` | `01` | `02` 是 1 字节整数，给出 `rootpage = 2` |
| `0x0fc9..0x1000` | `7b` | `sql` 是 55 字节的建表语句，末尾没有分号 |

这里的文本类型码是十六进制。`0x17 = 23` 对应 `(23 - 13) / 2 = 5` 字节，`0x7b = 123` 对应 `(123 - 13) / 2 = 55` 字节。把记录头也算上，`6 + 5 + 5 + 5 + 1 + 55 = 77`，正好与载荷长度相符。

**读 Page 2 页头（`ch24`）**。`rootpage = 2` 把我们带到文件偏移 `0x1000`。这里直接从表叶页标志 `0d` 开始。

```bash
cargo run --offline --locked -q -- "$db" ".hex 2 32"
```

```text
00001000  0d 00 00 00 01 0f f1 00  0f f1 00 00 00 00 00 00  |................|
00001010  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
```

**读 Page 2 页尾（`ch24`）**。页内偏移 `8..10` 处的 `0f f1` 指向页内 `0x0ff1 = 4081`。加上本页的文件起点，得到 `0x1000 + 0x0ff1 = 0x1ff1`。

```bash
cargo run --offline --locked -q -- "$db" ".hex 2 4096" | tail -n 1
```

```text
00001ff0  00 0d 01 03 00 21 68 65  6c 6c 6f 2d 72 75 73 74  |.....!hello-rust|
```

文件偏移 `0x1ff0` 的 `00` 在记录外。真正的 Cell 占 `0x1ff1..0x2000`，恰好 15 字节。

| 页内偏移 | 原始字节 | 含义 |
| :--- | :--- | :--- |
| `0x0ff1` | `0d` | 载荷长度 Varint 为 13 字节 |
| `0x0ff2` | `01` | `rowid = 1`，也就是 `id = 1` |
| `0x0ff3` | `03` | 记录头长 3 字节，含自身 |
| `0x0ff4` | `00` | `id` 的 Serial Type 为 0，`INTEGER PRIMARY KEY` 已存入 `rowid`，记录体无需重复存储 |
| `0x0ff5` | `21` | `title` 的 Serial Type 为 `0x21 = 33`，文本长度为 `(33 - 13) / 2 = 10` 字节 |
| `0x0ff6..0x1000` | `68 65 6c 6c 6f 2d 72 75 73 74` | UTF-8 文本 `hello-rust`，没有 NUL 终止符 |

再算一次长度。记录头与正文合计 `3 + 10 = 13` 字节，加上长度和行号两个单字节 Varint，共 `1 + 1 + 13 = 15` 字节。最后一个字符 `t` 正好落在本页的最后一个字节。

把这两张 B-Tree 页放在一起，就能看清文件头对页内布局的影响。

| 对比项 | Page 1（`PageId::ROOT`） | 其他 B-Tree 页 |
| :--- | :--- | :--- |
| **文件起始字节偏移** | `0`（`0x00000000`） | `(page_id - 1) * 4096`（Page 2 为 `0x00001000`） |
| **前 100 字节用途** | 100 字节 SQLite 数据库文件头 | 无文件头，直接用于 B-Tree 页头与数据 |
| **B-Tree 页头起始偏移** | 页内偏移 `100`（`0x64`） | 页内偏移 `0`（`0x00`） |
| **Cell 指针数组起始偏移** | 叶子页 `108`（`0x6c`），内部页 `112`（`0x70`） | 叶子页 `8`（`0x08`），内部页 `12`（`0x0c`） |
| **Cell 内容区生长方向** | 从页内偏移 `4096` 向低地址生长 | 从页内偏移 `4096` 向低地址生长 |

短短两屏十六进制输出，已经把 SQLite 整个单文件存储引擎的骨架展露无遗：**本实验及本书实现的数据库按 4096 字节对齐切分成页，Page 1 独享前 100 字节文件头，页内元数据向后生长、记录内容从页尾向前生长**。

## 为什么是 4096 字节：定长页的底层哲学

在动手写代码之前，我们必须用三层视角彻底搞明白一个根本问题：为什么 SQLite 采用**定长页（Fixed-Size Page）**，且默认页大小通常为 **4096 字节**？同一 SQLite 文件内页大小固定，官方允许 512–65536 字节的二次幂；本书只支持 4096 字节。其他存储引擎同样有块式组织，但不等同于 SQLite 的可直接计算偏移的物理页（例如 RocksDB 的 SST 数据块是近似大小目标，压缩后的实际长度可变）。

### 第一层：硬件与操作系统的物理现实

磁盘和操作系统内核从来不是按“1 个字节”来搬运数据的：

1. **操作系统虚拟内存页（OS Page）**：在绝大多数 x86_64 Linux、Windows 以及主流服务器上，操作系统的页缓存（Page Cache）与 MMU 页表粒度正是 **4096 字节（4 KiB）**。在操作系统页同为 4096 字节的条件下，对齐的数据库读写不会跨过两个缓存页边界。这有助于减少额外跨页处理；实际缺页、缓存命中、设备请求次数和锁行为仍取决于系统及访问状态。
2. **现代 NVMe SSD 与高级格式磁盘（4Kn）**：现代固态硬盘的最小物理编程页（NAND Page）通常是 4 KiB、8 KiB 或 16 KiB，传统机械硬盘也早已从 512 字节演进为 4096 字节物理扇区。如果数据库页大小小于 4 KiB（例如早期 SQLite 的 1024 字节默认页），小于设备写入粒度的更新可能触发 **Read-Modify-Write（读–改–写）** 并增加写放大；具体是否发生取决于文件系统、控制器缓存、FTL 与写入合并机制。

### 第二层：B+Tree 扇出与树高平衡

冷缓存点查询的随机页访问次数与 B-Tree 的树高相关；实际查询延迟还取决于缓存、访问路径、比较和计算代价。页大小直接决定了 B+Tree 内部节点能容纳多少个子节点指针（即扇出 Fanout）：

- 在 SQLite 的 Table B-Tree 内部页（`0x05`）中，每个 Cell 仅包含 4 字节左子页号 + 1–9 字节 `rowid` Varint（通常约 6–10 字节），加上 2 字节 Cell 指针，平均每条索引项仅占约 **12 字节**。
- 一页 4096 字节扣除 12 字节页头后可用 4084 字节，单页扇出可达 **340+**。
- 一棵高度仅为 **3 层**的 4096 字节 B+Tree，内部节点扇出为 `340 × 340 ≈ 115,600` 个叶子页；若每个叶子页存 50 行记录，**仅仅 3 次页读取就能定位近 600 万行数据**，4 层更是可以覆盖超过 10 亿行！

如果页太小（比如 512 字节），在相同每 Cell 约 12 字节的估算下扇出降到约 40；给定数据量及叶页容量，树高可能增加，不能直接推导为翻倍；如果页太大（比如 65536 字节），虽然扇出更高，但修改区区 20 字节的一行记录时，Rollback Journal 或 WAL 也必须整页拷贝 64 KiB，造成巨大的日志写放大与缓存内存浪费。**4096 字节恰好落在随机读树高、日志写放大与 OS 页对齐三者交汇的黄金甜点区**。

### 第三层：缓存管理与空间复用的系统不变量

把整个 `.db` 文件切分成编号为 `1, 2, 3, ...` 的等长 4096 字节块后，存储引擎立刻获得两个极度优雅的系统不变量：

- **O(1) 物理寻址**：任意页 `PageId(p)` 在主 `.db` 文件中的字节偏移永远是 `(p - 1) * 4096`，无需任何外部“页号→文件偏移”映射表。
- **按页回收与复用**：当一张表被 `DROP TABLE` 或大量行被 `DELETE` 时，被腾空的 4096 字节页可以直接挂入 Freelist 空闲链表；下次任何其他表需要新页时直接摘下来复用，这使完整空闲页可以被同样大小的新页复用，但不保证页内、文件布局或物理设备没有碎片。

> **💡 SQLite 内核揭秘：从 1024 字节到 4096 字节的历史跨越**
> 从 2004 年 SQLite 3.0.0 到 2016 年的整整 12 年里，SQLite 的默认页大小其实是 **1024 字节**（为了照顾早期 32 位嵌入式设备的极小内存）。直到 **SQLite 3.12.0（2016 年 3 月）**，开发团队才正式将默认页大小提升至 **4096 字节**。SQLite 官方说明这一默认值更适合现代硬件，实际收益随工作负载而变（见 [3.12.0 默认页大小变更](https://sqlite.org/pgszchng2016.html)）。另外，在 100 字节文件头中，页大小字段只占 2 字节（`u16`），最大只能存 `65535`，于是 SQLite 规定了一个著名特例：**当这两字节的值为 `1` 时，实际含义代表 `65536` 字节**！我们在第 2 章的 `DatabaseHeader::parse` 中会精确处理这一特例。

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

来看看如果不慎把 `from_be_bytes` 写成了 `from_ne_bytes`（或 `from_le_bytes`），解析上面 `$db` 文件头偏移 `16..18` 的字节 `[0x10, 0x00]` 会发生什么：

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

写入端也可能出错。小端机器上，`4096u16.to_ne_bytes()` 得到 `00 10`。读回时如果又用了 `from_ne_bytes`，自己的往返测试仍会通过。让另一个实现读这份数据，才能暴露读写双方共有的错误。

**字节序反例（`ch1`、`ch24` 均可）**。只在副本上把文件偏移 16 起的两个字节改成 `00 10`。`conv=notrunc` 保留其余数据，以便把失败归因于页大小。下面记录了 SQLite 3.55.0 的标准错误，退出码应为 1。

```bash
cp "$db" "$lab/broken.db"
printf '\000\020' | dd of="$lab/broken.db" bs=1 seek=16 conv=notrunc 2>/dev/null
sqlite3 -init /dev/null "$lab/broken.db" "SELECT * FROM items;"
```

```text
Parse error in 4th command line argument: file is not a database (26)
```

> **💡 SQLite 内核揭秘：为什么 SQLite 宁愿在 x86 上多做一次字节翻转，也要坚持大端序？**
> 一方面，大端序让任何十六进制转储工具（如 `hexdump` 或 `.hex`）里的数字从左到右直接符合人类阅读习惯——看到 `00 00 00 02` 一眼就知道是 `2`，看到 `10 00` 一眼就知道是 `4096`，无需在大脑里倒序重排字节；另一方面，更重要的是**跨平台文件可移植性**——你在 ARM64 手机上生成的 SQLite `.db` 文件，拷贝到大端序的 PowerPC/s390x 服务器或 x86_64 笔记本上，无需任何转换就能直接打开。此外，在现代 CPU 上，大端转换仅对应一条单周期指令（x86 的 `bswap` / ARM 的 `rev`），开销几乎为零。

## 生产级实现一：`format_hex_dump` 纯函数

**完整实现（`ch24`）**。现在来看 `mini-sqlite` 中真正用于 `.hex` 命令的格式化函数，它位于 `src/format/header.rs` 的末尾。注意它如何优雅地处理**任意非 16 字节对齐的尾行**、**第 8 字节后的视觉分组空格**以及**可打印 ASCII 过滤**：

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

**完整实现（`ch24`）**。接下来我们构建命令行入口 `src/main.rs`。为了同时支持两种高频工作流——**交互式探索（REPL）**和**脚本化单条命令批处理（适合和官方 `sqlite3` 做自动化对比测试）**——我们设计了两个可选位置参数：`[db]` 与 `[cmd]`：

- `mini-sqlite`：不传参数，直接打开纯内存库 `:memory:` 并进入交互式 REPL。
- `mini-sqlite "$db"`：打开或创建指定文件库并进入交互式 REPL。
- `mini-sqlite "$db" ".hex 1 128"` 或 `mini-sqlite "$db" "SELECT * FROM items;"`：执行单条元命令或 SQL，在成功执行后由 `main` 调用可返回错误的 `close_for_handoff()`，确认交接屏障再退出。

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

**完整实现（`ch24`）**。现在来看 `src/repl.rs` 的完整实现。它把以点号 `.` 开头的诊断元命令（`.help`、`.dbinfo`、`.tables`、`.schema`、`.hex`、`.checkpoint`、`.quit`）和普通 SQL 语句统一纳入 `execute_repl_command` 调度：

```rust
// src/repl.rs
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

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
            let cat = db.session_catalog()?;
            let names: Vec<&str> = cat.tables.iter().map(|t| t.name.as_str()).collect();
            if !names.is_empty() {
                println!("{}", names.join("  "));
            }
            return Ok(());
        }
        ".schema" => {
            let cat = db.session_catalog()?;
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

这里的 `.tables` 和 `.schema` 调用当前会话的 `session_catalog()`，因此可以读取本次事务尚未提交的 DDL，并遵守已有读快照。依次执行 `BEGIN;`、`CREATE TABLE pending(x);`、`.tables`、`.schema`、`ROLLBACK;`、`.tables`，应先能看到 pending，回滚后不再看到它。不要把元命令的目录查询改成独立连接读取。

细看 `.hex` 分支的这几行代码，它把我们前面总结的所有防御性细节全部落地了：

1. **合法性在边界拦截**：`PageId::try_from_u32(raw_page, ".hex command")?` 如果用户输入 `.hex 0`，立刻返回 `Error::Corrupt("unexpected zero PageId while reading .hex command")`，绝不会发生 `0 - 1` 的整数下溢。
2. **精确计算 1-based 页偏移**：`page_id.file_offset(SUPPORTED_PAGE_SIZE as usize)` 严格执行 `(page_id - 1) * 4096`。输入 `.hex 1` 从偏移 `0x00000000` 开始，输入 `.hex 2` 从偏移 `0x00001000` 开始。
3. **封顶读取长度与截断安全**：`limit.min(SUPPORTED_PAGE_SIZE as usize)` 防止用户误敲 `.hex 1 999999999` 触发巨额内存分配；同时用 `file.read(&mut buf)?` 返回实际读到的字节数 `n`，再把 `&buf[..n]` 传给 `format_hex_dump`，即便文件被截断也能安全输出已存在的部分，绝不 panic。
4. **REPL 循环的错误隔离**：在 `run_repl` 中，单条命令失败只通过 `eprintln!("Error: {err}");` 打印错误并继续等待下一条输入，绝不因为用户敲错一条 SQL 就把整个交互会话踢出去。

> **🦀 Rust 惯用法与避坑：为什么 `print!("mini-sqlite> ")` 后面必须 `stdout.flush()?`？**
> `print!` 打印的提示符没有换行符，显式刷新能及时送出已写入的内容。还要留意迭代顺序。当前 `run_repl` 的 `for` 循环先读取一行，才进入循环体打印提示符。因此刚启动时需要先输入命令，`.quit` 那一行也会留下提示符。要在输入前看到提示符，应先打印并刷新，再调用 `read_line`。

## 设计权衡与工程取舍

回顾本章的 REPL 与 `.hex` 实现，我们有意识地做出了几项克制的权衡：

| 设计点 | 本章选择 | 未选方案与权衡理由 |
| :--- | :--- | :--- |
| **行编辑体验** | 标准库 `io::stdin().lock().lines()` | 未引入 `rustyline` / `reedline`（虽然支持方向键历史记录，但会引入大量终端控制依赖，偏离“8 依赖极简内核”原则） |
| **输出格式** | 与 `sqlite3 -list -nullvalue NULL` 一致的竖线 `\|` 分隔格式 | 对照时需要统一表头、NULL、BLOB 及文本转义约定；mini 默认打印列名，而官方 sqlite3 默认不输出表头。批量 API 仅返回最后一个结果表，不等同于官方 CLI 的全部输出 |
| **`.hex` 读取通道** | 直接 `File::open(path)` 读取主 `.db` 磁盘字节 | 让 `.hex` 成为客观的“磁盘照妖镜”——你能清楚看到未 Checkpoint 前主 `.db` 尚未变化、执行 `.checkpoint` 后主 `.db` 字节立刻更新的真实物理过程 |
| **单行语句输入** | REPL 按行提交 | 保持 `repl.rs` 精炼在 120 行左右；多行脚本可通过 `mini-sqlite db.db "SQL1; SQL2;"` 或管道传入 |

## 单元测试：锁死 `format_hex_dump` 与边界行为

**单元测试示例（`ch24`）**。虽然 `format_hex_dump` 只有不到 30 行，但写出覆盖典型场景（16 字节对齐、非对齐尾行、非零基址、不可打印控制字符）的单元测试，能确保这把显微镜永远精准：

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

第二个断言里，`fe` 与左竖线之间有 39 个空格。`fe` 自带 1 个尾随空格，12 个空位各补 3 个空格，再加上分组和 ASCII 栏前的两个空格。这样即使末行只有 4 字节，右边的 ASCII 栏仍能对齐。

## 动手实验：与官方 `sqlite3` 进行第一次物理互测

沿用开头的 `$db`。下面的标签指命令所需的源码版本，切换时请使用干净的学习副本。可以在两个副本间切换工作目录，保留同一终端里的临时路径。

### 读取第二页（`ch1`）

`ch1` 打开已有文件，`.hex` 需要同时给出页号和字节数。试着把三行输入送入 REPL。

```bash
printf '%s\n' .help '.hex 2 16' .quit | cargo run --offline --locked -q -- "$db"
```

```text
.hex PAGE BYTES | .quit
00000000: 0d 00 00 00 01 0f f1 00 0f f1 00 00 00 00 00 00
```

这一版的 `00000000` 是本次读取的起点。对照前面 `ch24` 的 `00001000`，两边的首行字节完全相同。`ch1` 还没有 ASCII 栏、`.dbinfo` 或 SQL 执行器。

### 拒绝零页号（`ch1`）

单条命令模式下，下面的命令应返回退出码 1。先检查页号能避免在计算 `page - 1` 时发生下溢。

```bash
cargo run --offline --locked -q -- "$db" ".hex 0 16"
```

```text
Error: 1-based page and at most 4096 bytes
```

### 从文件头读到查询结果（`ch24`）

把完整 REPL 的输出和开头的手算结果对照。文件页数来自头部，表名来自第一页，查询走到第二页。末尾保留了处理 `.quit` 时打印的提示符，省略行尾空格。

```bash
printf '%s\n' .dbinfo .tables 'SELECT * FROM items;' .quit | cargo run --offline --locked -q -- "$db"
```

```text
mini-sqlite v0.1.0 (enter .help for usage, .quit to exit)
mini-sqlite> database page size:  4096
write format:        1
read format:         1
reserved bytes:      0
file change counter: 2
database page count: 2
freelist page count: 0
schema cookie:       1
schema format:       4
text encoding:       1 (utf8)
sqlite version:      3055000
mini-sqlite> items
mini-sqlite> id|title
1|hello-rust
mini-sqlite>
```

### 由 Rust 写库，用 SQLite 复查（`ch24`）

换一个新文件。先确认 Rust 命令成功退出，再用 SQLite 检查结构并读出行值。这样既检查了页面布局，也能发现把文本长度或列序写错的问题。

```bash
cargo run --offline --locked -q -- "$lab/books.db" "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT); INSERT INTO books VALUES (1, 'Mini-SQLite in Rust');"
sqlite3 -init /dev/null -list "$lab/books.db" "PRAGMA integrity_check; SELECT * FROM books;"
```

```text
ok
1|Mini-SQLite in Rust
```

在带有 `ch1` 标签的 `main` 仓库根目录运行 `python3 book/verify_samples.py`，可以用 SQLite 3.55.0、已缓存依赖的 Cargo 和 Python 3 重放上述实验及附录 A 的文件头示例。维护书稿时可加 `--write` 更新命令下方的输出，校验器会保留手写解释。

## 常见排错清单

在完成本章实验时，如果你遇到异常输出，可以按下面这张对照表快速排查：

| 现象 | 常见原因 | 排查与解决方法 |
| :--- | :--- | :--- |
| `ch1` 的 `.hex 1 128` 没有输出 | 文件刚被 `touch` 创建为空文件（0 字节），或尚未执行任何建表语句 | 官方 `sqlite3` 在空库执行第一条 DDL 前不会写入 Page 1；先执行一条 `CREATE TABLE` |
| `ch24` 打开官方建好的库报 `ExternalJournalPresent` | 官方 `sqlite3` 在 WAL 模式下仍开着连接，或者异常退出留下了 `-wal`/`-shm` 文件 | 先用 `sqlite3 "$db" "PRAGMA wal_checkpoint(TRUNCATE);"` 并正常退出 |
| `ch24` 的 `.dbinfo` 显示 `page size` 报错 `UnsupportedFeature` | 目标库由特殊工具或 `PRAGMA page_size = 1024/8192` 创建 | 这是 Level 2 契约的正常保护行为；用 `PRAGMA page_size = 4096; VACUUM;` 重建即可 |
| REPL 中看不到 `mini-sqlite>` 提示符 | `ch1` 不打印提示符，`ch24` 先读行再打印 | 输入 `.help` 并回车，观察帮助和提示符的顺序 |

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

## 阶段源码实验

在干净的学习副本内切换到 `ch1`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch1
cargo test --offline --locked --test chapter_01
cargo test --offline --locked
```

下面是 `ch1` 中的 `tests/chapter_01.rs` 全文。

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

#[test]
fn partial_page_prefix_stops_at_eof_and_rejects_oversize() {
    let mut b = std::io::Cursor::new(vec![1; 4099]);
    assert_eq!(read_page_prefix(&mut b, 2, 8).unwrap(), vec![1; 3]);
    assert!(read_page_prefix(&mut b, 2, 4097).is_err());
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
