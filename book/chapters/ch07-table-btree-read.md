# 第 7 章：Table B+Tree 结构与显式栈只读游标

> **运行版本**　章末独立实验使用 `ch7`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

前面六章我们一直在打磨“单页”与“单条记录”的积木：文件头、分页缓存、Varint、Record、Slotted Page 以及 Overflow 溢出链。从本章开始，所有积木正式装配成一棵真正的多级磁盘数据结构——**SQLite Table B+Tree**！

学完本章后，你将迎来一个激动人心的里程碑：我们的 `mini-sqlite` 将能够直接打开官方 `sqlite3` 生成的多级数据库文件（哪怕包含负数 `rowid`、300 多行跨多级内部页、以及 6000 字节的溢出大文本），用 $O(\log N)$ 二分查找精准定位任意一行，并用显式栈游标 `TableBtreeCursor` 按 `rowid` 严格升序扫描全表！

---

## 7.1 Table B+Tree 的整体拓扑：为什么 SQLite 表用 B+Tree 而不用普通 B-Tree？

在 SQLite 中，每一张普通表（非 `WITHOUT ROWID`）在磁盘上都对应一棵独立的 **Table B+Tree**，其唯一的排序键是 64 位有符号整数 `rowid`（`i64`）。它只使用两种页类型：
- **内部路由页 `TableInterior`（`0x05`）**：不存任何行数据（Payload），只存路由分隔键 `key: RowId` 和子页指针 `left_child: PageId`，外加页头末尾的 `right_most_child: PageId`。
- **数据叶子页 `TableLeaf`（`0x0D`）**：存储真实的 `(rowid, record_payload)` 行数据（含可选的 4 字节溢出页指针）。

### 为什么内部页绝不存行数据？算一笔扇出（Fanout）账！

假设每行平均 200 字节，忽略溢出，按每行约 206 字节的页内成本估算，一个普通 4096B 叶页最多容纳约 19 行。若内部页也存完整行数据，扇出同样会受行大小制约。

SQLite 的 **Table B+Tree** 中，内部 Cell 只有 4 字节左子页指针和 1–9 字节 RowId Varint，再加 2 字节槽位：每条路由项共占 **7–15 字节**，负 RowId 的 Varint 固定为 9 字节。内部页页头为 12 字节，普通页有 4084 字节可放这些项；若每项 9 字节，最多放 453 个 Cell，另有最右子页，最多 454 个分支。这是满载估算，不是每页的实际利用率或固定扇出。

若每层按约 450 分支、每叶约 19 行估算：树高 2 可存约 8550 行，树高 3 可达约 385 万行（仅行数据约 770MB）。实际树高取决于数据大小、RowId 编码、页面利用率以及溢出页分布，因此不能从行数直接保证具体页数或树高。

`MAX_BTREE_DEPTH = 32` 是 mini-sqlite 的保护性深度上限。它限制一次下潜的路径长度；其他校验还需要检查重复页引用、页型、路由范围和叶页深度。Page 1 特殊虚根规则见第 9–10 章。

### Table B+Tree 路由不变量（极其重要！）

设一个 `TableInterior` 页面包含 $n$ 个有序 Cell：$(c_0, k_0), (c_1, k_1), \dots, (c_{n-1}, k_{n-1})$，以及页头末尾的 `right_most_child` 记为 $c_n$。SQLite 严格保证以下路由不变量：

- 子树 $c_0$ 中的所有 `rowid` 满足：$\text{rowid} \le k_0$；
- 子树 $c_i$（$1 \le i < n$）中的所有 `rowid` 满足：$k_{i-1} < \text{rowid} \le k_i$；
- 最右侧子树 $c_n$（`right_most_child`）中的所有 `rowid` 满足：$\text{rowid} > k_{n-1}$。

> **💡 SQLite 内核揭秘：`<=` 还是 `<`？一字之差决定查找成败！**
> 很多教科书的 B+Tree 约定“右子树 $\ge k_i$”，但 **SQLite Table B+Tree 恰好相反：左子树 `left_child` 包含 `rowid <= k_i`（闭区间），右子树包含 `rowid > k_i`（开区间）！** 换句话说，分隔键 $k_i$ 通常是左侧子树中的**最大 `rowid`**。
> 因此在内部页二分查找目标 `target` 时，我们要找的是**第一个满足 `cell.key >= target` 的位置 `lo`**（即 `if cell.key < target { lo = mid + 1 } else { hi = mid }`），然后立刻进入 `cell[lo].left_child`；如果所有键都严格小于 `target`（`lo == count`），才进入 `right_most_child`！如果把 `<` 错写成 `<=`，每次查找恰好等于分隔键的 `rowid` 时都会走错分支返回 `None`！

---

## 7.2 `TableLeaf` (`0x0D`) 与 `TableInterior` (`0x05`) 的 Cell 二进制布局

在进入游标代码之前，我们先精确核对 `src/storage/btree/cell.rs` 中解析的两种 Table Cell 二进制格式。

### 1. Table B-Tree Leaf Cell (`0x0D`)

| 顺序 | 字段 | 编码方式 | 说明 |
| :---: | :--- | :--- | :--- |
| 1 | `payload_len` | 无符号 Varint（1~9 字节） | 完整 Record 字节总长度 $P$ |
| 2 | `rowid` | 有符号 `i64` Varint（1~9 字节） | 行的 64 位有符号主键（负数占满 9 字节补码） |
| 3 | `local_payload` | 原始字节流（`local_len` 字节） | 由 `compute_local_payload_len(P, TableLeaf)` 决定 |
| 4 | `first_overflow` | 4 字节大端 `u32`（**可选**） | 仅当 `P > 4061` 时存在，严禁为 0 |

