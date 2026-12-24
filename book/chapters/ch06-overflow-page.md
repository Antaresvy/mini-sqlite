# 第 6 章：Overflow Page 溢出页链与精确阈值数学

> **运行版本**　章末独立实验使用 `ch6`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

上一章结尾我们留下了一个尖锐的问题：一个标准 4096 字节的 `TableLeaf` 槽页，扣除 8 字节页头和 2 字节指针后，最多只能容纳 `4086` 字节的单个 Cell。如果用户插入一篇 10KB 的 Markdown 文章、一张 200KB 的缩略图 BLOB，或者对一个 1200 字节的长 URL 字段建立索引，B-Tree 页面该怎么办？

答案是 **Overflow Page（溢出页链）**。本章我们将深入 SQLite 规范中最容易写错、也是字节级兼容性成败关键的**本地载荷阈值数学公式**（精确到 1 字节的 `X = 4061`、`X = 1002` 与 `M = 489`），亲手推导官方真实案例（1204 字节索引记录为何精确拆成 `489B 本地 + 715B 溢出`），并在 `src/storage/overflow.rs` 中实现带 OOM 物理容量拦截与环路防御的溢出链读取器 `read_payload()`。

> **📌 里程碑边界说明（M1 只读兼容 → M2 写路径）**：
> 按照本书渐进式里程碑节奏，本章聚焦于 **Overflow 磁盘格式数学、阈值计算 `compute_local_payload_len()` 以及安全读取与拼接 `read_payload()`**——有了它们，第 7 章就能无损读取官方 `sqlite3` 生成的支持范围和载荷资源上限内的大行与多级 B-Tree！而溢出页的分配写入 `store_overflow_payload()` 与回收释放 `free_overflow_chain()` 需要依赖 Freelist 页面分配器，我们将在 **第 9 章（B-Tree 插入分裂）** 与 **第 10 章（删除合并与 Freelist）** 中完整展开其写路径。

---

## 6.1 为什么不能把大记录直接塞进叶页，也不能全部扔到页外？

面对一条 10KB 的记录，新手通常会想到两个极端方案，但它们在工程上都行不通：

### 反例 1：允许单个 Cell 跨连续多页存放

如果把 10KB 记录直接平铺在连续的 3 个物理页上，整个 B-Tree 的“定长页”抽象瞬间瓦解——分页缓存（Pager）、槽页指针偏移、页分裂算法以及 WAL 帧格式（每帧包含一个 4096 字节页镜像，另有帧头）全部要推倒重来。

### 反例 2：只要超过阈值，就把整条 Payload 全部搬到溢出页，本地留 0 字节

看起来很省事，但仔细想想代价有多高：
- 假设一张表有 `(id INTEGER PRIMARY KEY, status INT, title TEXT, body TEXT)`，其中 `body` 占 8KB。用户频繁执行 `SELECT id, title FROM posts WHERE status = 1`。
- 如果本地留 0 字节，**哪怕只读取最前面的 `status` 列，也必须额外发起一次随机磁盘 I/O 跳到溢出页**！
- 更致命的是 **Index B-Tree**：索引页需要在每次二分查找时快速比较键值前缀，而且每个内部页必须至少能容纳 4 条 Cell 以保证 B-Tree 的扇出（fanout）不至于退化成链表。如果单条大索引键独占整页，B-Tree 就会失去平衡性！

### SQLite 的折中艺术：本地前缀 + 单向溢出页链

SQLite 的解法兼顾了“高扇出”与“前缀局部性”：
1. 当记录总载荷 `P` 不超过页类型上限 `X` 时，**100% 留在 B-Tree 页本地**，不产生任何溢出页，Cell 末尾也不附带溢出页指针。
2. 当 `P > X` 时，把前 `local_len` 字节（至少保留 `M = 489` 字节）留在 B-Tree 页本地，紧接着在 Cell 末尾追加一个 **4 字节大端 `u32` 的 `first_overflow` 页号**，指向由若干 4096 字节溢出页串联而成的单向链表。

[[DIAGRAM:overflow_layout]]

每个 4096 字节的溢出页结构极其简洁：

| 页内字节偏移 | 长度（字节） | 类型 | 含义 |
| :---: | :---: | :---: | :--- |
| `0..4` | 4 | `u32` (Big-Endian) | `next_overflow`：下一页溢出页的 1-based 页号；`0` 表示当前页是链表尾页 |
| `4..4096` | 4092 | `[u8; 4092]` | 本页携带的有效载荷切片（`OVERFLOW_CHUNK_CAPACITY = 4092`） |

最后一页若不足 4092 字节，剩余尾部字节是未使用的填充字节（读取时严格按剩余所需字节数 `need = (total_len - out.len()).min(4092)` 截断，绝不能把末尾垃圾字节拼进 Record）。

---

## 6.2 精确到 1 字节的 SQLite 溢出阈值数学

这是无数自制 SQLite 引擎翻车的重灾区：**只要本地载荷长度算差了哪怕 1 个字节，你的 Cell 解析器就会把 Record 数据错当成 4 字节 `first_overflow` 页号，或者把下一条记录当成溢出指针，导致整个数据库读出来全是乱码！**

我们直接对照 SQLite 官方文件格式规范（File Format §1.6 "B-tree Pages"），在可用页大小 $U = \text{PAGE\_SIZE} = 4096$（保留字节为 0）下，逐个推导四个核心常数。

### 四个核心常数（$U = 4096$）

1. **单溢出页有效容量**：
   $$C = U - 4 = 4096 - 4 = 4092\text{ 字节}$$
