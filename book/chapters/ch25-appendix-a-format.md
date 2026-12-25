# 附录 A：SQLite 3 二进制文件格式与 `mini-sqlite` 日志格式速查手册

本附录汇集了 `mini-sqlite` 在磁盘上读写的所有二进制协议细节——既涵盖与官方 SQLite 3（Level 2）字节级互操作的主库 `.db` 格式，也涵盖 `mini-sqlite` 专用的 `-mini-journal` 回滚日志与 `-mini-wal` 预写日志格式。本附录讲述所支持的文件格式子集及教学日志；关键偏移量、大端序规则与边界常数可对照仓库源码（`src/format/`、`src/storage/`、`src/transaction/`）核验。

> **通用字节序约定**
> 除非特别说明，SQLite 3 主库文件、`-mini-journal` 与 `-mini-wal` 中的所有多字节无符号/有符号整数（`u16`、`u32`、`u64`、`i16`、`i24`、`i32`、`i48`、`i64`、`f64`）一律采用 **大端序（Big-Endian, Network Byte Order）**。物理页号 `PageId` 从 `1` 开始编号，Page `n` 在主库文件中的字节偏移为 `(n - 1) * 4096`。

## A.1 100 字节数据库文件头（Page 1 偏移 `0..100`）

SQLite 3 数据库文件的第 1 页（`PageId::ROOT = 1`）前 `100` 字节固定为数据库文件头，由 `src/format/header.rs` 中的 `DatabaseHeader` 解析与编码。所有字段偏移与 `mini-sqlite` 校验规则如下表所示：

| 字节偏移 | 长度 | 类型 | 字段名（`DatabaseHeader`） | 默认值 | 说明与 `mini-sqlite` 校验规则 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `0..16` | 16 B | `[u8; 16]` | `SQLITE_MAGIC` | `"SQLite format 3\0"` | 固定魔数，不匹配返回 `Error::Corrupt` |
| `16..18` | 2 B | `u16 BE` | `page_size` | `4096` (`0x1000`) | 原始值 `1` 代表 `65536`；非 2 的幂或不在 `512..=65536` 报 `Corrupt`；非 `4096` 报 `UnsupportedFeature` |
| `18` | 1 B | `u8` | `write_version` | `1` | 文件格式写版本（`1` = Rollback，`2` = WAL）；非 `1\|2` 报 `UnsupportedFeature` |
| `19` | 1 B | `u8` | `read_version` | `1` | 文件格式读版本（`1` = Rollback，`2` = WAL）；非 `1\|2` 报 `UnsupportedFeature` |
| `20` | 1 B | `u8` | `reserved_space` | `0` | 每页末尾保留字节数；非 `0` 报 `UnsupportedFeature`（`usable_size = 4096 - 0 = 4096`） |
| `21` | 1 B | `u8` | `max_payload_frac` | `64` (`0x40`) | 必须为 `64`，否则报 `Error::Corrupt` |
| `22` | 1 B | `u8` | `min_payload_frac` | `32` (`0x20`) | 必须为 `32`，否则报 `Error::Corrupt` |
| `23` | 1 B | `u8` | `leaf_payload_frac` | `32` (`0x20`) | 必须为 `32`，否则报 `Error::Corrupt` |
| `24..28` | 4 B | `u32 BE` | `change_counter` | `1` | 每次事务修改数据库时递增，供外部缓存失效检测 |
| `28..32` | 4 B | `u32 BE` | `db_size_pages` | 实际页数 | 独立主库中只有非零且 version_valid_for 等于 change_counter 时可信，否则用物理完整文件页数；提交时同步更新 |
| `32..36` | 4 B | `u32 BE` | `first_freelist_trunk` | `0` (`None`) | 首个 Freelist Trunk 页号；`0` 解析为 `Option<PageId>::None` |
| `36..40` | 4 B | `u32 BE` | `total_freelist_pages` | `0` | Freelist 中所有 Trunk 页 + Leaf 页的总数 |
| `40..44` | 4 B | `u32 BE` | `schema_cookie` | `0` | DDL 变更计数器；每次 `CREATE`/`DROP` 递增 |
| `44..48` | 4 B | `u32 BE` | `schema_format` | `4` | 支持 `4`（及空库初始 `0`）；`1/2/3` 报 `UnsupportedFeature` |
| `48..52` | 4 B | `u32 BE` | `default_cache_size` | `0` | 建议页缓存大小（`0` 表示采用默认） |
| `52..56` | 4 B | `u32 BE` | `largest_root_btree_page` | `0` | 非 `0` 表示 `auto_vacuum` / Pointer-Map 库，报 `UnsupportedFeature` |
| `56..60` | 4 B | `u32 BE` | `text_encoding` | `1` (UTF-8) | `0\|1` = UTF-8；`2` = UTF-16LE、`3` = UTF-16BE 报 `UnsupportedFeature`；其余报 `Corrupt` |
| `60..64` | 4 B | `u32 BE` | `user_version` | `0` | 供应用层读写的 `PRAGMA user_version` |
| `64..68` | 4 B | `u32 BE` | `incremental_vacuum_mode` | `0` | 非 `0` 表示开启增量回收，报 `UnsupportedFeature` |
| `68..72` | 4 B | `u32 BE` | `application_id` | `0` | 供应用层识别文件类型的 `PRAGMA application_id` |
| `72..92` | 20 B | `[u8; 20]` | 保留扩展区 | 全 `0` | 必须全部为 `0x00`，出现非零字节报 `Error::Corrupt` |
| `92..96` | 4 B | `u32 BE` | `version_valid_for` | `1` | 标明页数字段等 header 状态对应的 change_counter；不相等时不能相信独立主库的 db_size_pages |
| `96..100` | 4 B | `u32 BE` | `sqlite_version_number` | `3_055_000` | 写入引擎版本号（`3 * 1_000_000 + 55 * 1_000 + 0` = SQLite 3.55.0） |