### 2. Table B-Tree Interior Cell (`0x05`)

| 顺序 | 字段 | 编码方式 | 说明 |
| :---: | :--- | :--- | :--- |
| 1 | `left_child` | 4 字节大端 `u32` | 左侧子页的 1-based `PageId`（严禁为 0） |
| 2 | `key` | 有符号 `i64` Varint（1~9 字节） | 分隔 `rowid`，`left_child` 中所有行满足 `rowid <= key` |

注意：两种 Cell 都是**完全自定界（self-delimiting）**的——只要给它一个从 `SlottedPageRef::cell_slice_from_offset(idx)` 拿到的切片 `&buf[off..PAGE_SIZE]`，解析器就能精准算出这条 Cell 实际占用了多少字节，并把精准截断的原始切片保存在 `raw_cell: &'a [u8]` 字段中！这个 `raw_cell` 看似不起眼，在第 9 章 B-Tree 分裂时将发挥“零重分配保留溢出链”的神效。

---

## 7.3 页类型封装与零拷贝 Cell 解析器

### 页类型守卫：`src/storage/btree/page.rs`

为了防止损坏文件让 Table B+Tree 的指针跳进一个 Index 页面（`0x02`/`0x0A`），我们在 `src/storage/btree/page.rs` 中提供了统一的守卫函数和深度常量：

```rust
// src/storage/btree/page.rs
use crate::error::{Error, Result};
use crate::storage::io::PageBuf;
use crate::storage::slotted::{BtreePageType, SlottedPageRef};
use crate::types::PageId;

/// Maximum B-Tree depth allowed before declaring a cyclic/corrupt B-Tree pointer chain.
/// Even a multi-terabyte SQLite database has B-Tree height <= 8; capping at 32 safely catches cycles.
pub const MAX_BTREE_DEPTH: usize = 32;

#[inline]
pub fn parse_table_page(page_id: PageId, buf: &PageBuf) -> Result<SlottedPageRef<'_>> {
    let page = SlottedPageRef::parse(page_id, buf)?;
    if !page.page_type().is_table() {
        return Err(Error::Corrupt(format!(
            "expected Table B-Tree page (0x05 or 0x0D) on {page_id}, found {:?}",
            page.page_type()
        )));
    }
    Ok(page)
}
```

### `TableLeafCellRef<'a>` 与 `TableInteriorCellRef<'a>`

现在精读 `src/storage/btree/cell.rs` 中的两个零拷贝解析结构体：

```rust
// src/storage/btree/cell.rs
/// Parsed zero-copy view of a Table B-Tree Leaf (`0x0D`) cell.
#[derive(Debug, Clone, Copy)]
pub struct TableLeafCellRef<'a> {
    pub rowid: RowId,
    pub payload_len: usize,
    pub local_payload: &'a [u8],
    pub first_overflow: Option<PageId>,
    pub raw_cell: &'a [u8],
}

impl<'a> TableLeafCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        let (p_u64, n1) = decode_varint(slice)?;
        let payload_len = usize::try_from(p_u64)
            .map_err(|_| Error::Corrupt("table leaf payload length overflow".into()))?;
        let (raw_rowid, n2) = decode_varint_i64(&slice[n1..])?;
        let hdr_len = n1 + n2;

        let (local_len, has_overflow) =
            compute_local_payload_len(payload_len, BtreePageType::TableLeaf);
        let tail_len = if has_overflow { 4 } else { 0 };
        let total_cell_len = hdr_len
            .checked_add(local_len)
            .and_then(|x| x.checked_add(tail_len))
            .ok_or_else(|| Error::Corrupt("table leaf cell size overflow".into()))?;
        if total_cell_len > slice.len() {
            return Err(Error::Corrupt(format!(
                "truncated table leaf cell: need {total_cell_len} bytes, remaining {}",
                slice.len()
            )));
        }

        let local_payload = &slice[hdr_len..hdr_len + local_len];
        let first_overflow = if has_overflow {
            let off = hdr_len + local_len;
            let raw = u32::from_be_bytes([
                slice[off],
                slice[off + 1],
                slice[off + 2],
                slice[off + 3],
            ]);
            Some(PageId::try_from_u32(raw, "table leaf overflow pointer")?)
        } else {
            None
        };

        Ok(Self {
            rowid: RowId(raw_rowid),
            payload_len,
            local_payload,
            first_overflow,
            raw_cell: &slice[..total_cell_len],
        })
    }

    pub fn read_full_payload(&self, reader: &impl PageReader) -> Result<Bytes> {
        crate::storage::overflow::read_payload(
            reader,
            self.payload_len,
            self.local_payload,
            self.first_overflow,
        )
    }
}

/// Parsed zero-copy view of a Table B-Tree Interior (`0x05`) cell.
#[derive(Debug, Clone, Copy)]
pub struct TableInteriorCellRef<'a> {
    pub left_child: PageId,
    pub key: RowId,
    pub raw_cell: &'a [u8],
}

impl<'a> TableInteriorCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        if slice.len() < 5 {
            return Err(Error::Corrupt("truncated table interior cell".into()));
        }
        let raw_child = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]);
        let left_child = PageId::try_from_u32(raw_child, "table interior left_child")?;
        let (key_i64, n) = decode_varint_i64(&slice[4..])?;
        Ok(Self {
            left_child,
            key: RowId(key_i64),
            raw_cell: &slice[..4 + n],
        })
    }
}
```

