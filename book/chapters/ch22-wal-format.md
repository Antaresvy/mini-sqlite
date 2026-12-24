# 第 22 章：WAL 预写日志格式、提交边界帧与崩溃索引重建

> **本章目标**：上一章的 Rollback Journal 虽然坚如磐石，但它有三个难以逾越的天花板：每次提交需要 **4 次 `sync`**（含日志清理屏障）、往主 `.db` 做大量**随机写**、以及写主库期间**读写完全互斥**。本章将介绍现代嵌入式与云原生数据库的吞吐利器——**WAL（Write-Ahead Logging）**，完整推导 `MSWAL001` 的 32 字节文件头、24 字节帧头、`db_pages_on_commit > 0` 原子提交边界、累积 CRC32 校验链与 `salt` 代际防串帧机制，并深度复盘我们在 WAL 落地过程中真实踩中的两个 **P0 级严重缺陷（P0-1 与 P0-2）**。

---

## 22.1 为什么 Rollback Journal 会拖慢写吞吐并阻塞读？

回顾第 21 章的 Rollback Journal 提交流程，每提交哪怕只改了一行的事务，磁盘都要经历一场漫长的折腾：

| 维度 | Rollback Journal 模式 | WAL（Write-Ahead Logging）模式 |
| :--- | :--- | :--- |
| **主 `.db` 文件在 `COMMIT` 时** | 必须被原地随机覆写 | **纹丝不动！**（稍后由 Checkpoint 异步批量回写） |
| **写日志的内容** | 写**修改前**的原始页（Undo Log） | 写**修改后**的新脏页（Redo Log） |
| **写盘 I/O 模式** | 日志顺序写 + 主库大量**随机写** | **100% 顺序追加写（Append-Only）**到 `-mini-wal` 末尾 |
| **单次提交 `fsync` 次数** | 3 次（日志体、日志头、主库，清日志还需 1 次） | **仅 1 次 `wal.sync()`！** |
| **并发读写模型** | 写主库时所有读事务必须阻塞 | **读不阻塞写、写不阻塞读**（为第 23 章 MVCC 奠基） |

WAL 的核心哲学极其优雅，一句话就能概括：**“永远不要在提交的临界路径上原地覆写主库，而是把修改后的新页封装成帧（Frame），顺序追加到 `-mini-wal` 日志末尾，并只用最后一帧上的一个非零标记来原子宣告提交！”**

---

## 22.2 `MSWAL001` 二进制格式：文件头、帧头与四大防线

在 `src/transaction/wal/format.rs` 中，我们设计了清晰、紧凑、与官方 SQLite WAL 思想完全同构的 `MSWAL001` 格式。

### 1. 32 字节 WAL 文件头（Offset `0..32`）

| 偏移 | 长度 | 字段 | 说明 |
| :---: | :---: | :--- | :--- |
| `0..8` | 8B | `WAL_MAGIC` | 固定 ASCII `b"MSWAL001"` |
| `8..16` | 8B | `generation` | 大端 `u64`，每次全量 Truncate Checkpoint 重置 WAL 后严格递增 |
| `16..20` | 4B | `page_size` | 大端 `u32`，必须等于 `4096` |
| `20..24` | 4B | `salt1` | 大端 `u32`，本代 WAL 的随机数盐值 1 |
| `24..28` | 4B | `salt2` | 大端 `u32`，本代 WAL 的随机数盐值 2 |
| `28..32` | 4B | `header_crc32` | 对前 28 字节 `h[0..28]` 计算的 CRC32 |

### 2. 4120 字节 WAL 帧（24B 帧头 + 4096B 页面内容）

第 `frame_no` 帧（1-based）在 `-mini-wal` 文件中的精确字节偏移由下式唯一确定：

$$\text{offset}(\text{frame\_no}) = 32 + (\text{frame\_no} - 1) \times (24 + 4096) = 32 + (\text{frame\_no} - 1) \times 4120$$

每帧前 24 字节的 `WalFrameHeader` 布局如下：

| 偏移 | 长度 | 字段 | 说明 |
| :---: | :---: | :--- | :--- |
| `0..4` | 4B | `page_id` | 大端 `u32`，本帧对应主库的 1-based 页号 |
| `4..8` | 4B | `db_pages_on_commit` | **核心提交边界字段！**事务中间帧固定为 `0`；**唯有事务最后一帧填新数据库总页数（`> 0`）** |
| `8..12` | 4B | `salt1` | 必须与文件头 `salt1` 完全一致 |
| `12..16` | 4B | `salt2` | 必须与文件头 `salt2` 完全一致 |
| `16..20` | 4B | `cumulative_crc` | **累积校验和**：从第 1 帧开始链式滚动计算至本帧的 CRC32 |
| `20..24` | 4B | `reserved` | 保留清零 |