2. **最小本地载荷阈值 $M$**（对 Table Leaf、Index Leaf、Index Interior 通用）：
   $$M = \left\lfloor \frac{(U - 12) \times 32}{255} \right\rfloor - 23 = \left\lfloor \frac{4084 \times 32}{255} \right\rfloor - 23 = \left\lfloor \frac{130688}{255} \right\rfloor - 23 = 512 - 23 = 489\text{ 字节}$$
   *直觉解释*：$\frac{32}{255} \approx \frac{1}{8}$，扣除 12 字节页头和约 23 字节的 Cell 头部与指针开销后，即使每条记录都溢出，一个 4096 字节的 B-Tree 页至少也能放下约 8 条记录的本地前缀。
3. **Table B-Tree Leaf (`0x0D`) 最大本地载荷阈值 $X_{\text{table}}$**：
   $$X_{\text{table}} = U - 35 = 4096 - 35 = 4061\text{ 字节}$$
   *直觉解释*：表叶页允许一条大记录尽量独享整页而不必溢出。规范直接规定 `U - 35`，为页头、指针、长度和行号等元数据留出余量；这里不能用单独一条 Cell 的实际开销反推或改写这个固定阈值。
4. **Index B-Tree Leaf (`0x0A`) 与 Interior (`0x02`) 最大本地载荷阈值 $X_{\text{index}}$**：
   $$X_{\text{index}} = \left\lfloor \frac{(U - 12) \times 64}{255} \right\rfloor - 23 = \left\lfloor \frac{4084 \times 64}{255} \right\rfloor - 23 = \left\lfloor \frac{261376}{255} \right\rfloor - 23 = 1025 - 23 = 1002\text{ 字节}$$
   *直觉解释*：$\frac{64}{255} \approx \frac{1}{4}$！该公式使普通索引页具备容纳多个最大本地载荷 Cell（约 4 条）的容量，避免一条长键独占内部页；它不表示每个索引页实际始终含有至少 4 条记录。平衡算法另行维护结构。

> **💡 SQLite 内核揭秘：为什么 `TableInterior` (`0x05`) 的最大本地载荷是 0？**
> 因为 Table B+Tree 是严格的 B+Tree：数据只存储在叶页 `0x0D` 中，内部页 `0x05` 的 Cell 只包含 `[left_child: 4B][key: varint_i64]`，根本没有 Payload，也就不可能产生溢出页！而 Index B-Tree 是经典的 B-Tree，内部页 `0x02` 自身也承载完整的索引记录，因此 `IndexInterior` 与 `IndexLeaf` 共享完全相同的 `X = 1002` 与 `M = 489` 溢出规则！

### 当 $P > X$ 时，如何计算精确的 `local_len`？

最容易踩坑的地方来了！很多人以为“只要 $P > X$，本地就放 $X$ 字节（或者放 $M$ 字节）”。**错！这两种想法都与官方 SQLite 不兼容！**

SQLite 的真实设计目标是：**在尽量不浪费最后一个溢出页的前提下，让尽可能多的字节留在本地**。令溢出余数 $K$ 为：

$$K = M + ((P - M) \bmod (U - 4))$$

然后按以下分段规则决定最终的本地载荷长度 `local_len`：

$$\text{local\_len} = \begin{cases} P, & \text{if } P \le X \text{（无溢出页）} \\ K, & \text{if } P > X \text{ 且 } K \le X \\ M, & \text{if } P > X \text{ 且 } K > X \end{cases}$$

仔细品味这个公式的精妙之处：
- `(P - M) % 4092` 算的是“把最基本的 `M = 489` 字节留在本地后，剩下的部分按每页 4092 字节整页装填，最后还多出多少零头”。
- 如果把这份零头直接吸收到本地（即 `K = M + 零头`）之后，总本地长度依然不超过上限 `X`（`K <= X`），那么就把它留在本地——**这样刚好省下了一整个只装了几个零头字节的溢出页**！
- 如果加上零头后超过了 `X`（`K > X`），那就退回到最小本地阈值 `M = 489`，把多出来的部分放进新分配的最后一个溢出页。

### 实战演算：为什么 1204 字节的索引记录拆成 `489B 本地 + 715B 溢出`？

假设我们有一张表 `CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT); CREATE INDEX idx_body ON docs(body);`，插入一条 `body` 为 **1200 字节** 的字符串。

1. **先算索引 Record 的总长度 $P$**：
   - 索引 Record 包含两列：`(body, rowid)`。
   - `body` 长度 1200 字节，其 Serial Type 为 $1200 \times 2 + 13 = 2413$，编码成 Varint 占 **2 字节**（`0x92 0x6D`）。
   - 假设 `rowid = 1`，SQLite 使用 Serial Type `9`（常量整数 `1`，数据区占 0 字节），Serial Type 本身占 **1 字节**。
   - Record Header 长度字节本身占 **1 字节**（值 `4`）。
   - 因此整个索引 Record 总长度：
     $$P = 1\text{ (hdr\_len)} + 2\text{ (st\_body)} + 1\text{ (st\_rowid)} + 1200\text{ (body)} + 0\text{ (rowid=1)} = 1204\text{ 字节}$$
2. **在 Table Leaf (`0x0D`) 中存放这条记录**：
   - 表 Record 长度恰为 `1204` 字节：`INTEGER PRIMARY KEY` 在表 Record 中用 `NULL` 占位，Serial Type `0` 占 1B；文本 Serial Type 占 2B，加上 1B 头长 Varint，Header 共 4B，正文 1200B。
   - 因为 $P \le X_{\text{table}} = 4061$，**不触发溢出**，`local_len = P`，`has_overflow = false`！
3. **在 Index Leaf (`0x0A`) 中存放这条 `P = 1204` 字节的索引记录**：
   - 因为 $1204 > X_{\text{index}} = 1002$，**触发溢出**！
   - 代入 $K$ 公式：
     $$K = 489 + ((1204 - 489) \bmod 4092) = 489 + (715 \bmod 4092) = 489 + 715 = 1204$$
   - 检查 $K \le X_{\text{index}}$：$1204 \le 1002$ 为**假**！
   - 因此退回到 $M$：**`local_len = 489` 字节留在索引叶页本地，剩余 `1204 - 489 = 715` 字节写入第 1 个溢出页**，并在索引 Cell 末尾附带 4 字节 `first_overflow` 页号！