请留意 `TableLeafCellRef::parse()` 中的两点防御性编程细节：
1. **防算术溢出**：使用 `hdr_len.checked_add(local_len).and_then(|x| x.checked_add(tail_len))`，即便损坏文件把 `payload_len` 写成一个极大值，也绝不会因为加法回绕而绕过 `total_cell_len > slice.len()` 检查。
2. **极速二分查找**：在叶页内做二分查找比较 `cell.rowid` 时，我们只需要调用 `TableLeafCellRef::parse()`——它是 100% 零拷贝、零 I/O 的，**只有命中目标行之后**才按需调用 `cell.read_full_payload(reader)` 去拉取溢出页与解码 Record！

---

## 7.4 为什么递归遍历在数据库游标中行不通？

现在我们要实现全表扫描与范围扫描。在算法课上，遍历一棵多叉树最自然的写法是递归：

```rust
// 反例（不要这样写）：递归函数无法“暂停”并按需吐出一行！
fn scan_recursive(reader: &impl PageReader, pid: PageId, out: &mut Vec<Row>) -> Result<()> {
    let buf = reader.read_page(pid)?;
    let view = parse_table_page(pid, &buf)?;
    match view.page_type() {
        BtreePageType::TableLeaf => { /* 把整页所有行塞进 out */ }
        BtreePageType::TableInterior => {
            for i in 0..view.cell_count() {
                scan_recursive(reader, child_i, out)?;
            }
            scan_recursive(reader, right_most, out)?;
        }
        _ => unreachable!(),
    }
    Ok(())
}
```

递归写法在真实的数据库执行引擎（尤其是第 14 章的 VDBE 虚拟机与第 18 章的 Nested Loop Join）中存在**三个实际问题**：

1. **无法暂停与恢复（Not Suspendable）**：
   设想用户执行 `SELECT * FROM logs LIMIT 5;`，或者在 Join 中驱动表每吐出 1 行就需要探测一次内表。上面的朴素递归函数一旦开始便会把所有行物化到 `Vec` 里，瞬间撑爆内存，根本无法做到 Volcano / VDBE 级别的**拉取式流执行（Pull-based Streaming）**——执行引擎需要的是 `cursor.rewind()` → `cursor.current_row()` → `cursor.advance()` 这样随时可暂停的状态机！
2. **Rust 借用生命周期的“自引用陷阱”**：
   有人想把游标写成 `struct Cursor<'a> { pager: &'a Pager, pages: Vec<SlottedPageRef<'a>> }`。很快 Rust 借用检查器就会无情拒绝你：
   - 第一，如果游标长期持有 `&'a Pager` 或 `&'a mut WriteTx` 的借用，那么在 `UPDATE t SET x = x + 1` 或 `DELETE` 期间，游标和写事务无法同时共存；
   - 第二，`SlottedPageRef<'a>` 借用了 `PageBuf`，而 `PageBuf` 本身又存放在游标的 `Vec` 里——这就是 Rust 中臭名昭著的**自引用结构体（Self-Referential Struct）**，无法安全移动！
3. **恶意成环 B-Tree 直接栈溢出（Stack Overflow）**：
   如果损坏文件把 Page 2 的 `left_child` 指回 Page 2，未做深度限制的递归会瞬间耗尽 8MB 线程栈导致整个进程 `SIGSEGV` 崩溃（无法被 `Result` 捕获）。

### 优雅破局：显式栈 `Vec<StackFrame>` + 持有 `Arc<PageBuf>`

`src/storage/btree/cursor.rs` 的解法干净利落，堪称 Rust 系统编程的教科书级范例：

```rust
// src/storage/btree/cursor.rs
#[derive(Debug)]
struct StackFrame {
    page_id: PageId,
    buf: Arc<PageBuf>,
    /// For `TableInterior`: `0..cell_count` means currently descending into `cell[idx].left_child`,
    /// `cell_count` means descending into `right_most_child`.
    /// For `TableLeaf`: index of the current cell (`0..cell_count`).
    slot_idx: u16,
    cell_count: u16,
    is_leaf: bool,
}

/// Explicit-stack forward cursor over a SQLite Table B+Tree (`0x0D` / `0x05`).
///
/// Using an explicit `Vec<StackFrame>` owning `Arc<PageBuf>` decouples cursor lifetime
/// from temporary borrows of `Pager` or `Transaction`, and prevents stack overflow or
/// infinite loops on corrupted circular B-Tree files.
pub struct TableBtreeCursor {
    root_page: PageId,
    stack: Vec<StackFrame>,
    visited_pages: HashSet<PageId>,
    exhausted: bool,
}
```

> **🦀 Rust 惯用法与避坑：`TableBtreeCursor` 为何完全不需要生命周期参数 `<'a>`？**
> 1. **拥有 `Arc<PageBuf>` 而非借用 `&'a PageBuf`**：每下降一层，游标把 `reader.read_page(cur_id)?` 返回的 `Arc<PageBuf>` 存进 `StackFrame`。因为 `Arc` 是共享所有权，游标本身是 `'static` 的，可以轻松放进 VDBE 虚拟机的 `Vec<Option<Cursor>>` 槽位里任意移动、暂停、跨指令存活！
> 2. **方法级临时借用 `&impl PageReader`**：只有在 `rewind()`、`seek_ge()`、`advance()`、`current_row()` 被调用的那一瞬间，才临时传入 `reader: &impl PageReader`。方法返回后，对 `Pager` 或事务的借用立即结束！
> 3. **零拷贝按需重解析**：当需要访问栈顶页内的某个 Cell 时，在方法局部执行 `let view = parse_table_page(top.page_id, &top.buf)?;`——前面说过 `SlottedPageRef` 纯栈上分配、零堆开销，彻底绕开了自引用结构体难题！

---