### 为什么需要“提交边界 + 累积 CRC32 + Salt”三重防线？

假设一笔事务修改了 3 个页（Page 1, Page 2, Page 3），分别追加为 Frame 1、Frame 2、Frame 3：
- **防线 1：原子提交边界 `db_pages_on_commit > 0`**
  - Frame 1：`db_pages_on_commit = 0`（中间帧）
  - Frame 2：`db_pages_on_commit = 0`（中间帧）
  - Frame 3：`db_pages_on_commit = 5`（**提交帧！**同时记录提交后数据库总页数为 5）
  如果写完 Frame 2 就突然断电，Frame 3 没写出来，重启扫描时永远不会把 Frame 1 和 Frame 2 视为已提交！
- **防线 2：累积校验和 `cumulative_crc`**
  为什么不能每帧只算自己的独立 CRC32？设想 OS 把 Frame 3（提交帧）乱序先落盘了，而 Frame 2 在断电时写了一半（撕裂写）！如果是独立校验，扫描器甚至可能跳着认出 Frame 3。而**链式累积 CRC32** 把 `prev_crc` 喂进下一帧的 `Hasher`——只要前面任意一帧少了一个比特、或者被乱序丢弃，后续所有帧的 `cumulative_crc` 瞬间雪崩失效，确保提交前缀绝对连续完整！
- **防线 3：代际盐值 `salt1` / `salt2`**
  当一轮 Checkpoint 完成并复用 WAL 文件时，如果文件尾部还残留着上一代（`generation - 1`）的旧帧字节，新写入的帧带有全新的 `(salt1, salt2)`。重启扫描一旦撞到 `fhdr.salt1 != wh.salt1 || fhdr.salt2 != wh.salt2`，立刻判定有效日志到此为止，绝不会把前朝旧帧误当作本代新提交！

来看 `src/transaction/wal/format.rs` 的真实编码与累积校验实现：

```rust
// src/transaction/wal/format.rs
pub const WAL_MAGIC: &[u8; 8] = b"MSWAL001";
pub const WAL_HEADER_SIZE: usize = 32;
pub const WAL_FRAME_HEADER_SIZE: usize = 24;
pub const WAL_FRAME_SIZE: usize = WAL_FRAME_HEADER_SIZE + PAGE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalHeader {
    pub generation: u64,
    pub page_size: u32,
    pub salt1: u32,
    pub salt2: u32,
}

impl WalHeader {
    pub fn encode(&self) -> [u8; WAL_HEADER_SIZE] {
        let mut h = [0u8; WAL_HEADER_SIZE];
        h[0..8].copy_from_slice(WAL_MAGIC);
        h[8..16].copy_from_slice(&self.generation.to_be_bytes());
        h[16..20].copy_from_slice(&self.page_size.to_be_bytes());
        h[20..24].copy_from_slice(&self.salt1.to_be_bytes());
        h[24..28].copy_from_slice(&self.salt2.to_be_bytes());
        let mut hasher = Hasher::new();
        hasher.update(&h[0..28]);
        h[28..32].copy_from_slice(&hasher.finalize().to_be_bytes());
        h
    }

    pub fn decode(h: &[u8; WAL_HEADER_SIZE]) -> Option<Self> {
        if &h[0..8] != WAL_MAGIC {
            return None;
        }
        let stored_crc = u32::from_be_bytes([h[28], h[29], h[30], h[31]]);
        let mut hasher = Hasher::new();
        hasher.update(&h[0..28]);
        if hasher.finalize() != stored_crc {
            return None;
        }
        let generation = u64::from_be_bytes(h[8..16].try_into().unwrap());
        let page_size = u32::from_be_bytes(h[16..20].try_into().unwrap());
        let salt1 = u32::from_be_bytes(h[20..24].try_into().unwrap());
        let salt2 = u32::from_be_bytes(h[24..28].try_into().unwrap());
        if page_size != PAGE_SIZE as u32 {
            return None;
        }
        Some(Self {
            generation,
            page_size,
            salt1,
            salt2,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalFrameHeader {
    pub page_id: PageId,
    /// `0` for intermediate non-commit frames; new database page count (`> 0`) on the commit frame!
    pub db_pages_on_commit: u32,
    pub salt1: u32,
    pub salt2: u32,
    pub cumulative_crc: u32,
}

impl WalFrameHeader {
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
}

#[inline]
pub fn frame_offset(frame_no: u64) -> u64 {
    debug_assert!(frame_no >= 1);
    (WAL_HEADER_SIZE as u64) + (frame_no - 1) * (WAL_FRAME_SIZE as u64)
}
```