再来算一个更有趣的边界案例：**如果一条表记录长度正好是 $P = 4600$ 字节呢？**
- $4600 > X_{\text{table}} = 4061$，触发溢出。
- $K = 489 + ((4600 - 489) \bmod 4092) = 489 + (4111 \bmod 4092) = 489 + 19 = 508$。
- 检查 $508 \le 4061$ 为**真**！
- 所以 SQLite 在表叶页本地保留 **508 字节**，溢出页刚好塞满整整 **1 页（`4600 - 508 = 4092` 字节）**，一字节不剩，成功省掉了第 2 个溢出页！

| 场景示例 | 页类型 | 总载荷 $P$ | 阈值 $X$ | 余数 $K$ | 本地字节 `local_len` | 溢出字节 | 溢出页数 |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| 1200B 文本表行 | `TableLeaf` | 1204 | 4061 | — | 1204 | 0 | 0 |
| 1200B 文本索引行 | `IndexLeaf` | 1204 | 1002 | 1204 (> X) | **489** | **715** | 1 |
| 刚好省 1 页的表行 | `TableLeaf` | 4600 | 4061 | 508 (≤ X) | **508** | **4092** | 1 |
| 10KB 大表行 | `TableLeaf` | 10000 | 4061 | 1816 (≤ X) | **1816** | **8184** | 2 |
| 10KB 大索引行 | `IndexLeaf` | 10000 | 1002 | 1816 (> X) | **489** | **9511** | 3 |

---

## 6.3 编译期常量与 `compute_local_payload_len()` 实现

在 `src/storage/overflow.rs` 中，我们把上述公式全部实现为 Rust 的 `const` 常量与 `const fn`，使常量实参的计算可以在编译期求值，并便于编译器内联；运行期传入的载荷长度仍需实际计算：

```rust
// src/storage/overflow.rs
use std::collections::HashSet;

use bytes::{Bytes, BytesMut};

use crate::error::{Error, Result};
use crate::storage::freelist::{allocate_page, free_page};
use crate::storage::io::PAGE_SIZE;
use crate::storage::pager::{PageReader, PageWriter};
use crate::storage::slotted::BtreePageType;
use crate::types::PageId;

/// Bytes per overflow page available for payload (`4096 - 4 = 4092`).
pub const OVERFLOW_CHUNK_CAPACITY: usize = PAGE_SIZE - 4;

/// Minimum local payload threshold `M = ((U - 12) * 32 / 255) - 23 = 489` for `U = 4096`.
pub const MIN_LOCAL_PAYLOAD: usize = ((PAGE_SIZE - 12) * 32 / 255) - 23;

/// Maximum local payload threshold `X` before an overflow page chain is triggered:
/// - Table B-Tree Leaf (`0x0D`): `U - 35 = 4061` bytes.
/// - Index B-Tree Leaf (`0x0A`) & Interior (`0x02`): `((U - 12) * 64 / 255) - 23 = 1002` bytes.
#[inline]
pub const fn max_local_payload(page_type: BtreePageType) -> usize {
    match page_type {
        BtreePageType::TableLeaf => PAGE_SIZE - 35,
        BtreePageType::IndexLeaf | BtreePageType::IndexInterior => {
            ((PAGE_SIZE - 12) * 64 / 255) - 23
        }
        BtreePageType::TableInterior => 0,
    }
}

/// Compute `(local_payload_bytes, requires_overflow)` per SQLite's exact cell overflow specification.
#[inline]
pub const fn compute_local_payload_len(
    total_payload_len: usize,
    page_type: BtreePageType,
) -> (usize, bool) {
    let max_local = max_local_payload(page_type);
    if total_payload_len <= max_local {
        return (total_payload_len, false);
    }
    let surplus =
        MIN_LOCAL_PAYLOAD + ((total_payload_len - MIN_LOCAL_PAYLOAD) % OVERFLOW_CHUNK_CAPACITY);
    let local = if surplus <= max_local {
        surplus
    } else {
        MIN_LOCAL_PAYLOAD
    };
    (local, true)
}
```

> **🦀 Rust 惯用法与避坑：小心整数除法顺序与无符号下溢！**
> 1. 千万不要写成 `(PAGE_SIZE - 12) * (32 / 255)`，因为整数除法 `32 / 255 == 0` 会把结果直接归零！必须先乘后除：`((PAGE_SIZE - 12) * 32 / 255) - 23`。
> 2. 在 `compute_local_payload_len()` 中，`total_payload_len - MIN_LOCAL_PAYLOAD` 绝不会发生 `usize` 下溢（underflow），因为前一行已经确保 `total_payload_len > max_local`，而对于 `TableLeaf`（4061）与 `IndexLeaf`/`IndexInterior`（1002），均有 `max_local >= MIN_LOCAL_PAYLOAD`（489）。
> 3. 唯一例外是调用者误把 `BtreePageType::TableInterior` 传入且 `total_payload_len < 489`——因此在 `TableInteriorCellRef::parse()` 中根本不会调用 `compute_local_payload_len()`。

---

## 6.4 安全读取与拼接溢出链：`read_payload()` 的五道防线

从磁盘读取一条带有溢出链的 Record 时，我们面对的是**完全不可信的外部字节**。如果只是简单地 `BytesMut::with_capacity(total_len)` 然后顺着链表 `while next != 0` 一直读，只需要一个 8KB 的恶意 `.db` 文件就能把你的数据库进程打崩溃：

### 三种经典的损坏文件攻击向量