第七轮修复的真实判定来自 DatabaseHeader::has_valid_db_size：

```rust
pub fn has_valid_db_size(&self) -> bool {
    self.db_size_pages != 0 && self.version_valid_for == self.change_counter
}
```

独立主库的 Pager 和 mark==0 的 WAL 快照头必须使用同一正规化逻辑，防止写事务依据陈旧非零页数截断 overflow 页。正常已提交的私有 WAL 不按此旧文件规则猜大小，而是严格验证其提交标记和合并视图 Page 1 的页数关系（第 22、23 章）。 V9 将 `WalState::committed_version` 同读者水位、逻辑页数一起捕获并用于 SQL 会话的升级检查，这是当前打开实例的内存提交版本，不是 SQLite 文件头的 change_counter，也不是私有 WAL 头新增字节。回写与日志重置不使已提交版本回绕；v9 未改变本附录主库和日志的磁盘布局。

**生成默认文件头（`main`）**。在仓库根目录运行示例。`examples/book_header.rs` 调用 `DatabaseHeader::new_default(1).encode(&mut bytes)`，只输出 100 字节。`hexdump -Cv` 保留重复行，`sed` 去掉末尾单独显示长度的地址行。这样可以单独核对编码器，不受建表和插入引起的计数变化影响。

```bash
cargo run --offline --locked -q --example book_header | hexdump -Cv | sed '$d'
```

```text
00000000  53 51 4c 69 74 65 20 66  6f 72 6d 61 74 20 33 00  |SQLite format 3.|
00000010  10 00 01 01 00 40 20 20  00 00 00 01 00 00 00 01  |.....@  ........|
00000020  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 04  |................|
00000030  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 00  |................|
00000040  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00  |................|
00000050  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 01  |................|
00000060  00 2e 9d 98                                       |....|
```

最后 4 字节 `00 2e 9d 98` 按大端序解读为 `0x002e9d98 = 3_055_000`。与第 1 章的两页文件相比，默认头中的 `change_counter`、`db_size_pages`、`schema_cookie` 和 `version_valid_for` 分别是 `1、1、0、1`，因为这里还没有执行建表和插入。

在解析文件头时，区分“损坏文件（`Error::Corrupt`）”与“合法但超出 Level 2 子集的特性（`Error::UnsupportedFeature`）”至关重要。`src/format/header.rs` 中的 `validate_supported()` 明确划定了这条红线：

```rust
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
```

## A.2 四类 B-Tree 页头与 Slotted Page 内存布局

在 `src/storage/slotted.rs` 中，每个 B-Tree 页面的页头起始偏移 `base` 由 `PageId::btree_header_offset()` 决定：
- **Page 1（`sqlite_schema` 根页）**：`base = 100`（紧跟 100 字节数据库文件头之后）；
- **Page ≥ 2（所有其他表/索引页）**：`base = 0`。

### 四种页面类型标志（`buf[base]`）

| 标志字节 | `BtreePageType` 枚举 | 页头长度 | 角色与存键不变量 |
| :--- | :--- | :--- | :--- |
| `0x02` | `IndexInterior` | `12 B` | Index B-Tree 内部节点：**直接存储完整索引记录**（不在子节点重复），含 `right_most_child` |
| `0x05` | `TableInterior` | `12 B` | Table B+Tree 内部节点：仅存 `(left_child, separator_rowid)` 路由键，含 `right_most_child` |
| `0x0A` | `IndexLeaf` | `8 B` | Index B-Tree 叶节点：存储完整索引记录，无 `right_most_child` |
| `0x0D` | `TableLeaf` | `8 B` | Table B+Tree 叶节点：100% 表业务行数据存于此，无 `right_most_child` |

### B-Tree 页头逐字节布局（相对于 `base`）

| 相对偏移 | 长度 | 类型 | 字段名 | 语义与合法性校验 |
| :--- | :--- | :--- | :--- | :--- |
| `+0` | 1 B | `u8` | `page_type` | 必须为 `0x02 / 0x05 / 0x0A / 0x0D`，否则报 `Corrupt` |
| `+1..+3` | 2 B | `u16 BE` | `first_freeblock` | 页内首个空闲块偏移；`0` 表示无空闲块（紧凑页） |
| `+3..+5` | 2 B | `u16 BE` | `cell_count` | 本页包含的 Cell 数量 N |
| `+5..+7` | 2 B | `u16 BE` | `cell_content_area` | Cell 内容区起始偏移；原始值 `0` 代表 `65536`（在 4096B 空页上写入 `4096 = 0x1000`） |
| `+7` | 1 B | `u8` | `fragmented_free_bytes` | 页内小于 4 字节的碎片空闲字节总数（紧凑重组后归 `0`） |
| `+8..+12` | 4 B | `u32 BE` | `right_most_child` | **仅内部页（`0x02`/`0x05`）存在**；非零 `PageId`，指向大于本页最大键的最右子树 |

### 4096 字节 Slotted Page 空间增长模型

```text
Offset 0 (或 Page 1 的 100)
+-----------------------------------------------------------------------+
| B-Tree Page Header (叶页 8B / 内部页 12B)                               |
+-----------------------------------------------------------------------+
| Cell Pointer Array: N * 2B (u16 BE)，按键逻辑升序排列，向下增长  ↓     |
+-----------------------------------------------------------------------+
|                         Unallocated Free Space                        |
|               (ptr_array_end <= cell_content_area)                    |
+-----------------------------------------------------------------------+
| Cell Content Area: 变长 Cell 与 Freeblock，从页尾 4096 向上增长  ↑     |
|   每个 Freeblock 头 4B: [next_freeblock: u16 BE][block_size: u16 BE]   |
|   每个 Cell 槽最小占 4B (cell_slot_footprint(len) = len.max(4))       |
+-----------------------------------------------------------------------+
Offset 4096 (PAGE_SIZE)
```