---

## 22.3 WAL 顺序提交路径：`WalEngine::commit_pages`

当 `Database` 处于 `JournalMode::Wal` 时，事务提交不再调用 Rollback Journal，而是进入 `src/transaction/wal/engine.rs` 的 `WalEngine::commit_pages`：

```rust
// src/transaction/wal/engine.rs
pub fn commit_pages(
    &self,
    expected_base_frame: Option<FrameNo>,
    dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    new_db_pages: u32,
) -> Result<FrameNo> {
    let _wg = self.write_lock.lock();
    if dirty_pages.is_empty() {
        return Ok(self.state.read().committed_frame);
    }

    let (generation, salt1, salt2, mut prev_crc, mut next_fno) = {
        let st = self.state.read();
        if let Some(base) = expected_base_frame
            && base < st.committed_frame
        {
            return Err(Error::BusySnapshot);
        }
        (
            st.generation,
            st.salt1,
            st.salt2,
            st.last_crc,
            st.committed_frame + 1,
        )
    };

    // Remove bytes left by an earlier failed append before writing a new one.
    // A committed prefix is never truncated here. A sync error may have
    // persisted some tail bytes; subsequent success must not publish them.
    let prefix_len = if next_fno == 1 {
        0
    } else {
        frame_offset(next_fno)
    };
    if self.wal_storage.len()? > prefix_len {
        self.wal_storage.set_len(prefix_len)?;
    }

    // Ensure WAL header is written when starting a new generation.
    if next_fno == 1 {
        let wh = WalHeader {
            generation,
            page_size: PAGE_SIZE as u32,
            salt1,
            salt2,
        };
        self.wal_storage.write_at(0, &wh.encode())?;
    }

    let total = dirty_pages.len();
    let mut new_entries = Vec::with_capacity(total);

    for (idx, (&pid, page_buf)) in dirty_pages.iter().enumerate() {
        let is_commit_frame = idx + 1 == total;
        let commit_pages = if is_commit_frame { new_db_pages } else { 0 };
        let crc = WalFrameHeader::compute_cumulative_crc(
            prev_crc,
            pid,
            commit_pages,
            salt1,
            salt2,
            page_buf.as_ref(),
        );
        prev_crc = crc;
        let fhdr = WalFrameHeader {
            page_id: pid,
            db_pages_on_commit: commit_pages,
            salt1,
            salt2,
            cumulative_crc: crc,
        };
        let off = frame_offset(next_fno);
        let mut frame = vec![0u8; WAL_FRAME_SIZE];
        frame[..WAL_FRAME_HEADER_SIZE].copy_from_slice(&fhdr.encode());
        frame[WAL_FRAME_HEADER_SIZE..].copy_from_slice(page_buf.as_ref());
        self.wal_storage.write_at(off, &frame)?;

        self.wal_cache
            .put(generation, next_fno, Arc::clone(page_buf));
        new_entries.push((
            pid,
            FrameEntry {
                frame_no: next_fno,
                file_offset: off,
            },
        ));
        next_fno += 1;
    }

    // Durable barrier BEFORE publishing frames to `WalState::index`!
    self.wal_storage.sync()?;

    let final_committed = next_fno - 1;
    {
        let mut st = self.state.write();
        for (pid, entry) in new_entries {
            st.index.push(pid, entry);
        }
        st.committed_frame = final_committed;
        st.last_crc = prev_crc;
        st.db_pages_at_commit = new_db_pages;
        st.commit_db_pages.insert(final_committed, new_db_pages);
    }
    Ok(final_committed)
}
```

请留意四个关键顺序：
0. **确认提交前缀边界**：`frame_offset(next_fno)` 是下一帧起点，若首帧则以 0 为前缀长度。若上次 fsync 失败后残留较长尾部，先截断尾部再追加新提交，使新提交较短时也不会把旧尾帧随新同步持久化。
1. **全程不持 `state.write()` 做磁盘 I/O**：整个 `write_at` 和最耗时的 `wal_storage.sync()` 都在 `write_lock`（单写者互斥锁）下进行，而**不持有 `state` 的读写锁**！这意味着在写事务苦等 `fsync` 落盘的几毫秒内，已注册的读者仍能获取 `state.read()` 查询历史帧；为了与 Rollback Journal 原地写入和 Truncate 的代际切换共享一致的门闩，新读者注册需要短暂等待 `write_lock`。
2. **先 `wal_storage.sync()?`，后发布到内存 `WalState::index`**：绝不允许其他读者看到尚未落盘的新帧；万一 `sync()` 失败，内存 `WalState` 纹丝不动，未同步的尾帧不能通过内存索引访问；重启是否接受尾帧取决于实际落盘字节与有效提交边界，而同进程下一次提交会先截去未发布的尾部。。
3. **一次性原子发布整批 `new_entries` 并推进 `committed_frame`**：在极短的 `self.state.write()` 临界区内，把本事务的所有帧一次性挂入 `st.index` 并更新 `st.committed_frame`。任何新开启的读事务，要么看到这笔事务的全部页，要么一个页也看不到！