1. **OOM 预分配炸弹（Denial of Service）**：
   恶意文件只有一个 4KB 的 Page 1，却把某个 Cell 的 `payload_len` varint 篡改成 `0x7FFF_FFFF`（2 GiB）。如果代码盲目执行 `BytesMut::with_capacity(total_len)`，在读取第一个溢出页之前进程就已经因为内存耗尽被操作系统 OOM Killer 击毙！
2. **溢出链表成环（Infinite Loop）**：
   Page 3 的前 4 字节指向 Page 4，Page 4 的前 4 字节指回 Page 3（或者 Page 3 直接指向自己），`total_len` 设为 100MB。没有环检测的代码会陷入无限读取循环。
3. **非法回指 Page 1 / 链尾截断 / 链尾多出幽灵页**：
   - 溢出指针指向 `Page 1`（数据库文件头 + `sqlite_schema` 根页）在合法 SQLite 文件中绝对不可能出现；
   - 链表提前遇到 `next = 0`，但读到的总字节数还小于 `total_len`（截断损坏）；
   - 已经凑齐了 `total_len` 字节，但当前溢出页的 `next` 居然还不为 `0`（说明链表长度与声明载荷长度不一致，属于严重结构损坏）。

### `read_payload()` 的完整防御实现

现在我们逐行研读 `src/storage/overflow.rs` 中的 `read_payload()`，看它如何用优雅且紧凑的 Rust 代码一次击破全部五类异常：

```rust
// src/storage/overflow.rs
/// Reassemble a full cell payload across `local_bytes` and its optional `first_overflow` page chain.
///
/// Guards against:
/// 1. Corrupt `total_len` exceeding physical database capacity (preventing OOM pre-allocation).
/// 2. Cyclic overflow pointers (`visited` set + `page_count` step limit).
/// 3. Prematurely terminated or trailing extra overflow pages.
pub fn read_payload(
    reader: &impl PageReader,
    total_len: usize,
    local_bytes: &[u8],
    first_overflow: Option<PageId>,
) -> Result<Bytes> {
    if first_overflow.is_none() {
        if local_bytes.len() != total_len {
            return Err(Error::Corrupt(format!(
                "non-overflow cell local len {} != declared payload len {total_len}",
                local_bytes.len()
            )));
        }
        return Ok(Bytes::copy_from_slice(local_bytes));
    }

    if total_len <= local_bytes.len() {
        return Err(Error::Corrupt(
            "overflow pointer present on cell whose local bytes already satisfy total_len".into(),
        ));
    }

    let max_db_pages = reader.page_count() as usize;
    let max_possible = local_bytes
        .len()
        .saturating_add(max_db_pages.saturating_mul(OVERFLOW_CHUNK_CAPACITY));
    if total_len > max_possible {
        return Err(Error::Corrupt(format!(
            "declared payload length {total_len} exceeds database physical capacity {max_possible}"
        )));
    }

    let mut out = BytesMut::with_capacity(total_len);
    out.extend_from_slice(local_bytes);

    let mut visited = HashSet::new();
    let mut cur = first_overflow;

    while out.len() < total_len {
        let pid = cur.ok_or_else(|| {
            Error::Corrupt(format!(
                "overflow chain ended early: got {} of {total_len} bytes",
                out.len()
            ))
        })?;
        if pid.is_root_page() {
            return Err(Error::Corrupt(
                "overflow chain illegally points to Page 1".into(),
            ));
        }
        if !visited.insert(pid) || visited.len() > max_db_pages {
            return Err(Error::Corrupt(format!(
                "cycle detected in overflow page chain at {pid}"
            )));
        }

        let page = reader.read_page(pid)?;
        let next = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
        let need = (total_len - out.len()).min(OVERFLOW_CHUNK_CAPACITY);
        out.extend_from_slice(&page[4..4 + need]);
        cur = next;
    }

    if cur.is_some() {
        return Err(Error::Corrupt(
            "overflow chain has extra pages after full payload length was reached".into(),
        ));
    }

    Ok(out.freeze())
}
```

让我们仔细品味这段代码里的几个工程细节：

1. **快速路径（Fast Path）零 `HashSet` 分配**：
   99% 的普通数据库行都没有溢出页（`first_overflow.is_none()`）。函数入口处直接校验 `local_bytes.len() == total_len` 并返回 `Bytes::copy_from_slice(local_bytes)`，完全跳过 `HashSet` 初始化与容量计算。
2. **饱和算术防溢出（`saturating_mul` / `saturating_add`）**：
   计算物理容量上限 `max_possible = local_bytes.len() + max_db_pages * 4092` 时，特意使用了 `saturating_mul` 与 `saturating_add`。在 32 位平台或极端 `page_count` 损坏值下，绝不会触发算术溢出回绕。只要数据库只有 10 页（40KB），任何声明超过约 45KB 的载荷都会在 `BytesMut::with_capacity()` **之前**被当场拒之门外！
3. **静态分发泛型 `&impl PageReader`**：
   注意函数签名接受 `reader: &impl PageReader`，而非具体的 `&Pager`。这意味着同一个 `read_payload()` 可以无缝运行在：
   - 只读 `Pager`（直接读主库与 Clean Cache）；
   - 写事务 `InMemoryWriteTx` / `WriteTransaction`（优先读事务私有 `dirty_pages`）；
   - MVCC `ReadTransaction`（按快照水位线读 WAL 历史帧）。
4. **严格校验链尾 `if cur.is_some()`**：
   当 `while out.len() < total_len` 退出时，我们已经完整凑齐了 `total_len` 字节。如果此时 `cur` 居然还指向下一页（`Some(...)`），说明磁盘上存在多余的悬挂溢出页，立刻返回 `Error::Corrupt` 暴露问题。

---

## 6.5 溢出指针在 Cell 中的精确落点与 `PageId` 零哨兵边界

要真正理解 `read_payload()` 是如何被上层 B-Tree 调用的，我们还必须看清 **4 字节 `first_overflow` 指针在 Cell 二进制流中的落点**，以及 `PageId` 零哨兵如何保障指针编解码绝不产生无效页号。