## 7.5 逐行精读 `TableBtreeCursor` 的核心状态机

`TableBtreeCursor` 就像一台在 B+Tree 上行走的精密机械臂，由四个核心动作组成：**左缘下潜（`descend_leftmost`）**、**范围二分定位（`seek_ge`）**、**单步推进（`advance`）** 与 **防环守卫（`push_guard`）**。

### 1. 防环与深度双重守卫 `push_guard()`

每当游标准备踏入一个新的页面 `pid` 时，必须先过 `push_guard()` 这一关：

```rust
// src/storage/btree/cursor.rs
    fn push_guard(&mut self, pid: PageId) -> Result<()> {
        if self.stack.len() >= MAX_BTREE_DEPTH {
            return Err(Error::Corrupt(format!(
                "B-Tree depth exceeded {MAX_BTREE_DEPTH} (possible cycle at {pid})"
            )));
        }
        // Check active ancestor stack for direct cycle AND total visited B-Tree nodes!
        if self.stack.iter().any(|f| f.page_id == pid) || !self.visited_pages.insert(pid) {
            return Err(Error::Corrupt(format!(
                "cycle or duplicate page reference {pid} detected in Table B-Tree"
            )));
        }
        Ok(())
    }
```

注意这里同时检查了两个条件：
- `self.stack.len() >= MAX_BTREE_DEPTH`（32 层深度硬上限）；
- `self.stack.iter().any(|f| f.page_id == pid) || !self.visited_pages.insert(pid)`：在合法的 B+Tree 中，**任意一个物理页在一次单向扫描中绝不可能被访问两次**！如果两个不同的内部页指针同时指向同一个叶页（DAG 交叉引用损坏），或者子页指回祖先页（成环损坏），`visited_pages.insert(pid)` 都会立刻返回 `false` 并精准报错 `Error::Corrupt`！

### 2. 重置与左缘下潜：`rewind()` & `descend_leftmost()`

```rust
// src/storage/btree/cursor.rs
    /// Position cursor at the very first (smallest `rowid`) record in the Table B+Tree.
    pub fn rewind(&mut self, reader: &impl PageReader) -> Result<bool> {
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;
        self.descend_leftmost(reader, self.root_page)
    }

    fn descend_leftmost(&mut self, reader: &impl PageReader, start_page: PageId) -> Result<bool> {
        let mut cur_id = start_page;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_table_page(cur_id, &buf)?;
            let count = view.cell_count();

            if view.page_type() == BtreePageType::TableLeaf {
                if count == 0 {
                    // An empty leaf (e.g. empty root table, or after deletions): advance to next sibling if any.
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: 0,
                        cell_count: 0,
                        is_leaf: true,
                    });
                    return self.advance_from_exhausted_leaf(reader);
                }
                self.stack.push(StackFrame {
                    page_id: cur_id,
                    buf,
                    slot_idx: 0,
                    cell_count: count,
                    is_leaf: true,
                });
                return Ok(true);
            } else {
                let first_child = if count > 0 {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(0)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(StackFrame {
                    page_id: cur_id,
                    buf,
                    slot_idx: 0,
                    cell_count: count,
                    is_leaf: false,
                });
                cur_id = first_child;
            }
        }
    }
```

请留意第 141~151 行对 **空叶页（`count == 0`）** 的妥善处理：
- 如果整张表是空的（根页本身是 `0` 条 Cell 的空叶页），`advance_from_exhausted_leaf()` 会弹出栈帧、置 `self.exhausted = true` 并优雅返回 `Ok(false)`；
- 当前游标也有跳过空叶页的防御分支。不过普通非根空叶不是合法的已提交树结构；最终引擎的完整性检查明确报告它。Page 1 唯一的特殊情况是零 Cell **内部**虚根指向非空子页，并非普通非根空叶合法。

### 3. 单步前进与回溯爬升：`advance()` & `advance_from_exhausted_leaf()`

```rust
// src/storage/btree/cursor.rs
    /// Move cursor to the next row in ascending `rowid` order; returns `Ok(false)` at EOF.
    pub fn advance(&mut self, reader: &impl PageReader) -> Result<bool> {
        if self.exhausted || self.stack.is_empty() {
            self.exhausted = true;
            return Ok(false);
        }

        if let Some(top) = self.stack.last_mut()
            && top.is_leaf
        {
            top.slot_idx += 1;
            if top.slot_idx < top.cell_count {
                return Ok(true);
            }
        }
        self.advance_from_exhausted_leaf(reader)
    }

    fn advance_from_exhausted_leaf(&mut self, reader: &impl PageReader) -> Result<bool> {
        // Pop finished leaf (and any finished interior ancestors).
        while let Some(frame) = self.stack.pop() {
            if frame.is_leaf {
                continue;
            }
            let next_slot = frame.slot_idx + 1;
            if next_slot <= frame.cell_count {
                let view = parse_table_page(frame.page_id, &frame.buf)?;
                let child = if next_slot < frame.cell_count {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(next_slot)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(StackFrame {
                    slot_idx: next_slot,
                    ..frame
                });
                return self.descend_leftmost(reader, child);
            }
        }

        self.exhausted = true;
        Ok(false)
    }
```

看看这个推进过程有多丝滑：
- **页内快路径**：只要当前叶页还有下一条 Cell（`top.slot_idx < top.cell_count`），只需要把 `slot_idx += 1`，**零磁盘读取、零缓存查找、零内存分配**！
- **跨页回溯路径**：叶页耗尽后，沿着 `stack` 向上弹出已走完的帧；遇到第一个还有右侧兄弟分支的内部页（`next_slot <= frame.cell_count`），当 `next_slot < cell_count` 时取 `cell[next_slot].left_child`，当 `next_slot == cell_count` 时取 `right_most_child`，把更新后的 `frame` 压回栈，再调用 `descend_leftmost()` 一路下潜到新子树的最左叶页！