---

## 22.4 崩溃重启与 WAL 索引重建

进程崩溃重启后，内存里的 `WalState::index` 全部丢失，但磁盘上的 `-mini-wal` 还在。`WalEngine::open()`（调用 `src/transaction/wal/recovery.rs` 中唯一的 `recover_wal_into_state`）负责从头顺序扫描 `-mini-wal`，重建内存多版本索引：

```rust
// src/transaction/wal/recovery.rs
pub fn recover_wal_into_state(wal_storage: &dyn Storage, state: &mut WalState) -> Result<()> {
    let wal_len = wal_storage.len()?;
    if wal_len < WAL_HEADER_SIZE as u64 {
        if wal_len > 0 {
            wal_storage.set_len(0)?;
            wal_storage.sync()?;
        }
        return Ok(());
    }

    let mut hbuf = [0u8; WAL_HEADER_SIZE];
    wal_storage.read_at(0, &mut hbuf)?;
    let Some(wh) = WalHeader::decode(&hbuf) else {
        wal_storage.set_len(0)?;
        wal_storage.sync()?;
        return Ok(());
    };

    state.generation = wh.generation;
    state.salt1 = wh.salt1;
    state.salt2 = wh.salt2;

    let max_frames = (wal_len - WAL_HEADER_SIZE as u64) / (WAL_FRAME_SIZE as u64);
    let mut prev_crc = 0u32;
    let mut pending: Vec<(PageId, FrameEntry, u32)> = Vec::new();
    let mut valid_tail_frames = 0u64;

    for fno in 1..=max_frames {
        let off = frame_offset(fno);
        let mut fbuf = vec![0u8; WAL_FRAME_SIZE];
        // P0-2 fix: propagate transient I/O errors to caller; NEVER truncate valid WAL on read error!
        wal_storage.read_at(off, &mut fbuf)?;
        let fhdr_arr: [u8; WAL_FRAME_HEADER_SIZE] =
            fbuf[..WAL_FRAME_HEADER_SIZE].try_into().unwrap();
        let Ok(fhdr) = WalFrameHeader::decode(&fhdr_arr) else {
            break;
        };
        if fhdr.salt1 != wh.salt1 || fhdr.salt2 != wh.salt2 {
            break;
        }
        let page_slice = &fbuf[WAL_FRAME_HEADER_SIZE..];
        let expected_crc = WalFrameHeader::compute_cumulative_crc(
            prev_crc,
            fhdr.page_id,
            fhdr.db_pages_on_commit,
            fhdr.salt1,
            fhdr.salt2,
            page_slice,
        );
        if fhdr.cumulative_crc != expected_crc {
            break;
        }
        prev_crc = expected_crc;
        pending.push((
            fhdr.page_id,
            FrameEntry {
                frame_no: fno,
                file_offset: off,
            },
            fhdr.db_pages_on_commit,
        ));

        if fhdr.db_pages_on_commit > 0 {
            let new_pages = fhdr.db_pages_on_commit;
            for (pid, entry, _) in pending.drain(..) {
                state.index.push(pid, entry);
            }
            state.committed_frame = fno;
            state.last_crc = prev_crc;
            state.db_pages_at_commit = new_pages;
            state.commit_db_pages.insert(fno, new_pages);
            valid_tail_frames = fno;
        }
    }

    let valid_len = (WAL_HEADER_SIZE as u64) + valid_tail_frames * (WAL_FRAME_SIZE as u64);
    if wal_len > valid_len {
        wal_storage.set_len(valid_len)?;
        wal_storage.sync()?;
    }
    Ok(())
}
```

看看 `pending` 缓冲区如何优雅地处理各种崩溃尾部形态：