`SlottedPageRef::parse` 在解析阶段强制校验四项防线：
1. `ptr_array_end = base + header_size + cell_count * 2 <= cell_content_area <= 4096`；
2. 每个 Cell 指针 `off` 严格满足 `cell_content_area <= off < 4096`；
3. Freeblock 链表严格单调递增（`next == 0 || next >= cur + size`）、`size >= 4`、`cur + size <= 4096`，且遍历步数不超过 `PAGE_SIZE / 4`，彻底阻断空闲块成环死循环；
4. 最小 4 字节槽位不变量：任何编码后不足 4 字节的 Cell 在落盘时都占用 4 字节槽位，以便将来被删除时能原地写入 4 字节 Freeblock 头。

下面是 `src/storage/slotted.rs` 中防止恶意构造环形空闲块链表的 `validate_freeblock_chain` 实现：

```rust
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

### 实战示例：一个含 2 条记录的紧凑 `TableLeaf`（Page 2）十六进制剖析

```text
Offset 0x0000: 0d 00 00 00 02 0f ef 00 | 0f f8 0f ef | 00 00 ... (全 0 未分配区)
               │  └─┬─┘ └─┬─┘ └─┬─┘ │    └─┬─┘ └─┬─┘
               │    │     │     │   │      │     └─ Cell[1] 偏移 = 0x0FEF (4079)
               │    │     │     │   │      └─────── Cell[0] 偏移 = 0x0FF8 (4088)
               │    │     │     │   └────────────── fragmented_free_bytes = 0
               │    │     │     └────────────────── cell_content_area = 0x0FEF (4079)
               │    │     └──────────────────────── cell_count = 2
               │    └────────────────────────────── first_freeblock = 0 (无碎片)
               └─────────────────────────────────── page_type = 0x0D (TableLeaf)