> **💡 SQLite 内核揭秘：SQLite 的 B+Tree 叶页之间没有“双向链表兄弟指针”！**
> 许多教材（如 MySQL InnoDB）会在每个 B+Tree 叶页头部放 `prev_leaf` 和 `next_leaf` 指针，便于范围扫描直接横向跳跃。但 **SQLite 的叶页头只有 8 字节，根本没有兄弟指针！** 原因有二：其一，省去了叶页分裂/合并时额外修改左右相邻叶页并写入日志的 I/O 开销；其二，所有内部祖先页本来就常驻在显式栈 `stack`（和 Pager Cache）的 RAM 里，向上回溯一层再下潜到下一个兄弟叶页的 不必额外维护叶页链指针，但跨页访问的成本仍取决于缓存、页面校验和 I/O！

### 4. 范围起点二分定位：`seek_ge()`

当执行 `SELECT * FROM items WHERE id >= 100` 时，我们不需要从头全表扫描，直接调用 `seek_ge(reader, RowId(100))` 就能以 $O(\log N)$ 复杂度直达目标位置：

```rust
// src/storage/btree/cursor.rs
    /// Position cursor at the first entry with `rowid >= target` (for `SeekGE` range scans).
    pub fn seek_ge(&mut self, reader: &impl PageReader, target: RowId) -> Result<bool> {
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;

        let mut cur_id = self.root_page;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_table_page(cur_id, &buf)?;
            let count = view.cell_count();

            match view.page_type() {
                BtreePageType::TableLeaf => {
                    if count == 0 {
                        self.exhausted = true;
                        return Ok(false);
                    }
                    // Binary search first leaf cell with `cell.rowid >= target`.
                    let mut lo = 0u16;
                    let mut hi = count;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                        if cell.rowid < target {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: lo,
                        cell_count: count,
                        is_leaf: true,
                    });
                    if lo >= count {
                        return self.advance(reader);
                    }
                    return Ok(true);
                }
                BtreePageType::TableInterior => {
                    // In Table B+Tree interior page, `cell[i].left_child` holds keys `<= cell[i].key`.
                    let mut lo = 0u16;
                    let mut hi = count;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        let cell = TableInteriorCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                        if cell.key < target {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let next_child = if lo < count {
                        TableInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
                    } else {
                        view.right_most_child().unwrap()
                    };
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: lo,
                        cell_count: count,
                        is_leaf: false,
                    });
                    cur_id = next_child;
                }
                _ => unreachable!(),
            }
        }
    }
```

请特别欣赏第 95~97 行的边界处理：`if lo >= count { return self.advance(reader); }`！
什么时候会发生 `lo == count`？假设内部页的分隔键是 `k_0 = 100`，但左叶页里原本的 `rowid = 100` 已经被删除了（左叶页最大键现在是 `98`，右叶页最小键是 `105`）。此时查找 `seek_ge(99)` 会按 `99 <= 100` 落入左叶页，页内二分得到 `lo == count`（左叶页里没有 `>= 99` 的行）。调用 `self.advance(reader)` 立刻无缝跨进右叶页的第 0 条记录 `105`！少了这三行代码，删除后做范围查询就会错误地提前返回 EOF。

### 5. 读取当前行：`current_raw()`、`current_row()` 与 `current_rowid()`

```rust
// src/storage/btree/cursor.rs
    /// Return `(RowId, raw_record_payload)` at the current cursor position.
    pub fn current_raw(&self, reader: &impl PageReader) -> Result<(RowId, Bytes)> {
        let top = self
            .stack
            .last()
            .filter(|f| f.is_leaf && f.slot_idx < f.cell_count)
            .ok_or_else(|| Error::Execution("TableBtreeCursor is not positioned on a valid row".into()))?;
        let view = parse_table_page(top.page_id, &top.buf)?;
        let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(top.slot_idx)?)?;
        let payload = cell.read_full_payload(reader)?;
        Ok((cell.rowid, payload))
    }

    /// Return `(RowId, Vec<Value>)` at the current cursor position.
    pub fn current_row(&self, reader: &impl PageReader) -> Result<(RowId, Vec<Value>)> {
        let (rowid, payload) = self.current_raw(reader)?;
        let values = decode_record(&payload)?;
        Ok((rowid, values))
    }
```

---

## 7.6 高频点查与极值探测：`seek_table_rowid` 与 `max_table_rowid`

除了支持流式扫描的 `TableBtreeCursor`，在 `src/storage/btree/table.rs` 中，我们还提供了三个高频工具函数，分别服务于主键点查、全表物化以及自增 `rowid` 分配。

### 1. $O(\log N)$ 无栈帧点查：`seek_table_rowid()`

点查（如 `SELECT * FROM items WHERE id = 5000` 或二级索引回表）不需要之后继续向后迭代，因此根本不必分配 `Vec<StackFrame>` 和 `HashSet`，只需一个循环变量 `cur_id` 和 `0..MAX_BTREE_DEPTH` 深度守卫即可直捣叶页：