### 三种带 Payload 的 Cell 溢出尾部布局

在 SQLite 中，不同页类型的 Cell 头部不同，但它们的溢出尾部遵循完全统一的规律：**只要 `compute_local_payload_len(payload_len, page_type)` 返回 `has_overflow == true`，就紧跟在 `local_len` 字节本地载荷之后，额外附带 4 字节大端 `u32` 的 `first_overflow` 页号**。

| 页类型 | Cell 头部字段 | 本地载荷区间 | 溢出指针（仅当 `has_overflow == true`） |
| :--- | :--- | :--- | :--- |
| `TableLeaf` (`0x0D`) | `payload_len: varint` + `rowid: varint_i64` | `slice[n1+n2 .. n1+n2+local_len]` | `slice[off .. off+4]`（4B BE `u32`） |
| `IndexLeaf` (`0x0A`) | `payload_len: varint` | `slice[n1 .. n1+local_len]` | `slice[off .. off+4]`（4B BE `u32`） |
| `IndexInterior` (`0x02`) | `left_child: u32 BE` + `payload_len: varint` | `slice[4+n1 .. 4+n1+local_len]` | `slice[off .. off+4]`（4B BE `u32`） |

请注意一个关键事实：**SQLite 磁盘格式中没有任何“是否溢出”的 1-bit 标志位！**

解析器判断一个 Cell 末尾究竟有没有那 4 字节 `first_overflow` 指针，**100% 依赖 `payload_len` 与 `page_type` 代入 `compute_local_payload_len()` 算出来的结果**！这就是为什么哪怕阈值公式偏差 1 字节，都会引发灾难性的解析错位：

### 反例：如果误把 `IndexLeaf` 的上限当成 `1003` 会发生什么？

假设有人手写公式时把 `- 23` 误写成了 `- 22`，算出 `X_index = 1003`。现在打开一个官方 `sqlite3` 写入的库，里面恰好有一条 `payload_len = 1003` 的索引记录：
1. **官方 `sqlite3` 写入时**：判定 `1003 > 1002`，触发溢出，算出 `surplus = 489 + (514 % 4092) = 1003 > 1002`，退回 `local_len = 489`；于是在索引叶页上只写了 **489 字节载荷 + 4 字节 `first_overflow`（共 493 字节）**，把其余 514 字节写进溢出页！
2. **写错公式的解析器读取时**：判定 `1003 <= 1003`，认为“无溢出”，试图直接从叶页里向后硬读 **1003 字节**！结果不仅把 4 字节溢出页号当成了字符串内容，还一路越界吃掉了页内后面好几条相邻 Cell 的原始字节，最后在 `decode_record()` 里报出莫名其妙的非法 Serial Type 错误——排查这种“差 1 字节”的幽灵 Bug 往往要耗费整整一个下午！

### `PageId` 的零哨兵安全转换

在溢出页的 `0..4` 字节中，`0x0000_0000` 表示“没有下一页（链表结束）”，而非“第 0 页”。我们在第 2 章为 `PageId` 设计的 `NonZeroU32` 包装提供了两个极佳的边界转换函数：

```rust
// src/types/page_id.rs
#[inline]
pub fn from_be_bytes_opt(bytes: [u8; 4]) -> Option<Self> {
    Self::new(u32::from_be_bytes(bytes))
}

#[inline]
pub fn opt_to_be_bytes(page: Option<Self>) -> [u8; 4] {
    page.map_or(0u32, Self::get).to_be_bytes()
}
```

而在解析 Cell 末尾的 `first_overflow` 时（此时已经确定 `has_overflow == true`，因此页号**绝对不能为 0**），我们调用的是 `PageId::try_from_u32(raw, "table leaf overflow pointer")?`，直接把 `0` 拦截为 `Error::Corrupt`。而在遍历溢出页链内部时，`next` 允许为 `0`（表示链尾），因此 `read_payload()` 调用 `PageId::from_be_bytes_opt(...)` 将 `0` 优雅地映射为 `None`。类型系统把“必填非零页号”和“可选链表尾哨兵”在编译期区分得一清二楚！

### 提前预览：写路径与释放路径的接口契约（M1 → M2 衔接）

虽然溢出页的写入与释放将在第 9 章（插入分裂）和第 10 章（删除与 Freelist）结合完整事务上下文详述，但为了让你对 `src/storage/overflow.rs` 的全貌一目了然，我们先看一下两个写接口的签名与契约：

```rust
// src/storage/overflow.rs（完整实现将在第 9 章与第 10 章深入剖析）

/// Write any overflow portion of `payload` into a newly allocated chain of overflow pages,
/// returning `(local_len, first_overflow_page)`.
pub fn store_overflow_payload(
    tx: &mut impl PageWriter,
    payload: &[u8],
    page_type: BtreePageType,
) -> Result<(usize, Option<PageId>)>

/// Free an entire overflow page chain back to the Freelist, guarding against cycles.
pub fn free_overflow_chain(
    tx: &mut impl PageWriter,
    first_overflow: Option<PageId>,
) -> Result<()>
```

注意读写接口的对称设计：
- **读路径**只需要 `&impl PageReader`，返回不可变、引用计数的 `Bytes`；
- **写路径**需要 `&mut impl PageWriter`，确保所有新分配的溢出页（通过 `allocate_page(tx)`）与释放的溢出页（通过 `free_page(tx, pid)`）全部处于事务保护之下，回滚时自动丢弃，绝不污染主库文件。