Offset 0x0FEF: [Cell[1]: 9 bytes, rowid=2]  Offset 0x0FF8: [Cell[0]: 8 bytes, rowid=1]
```

注意：**Cell Pointer Array 必须严格按键逻辑升序排列**（`ptr[0]` 指向 `rowid=1`，`ptr[1]` 指向 `rowid=2`），而物理存储区中 Cell 的先后顺序可以任意——二分查找仅访问紧凑的 2 字节指针数组，无需搬移变长载荷。

## A.3 四种 Cell 二进制布局速查

所有 Cell 的零拷贝解析器位于 `src/storage/btree/cell.rs`。四种 Cell 的精确二进制格式如下：

### 1. Table B-Tree Leaf Cell（`0x0D`，`TableLeafCellRef`）

| 顺序 | 字段 | 编码类型 | 大小 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `payload_len` (P) | Varint (`u64`) | 1~9 B | Record 载荷总字节数（含溢出部分） |
| 2 | `rowid` | Varint (`i64`) | 1~9 B | 64 位有符号行键（负数占满 9 字节） |
| 3 | `local_payload` | Raw Bytes | `local_len` B | 存于本页的 Record 前缀（见 A.4 公式） |
| 4 | `first_overflow` | `u32 BE` | 0 或 4 B | 仅当 `P > 4061` 时存在，指向首溢出页 |

### 2. Table B-Tree Interior Cell（`0x05`，`TableInteriorCellRef`）

| 顺序 | 字段 | 编码类型 | 大小 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `left_child` | `u32 BE` | 4 B | 左子树物理页号（非零 `PageId`），包含所有 `rowid <= key` 的行 |
| 2 | `key` | Varint (`i64`) | 1~9 B | 分隔 `rowid`（左子树中的最大 `rowid`） |

### 3. Index B-Tree Leaf Cell（`0x0A`，`IndexLeafCellRef`）

| 顺序 | 字段 | 编码类型 | 大小 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `payload_len` (P) | Varint (`u64`) | 1~9 B | 索引 Record 总字节数（`[indexed_cols..., rowid]`） |
| 2 | `local_payload` | Raw Bytes | `local_len` B | 存于本页的索引 Record 前缀（阈值 `1002B`） |
| 3 | `first_overflow` | `u32 BE` | 0 或 4 B | 仅当 `P > 1002` 时存在，指向首溢出页 |

### 4. Index B-Tree Interior Cell（`0x02`，`IndexInteriorCellRef`）

| 顺序 | 字段 | 编码类型 | 大小 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `left_child` | `u32 BE` | 4 B | 左子树物理页号（所有键严格小于本 Cell 索引键） |
| 2 | `payload_len` (P) | Varint (`u64`) | 1~9 B | 与 `IndexLeafCell` 完全同构的索引 Record 总长度 |
| 3 | `local_payload` | Raw Bytes | `local_len` B | 本页内嵌的索引 Record 前缀（阈值同样为 `1002B`） |
| 4 | `first_overflow` | `u32 BE` | 0 或 4 B | 仅当 `P > 1002` 时存在；提升至内部页时直接复用，无需重写溢出链 |

> **SQLite 内核揭秘：为什么 `IndexInteriorCell` 提升时无需重分配溢出页？**
> 观察表格 3 与表格 4：`IndexInteriorCell` 在字节布局上恰好等于 **`4 字节 left_child` + 完整的 `IndexLeafCell`**！因此 `src/storage/btree/cell.rs` 的 `encode_index_interior_cell(left_child, leaf_cell_body)` 只需在已编码的叶 Cell 前拼接 4 字节页号，其尾部携带的 `first_overflow` 指针保持原封不动，既零拷贝又天然兼容官方 SQLite。

### 实战示例：逐字节解码 `TableLeafCell` 与 `IndexInteriorCell`

假设表 `users(id INTEGER PRIMARY KEY, name TEXT)` 插入行 `(1, 'Alice')`：
1. Record 编码：`id` 作为 `rowid` 别名在 Record 中存 `NULL`（Serial Type `0`），`'Alice'` 长 5 字节（Serial Type `5 * 2 + 13 = 23 = 0x17`）。Record Header 为 `[0x03, 0x00, 0x17]`（3 字节），Body 为 `b"Alice"`（5 字节），总载荷 P = 8 字节。
2. 拼装为 `TableLeafCell`（10 字节）：
   ```text
   08          01          03 00 17 41 6c 69 63 65
   ├─ P = 8    ├─ rowid=1  └─ Record Payload (8 bytes: [NULL, "Alice"])
   ```
3. 若建有二级索引 `CREATE INDEX idx_name ON users(name)`，对应的 `IndexLeafCell` 索引 Record 为 `["Alice", 1]`（Serial Type `0x17`, `0x09` 即 `ConstOne` 0 字节！），Record 长 `3 + 5 = 8` 字节，拼装为 `IndexLeafCell`（9 字节）：
   ```text
   08          03 17 09 41 6c 69 63 65
   ├─ P = 8    └─ Index Record (8 bytes: ["Alice", ConstOne(1)])
   ```
4. 当该索引项因叶节点分裂被提升至 `IndexInterior`（`0x02`）且其左子树为 Page 4 时，只需前置 4 字节大端页号 `00 00 00 04`，形成 13 字节的 `IndexInteriorCell`：
   ```text
   00 00 00 04   08          03 17 09 41 6c 69 63 65
   ├─ left=P4    ├─ P = 8    └─ 原封不动的 IndexLeafCell Body
   ```

## A.4 Overflow 溢出页链表与 `X / M / K` 公式全解（含算例）

当单条 Record 载荷长度 P 超过单页本地上限 X 时，SQLite 将超出部分切分并串接进 **Overflow Page（溢出页）单向链表**。每页可用空间 U = page_size - reserved_space = 4096 字节。

### 1. 溢出页物理布局（4096 B）

| 字节偏移 | 长度 | 类型 | 字段名 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `0..4` | 4 B | `u32 BE` | `next_overflow` | 下一个溢出页的 `PageId`；`0` 表示链表终点 |
| `4..4096` | 4092 B | `[u8; 4092]` | `chunk_data` | 有效载荷分片（`OVERFLOW_CHUNK_CAPACITY = 4092`）；尾页仅前 `remaining` 字节有效 |

### 2. 精确本地载荷公式（`U = 4096`）

| 参数 | 通用 SQLite 整数公式 | `U = 4096` 精确值 | 含义 |
| :--- | :--- | :--- | :--- |
| X_table | U - 35 | `4061` B | Table Leaf (`0x0D`) 触发溢出的最大本地载荷 |
| X_index | ⌊(U - 12) × 64 / 255⌋ - 23 | `1002` B | Index Leaf (`0x0A`) & Interior (`0x02`) 触发溢出的最大本地载荷 |
| M | ⌊(U - 12) × 32 / 255⌋ - 23 | `489` B | 发生溢出时保底留在 B-Tree 页内的最小本地字节数 |
| K | M + ((P - M) mod (U - 4)) | 489 + ((P - 489) mod 4092) | 候选本地字节数（旨在让最后一个溢出页尽量填满、减少浪费） |
| `local_len` | if  P ≤ X  then  P  else if  K ≤ X  then  K  else  M | — | 最终写入 B-Tree Cell 的本地载荷字节数 |

`src/storage/overflow.rs` 中对应的编译期常量函数实现如下：

```rust
pub const OVERFLOW_CHUNK_CAPACITY: usize = PAGE_SIZE - 4; // 4092
pub const MIN_LOCAL_PAYLOAD: usize = ((PAGE_SIZE - 12) * 32 / 255) - 23; // 489

pub const fn max_local_payload(page_type: BtreePageType) -> usize {
    match page_type {
        BtreePageType::TableLeaf => PAGE_SIZE - 35,                       // 4061
        BtreePageType::IndexLeaf | BtreePageType::IndexInterior => {
            ((PAGE_SIZE - 12) * 64 / 255) - 23                            // 1002
        }
        BtreePageType::TableInterior => 0,
    }
}