| 磁盘上的 WAL 尾部异常形态 | 扫描器判定逻辑 | 恢复后文件与索引结果 |
| :--- | :--- | :--- |
| 文件长度 `< 32B`（头撕裂） | `wal_len < WAL_HEADER_SIZE` | 清零截断为 `0B`，无 WAL 帧 |
| 32B 文件头魔数或 CRC 损坏 | `WalHeader::decode(&hbuf) == None` | 清零截断为 `0B`，无 WAL 帧 |
| 未提交尾帧（`db_pages_on_commit == 0`） | 留在 `pending` 中永不 `drain` | 截断回上一个提交边界 `valid_tail_frames` |
| 半截撕裂尾帧（如 `+2060B`） | `max_frames` 整除自动跳过残骸 | `wal_len > valid_len` 将残骸一并截断 |
| 前朝旧帧残骸（`salt` 不匹配） | `fhdr.salt1 != wh.salt1 \|\| fhdr.salt2 != wh.salt2` → `break` | 截断旧代残骸，只保留本代有效提交 |
| 乱序/损坏帧（CRC 链断裂） | `fhdr.cumulative_crc != expected_crc` → `break` | 截断该帧及之后全部帧 |
| **瞬时 `read_at` 报 `Error::Io`** | **`wal_storage.read_at(off, &mut fbuf)?;` 直接向上报错！** | **绝不截断！磁盘字节 100% 完好留待重试（P0-2）** |

---

## 22.5 真实踩坑复盘（P0-1）：重开 WAL 数据库后，新提交竟把旧 WAL 给“盖没”了！

接下来分享我们在外部验收测试中踩中的两个货真价实的 **P0 级数据丢失 Bug**。先看第一个：**P0-1**（`tests/acceptance_review.rs::reopened_wal_must_not_overwrite_next_commit`）：

```rust
// tests/acceptance_review.rs
#[test]
fn reopened_wal_must_not_overwrite_next_commit() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    // 不显式做 checkpoint，考察磁盘上仍有已提交 WAL 时的重新打开路径。
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "1");
    db.execute("UPDATE t SET v=2;").unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "2");
}
```

### 诡异现象

在旧版代码中，上面这个测试的结果令人大跌眼镜：
- `SELECT v FROM t` 确实读出了 `1`；
- `UPDATE t SET v=2;` 也返回了 `Ok`；
- `db.prepare_for_sqlite3().unwrap();` 也成功了；
- 但最后官方 `sqlite3` 打开 `test.db` 一查，**结果竟然是 `1`，刚刚提交的 `v=2` 凭空蒸发了！**

### 根因解剖

把时间线慢放一遍，真相瞬间令人脊背发凉：
1. 第一次关闭前，`v=1` 写在了 `-mini-wal`（Frame 1..N），主库 `test.db` 里还是旧值 `v=0`；
2. 重新调用 `Database::open(&path)`：
   - `WalEngine::open` 成功恢复了 `-mini-wal`，此时 `wal.committed_frame() > 0`（WAL 里躺着 `v=1`）；
   - **致命错误**：`Database::open` 硬编码传给 `init_with_storages` 的默认模式是 `JournalMode::RollbackJournal`！
3. 接下来执行 `UPDATE t SET v=2;`：
   - 读阶段走 `wal.begin_read()`，从 WAL 读出 `v=1`，构造脏页 `v=2`；
   - **提交阶段**：因为当前模式是 `RollbackJournal`，它竟然绕过了 WAL，直接把 `v=2` 写进了主库 `test.db`！此时磁盘上出现了极其分裂的状态：**主库里是较新的 `v=2`，但 `-mini-wal` 里依然躺着未回写的旧帧 `v=1`！**
4. 最后调用 `prepare_for_sqlite3()` 执行 `Truncate` Checkpoint：
   - Checkpoint 忠实地把 `-mini-wal` 里的旧帧 `v=1` 回写进主库，**一把把主库里刚刚提交的 `v=2` 覆盖回了 `v=1`！**

### 根治方案：打开时自动保留 WAL 模式

让我们看看 `src/database.rs` 中完整的 5 步冷启动恢复序列（`init_with_storages`），感受 Rollback Journal 恢复、Pager 校验、WAL 恢复、Schema 校验与 P0-1 模式保持如何环环相扣：