> **💡 SQLite 内核揭秘：为什么 `store_overflow_payload` 要先批量分配页号，再逐页写入？**
> 观察第 9 章将详细讲解的 `store_overflow_payload()`：它先循环调用 `allocate_page(tx)` 收集完整的 `page_ids: Vec<PageId>`，然后再遍历写入每页的 `[next_pid: 4B][chunk]`。这是因为溢出页链是**正向单链表**——写第 `idx` 页时就必须知道第 `idx + 1` 页的 `PageId`！先分配全部页号（或在写入后回填指针）能让每页只调用一次 `tx.write_page()`，既清晰又高效。

### 为什么 `read_payload` 还要额外检查 `total_len <= local_bytes.len()`？

回头看 `read_payload()` 的第 73~77 行：

```rust
// src/storage/overflow.rs
if total_len <= local_bytes.len() {
    return Err(Error::Corrupt(
        "overflow pointer present on cell whose local bytes already satisfy total_len".into(),
    ));
}
```

这条检查看似多余（如果调用方严格按照 `compute_local_payload_len()` 传参，有 `first_overflow` 时必然 `local_bytes.len() < total_len`），但作为独立的公共函数，它执行的是**纵深防御（Defense in Depth）**：防止调用方误传错位的参数，从而在下方 `total_len - out.len()` 计算剩余字节数时发生无符号整数下溢或死循环。好的存储引擎代码从不把安全性押注在“调用者一定不会传错参数”的假设上。

---

## 6.6 端到端追踪：拼接一条 10,000 字节的 `TableLeaf` 溢出记录

让我们跟着 `src/storage/overflow.rs` 单元测试里的 `10_000` 字节数据，手算一遍整个存储与拼接过程：

1. **输入**：`big: Vec<u8>`，长度 $P = 10000$，页类型 `BtreePageType::TableLeaf`。
2. **计算阈值**：
   - `max_local = 4061`，$10000 > 4061$，需要溢出。
   - `surplus = 489 + ((10000 - 489) % 4092) = 489 + (9511 % 4092) = 489 + 1327 = 1816`。
   - `1816 <= 4061` 成立！因此 `local_len = 1816`。
3. **计算溢出尾部**：
   - `overflow_tail = &big[1816..10000]`，长度 `10000 - 1816 = 8184` 字节。
   - 注意看 `8184 / 4092 = 2`（整除，余数 0）！这正是 `surplus` 公式的神奇效果：**2 个溢出页 100% 满载，零浪费！**
4. **磁盘页面分布**（假设分配到 Page 2 与 Page 3）：
   - B-Tree 叶页 Cell 内：`[payload_len=10000][rowid][big[0..1816]][next=0x00000002]`
   - **Page 2**：`[0x00, 0x00, 0x00, 0x03]` + `big[1816..5908]`（4092B）
   - **Page 3**：`[0x00, 0x00, 0x00, 0x00]` + `big[5908..10000]`（4092B）
5. **`read_payload()` 读取轨迹**：
   - 校验 `10000 <= 1816 + 3 * 4092 = 14092`，通过 OOM 检查。
   - 预分配 `BytesMut::with_capacity(10000)`，拷贝 `big[0..1816]`（`out.len() = 1816`）。
   - 第 1 轮循环：读取 Page 2，`visited.insert(Page(2))`，`next = Some(Page(3))`，`need = min(8184, 4092) = 4092`，拷贝 `page[4..4096]`（`out.len() = 5908`）。
   - 第 2 轮循环：读取 Page 3，`visited.insert(Page(3))`，`next = None`，`need = min(4092, 4092) = 4092`，拷贝 `page[4..4096]`（`out.len() = 10000`）。
   - 退出循环，确认 `cur.is_none()`，返回 `out.freeze()`——与原始 `big` 逐字节完全一致！

---

## 6.7 单元测试与官方 `sqlite3` 实测互验

以下是 `src/storage/overflow.rs` 中经过编译验证的完整单元测试，覆盖了全部阈值断言、1204B 索引案例、另一个独立的 1203B 表载荷示例（不是上一节 1200B 文本生成的 Record）、10KB 读写往返、Freelist 回收以及自引用溢出环路拦截：

```rust
// src/storage/overflow.rs
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::storage::freelist::collect_freelist_pages;
    use crate::storage::io::MemoryStorage;
    use crate::storage::pager::{InMemoryWriteTx, Pager};

    #[test]
    fn verify_sqlite_exact_overflow_thresholds_and_chain_roundtrip() {
        assert_eq!(MIN_LOCAL_PAYLOAD, 489);
        assert_eq!(max_local_payload(BtreePageType::TableLeaf), 4061);
        assert_eq!(max_local_payload(BtreePageType::IndexLeaf), 1002);
        assert_eq!(max_local_payload(BtreePageType::IndexInterior), 1002);

        // Exact audit case: 1204-byte index record -> 489B local + 715B overflow!
        assert_eq!(
            compute_local_payload_len(1204, BtreePageType::IndexLeaf),
            (489, true)
        );
        // 1203-byte table record -> 1203B local, no overflow!
        assert_eq!(
            compute_local_payload_len(1203, BtreePageType::TableLeaf),
            (1203, false)
        );

        let mut pager = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
        let big: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();

        let (local_len, first_ovf) = {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            let (l, ovf) =
                store_overflow_payload(&mut tx, &big, BtreePageType::TableLeaf).unwrap();
            assert!(ovf.is_some());
            tx.commit_in_place().unwrap();
            (l, ovf)
        };

        let read_back = read_payload(&pager, big.len(), &big[..local_len], first_ovf).unwrap();
        assert_eq!(&read_back[..], &big[..]);

        // Free chain and verify freelist recovers all overflow pages
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            free_overflow_chain(&mut tx, first_ovf).unwrap();
            tx.commit_in_place().unwrap();
        }
        let free_pages = collect_freelist_pages(&pager).unwrap();
        assert_eq!(free_pages.len(), 2);

        // Cycle defense test: make first_ovf point back to itself
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            let p = first_ovf.unwrap();
            let mut loop_buf = [0u8; PAGE_SIZE];
            loop_buf[0..4].copy_from_slice(&p.get().to_be_bytes());
            tx.write_page(p, loop_buf).unwrap();
            // Reset freelist metadata so p is just a raw page
            tx.header_mut().first_freelist_trunk = None;
            tx.header_mut().total_freelist_pages = 0;
            tx.commit_in_place().unwrap();
        }
        assert!(matches!(
            read_payload(&pager, big.len(), &big[..local_len], first_ovf),
            Err(Error::Corrupt(_))
        ));
    }
}
```