pub const fn compute_local_payload_len(
    total_payload_len: usize,
    page_type: BtreePageType,
) -> (usize, bool) {
    let max_local = max_local_payload(page_type);
    if total_payload_len <= max_local {
        return (total_payload_len, false);
    }
    let surplus = MIN_LOCAL_PAYLOAD + ((total_payload_len - MIN_LOCAL_PAYLOAD) % OVERFLOW_CHUNK_CAPACITY);
    let local = if surplus <= max_local { surplus } else { MIN_LOCAL_PAYLOAD };
    (local, true)
}
```

### 3. 四组实战手算验证案例

| 场景 | 页面类型 | 总载荷 P | 阈值 X | 计算过程 | 本地字节 `local_len` | 溢出字节与页数 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| 案例 1：第 6 章的 1200B 文本入表 | `TableLeaf` | `1204` B | `4061` B | 1204 ≤ 4061，不溢出 | `1204` B | `0` B（0 页） |
| 案例 2：1200B 文本建索引（审核案例 1） | `IndexLeaf` | `1204` B | `1002` B | K = 489 + ((1204 - 489) mod 4092) = 1204 > 1002 ⇒ M | **`489` B** | `715` B（1 页） |
| 案例 3：属性测试大文本入表 | `TableLeaf` | `4800` B | `4061` B | K = 489 + ((4800 - 489) mod 4092) = 489 + 219 = 708 ≤ 4061 | **`708` B** | `4092` B（恰好 1 满页！） |
| 案例 4：10KB 大 BLOB 入表 | `TableLeaf` | `10000` B | `4061` B | K = 489 + ((10000 - 489) mod 4092) = 489 + 1327 = 1816 ≤ 4061 | **`1816` B** | `8184` B（恰好 2 满页！） |

观察案例 3 与案例 4 就能立刻领悟 K 公式的精妙之处：通过把余数留在本页，溢出链的每一页都被 100% 塞满 `4092B`，没有浪费哪怕一个字节的尾部碎片！

### 4. 溢出链表读取的 OOM 与防环守卫（`src/storage/overflow.rs`）

```rust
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
    let pid = cur.ok_or_else(|| Error::Corrupt("overflow chain ended early".into()))?;
    if pid.is_root_page() || !visited.insert(pid) || visited.len() > max_db_pages {
        return Err(Error::Corrupt(format!("illegal or cyclic overflow page {pid}")));
    }
    let page = reader.read_page(pid)?;
    cur = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
    let need = (total_len - out.len()).min(OVERFLOW_CHUNK_CAPACITY);
    out.extend_from_slice(&page[4..4 + need]);
}
if cur.is_some() {
    return Err(Error::Corrupt("overflow chain has trailing extra pages".into()));
}
```

## A.5 Freelist 空闲页链表（Trunk 页与 Leaf 页）

当 `DELETE` 或 `DROP TABLE` 释放不再使用的物理页（`page_id >= 2`）时，SQLite 并不立即缩小文件，而是将其挂入以文件头 `first_freelist_trunk` 为头的 **Trunk-Leaf 两级空闲页链表**（实现见 `src/storage/freelist.rs`）。

### Freelist Trunk 页布局（4096 B）

| 字节偏移 | 长度 | 类型 | 字段名 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `0..4` | 4 B | `u32 BE` | `next_trunk` | 下一个 Trunk 页号；`0` 表示链表尾 |
| `4..8` | 4 B | `u32 BE` | `leaf_count` (L) | 本 Trunk 页当前记录的 Leaf 页号个数（物理上限 `(4096 - 8) / 4 = 1022`；`mini-sqlite` 写入上限 `MAX_FREELIST_LEAVES_PER_TRUNK = 1016`） |
| `8..8+4L` | 4L B | `[u32 BE; L]` | `leaf_page_ids` | 空闲 Leaf 页号数组；Leaf 页自身内容无意义，分配前会被清零 |

### 分配与回收规则（LIFO 栈语义）

- **`allocate_page(tx)`**：
  1. 若 `first_freelist_trunk == None`，调用 `tx.extend_new_page()` 在文件尾追加新页；
  2. 若当前 Trunk 页的 `leaf_count > 0`，弹出末尾槽位 `slot[leaf_count - 1]`，将 `leaf_count -= 1`、`total_freelist_pages -= 1`，并将该 Leaf 页清零后返回；
  3. 若当前 Trunk 页的 `leaf_count == 0`，将 `first_freelist_trunk` 推进为 `next_trunk`，`total_freelist_pages -= 1`，直接复用该 Trunk 页自身。
- **`free_page(tx, page_id)`**：
  1. 严禁释放 Page 1（否则返回 `Error::Corrupt`）；
  2. 若存在 Trunk 且 `leaf_count < 1016`，直接把 `page_id` 追加到 `slot[leaf_count]`，`leaf_count += 1`、`total_freelist_pages += 1`；
  3. 否则将 `page_id` 提升为新的链表头 Trunk（`next_trunk = prev_trunk`，`leaf_count = 0`），更新 `first_freelist_trunk = Some(page_id)`。

两级 Freelist 链表的物理拓扑如下（所有 Trunk 页与 Leaf 页计数之和必须严格等于文件头偏移 `36..40` 的 `total_freelist_pages`）：

```text
Page 1 Header [32..36]: first_freelist_trunk = Page 9, total_freelist_pages = 5
      │
      ▼
+-------------------------------+       +-------------------------------+
| Trunk Page 9                  |       | Trunk Page 4                  |
| [0..4] next_trunk = 4         |──────▶| [0..4] next_trunk = 0 (END)   |
| [4..8] leaf_count = 2         |       | [4..8] leaf_count = 1         |
| [8..12]  leaf[0] = Page 7     |       | [8..12]  leaf[0] = Page 3     |
| [12..16] leaf[1] = Page 8     |       +-------------------------------+
+-------------------------------+
  (共 2 个 Trunk 页 + 3 个 Leaf 页 = 5 页，与 total_freelist_pages 一致)