```rust
// src/database.rs
fn init_with_storages(
    db_path: Option<PathBuf>,
    main_db: Arc<dyn Storage>,
    journal_storage: Arc<dyn Storage>,
    wal_storage: Arc<dyn Storage>,
    mode: JournalMode,
) -> Result<Self> {
    // 1. Recover any leftover Hot Rollback Journal BEFORE reading Page 1!
    if main_db.len()? > 0 {
        let _ = recover_hot_journal(main_db.as_ref(), journal_storage.as_ref())?;
    }

    // 2. Ensure Page 1 is initialized & validated via Pager.
    let pager = Pager::open(Arc::clone(&main_db))?;
    let main_db_pages = pager.page_count();
    let main_cache = Arc::new(MainDbCache::new(512));
    let wal_cache = Arc::new(WalFrameCache::new(512));
    main_cache.put_clean(PageId::ROOT, pager.read_page(PageId::ROOT)?);

    // 3. Open/recover WAL engine (replays committed frames, truncates torn tail).
    let wal = Arc::new(WalEngine::open(
        Arc::clone(&main_db),
        Arc::clone(&wal_storage),
        Arc::clone(&main_cache),
        Arc::clone(&wal_cache),
        main_db_pages,
    )?);

    // 4. Fail-safe: validate sqlite_schema compatibility right on open.
    {
        let snap = wal.begin_read()?;
        let _ = Catalog::load(&snap)?;
    }

    // P0-1 fix: if recovered WAL contains committed frames, stay in WAL mode so
    // subsequent commits NEVER bypass uncheckpointed WAL frames!
    let effective_mode = if wal.committed_frame() > 0 {
        JournalMode::Wal
    } else {
        mode
    };
    // ... 构造 DbInner 并返回 Database
```

只要磁盘上的 `-mini-wal` 恢复出了任何已提交帧（`wal.committed_frame() > 0`），数据库打开后**必须自动保持在 `JournalMode::Wal`**，强制后续所有新提交继续顺序追加到 WAL 末尾（`v=2` 追加在 `v=1` 之后），绝不允许绕开 WAL 偷写主库！

> **💡 SQLite 内核揭秘：为什么官方 SQLite 的 `PRAGMA journal_mode = WAL` 是持久化的？**
> 在官方 SQLite 中，一旦开启 WAL 模式，Page 1 文件头的偏移 `18` 和 `19` 两个字节（File Format Write/Read Version）会被永久改写为 `2`。这样哪怕进程重启重新打开数据库，SQLite 一读 Page 1 就知道它处于 WAL 模式，直到用户显式切回 `DELETE` 模式并完成全量 Checkpoint 才会把这两个字节改回 `1`。

---

## 22.6 真实踩坑复盘（P0-2）：一次瞬时 `read_at` I/O 报错，竟把 16512B 的完好 WAL 截断成了 32B！

紧接着，第二个 **P0 级事故（P0-2）** 更隐蔽、杀伤力更大！请看 `tests/acceptance_review.rs` 里的复现测试：

```rust
// tests/acceptance_review.rs
// 只模拟瞬时读错误，磁盘上的所有字节都保持完好。恢复器必须保留再次尝试的机会。
struct ReadFault(Arc<MemoryStorage>);
impl Storage for ReadFault {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> mini_sqlite::error::Result<()> {
        if off == 32 {
            return Err(Error::Io(std::io::Error::other(
                "first WAL frame read failed",
            )));
        }
        self.0.read_at(off, buf)
    }
    // ... 其余方法委托给 self.0
}

#[test]
fn wal_read_error_must_not_truncate_committed_frames() {
    let main = Arc::new(MemoryStorage::new());
    let j = Arc::new(MemoryStorage::new());
    let w = Arc::new(MemoryStorage::new());
    let db =
        Database::open_with_storages(main.clone(), j.clone(), w.clone(), JournalMode::Wal).unwrap();
    db.execute(INIT).unwrap();
    drop(db);
    let len = w.len().unwrap(); // 例如 16512 字节 (32 + 4 * 4120)
    let failed = Database::open_with_storages(
        main.clone(),
        j.clone(),
        Arc::new(ReadFault(w.clone())),
        JournalMode::Wal,
    )
    .is_err();
    assert_eq!(w.len().unwrap(), len, "open returned an error: {failed}");
    assert!(failed);
    let db = Database::open_with_storages(main, j, w, JournalMode::Wal).unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "0");
}
```

### 一字之差酿成大祸：`if let Err(_) { break; }` vs `?`

看看旧版 `WalEngine::open` 循环里那行看似“温柔容错”的代码：

```rust
// ❌ 致命旧代码：把瞬时 I/O 读错误当成了“日志尾部截断”！
if wal_storage.read_at(off, &mut fbuf).is_err() {
    break;
}
```