> **🔬 动手与 sqlite3 互测：用官方 `sqlite3` 亲眼验证 `489B 本地 + 715B 溢出`**
> 在终端中执行以下命令，让官方 `sqlite3` 真正写出一张带索引的 1200 字节文本表，并查看页数与溢出页指针：
>
> ```bash
> lab=$(mktemp -d)
> db="$lab/ovf_demo.db"
> sqlite3 -init /dev/null "$db" "
>   PRAGMA page_size=4096;
>   CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT);
>   CREATE INDEX idx_body ON docs(body);
>   INSERT INTO docs VALUES (1, printf('%01200d', 42));
>   SELECT name, rootpage FROM sqlite_schema;
>   PRAGMA page_count;
>   SELECT name,pagetype,pageno,payload FROM dbstat
>     WHERE name IN ('docs','idx_body') ORDER BY pageno;
> "
> ```
>
> 你会看到 `PRAGMA page_count` 输出 **4**！为什么只有 1 行 1200 字节的数据却占了 4 个 4KB 页面？
> - **Page 1**：`sqlite_schema` 根页；
> - **Page 2**：`docs` 表叶页（`1204B <= 4061B`，完全本地存放，无溢出）；
> - **Page 3**：`idx_body` 索引叶页（`1204B > 1002B`，本地只放了 **489 字节**，末尾 4 字节指向 **Page 4**！）；
> - **Page 4**：`idx_body` 的溢出页，前 4 字节为 `00 00 00 00`（链尾），紧接着正是第 490~1204 字节的剩余 **715 字节**，末尾以 ASCII `'4'` `'2'`（`0x34 0x32`）收尾！
>
> 你可以用 `od` 亲自验明正身：
> ```bash
> # 查看 Page 4 前 16 字节（00 00 00 00 后接大量 '0' 即 0x30）
> od -An -v -tx1 -j $((3 * 4096)) -N 16 "$db"
> # 查看 Page 4 偏移 4 + 715 - 16 处，应当正好看到 "0000000000000042"！
> od -An -v -tx1 -j $((3 * 4096 + 4 + 715 - 16)) -N 16 "$db"
> ```
> 当你在终端里亲眼看到 `3030 3030 3432` 精确出现在溢出页的有效载荷末端（它的结束偏移为 `4 + 715`，不包含终点）的那一刻，公式里那几个看似神秘的数字（`489`、`1002`、`4061`、`4092`）就彻底活过来了！

---

<!-- measured:6 -->

**本机实测**　dbstat 给出的对象、页类型、页号、载荷字节数，以及溢出数据末尾的 16 字节。

```text
docs|leaf|2|1204
idx_body|leaf|3|489
idx_body|overflow|4|715
0000000000000042
```

<!-- end:6 -->

## 6.8 工程权衡、性能考量与常见陷阱

### 1. 为什么要做“延迟拼接”或“前缀剪枝”？

在 `mini-sqlite` 中，`TableLeafCellRef::read_full_payload()` 会一次性将本地前缀和所有溢出页拼接成完整的 `Bytes`。对于绝大多数查询（尤其是 `SELECT *`）这是最简洁的方案。不过如果你在做工业级性能优化，还可以思考一个进阶方向：
- **前缀剪枝（Prefix Pruning）**：由于前 489 字节永远在本地，在 `WHERE` 过滤或索引比较中，如果前 489 字节已经能分出大小或判定不相等，就可以直接跳过所有溢出页 I/O！官方 SQLite 在比较超长 `TEXT`/`BLOB` 索引键时就利用了这一特性。

### 2. 溢出页的局部性碎片与顺序读

如果频繁插入并删除大量超大 BLOB，Freelist 返回的溢出页号可能不再物理连续，读取单条 10MB BLOB 时会产生 2500 次随机磁盘寻道（在机械硬盘上非常昂贵，在 NVMe SSD 上也会增加系统调用开销）。因此生产环境通常建议把超过数 MB 的二进制大对象存储在对象存储或独立文件中，数据库里只存元信息与路径，或者使用 SQLite 的增量 BLOB I/O 接口（`sqlite3_blob_open`）。

### 3. 四个最容易犯的编码错误

| 常见错误 | 后果 | 正确做法 |
| :--- | :--- | :--- |
| 把 `TableLeaf` 的 `X = 4061` 错用到 `IndexLeaf` | 索引记录超过 1002B 时未拆分，官方 `sqlite3` 报 `database disk image is malformed` | 严格按 `BtreePageType` 查 `max_local_payload()` |
| 当 `surplus > max_local` 时仍返回 `max_local` 而非 `MIN_LOCAL_PAYLOAD` | 本地多放了 `1002 - 489 = 513` 字节，与官方 SQLite 字节不兼容 | 严格执行 `if surplus <= max_local { surplus } else { MIN_LOCAL_PAYLOAD }` |
| 忘记在 `read_payload()` 前做物理容量检查 | 恶意 4KB 文件声明 `total_len = 4GB` 直接触发 OOM Crash | 用 `max_db_pages * 4092 + local_bytes.len()` 提前拦截 |
| 只检测 `visited.len() > max_db_pages` 不检测 `HashSet` 去重 | 遇到 2 节点小环在 100 万页的大库上要空转 100 万次才报错 | `HashSet::insert(pid)` 在第 1 次回访成环节点时 $O(1)$ 立即中断 |