```

## A.6 SQLite Varint（1~9 字节）与 Record Serial Type 完整速查表

### 1. 大端序 Varint 编码规则（`src/format/varint.rs`）

SQLite 的 Varint 与 Protobuf 的小端序 LEB128 **完全不同**——它采用大端序，最多 9 字节，正好覆盖全部 64 位整数：

| 字节序号 | 续传位（bit 7） | 有效数据位 | 累积承载位宽 | 最大可表示无符号整数 |
| :--- | :--- | :--- | :--- | :--- |
| 第 1 字节 | `1` = 有后续，`0` = 结束 | 低 7 位 | 7 bit | `127` (`0x7F`) |
| 第 2 字节 | 同上 | 低 7 位 | 14 bit | `16_383` (`0x3FFF`) |
| 第 3 字节 | 同上 | 低 7 位 | 21 bit | `2_097_151` |
| 第 4 字节 | 同上 | 低 7 位 | 28 bit | `268_435_455` |
| 第 5 字节 | 同上 | 低 7 位 | 35 bit | `34_359_738_367` |
| 第 6 字节 | 同上 | 低 7 位 | 42 bit | `4_398_046_511_103` |
| 第 7 字节 | 同上 | 低 7 位 | 49 bit | `562_949_953_421_311` |
| 第 8 字节 | 同上 | 低 7 位 | 56 bit | `72_057_594_037_927_935` |
| **第 9 字节** | **无续传位（全 8 位皆为数据）** | **全部 8 位** | **64 bit** | `u64::MAX`（含全部负 `i64` 补码） |

> **Rust 惯用法：负数 `rowid` 的 Varint 编码**
> 当 `rowid = -1_i64` 时，转为 `u64` 的补码比特为 `0xFFFF_FFFF_FFFF_FFFF`，因此编码成 9 字节 `[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]`。只要解码器在第 9 字节按 `acc = (acc << 8) | (b as u64)` 处理再强转为 `i64`，即可无损往返所有 `i64::MIN..=i64::MAX`。

### 2. Record 结构与 Serial Type 全量对照表（`src/format/serial_type.rs`）

每条 Record 载荷由 **Record Header** 与 **Record Body** 拼接而成：

```text
+-----------------------+------------------+-----+------------------+----------------+-----+----------------+
| header_size (varint)  | serial_type_1    | ... | serial_type_k    | field_body_1   | ... | field_body_k   |
+-----------------------+------------------+-----+------------------+----------------+-----+----------------+
|<---------------------- 恰好占 header_size 字节 ------------------>|<----------- Body 字节流 ------------->|
```

注意：`header_size` **包含自身 Varint 占用的字节数**。当列数达到约 127 列时，`st_bytes_len = 127`，若 `header_size` 为 `128` 则自身 Varint 从 1 字节突变为 2 字节，导致总头长变为 `129`。`encode_record` 使用不动点循环 `while varint_len(header_size) + st_bytes_len != header_size` 精确求解。

| Serial Type 编码 N | `SerialType` 枚举 | Body 字节数 | 存储类型与取值范围 |
| :--- | :--- | :--- | :--- |
| `0` | `Null` | `0 B` | SQL `NULL`（同时也是 `INTEGER PRIMARY KEY` 在磁盘 Record 中的占位符） |
| `1` | `Int8` | `1 B` | 8 位有符号大端补码整数（`-128..=127`） |
| `2` | `Int16` | `2 B` | 16 位有符号大端补码整数（`-32_768..=32_767`） |
| `3` | `Int24` | `3 B` | 24 位有符号大端补码整数（`-8_388_608..=8_388_607`） |
| `4` | `Int32` | `4 B` | 32 位有符号大端补码整数（`i32::MIN..=i32::MAX`） |
| `5` | `Int48` | `6 B` | 48 位有符号大端补码整数（`-(1 << 47)..=(1 << 47) - 1`） |
| `6` | `Int64` | `8 B` | 64 位有符号大端补码整数（`i64::MIN..=i64::MAX`） |
| `7` | `Float64` | `8 B` | IEEE-754 双精度大端浮点数（`NaN` 在编码时按 SQLite 规范转为 `SerialType::Null`） |
| `8` | `ConstZero` | `0 B` | 整数常量 `0`（Schema Format 4 零字节优化） |
| `9` | `ConstOne` | `0 B` | 整数常量 `1`（Schema Format 4 零字节优化） |
| `10`、`11` | *保留* | — | SQLite 内部保留类型，解析时一律返回 `Error::Corrupt` |
| N ≥ 12 且为**偶数** | `Blob((N - 12) / 2)` | (N - 12) / 2 B | 二进制大对象 `BLOB`（空 BLOB 编码为 `12`） |
| N ≥ 13 且为**奇数** | `Text((N - 13) / 2)` | (N - 13) / 2 B | UTF-8 字符串 `TEXT`，无 `\0` 终止符（空串编码为 `13`） |

其中 24 位与 48 位非标准宽度整数在 `src/format/record.rs` 中通过**算术右移**实现零分支符号扩展：

```rust
// Int24: 先左移 8 位把 bit 23 推到 i32 最高符号位，再算术右移 8 位完成符号扩展
let raw = ((slice[0] as u32) << 16) | ((slice[1] as u32) << 8) | (slice[2] as u32);
let signed = ((raw << 8) as i32) >> 8;

// Int48: 先左移 16 位把 bit 47 推到 i64 最高符号位，再算术右移 16 位完成符号扩展
let raw = ((slice[0] as u64) << 40) | ((slice[1] as u64) << 32) | ((slice[2] as u64) << 24)
        | ((slice[3] as u64) << 16) | ((slice[4] as u64) << 8)  | (slice[5] as u64);