当磁盘或网络存储（NFS/EBS）发生一次**瞬时读错误**（`EIO`、`EINTR` 或短暂抖动，磁盘上的字节其实 100% 完好！）时：
1. 读取 Frame 1（偏移 `32`）返回 `Err(Error::Io)`；
2. 旧代码执行 `break;`，此时 `valid_tail_frames == 0`；
3. 跳出循环后紧接着执行：
   ```rust
   let valid_len = 32 + 0 * 4120; // 32 字节！
   if wal_len > valid_len {
       wal_storage.set_len(32)?;  // ☠️ 亲手毁掉了全部 16512 字节的已提交事务！
       wal_storage.sync()?;
   }
   ```
4. 更可怕的是，`Database::open` 竟然还返回了 `Ok(db)`，悄悄把用户全部已提交数据清零了！

### 根治方案：严格区分“数据格式尾（CRC/Salt 不匹配）”与“I/O 读取错误”

在 `src/transaction/wal/engine.rs` 和 `src/transaction/wal/recovery.rs` 中，我们把那一行改成了最纯粹、最诚实的 Rust 错误传播：

```rust
// src/transaction/wal/engine.rs & recovery.rs
// P0-2 fix: propagate transient read_at I/O errors instead of breaking & truncating WAL!
wal_storage.read_at(off, &mut fbuf)?;
```

- **I/O 读错误（`read_at` 返回 `Err`）**：说明我们**根本没读到磁盘上的字节**，无权对日志有效性做任何判决！必须立即用 `?` 向上传播错误、中止 `open()`，**绝对不调用 `set_len`**，完好保留磁盘上的全部 16512 字节，把重试恢复的机会留给下一次打开！
- **数据层不匹配（`decode` 失败、`salt` 不匹配、`cumulative_crc` 校验失败）**：说明我们确实完整读出了字节，确认从该帧起属于上一代残骸或崩溃撕裂尾，此时才安全地 `break` 并截断至最后一个已提交边界！

> **🦀 Rust 惯用法与避坑：绝不要在存储恢复路径里滥用 `.ok()` 或 `if let Err(_) { break; }`**
> 吞掉 `Result` 的具体错误类型是系统编程的大忌。只有**校验和/魔数/格式判定**（数据域）才能触发“视为日志结尾并截断”；任何来自操作系统的 `Error::Io`（介质域）都必须立刻中断并上报，绝不能转化为破坏性写操作（`set_len`）！

---

## 22.7 端到端测试与验证

除了上面两项 P0 级回归测试，`tests/crash_recovery.rs` 中还验证了 WAL 对撕裂尾帧的精准截断与恢复：

```rust
// tests/crash_recovery.rs
#[test]
fn wal_recovery_truncates_uncommitted_and_torn_trailing_frames() {
    let main_db = Arc::new(MemoryStorage::new());
    let journal = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::Wal,
        )
        .unwrap();
        db.execute("CREATE TABLE kv(id INTEGER PRIMARY KEY, v TEXT);")
            .unwrap();
        db.execute("INSERT INTO kv VALUES(1, 'committed');").unwrap();
        let valid_len = wal.len().unwrap();
        assert!(valid_len > 32);

        // Append half a torn frame to the tail of `-mini-wal`.
        let garbage = vec![0xDEu8; WAL_FRAME_SIZE / 2];
        wal.write_at(valid_len, &garbage).unwrap();
    }

    // Reopen must recover committed row and cleanly truncate torn tail!
    let db2 = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::Wal,
    )
    .unwrap();
    assert_eq!(
        db2.execute("SELECT id, v FROM kv;").unwrap().to_sqlite_list(),
        "1|committed"
    );
    assert_eq!(
        db2.execute("PRAGMA integrity_check;").unwrap().to_sqlite_list(),
        "ok"
    );
}
```

> **🔬 动手与 sqlite3 互测：验证 WAL 重开、撕裂截断与跨引擎交接**
> 运行以下命令，一次性验证本章全部 WAL 格式与 P0 级恢复用例：
> ```bash
> cargo test --test crash_recovery wal_recovery_truncates_uncommitted_and_torn_trailing_frames
> cargo test --test acceptance_review reopened_wal_must_not_overwrite_next_commit
> cargo test --offline --locked --test acceptance_review wal_read_error_must_not_truncate_committed_frames
> cargo test --offline --locked --test durability_matrix wal_failed_append_then_smaller_successful_append_discards_old_tail
> cargo test --offline --locked --test durability_matrix wal_every_write_and_sync_boundary_is_atomic_and_allows_retry
> ```
> 注意 `reopened_wal_must_not_overwrite_next_commit` 最后会调用真实的官方 `sqlite3` 读取经 `prepare_for_sqlite3()` 交接后的 `.db` 文件，确保最终结果为 `2`！