> **🦀 Rust 惯用法与避坑：`Bytes` vs `Vec<u8>` 作为 Payload 返回值**
> `read_payload()` 返回的是 `bytes::Bytes` 而非 `Vec<u8>`。在 `bytes` crate 中，`BytesMut::freeze()` 是一次**零拷贝**的原子所有权转换；之后哪怕上层需要把这段载荷切分成多个字段切片（如 `Bytes::slice()`），也只是增加一次轻量级引用计数，完全避免了大 BLOB 在存储层与执行引擎之间被反复 `memcpy`。

---

## 6.9 与上下游模块的协作全景

至此，M1 里程碑（只读兼容官方 `sqlite3`）的底层字节拼图已经集齐了五块：

1. **第 2 章**：100 字节文件头 + 强类型 `PageId` / `RowId` / `Value`；
2. **第 3 章**：`Storage` / `Pager` / `PageReader` 分页缓存抽象；
3. **第 4 章**：Varint 编解码 + Record 序列化格式；
4. **第 5 章**：`SlottedPageRef` 双向槽页解析与 Freeblock 校验；
5. **第 6 章**：`compute_local_payload_len()` 精确阈值 + `read_payload()` 溢出页链安全拼接。

在下一章（第 7 章）中，我们将把第 4、5、6 章的积木彻底组装起来——解析 `TableLeafCellRef`（`0x0D`）与 `TableInteriorCellRef`（`0x05`），并用显式栈游标 `TableBtreeCursor` 首次在真正的多级 SQLite B+Tree 上跑通全表扫描与 $O(\log N)$ 点查！

---

## 6.10 本章小结与动手练习

本章我们攻克了 SQLite 磁盘格式中最精密的一段数学：
- 推导并验证了 4096 字节页下的全部 Overflow 常量：`OVERFLOW_CHUNK_CAPACITY = 4092`、`MIN_LOCAL_PAYLOAD = 489`、`X_table = 4061`、`X_index = 1002`。
- 通过 `1204B` 索引记录（`489B 本地 + 715B 溢出`）与 `4600B` 表记录（`508B 本地 + 4092B 整页溢出`）的逐字节推演，理解了 `surplus` 公式如何消除溢出页尾部浪费。
- 实现了具备五道安全防线的 `read_payload()`，能拒绝超出物理容量上界的预分配请求、自引用/多跳成环、非法指向 Page 1、提前截断以及链尾多余页等已覆盖的损坏场景。物理容量检查不等于内存预算；超大合法载荷仍需额外资源限制。

**本章对应教学标签：`ch6`**。

### 动手练习

1. **编写 OOM 炸弹与断链单测**：
   在 `src/storage/overflow.rs` 的 `tests` 模块中添加三个测试：
   - 在仅包含 2 页的内存数据库上，调用 `read_payload(&pager, 1_000_000_000, &[0u8; 489], PageId::new(2))`，验证它瞬间返回 `Err(Error::Corrupt(_))` 而不申请 1GB 内存；
   - 构造一条声明长度 5000 字节、但第 1 个溢出页 `next = 0`（提前终止）的链，验证报错 `"overflow chain ended early"`；
   - 构造一条声明长度 4600 字节、读满 1 页后 `next` 却仍指向 `Page(3)` 的多余链，验证报错 `"overflow chain has extra pages"`。
2. **手算并验证边界点**：
   在 `U = 4096` 下，分别手算以下 4 个载荷长度在 `TableLeaf` 和 `IndexLeaf` 下的 `(local_len, has_overflow, 溢出页数)`，再写一个小型单元测试用 `compute_local_payload_len()` 核对答案：
   - $P = 1002$
   - $P = 1003$
   - $P = 4061$
   - $P = 4062$
3. **验证页大小推广公式**：
   假设未来你想支持 `PRAGMA page_size = 8192`（即 $U = 8192$），请代入本章公式手工算出新的 `OVERFLOW_CHUNK_CAPACITY`、`MIN_LOCAL_PAYLOAD`、`X_table` 和 `X_index`，并思考：如果 `page_size` 变成运行时动态配置，哪些 `const` 需要改成 `PageLayout` 结构体的方法？
4. **用官方 `sqlite3` 探测多跳溢出链**：
   用 `sqlite3` 插入一条 `zeroblob(20000)` 的记录，计算它需要多少个溢出页，然后用 `od` 顺着每页前 4 字节的 `next_overflow` 页号手动“跳”完整条链表，确认最后一页的前 4 字节恰好是 `00 00 00 00`。

## 阶段源码实验

在干净的学习副本内切换到 `ch6`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch6
cargo test --offline --locked --test chapter_06
cargo test --offline --locked
```

下面是 `ch6` 中的 `tests/chapter_06.rs` 全文。

```rust
use mini_sqlite::{
    storage::{
        BtreePageType, InMemoryWriteTx, MemoryStorage, PageWriter, Pager,
        compute_local_payload_len, read_payload,
    },
    types::PageId,
};
use std::sync::Arc;
#[test]
fn read_only_overflow_reader() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let id = tx.extend_new_page().unwrap();
    let mut page = [0u8; 4096];
    page[4..7].copy_from_slice(b"bbb");
    tx.write_page(id, page).unwrap();
    assert_eq!(
        &read_payload(&tx, 5, b"aa", Some(id)).unwrap()[..],
        b"aabbb"
    );
    assert!(read_payload(&tx, 5, b"aa", Some(PageId::ROOT)).is_err());
    assert_eq!(
        compute_local_payload_len(1204, BtreePageType::IndexLeaf),
        (489, true)
    );
}

#[test]
fn inline_payload_rejects_wrong_declared_length() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    assert_eq!(read_payload(&p, 3, b"abc", None).unwrap().as_ref(), b"abc");
    assert!(read_payload(&p, 4, b"abc", None).is_err());
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