let signed = ((raw << 16) as i64) >> 16;
```

编码端在 `SerialType::for_value` 中自动选择最紧凑的 Schema Format 4 类型编码，避免为 `0`、`1` 或小整数浪费磁盘空间：

```rust
pub fn for_value(value: &Value) -> Self {
    match value {
        Value::Null => Self::Null,
        Value::Integer(0) => Self::ConstZero,
        Value::Integer(1) => Self::ConstOne,
        Value::Integer(v) => match *v {
            -128..=127 => Self::Int8,
            -32_768..=32_767 => Self::Int16,
            -8_388_608..=8_388_607 => Self::Int24,
            i if (i32::MIN as i64..=i32::MAX as i64).contains(&i) => Self::Int32,
            i if (-(1i64 << 47)..=(1i64 << 47) - 1).contains(&i) => Self::Int48,
            _ => Self::Int64,
        },
        Value::Real(f) if f.is_nan() => Self::Null,
        Value::Real(_) => Self::Float64,
        Value::Text(s) => Self::Text(s.len()),
        Value::Blob(b) => Self::Blob(b.len()),
    }
}
```

## A.7 `mini-sqlite` 回滚日志格式（`-mini-journal`）

在 Rollback Journal 模式下，`mini-sqlite` 将事务修改前的原始页备份写入同目录的 `<db>-mini-journal`（避免与官方 SQLite 的 `-journal` 混淆），定义见 `src/transaction/journal.rs`。

### 1. 24 字节日志头（偏移 `0..24`，`JOURNAL_HEADER_SIZE = 24`）

| 字节偏移 | 长度 | 类型 | 字段名 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `0..8` | 8 B | `[u8; 8]` | `JOURNAL_MAGIC` | 固定 ASCII `"MSJRN001"`；写入原始页期间为全 `0`，仅在备份页 `sync` 后才写入有效魔数（Hot-Journal 激活点） |
| `8..12` | 4 B | `u32 BE` | `page_count` | 后续紧跟的原始页记录条数 |
| `12..16` | 4 B | `u32 BE` | `orig_db_pages` | 事务开始前主库的总页数（恢复时用于把主库截断回 `orig_db_pages * 4096`） |
| `16..20` | 4 B | `u32 BE` | `header_crc32` | 对头部前 16 字节 `h[0..16]` 计算的 `CRC32` 校验和 |
| `20..24` | 4 B | `[u8; 4]` | `reserved` | 填充 `0x00`（对齐至 8 字节边界） |

### 2. 4104 字节单条备份记录（`JOURNAL_RECORD_SIZE = 8 + 4096 = 4104`）

第 i 条记录（i ≥ 0）位于文件偏移 `24 + i * 4104`：

| 相对偏移 | 长度 | 类型 | 字段名 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `+0..+4` | 4 B | `u32 BE` | `page_id` | 被备份原始页的物理页号（非零 `PageId`，且 `<= orig_db_pages`） |
| `+4..+8` | 4 B | `u32 BE` | `crc32` | `CRC32(page_id.to_be_bytes() \|\| page_bytes)`，恢复前全量验证 |
| `+8..+4104` | 4096 B | `[u8; 4096]` | `orig_page` | 事务修改前的完整 4096 字节主库页镜像 |

### 3. 提交落盘与 Hot-Journal 临界点时序

```text
Step 1: write zeroed 24B hdr + all 4104B backup records  ──▶ (崩溃: 零头，恢复时直接忽略)
Step 2: journal.sync()                                   ──▶ 备份页全部落盘
Step 3: write valid "MSJRN001" + counts + header_crc32
Step 4: journal.sync()                                   ══▶ [Hot-Journal 激活点]
Step 5: write dirty pages to main .db + set_len()        ──▶ (崩溃: 触发幂等 Hot-Journal 回放!)
Step 6: main_db.sync()                                   ──▶ 新主库状态全部落盘
Step 7: zero 24B hdr + set_len(0) + journal.sync()       ══▶ [提交完成，日志失效]
```

## A.8 `mini-sqlite` 预写日志格式（`-mini-wal`）

在 WAL 模式下，所有写事务都将脏页顺序追加到 `<db>-mini-wal`，定义见 `src/transaction/wal/format.rs`。

### 1. 32 字节 WAL 文件头（偏移 `0..32`，`WAL_HEADER_SIZE = 32`）

| 字节偏移 | 长度 | 类型 | 字段名（`WalHeader`） | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `0..8` | 8 B | `[u8; 8]` | `WAL_MAGIC` | 固定 ASCII `"MSWAL001"` |
| `8..16` | 8 B | `u64 BE` | `generation` | WAL 代际号，每次 `TRUNCATE` 重置 WAL 时递增，供 `WalFrameCache` 隔离旧缓存 |
| `16..20` | 4 B | `u32 BE` | `page_size` | 固定 `4096`（不等于 `4096` 时 `WalHeader::decode` 返回 `None`） |
| `20..24` | 4 B | `u32 BE` | `salt1` | 当前代际盐值 1，教学实现按固定初值与增量演进；只用于区分代际 |
| `24..28` | 4 B | `u32 BE` | `salt2` | 当前代际盐值 2，同样按固定初值与增量演进 |
| `28..32` | 4 B | `u32 BE` | `header_crc32` | 对头部前 28 字节 `h[0..28]` 计算的 `CRC32`。头部校验独立于帧链校验；第 1 帧的 `prev_crc = 0` |

### 2. 4120 字节 WAL 帧结构（`WAL_FRAME_SIZE = 24 + 4096 = 4120`）

第 `frame_no` 帧（从 `1` 开始编号）的文件偏移由 `frame_offset(frame_no) = 32 + (frame_no - 1) * 4120` 确定。每帧由 24 字节 `WalFrameHeader` 与 4096 字节页面数据构成：

| 相对偏移 | 长度 | 类型 | 字段名（`WalFrameHeader`） | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `+0..+4` | 4 B | `u32 BE` | `page_id` | 该帧对应的主库物理页号（非零 `PageId`） |
| `+4..+8` | 4 B | `u32 BE` | `db_pages_on_commit` | **提交边界标志**：中间帧为 `0`；事务最后一帧为提交后的数据库总页数（`> 0`） |
| `+8..+12` | 4 B | `u32 BE` | `salt1` | 必须与 `WalHeader.salt1` 完全一致，否则视为完整坏帧，报告错误并保留日志 |
| `+12..+16` | 4 B | `u32 BE` | `salt2` | 必须与 `WalHeader.salt2` 完全一致 |
| `+16..+20` | 4 B | `u32 BE` | `cumulative_crc` | 链式累积 `CRC32(prev_crc \|\| page_id \|\| db_pages_on_commit \|\| salt1 \|\| salt2 \|\| page_bytes)` |
| `+20..+24` | 4 B | `[u8; 4]` | `reserved` | 填充 `0x00` |
| `+24..+4120` | 4096 B | `[u8; 4096]` | `page_bytes` | 该页在该帧时刻的完整 4096 字节新镜像 |

### 3. WAL 链式校验与提交前缀恢复规则

```text
[WalHeader 32B] -> [Frame 1: commit=0] -> [Frame 2: commit=5] -> [Frame 3: commit=0] -> [Torn 2000B]
      └─ crc0 ─────────▶ crc1 ────────────────▶ crc2 ────────────────▶ crc3 ──────────────▶ 校验中断!
                                                  ▲
                                    最大有效已提交水位 = Frame 2
                         (Frame 3 未提交 + Torn 尾部在恢复时被安全截断)