```rust
// src/storage/btree/table.rs
/// O(log N) binary-search point lookup by `RowId` on a SQLite Table B+Tree.
pub fn seek_table_rowid(
    reader: &impl PageReader,
    root_page: PageId,
    target: RowId,
) -> Result<Option<Vec<Value>>> {
    let mut cur_id = root_page;
    for _depth in 0..MAX_BTREE_DEPTH {
        let buf = reader.read_page(cur_id)?;
        let view = parse_table_page(cur_id, &buf)?;
        let count = view.cell_count();

        match view.page_type() {
            BtreePageType::TableLeaf => {
                let mut lo = 0u16;
                let mut hi = count;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                    match cell.rowid.cmp(&target) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => {
                            let payload = cell.read_full_payload(reader)?;
                            return Ok(Some(decode_record(&payload)?));
                        }
                    }
                }
                return Ok(None);
            }
            BtreePageType::TableInterior => {
                let mut lo = 0u16;
                let mut hi = count;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let cell = TableInteriorCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                    if cell.key < target {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                cur_id = if lo < count {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
            }
            _ => unreachable!(),
        }
    }
    Err(Error::Corrupt(format!(
        "Table B-Tree depth exceeded {MAX_BTREE_DEPTH} during seek_rowid"
    )))
}
```

### 2. $O(\log N)$ 最右极值探测：`max_table_rowid()`

在执行 `INSERT INTO t(name) VALUES ('bob')`（未指定 `rowid`）时，SQLite 需要自动分配 `max_rowid + 1`。由于 Table B+Tree 严格按 `rowid` 升序排列，整棵树最大的 `rowid` 必然位于**一路沿着 `right_most_child` 走到底的最右叶页的最后一条 Cell**！

```rust
// src/storage/btree/table.rs
/// Fast O(log N) lookup of the maximum `RowId` currently stored in a Table B+Tree (for auto-rowid allocation).
pub fn max_table_rowid(reader: &impl PageReader, root_page: PageId) -> Result<Option<RowId>> {
    let mut cur_id = root_page;
    for _depth in 0..MAX_BTREE_DEPTH {
        let buf = reader.read_page(cur_id)?;
        let view = parse_table_page(cur_id, &buf)?;
        let count = view.cell_count();
        match view.page_type() {
            BtreePageType::TableLeaf => {
                if count == 0 {
                    return Ok(None);
                }
                let last = TableLeafCellRef::parse(view.cell_slice_from_offset(count - 1)?)?;
                return Ok(Some(last.rowid));
            }
            BtreePageType::TableInterior => {
                cur_id = view.right_most_child().unwrap();
            }
            _ => unreachable!(),
        }
    }
    Err(Error::Corrupt("Table B-Tree cycle in max_table_rowid".into()))
}
```

例如树高恰好为 3 时，查找最大 `rowid` 只需访问 3 个树页。定位最后一条 Cell 不用二分，但进入每页时 `SlottedPageRef::parse` 仍会检查各槽位与 freeblock 链，因此 O(h) 描述页访问量，而不是保证每页全部解析成本为 O(1)。此外，我们在第 10 章删除合并节点后刷新父节点分隔键时，也会反复用到 `max_table_rowid()`。


### 3. 两种极值状态：最大值存在与行号空间饱和

自动 rowid 分配依赖这个最大值查询，但 `None` 表示空表，而某个最大值无法加一不表示空表。v4 修复已将两者拆开；本章源码提供 `allocate_table_rowid` 底层方法，章末实验实际检查最大 RowId 已占用时的正数探测，第 15 章再将它接入 INSERT 执行路径。若最大值等于 i64::MAX，则改用最多 100 次随机正整数探测；游标的 `seek_ge` 与 `current_rowid` 可以在不解码整条 Record 载荷的情况下判定候选是否已占用。生成随机候选不应直接取代唯一性检查。探测预算与错误传播参见第 15 章的 `allocate_table_rowid`。

此外，当前 `TableBtreeCursor::current_row` 返回的是**物理 Record**，不保证和更晚变更后的 schema 列数完全一致。SQLite 的 ADD COLUMN 可能让多个历史 Record 拥有更短尾部。第 14、15 章根据快照 TableMeta 思考逻辑行物化，绝不为了适配新 schema 在底层偷偷伪造字段或改变物理编码。

---

## 7.7 端到端追踪：在 2 级 B+Tree 上推演 `rewind()` → `advance()`

为了彻底内化显式栈的工作机制，假设有一棵高度为 2 的表 B+Tree：
- **根页 `Page(2)`（`TableInterior`）**：`cell_count = 2`，`cells = [(Page(3), key=10), (Page(4), key=20)]`，`right_most_child = Page(5)`。
- **叶页 `Page(3)`**：`rowids = [-5, 10]`
- **叶页 `Page(4)`**：`rowids = [15, 20]`
- **叶页 `Page(5)`**：`rowids = [25]`

追踪游标 `stack` 的每一步快照：

| 调用步骤 | `stack` 状态（自底向上） | 当前定位的 `rowid` | 返回值 |
| :--- | :--- | :---: | :---: |
| `rewind()` | `[Frame(P2, slot=0, int), Frame(P3, slot=0, leaf)]` | `-5` | `Ok(true)` |
| `advance()` #1 | `[Frame(P2, slot=0, int), Frame(P3, slot=1, leaf)]` | `10` | `Ok(true)` |
| `advance()` #2 | `P3` 耗尽 → 弹 `P3` → `P2.slot` 升至 `1` → 下潜 `P4` → `[Frame(P2, slot=1, int), Frame(P4, slot=0, leaf)]` | `15` | `Ok(true)` |
| `advance()` #3 | `[Frame(P2, slot=1, int), Frame(P4, slot=1, leaf)]` | `20` | `Ok(true)` |
| `advance()` #4 | `P4` 耗尽 → 弹 `P4` → `P2.slot` 升至 `2 == cell_count` → 取 `right_most_child = P5` → `[Frame(P2, slot=2, int), Frame(P5, slot=0, leaf)]` | `25` | `Ok(true)` |
| `advance()` #5 | `P5` 耗尽 → 弹 `P5` → `P2.next_slot = 3 > 2` → 弹 `P2` → 栈空，置 `exhausted = true` | — | `Ok(false)` |