---

## 22.8 本章小结与关键不变量

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-22.1** | 事务中间帧 `db_pages_on_commit == 0`，仅最后一帧填新总页数（`> 0`）作为原子提交边界 | `src/transaction/wal/format.rs`, `engine.rs` |
| **I-22.2** | `cumulative_crc` 必须链式纳入 `prev_crc`，彻底防乱序落盘与中间帧撕裂 | `src/transaction/wal/format.rs` |
| **I-22.3** | `commit_pages` 必须在 `wal_storage.sync()?` 成功后才能更新内存 `WalState::index` | `src/transaction/wal/engine.rs` |
| **I-22.4** | 打开数据库若 WAL 恢复出 `committed_frame > 0`，必须自动保持 `JournalMode::Wal`（P0-1） | `src/database.rs` |
| **I-22.5** | WAL 恢复遇到 `read_at` 返回 `Err(Error::Io)` 必须直接传播，绝不截断日志文件（P0-2） | `src/transaction/wal/engine.rs`, `recovery.rs` |

本章对应初版历史 Git Tag：`ch22-wal-format`。现在我们的 WAL 已经能高速顺序写入并防断电崩溃了，但还有一个终极挑战在等着我们：**当多个读线程、一个写线程、以及后台 Checkpoint 同时运转时，如何保证旧读者永远不会被 Checkpoint 踩踏？** 这正是第 23 章的重头戏！

---

## 22.9 思考题与动手练习

1. **同一页在单笔事务内被多次修改**：
   在 `WriteTransaction` 中，如果一个事务连续修改了 Page 5 三次，最终 `dirty_pages` 是 `BTreeMap<PageId, Arc<PageBuf>>`，只保留 Page 5 的最新版本，因此 WAL 里只需写 **1 帧** Page 5。但如果一个事务只改了 1 行却触碰了 10 个索引页，WAL 写放大率是多少？相比之下，如果一笔事务跨多个连续事务反复更新同一个热点页，WAL 里的多版本帧最终会在什么时候合并？
2. **`wal_storage.read_at` 遇到 `UnexpectedEof` vs `Other` I/O 错误**：
   在 `recover_wal_into_state` 中，因为我们已经先用 `wal_len = wal_storage.len()?` 算出了 `max_frames = (wal_len - 32) / 4120`，所以循环中读取 `1..=max_frames` 的每一帧偏移都在 `wal_len` 之内。既然如此，如果 `read_at` 依然报错，说明发生了什么？
3. **验证 `salt1`/`salt2` 防旧代串帧**：
   编写一个单元测试：在 WAL 完成一次 `Truncate` Checkpoint（`generation` 从 1 变成 2）后，人为在新的 WAL 末尾拼接一帧来自 `generation = 1` 的合法提交帧（带着旧的 `salt1`/`salt2`），验证重启后恢复器能精准拒绝这帧“前朝遗老”。
4. **Group Commit（组提交）构想**：
   目前 `WalEngine::commit_pages` 每次提交调一次 `wal_storage.sync()`。在高并发多线程写入场景下，如果在 `write_lock` 排队等待的 5 个写事务把各自的帧连续写入 `-mini-wal` 后，合并成**一次** `wal_storage.sync()` 再一起返回成功，写吞吐量（TPS）能提升多少？实现 Group Commit 时，`db_pages_on_commit` 应该打在哪些帧上？

## 阶段源码实验（v2）

以下是从**独立的教学源码标签 `v2-ch22-wal-format`** 直接读取的完整测试文件。此版本是逐章可编译的阶段实现；本章其他较晚出现的 SQL 或综合审核实验应在 `v2-ch24-final` 中运行。在学习副本中切换标签，不要切换有未提交修改的工作区。

```bash
git switch --detach v2-ch22-wal-format
cargo test --offline --locked --test chapter_22
```

文件 `tests/chapter_22.rs`：

```rust
use mini_sqlite::transaction::wal::WalHeader;
#[test]
fn decode_checksummed_header() {
    let h = WalHeader {
        generation: 1,
        page_size: 4096,
        salt1: 9,
        salt2: 5,
    };
    let mut a = h.encode();
    assert_eq!(WalHeader::decode(&a), Some(h));
    a[14] ^= 1;
    assert!(WalHeader::decode(&a).is_none());
}
```

可进一步运行该阶段全部测试：`cargo test --offline --locked`。先阅读本阶段断言，再对照前一章的源码增量；如需复核全部阶段，无需手动切换主仓库，运行最终工程中的 `python3 book/verify_chapter_versions.py` 即可。