```

恢复器逐帧验证 `salt1/salt2` 与 `cumulative_crc`，仅接纳以最后一个 `db_pages_on_commit > 0` 结尾的连续有效帧前缀。上图假设第 3 帧完整有效、最后一段不足一个帧，允许截断这段已验证的未提交尾部。若遇到非空的短头、完整坏头、完整坏帧或读取 I/O 错误，返回错误并保留文件，不能把不确定的损坏误判为未提交尾部。恢复结果经 WAL 同步后才发布内存索引。没有提交帧的有效 WAL 可以清空，但必须成功同步其空长度，不能因为当前观察到零长度就跳过持久化屏障。

### 4. `mini-sqlite` 附属日志与官方 SQLite 日志格式对比

为了防止官方 `sqlite3` 误解析教学版简化日志（也防止 `mini-sqlite` 误删官方未合并的日志），两者严格采用互不重叠的侧车文件名与边界契约：

| 对比维度 | `mini-sqlite` 侧车日志 | 官方 SQLite 3 侧车日志 | Level 2 互操作隔离机制 |
| :--- | :--- | :--- | :--- |
| 回滚日志文件名 | `<db>-mini-journal` | `<db>-journal` | `Database::open` 检测到 `<db>-journal` 存在即返回 `Error::ExternalJournalPresent` |
| WAL 文件名 | `<db>-mini-wal` | `<db>-wal` + `<db>-shm` | `Database::open` 检测到 `-wal` 或 `-shm` 即拒绝打开，要求先在官方 `sqlite3` 完成 Checkpoint |
| WAL 校验和算法 | 标准 IEEE `CRC32`（`crc32fast`） | 自定义双 32 位滚动校验（`s0, s1`） | 主库在 Level 2 子集内离线互操作；交接采用 `close_for_handoff()` 并检查成功，确保所有句柄与快照退出且日志已经同步 |
| 进程内并发索引 | 内存 `WalState` + `readers` 注册表 | 共享内存 `mmap` `-shm` 哈希表 | mini-sqlite 句柄之间使用文件锁与进程内协调；不共享官方 SQLite 锁协议。WalState 由 RwLock 等同步机制保护 |

**双私有日志不允许同时非空。** 合法的模式切换清除并同步旧日志之后才允许新协议追加；打开引擎时若 `-mini-journal` 与 `-mini-wal` 都非空，必须在回放之前返回 Corrupt、保留主库与两份私有日志，不按名字或文件修改时间猜测先后顺序。空私有 journal 仍需同步其失效状态。分别核验主库、journal、WAL 的身份和租约；交接时释放所有句柄，不能仅凭主库文件可读判断交接已经完成。

`src/transaction/wal/format.rs` 中链式校验和的计算实现清晰展示了每一帧如何进行非密码学的错误检测，关联前一帧与当前代际的盐值上：

```rust
pub fn compute_cumulative_crc(
    prev_crc: u32,
    page_id: PageId,
    db_pages_on_commit: u32,
    salt1: u32,
    salt2: u32,
    page_bytes: &[u8],
) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(&prev_crc.to_be_bytes());
    hasher.update(&page_id.get().to_be_bytes());
    hasher.update(&db_pages_on_commit.to_be_bytes());
    hasher.update(&salt1.to_be_bytes());
    hasher.update(&salt2.to_be_bytes());
    hasher.update(page_bytes);
    hasher.finalize()
}
```

## A.9 动手速查练习

1. **手算 Record 编码**：写出 SQL 行 `(NULL, 0, 1, -1, 'Hi')` 的完整十六进制 Record 字节流，并用 `encode_record` 的单元测试验证你的手算结果（提示：5 个 Serial Type 分别为 `0, 8, 9, 1, 17`，头部共 6 字节，Body 共 3 字节）。
2. **手算 Index 溢出临界值**：某二级索引项编码后的 Record 长度为 `P = 5000` 字节，在 `U = 4096` 下计算 `K`、`local_len` 以及需要分配的溢出页数量。
3. **十六进制实战读页（`ch24`）**。沿用第 1 章的 `$db`，用 `cargo run --offline --locked -q -- "$db"` 打开文件，依次运行 `.dbinfo` 与 `.hex 1 128`，圈出 `page_size`、`schema_cookie`、Page 1 的 B-Tree 类型字节（偏移 `100`）与 `cell_count`（偏移 `103..105`）。


### 为什么还要核对页内空间

一条空闲块链即使按偏移递增，也可能穿过仍在使用的记录。第 5 章先验证指针和链表边界。完整引擎在 `integrity_check` 遍历四种树页时取得每个 Cell 的编码长度，按至少 4 字节计算实际占用，再和空闲块一起按物理偏移排序。这样，两个区间只要重叠，就会在扫描时被发现。槽位数组与内容区之间的未分配空间不计入碎片，内容区内未占用的字节总数必须与页头一致且不超过 60。