对于上面这种合法非空叶的遍历，祖先路径由显式栈管理，路径帧空间为 $O(\text{tree\_height})$，能在任意一行暂停。为检测重复页引用，`visited_pages` 集合额外占用与访问过的 B-Tree 页数成比例的空间。还要注意：处理损坏文件中的空叶页时，`descend_leftmost` 与 `advance_from_exhausted_leaf` 会相互调用，不能宣称任意输入都完全无递归或只占固定内存。

---

## 7.8 与官方 `sqlite3` 首次硬核端到端互测

是时候验收成果了！`src/storage/btree/table.rs` 中的集成测试直接拉起系统里的官方 `sqlite3` 命令行，构造一张包含以下极端数据的真实数据库：
- 负 64 位整数主键 `-9999999999`（9 字节补码 Varint）；
- 主键 `0` 与空 BLOB `X''`；
- 递归 CTE 插入 300 条每条 ~1.4KB 的行（迫使官方 `sqlite3` 分裂出树高 $\ge 2$ 的多级 B+Tree）；
- 1 条包含 **6000 字节长文本**（本样本使用 1 个溢出页）的 `rowid = 5000` 大行。

然后由我们的 `Pager` + `scan_table_all` + `seek_table_rowid` + `max_table_rowid` + `table_tree_height` 原样读出并逐字节校验：

```rust
// src/storage/btree/table.rs
#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use tempfile::NamedTempFile;

    use super::*;
    use crate::storage::io::FileStorage;
    use crate::storage::pager::Pager;

    #[test]
    fn read_multilevel_official_sqlite3_table_with_overflow_and_negative_rowids() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path();
        let sql = "
            PRAGMA page_size=4096;
            CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT, blob_data BLOB);
            INSERT INTO items VALUES(-9999999999, 'negative-rowid', X'CAFEBABE');
            INSERT INTO items VALUES(0, 'zero-rowid', X'');
            WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<300)
              INSERT INTO items SELECT i, printf('item-%04d-%0800d', i, i), zeroblob(600) FROM seq;
            INSERT INTO items VALUES(5000, printf('%06000d', 7), zeroblob(10));
        ";
        let status = Command::new("sqlite3")
            .arg(path)
            .arg(sql)
            .status()
            .unwrap();
        assert!(status.success());

        let pager = Pager::open(Arc::new(FileStorage::open_main_db(path).unwrap())).unwrap();
        // Root page 1 is sqlite_schema; read first schema entry to get `items` rootpage!
        let schema_rows = scan_table_all(&pager, PageId::ROOT).unwrap();
        assert_eq!(schema_rows.len(), 1);
        let root_page_num = match &schema_rows[0].1[3] {
            Value::Integer(n) => *n as u32,
            other => panic!("unexpected rootpage value: {other:?}"),
        };
        let items_root = PageId::new(root_page_num).unwrap();
        let height = table_tree_height(&pager, items_root).unwrap();
        assert!(height >= 2, "expected multi-level B-Tree, got height={height}");

        let all = scan_table_all(&pager, items_root).unwrap();
        assert_eq!(all.len(), 303);
        assert_eq!(all[0].0, RowId(-9_999_999_999));
        assert_eq!(all[1].0, RowId(0));
        assert_eq!(all.last().unwrap().0, RowId(5000));

        // Verify 6000-byte overflow record decoded byte-for-byte accurately!
        let big_row = seek_table_rowid(&pager, items_root, RowId(5000))
            .unwrap()
            .unwrap();
        match &big_row[1] {
            Value::Text(s) => {
                assert_eq!(s.len(), 6000);
                assert!(s.ends_with('7'));
            }
            other => panic!("expected 6000-byte overflow text, got {other:?}"),
        }
        assert_eq!(max_table_rowid(&pager, items_root).unwrap(), Some(RowId(5000)));
    }
}
```

> **🔬 动手与 sqlite3 互测：执行测试并观察 `items` 表的物理树高**
> 运行以下测试命令：
> ```bash
> cargo test storage::btree::table::tests -- --nocapture
> ```
> 当 `ok` 绿字亮起的那一刻，你的 Rust 代码已经绕过官方 `libsqlite3.so`、纯靠自己从 0 写的字节解析器，**完整穿透了 Page 1 文件头 → `sqlite_schema` → 多级内部路由页 → 槽页指针二分 → 负 `rowid` 9 字节 Varint → 6000 字节 Overflow 链 → Record 解码** 这整条链路！

---

## 7.9 工程权衡与常见陷阱

1. **为什么 `INTEGER PRIMARY KEY` 列在 `big_row[0]` 里读出来是 `Value::Null`？**
   如果你在上面的测试里打印 `big_row`，会惊讶地发现 `big_row[0]` 是 `Value::Null` 而非 `Value::Integer(5000)`！这是因为 SQLite 规范为了避免重复存储 64 位主键，在 Record 载荷中把 `INTEGER PRIMARY KEY` 对应的列统一写成 `NULL`（Serial Type 0），真实值只存在 Cell 头部的 `rowid` 里。下一章（第 8 章 `sqlite_schema`）我们会完整揭开这个机制，并在上层读取时自动将 `rowid` 填回该列！
2. **注意 `mid = lo + (hi - lo) / 2` 的防溢出习惯**：
   虽然 `u16` 在 4096 字节页上 `count` 最大不超过 ~680，不会触发 `lo + hi` 溢出 `u16::MAX`（65535），但在系统编程中始终使用 `lo + (hi - lo) / 2` 是必须坚持的肌肉记忆。
3. **游标跨修改失效（Cursor Invalidation）**：
   因为 `StackFrame` 缓存了当时的 `Arc<PageBuf>` 快照，如果在同一个写事务中一边移动 `TableBtreeCursor`、一边往同一张表插入导致页分裂，旧游标手里拿的还是分裂前的旧页面。因此在第 15 章实现 `UPDATE` / `DELETE` 执行器时，我们会采用经典的“先扫描收集目标 `rowid`（或物化缓冲），再批量修改”策略，彻底规避“游标下修改树结构”的幽灵读/重复更新问题（Halloween Problem）。

---

## 7.10 本章小结与动手练习

本章我们把单页存储升级为了多级 Table B+Tree 引擎：
- 剖析了 Table B+Tree 内部页 `0x05` 仅存路由键带来 窄路由项带来的高扇出，并明确了 SQLite 左子树 `rowid <= key` 的关键路由不变量。
- 实现了零拷贝解析器 `TableLeafCellRef<'a>` 与 `TableInteriorCellRef<'a>`。
- 论证了递归扫描与借用式游标在 Rust 中的死局，并用显式栈 `Vec<StackFrame>`（持有 `Arc<PageBuf>`）构建了可暂停、无生命周期负担、带 `MAX_BTREE_DEPTH` 与 `visited_pages` 双重防环守卫的 `TableBtreeCursor`。
- 实现了 $O(\log N)$ 点查 `seek_table_rowid()`、最右极值探测 `max_table_rowid()`，并一次性通过了官方 `sqlite3` 多级溢出数据库的互测。

**本章对应教学标签：`ch7`**。

### 动手练习

1. **验证 `seek_ge()` 的删空边界**：
   在 `src/storage/btree/table.rs` 的测试中，使用 `TableBtreeCursor::seek_ge()` 分别测试以下 4 个查找目标并断言返回的 `rowid`：
   - `RowId(-10_000_000_000)`（小于最小键，应停在 `-9_999_999_999`）；
   - `RowId(150)`（精确命中，应停在 `150`）；
   - `RowId(301)`（落在 `300` 与 `5000` 之间的空隙，应跨页停在 `5000`）；
   - `RowId(9999)`（大于最大键，应返回 `Ok(false)` 且 `is_valid() == false`）。
2. **编写 B-Tree 环路攻击防御单测**：
   在内存 `Pager` 上手工构造一个 Page 2（`TableInterior`），将其 `right_most_child` 设为 `PageId(2)`（指向自己）。分别调用 `TableBtreeCursor::rewind()`、`seek_table_rowid()` 和 `max_table_rowid()`，验证三者都在毫秒内返回 `Err(Error::Corrupt(_))`，绝不陷入死循环。
3. **实现反向游标 `seek_last()` 与 `retreat()`（选做挑战）**：
   参考 `descend_leftmost()` 与 `advance()`，为 `TableBtreeCursor` 补充 `seek_last()`（一路沿 `right_most_child` 下潜到最右叶页的 `count - 1`）和 `retreat()`（按 `rowid` 降序向前步进），用于未来优化 `ORDER BY id DESC LIMIT 10` 查询！
4. **思考题**：
   在第 7.8 节的测试里，我们是通过 `scan_table_all(&pager, PageId::ROOT)` 读出 `sqlite_schema` 的第 0 行、再硬编码取 `cols[3]` 才拿到了 `items` 表的 `rootpage`。如果数据库里有几十张表、索引、视图和触发器，我们怎么知道每张表有哪些列、每列是什么类型亲和度、哪一列是 `rowid` 别名？答案就在第 8 章——**`sqlite_schema` 自举与 Catalog 元数据引擎**！

<!-- measured:7 -->

**本机实测**　上面 items 样本的页类型、页数和 Cell 总数。最后两行是 Rust 读取的行数及键范围。

```text
internal|1|150
leaf|151|303
overflow|1|0
COUNT(*)|MIN(id)|MAX(id)
303|-9999999999|5000
```

<!-- end:7 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch7`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch7
cargo test --offline --locked --test chapter_07
cargo test --offline --locked
```

下面是 `ch7` 中的 `tests/chapter_07.rs` 全文。

```rust
use mini_sqlite::{
    storage::{FileStorage, Pager, btree::scan_table_all},
    types::PageId,
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn read_sqlite_table() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(a); INSERT INTO t VALUES(12),(15);")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    assert_eq!(
        scan_table_all(&p, PageId::new(2).unwrap()).unwrap().len(),
        2
    );
}

#[test]
fn allocate_after_max_rowid_finds_positive_gap() {
    use mini_sqlite::storage::btree::table::{allocate_table_rowid, seek_table_rowid};
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(1),(9223372036854775807)").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let root = PageId::new(2).unwrap();
    let chosen = allocate_table_rowid(&p, root).unwrap();
    assert!(chosen.get() > 0);
    assert!(seek_table_rowid(&p, root, chosen).unwrap().is_none());
}

#[test]
fn rowid_seek_respects_signed_bounds() {
    use mini_sqlite::{
        storage::btree::table::seek_table_rowid,
        types::{RowId, Value},
    };
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v);INSERT INTO t(rowid,v) VALUES(-7,'old'),(8,'new')")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let root = PageId::new(2).unwrap();
    assert!(
        seek_table_rowid(&p, root, RowId(-7)).unwrap().unwrap()[0]
            .bit_identical(&Value::Text("old".into()))
    );
    assert!(seek_table_rowid(&p, root, RowId(0)).unwrap().is_none());
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
