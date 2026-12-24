# 第 22 章：WAL 预写日志格式、提交边界帧与崩溃索引重建

> **运行版本**　章末独立实验使用 `ch22`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **本章目标**：上一章的 Rollback Journal 虽然坚如磐石，但它有三个难以逾越的天花板：每次提交需要 **4 次 `sync`**（含日志清理屏障）、往主 `.db` 做大量**随机写**、以及写主库期间**读写完全互斥**。本章将介绍现代嵌入式与云原生数据库的吞吐利器——**WAL（Write-Ahead Logging）**，完整推导 `MSWAL001` 的 32 字节文件头、24 字节帧头、`db_pages_on_commit > 0` 原子提交边界、累积 CRC32 校验链与 `salt` 代际防串帧机制，并深度复盘我们在 WAL 落地过程中真实踩中的两个 **P0 级严重缺陷（P0-1 与 P0-2）**。

---

## 22.1 为什么 Rollback Journal 会拖慢写吞吐并阻塞读？

回顾第 21 章的 Rollback Journal 提交流程，每提交哪怕只改了一行的事务，磁盘都要经历一场漫长的折腾：

| 维度 | Rollback Journal 模式 | WAL（Write-Ahead Logging）模式 |
| :--- | :--- | :--- |
| **主 `.db` 文件在 `COMMIT` 时** | 必须被原地随机覆写 | 不修改主库页（随后显式 Checkpoint 或交接回写） |
| **写日志的内容** | 写**修改前**的原始页（Undo Log） | 写**修改后**的新脏页（Redo Log） |
| **写盘 I/O 模式** | 日志顺序写 + 主库大量**随机写** | **帧顺序追加写（Append-Only）**到 `-mini-wal` 末尾 |
| **单次提交 `fsync` 次数** | 4 次（日志体、日志头、主库、日志失效） | **仅 1 次 `wal.sync()`！** |
| **并发读写模型** | 原地提交拒绝其他活跃快照；提交门闩暂挡新快照 | 已登记旧读者可读历史页；新读者注册可能等待写者/Checkpoint 门闩 |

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
// src/transaction/wal/engine.rs：WalEngine 方法原文
    pub fn commit_pages(
        &self,
        expected_base_frame: Option<FrameNo>,
        dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
        new_db_pages: u32,
    ) -> Result<FrameNo> {
        let _wg = self.write_lock.lock();
        self.lease.verify()?;
        if dirty_pages.is_empty() {
            return Ok(self.state.read().committed_frame);
        }
        if new_db_pages == 0 || dirty_pages.keys().any(|pid| pid.get() > new_db_pages) {
            return Err(Error::Corrupt("invalid WAL write set page count".into()));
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

        // Never acknowledge a new transaction on top of a known-corrupt
        // committed prefix. In particular, verify superseded versions too;
        // crash recovery would otherwise reject the resulting WAL.
        self.verify_committed_prefix(None)?;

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
            let previous_crc = prev_crc;
            let crc = WalFrameHeader::compute_cumulative_crc(
                previous_crc,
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

            new_entries.push((
                pid,
                FrameEntry {
                    frame_no: next_fno,
                    file_offset: off,
                    header: fhdr,
                    previous_crc,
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
            // Publish the epoch together with the new visible WAL frame mark.
            st.committed_version = st.committed_version.wrapping_add(1);
        }
        Ok(final_committed)
    }
```

请留意四个关键顺序：
0. **确认提交前缀仍然有效**：在任何截断尾部或追加前运行 `verify_committed_prefix(None)`，重读并验证此前所有已提交帧。仅当成功才确认前缀边界。`frame_offset(next_fno)` 是下一帧起点，若首帧则以 0 为前缀长度。若上次 fsync 失败后残留较长尾部，先截断尾部再追加新提交，使新提交较短时也不会把旧尾帧随新同步持久化。
1. **全程不持 `state.write()` 做磁盘 I/O**：整个 `write_at` 和最耗时的 `wal_storage.sync()` 都在 `write_lock`（单写者互斥锁）下进行，而**不持有 `state` 的读写锁**！这意味着在写事务苦等 `fsync` 落盘的几毫秒内，已注册的读者仍能获取 `state.read()` 查询历史帧；为了与 Rollback Journal 原地写入和 Truncate 的代际切换共享一致的门闩，新读者注册需要短暂等待 `write_lock`。
2. **先 `wal_storage.sync()?`，后发布到内存 `WalState::index`**：绝不允许其他读者看到尚未落盘的新帧；万一 `sync()` 失败，内存 `WalState` 纹丝不动，未同步的尾帧不能通过内存索引访问；重启是否接受尾帧取决于实际落盘字节与有效提交边界，而同进程下一次提交会先截去未发布的尾部。。
3. **一次性在状态锁内发布整批 `new_entries`、水位和提交版本**：在极短的 `self.state.write()` 临界区内，把本事务的所有帧一次性挂入 `st.index`，更新 `st.committed_frame`、页数记录及 `st.committed_version`。每条 FrameEntry 还保存已验证的真实帧头和 previous_crc。新开启的读事务在同一发布/注册门闩下取得整批数据对应的版本号：要么看到这笔事务的全部页和新版本号，要么一个新页也看不到（第 23 章）。版本号不再由外层 Database 在释放 WAL 提交锁之后单独递增。

---

## 22.4 崩溃重启与 WAL 索引重建

进程崩溃重启后，内存里的 `WalState::index` 全部丢失，但磁盘上的 `-mini-wal` 还在。`WalEngine::open()`（调用 `src/transaction/wal/recovery.rs` 中唯一的 `recover_wal_into_state`）负责从头顺序扫描 `-mini-wal`，重建内存多版本索引：

```rust
// src/transaction/wal/recovery.rs
pub fn recover_wal_into_state(wal_storage: &dyn Storage, state: &mut WalState) -> Result<()> {
    // A failed read or barrier must leave the caller's index untouched so
    // that retrying recovery cannot publish or duplicate unconfirmed frames.
    let mut recovered = WalState::new(state.db_pages_at_commit);
    scan_wal(wal_storage, &mut recovered)?;
    *state = recovered;
    Ok(())
}

fn scan_wal(wal_storage: &dyn Storage, state: &mut WalState) -> Result<()> {
    let wal_len = wal_storage.len()?;
    if wal_len == 0 {
        // A previous TRUNCATE may have succeeded only in the OS cache. Before
        // another protocol can commit, make the observed empty WAL durable.
        return wal_storage.sync();
    }
    if wal_len < WAL_HEADER_SIZE as u64 {
        // A short header might be an interrupted first append, but it might
        // equally be external truncation of previously committed history.
        // The current format has no durable generation marker outside WAL
        // to distinguish them, so preserve these ambiguous bytes.
        return Err(Error::Corrupt(
            "truncated nonempty WAL header; preserving log for diagnosis".into(),
        ));
    }

    let mut hbuf = [0u8; WAL_HEADER_SIZE];
    wal_storage.read_at(0, &mut hbuf)?;
    let wh = WalHeader::decode(&hbuf).ok_or_else(|| {
        Error::Corrupt("invalid full WAL header; preserving log for diagnosis".into())
    })?;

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
        let corrupt = |reason: &str| {
            Error::Corrupt(format!(
                "WAL frame {fno}: {reason}; preserving log for diagnosis"
            ))
        };
        let fhdr =
            WalFrameHeader::decode(&fhdr_arr).map_err(|_| corrupt("invalid frame header"))?;
        if fhdr.salt1 != wh.salt1 || fhdr.salt2 != wh.salt2 {
            return Err(corrupt("generation salt mismatch"));
        }
        if fhdr_arr[20..24] != [0; 4] {
            return Err(corrupt("nonzero reserved bytes"));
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
            return Err(corrupt("cumulative CRC mismatch"));
        }
        let previous_crc = prev_crc;
        prev_crc = expected_crc;
        pending.push((
            fhdr.page_id,
            FrameEntry {
                frame_no: fno,
                file_offset: off,
                header: fhdr,
                previous_crc,
            },
            fhdr.db_pages_on_commit,
        ));

        if fhdr.db_pages_on_commit > 0 {
            let new_pages = fhdr.db_pages_on_commit;
            if pending.iter().any(|(pid, _, _)| pid.get() > new_pages) {
                return Err(corrupt("frame references page beyond commit page count"));
            }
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

    // A validated header without a commit owns no pages. Leaving it behind
    // would create two nonempty logs on the next interrupted rollback commit.
    let valid_len = if valid_tail_frames == 0 {
        0
    } else {
        frame_offset(valid_tail_frames + 1)
    };
    if wal_len > valid_len {
        wal_storage.set_len(valid_len)?;
    }
    // Even a complete, checksum-valid commit can exist only in the OS
    // cache after a failed sync. Make the whole prefix durable before
    // publishing it: a torn checkpoint must be recoverable from this WAL.
    wal_storage.sync()
}
```

### 为什么零字节也要同步

设主库初始值为 0，WAL 已确认提交 1。交接将 1 写回主库并截断 WAL，最后一次同步却报错。若在断电前立即重开，内核缓存显示长度为零，介质上仍可能留着旧帧。此时用回滚日志提交 2，一旦断电，旧帧就会重新盖住 2。

因此打开时连空 WAL 也要执行 `sync()`。同步失败就停止打开。还有一个易混淆的情形，第一次追加仅写出合法的 32 字节头。扫描确认没有提交帧后要把该头一起清掉并同步，否则回滚模式下一次崩溃会留下两个非空日志。完整坏帧与无法判定先后的双日志继续保留并报错。

### 为什么完整的提交帧也需要同步

本机故障注入测试 `wal_reopen_checkpoint_ok` 先确认 A=2、B=0，再将两者一起改为 1，并让 WAL 的提交同步失败。此时缓存里可以读到一整笔校验正确的事务，磁盘上却只保留了旧的 A=2。如果立刻回写主库，断电后重放旧 WAL 就会把 A 单独改回 2。

恢复器先在临时 `WalState` 中构建索引，验证完提交边界后同步整个有效前缀。同步失败时不发布索引，也不允许写回主库。这样即使下一次检查点只写了一半，仍有完整的恢复依据。在 `ch24` 可运行 `cargo test --offline --locked --test v6_recovery -- --nocapture` 观察两条路径。

下表列出扫描时的处理顺序。

| 磁盘上的 WAL 尾部异常形态 | 扫描器判定逻辑 | 恢复后文件与索引结果 |
| :--- | :--- | :--- |
| 完整且校验正确的提交前缀 | 可能仅在系统缓存中 | 同步成功再发布临时索引，失败则拒绝打开 |
| 文件长度为 `0B` | 上次截断可能未同步 | 同步空 WAL 成功后才能使用主库 |
| 只有合法头或已验证但无提交的帧 | 没有已提交页 | 清零长度并同步，避免下次启动时出现两套非空日志 |
| 非空且不足 32B 的头 | 无法区分首次追加撕裂与历史日志被截短 | `Error::Corrupt`，保留原字节 |
| 完整 32B 文件头魔数或 CRC 损坏 | `WalHeader::decode(&hbuf) == None` | `Error::Corrupt`，保留原字节 |
| 链上合法未提交尾帧（`db_pages_on_commit == 0`） | 留在 `pending` 中，末尾没有后续有效提交边界 | 截断回上一个提交边界 |
| 合法前缀之后不足一整帧的尾部（如 `+2060B`） | `max_frames` 整除，不可能组成完整提交帧 | 截断已确认不完整的尾部 |
| 完整帧 header、salt 或保留字节异常 | 完整帧的语义校验失败 | **报错且保留日志**，不能证明它属于未提交尾部 |
| 完整帧 CRC 链断裂（即使最后一帧） | `fhdr.cumulative_crc != expected_crc` | **报错且保留日志**；不可假设最后一帧一定是未提交的撕裂写 |
| 瞬时 `read_at` / `len` 报 `Error::Io` | 传播原错误 | 保留全部字节，以便重试 |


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

让我们看看 src/database.rs 中 init_with_storages 的真实冷启动路径。先持有全部三个存储的租约，确认两种私有日志并非同时非空，才有资格恢复；不论主库是否为空，都要完成 rollback 日志的持久清理。随后才扫描 WAL、决定合并视图或独立 Pager、验证 Schema 并确定日志模式。

```rust
// src/database.rs：Database 方法原文
fn init_with_storages(
    db_path: Option<PathBuf>,
    main_db: Arc<dyn Storage>,
    journal_storage: Arc<dyn Storage>,
    wal_storage: Arc<dyn Storage>,
    mode: JournalMode,
) -> Result<Self> {
    let lease = StorageLease::acquire(&[&main_db, &journal_storage, &wal_storage])?;
    // 1. Recover any leftover Hot Rollback Journal BEFORE reading Page 1!
    // A legal mode transition clears and syncs the old log before the
    // new persistence protocol can write. Simultaneous nonempty logs
    // mean ambiguous history (e.g. an older buggy executable); never
    // guess their relative ordering or modify either before diagnosis.
    if wal_storage.len()? > 0 && journal_storage.len()? > 0 {
        return Err(Error::Corrupt(
            "both rollback journal and WAL are nonempty; preserving both logs".into(),
        ));
    }
    // Always establish durable journal cleanliness: even a currently
    // empty main file must not bypass a potentially HOT journal.
    let _ = recover_hot_journal(main_db.as_ref(), journal_storage.as_ref())?;

    // 2. Recover WAL first, using only the count of complete main pages.
    // The physical main file may contain Page 1 from a newer checkpoint
    // without the file extension referenced by that header.
    let physical_pages = u32::try_from(main_db.len()? / PAGE_SIZE as u64)
        .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
    let main_cache = Arc::new(MainDbCache::new(512));
    let wal_cache = Arc::new(WalFrameCache::new(512));
    let wal = Arc::new(WalEngine::open_leased(
        Arc::clone(&main_db),
        Arc::clone(&wal_storage),
        Arc::clone(&main_cache),
        Arc::clone(&wal_cache),
        physical_pages,
        lease,
    )?);

    // 3. With a committed WAL, validate the merged view rather than the
    // (possibly torn/incomplete) standalone file. Otherwise retain the
    // strict Pager path, including initialization of an empty database.
    if wal.committed_frame() > 0 {
        wal.validate_recovered_overlay()?;
    } else {
        let pager = Pager::open(Arc::clone(&main_db))?;
        main_cache.put_clean(PageId::ROOT, pager.read_page(PageId::ROOT)?);
        wal.sync_main_db_pages(pager.page_count());
    }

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

    Ok(Self {
        inner: Arc::new(DbInner {
            db_path,
            main_db,
            journal_storage,
            wal_storage,
            main_cache,
            wal,
            mode: Mutex::new(effective_mode),
            db_state: Mutex::new(DatabaseState::Ready),
            writer_busy: Arc::new(Mutex::new(false)),
            active_tx: Mutex::new(None),
            auto_handoff_on_drop: true,
        }),
    })
}
```

无已提交 WAL 时，独立 Pager 按数据库文件头的有效性规则确定逻辑页数。第七轮源码修复指出：页数非零且 version_valid_for 等于文件 change_counter 时才信任页数字段，否则使用完整物理页数；mark==0 的快照头也必须采用这个逻辑页数，不能把陈旧非零值带回写事务。已提交私有 WAL 仍按明确提交页数核对合并 Page 1（不应用旧文件归一化绕过校验）。见第 23 章及 v7_page_count 实验。

`WalState::committed_version` 是当前打开实例的内存提交版本号，初始化为 0；WAL 恢复只重建持久化帧索引、页数与校验元数据，不把历史帧数重新解释成这个版本号，因为重开前的 SQL 会话和快照已经不存在。回放旧日志、Checkpoint 回写和代际截断均不新增逻辑提交。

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

当磁盘或网络存储（NFS/EBS）发生一次**瞬时读错误**（`EIO`、`EINTR` 或短暂抖动，此时不能断言磁盘字节已损坏）时：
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

### 根治方案：区分已证实的未提交尾部、日志损坏与 I/O 失败

在 `src/transaction/wal/engine.rs` 和 `src/transaction/wal/recovery.rs` 中，我们把那一行改成了最纯粹、最诚实的 Rust 错误传播：

```rust
// src/transaction/wal/engine.rs & recovery.rs
// P0-2 fix: propagate transient read_at I/O errors instead of breaking & truncating WAL!
wal_storage.read_at(off, &mut fbuf)?;
```

- **I/O 读错误（`read_at` 返回 `Err`）**：说明我们**根本没读到磁盘上的字节**，无权对日志有效性做任何判决！必须立即用 `?` 向上传播错误、中止 `open()`，**绝对不调用 `set_len`**，完好保留磁盘上的全部 16512 字节，把重试恢复的机会留给下一次打开！
- **数据层完整帧不匹配**（`decode` 失败、salt 不匹配、CRC 链断裂或保留字节不为零）：不能区分一笔未提交的完整长度撕裂写与一笔已经确认提交、后来介质损坏的日志。即使是最后一帧也不能简单删除。因此 `recover_wal_into_state` 返回 `Error::Corrupt` 并保持 WAL 的全部字节不变。
- **已证实的尾部未提交**：所有完整帧逐个通过验证，最后的 `pending` 没有提交标记，或合法前缀之后还剩不足一整帧的字节。此时仅保留最后完整有效的提交前缀。因本格式没有 WAL 文件外的持久化水位，无法检测恰好截断到有效旧提交边界的外部破坏；不声称可自动修复任何介质损坏。

> **🦀 Rust 惯用法与避坑：绝不要在存储恢复路径里滥用 `.ok()` 或 `if let Err(_) { break; }`**
> 吞掉 `Result` 的具体错误类型是系统编程的大忌。只有能够证明属于未提交、不完整尾部的字节才能被截断；完整帧格式错误、校验和错误或操作系统 I/O 错误必须停止恢复，保留原始字节以供诊断。

### 第四轮审核：一帧错误为什么会吞掉两个已确认事务？

审查基线版本在 WAL 里有两笔顺序提交。第 1 帧内容的单个比特被反转后，旧恢复器遇到 CRC 不匹配就执行 `break`。由于尚未扫描到任何提交帧，它把整个文件从 16512 字节截断为 32 字节，随后打开主库只读到了旧值 0，而不是先前确认提交的 2。这是确定的数据丢失，不只是 checksum 错误提示不够友好。

本轮修复选择 fail-closed：对于非空短 WAL 头、完整异常 WAL 头、任意完整坏帧，不论位于中间还是末尾，均报损坏并保留原文件。不能确认的历史禁止自动修剪。第一次写入 WAL 时若只落盘短头，也会报错而不是猜测并丢弃；这是为了安全而有意接受的可用性取舍。

```bash
cargo test --offline --locked --test v3_review wal_interior_damage_must_not_silently_discard_commits
cargo test --offline --locked --test wal_recovery_extended damaged_complete_wal_header_or_any_frame_is_never_discarded
cargo test --offline --locked --test wal_recovery_extended confirmed_uncommitted_append_prefixes_are_discarded_only_at_commit_boundary
```

扩展测试不止改变一处 CRC，而是逐帧改变页号、提交标记、盐、CRC、保留字节和页面内容，断言返回 `Error::Corrupt`，并逐字节比较恢复前后主库及 WAL；另外构造已经写出但 sync 失败的三页追加事务，将它的可见字节按帧边界和边界前后各 1 字节落盘，验证只有完整有效提交（即使先前未获成功确认）可在重启时被接受。

---

### 第五轮审核：启动时校验过的 WAL，读到磁盘时还能信任吗？

第四轮恢复整改证明了“冷启动时扫描整条链，不截断任何坏完整帧”。但在第五轮独立验收中，又复现了一个时间维度上的漏洞。假设数据库冷启动时 WAL 完好，恢复 scanner 已确认提交后 v=2。随后磁盘模拟器将最后一帧的一个字节改为 3 并同步。旧执行器在实际读取帧时只从 `file_offset + 24` 读取 4096 字节 payload，既不比较帧头，也不重算 CRC；Checkpoint 因此把损坏的页回写主库，随后截断日志。重启后实际 SELECT 结果变成了 3，而原来已确认的是 2。这不是 WAL 恢复扫描本身出了错，而是扫描结果和稍后实际 I/O 之间缺少一致性保证。

正确的思路是在每个 FrameEntry 中保存恢复时已经校验的“预期身份”：

```rust
// src/transaction/wal/index.rs
#[derive(Debug, Clone, Copy)]
pub struct FrameEntry {
    pub frame_no: FrameNo,
    pub file_offset: u64,
    /// Previously validated frame metadata, including cumulative CRC and salts.
    /// It is retained even after recovery so a later disk read cannot silently
    /// substitute a different page, commit marker, or self-consistent CRC.
    pub header: WalFrameHeader,
    /// Cumulative CRC of the preceding frame (0 for the first frame).
    pub previous_crc: u32,
}
```

FrameEntry 不再只有 frame_no 与 file_offset；header 是经过恢复 scanner 校验或成功提交时确立的完整元数据，previous_crc 是该帧在累积校验链中的真实前一 CRC。它们存储于内存多版本索引，不改变 MSWAL001 文件布局。提交批次成功前不发布这些条目；重启后从完整日志重新验证并重建。

现在真实读取有两个层次：先验证当前 32 字节 WAL 头必须逐字节等于预期代际、页大小、salt 与 CRC；再读完整的 4120 字节帧，从原始 24 字节头到 payload。头必须与保存的 FrameEntry.header 所编码的精确字节一致，包含页号、提交标记、salt、累积 CRC 及保留位。最后用保存在 entry 中的 previous_crc 重新计算 payload 累积校验和，不能用磁盘中刚刚读到却未经历史身份核对的 CRC 作为信任基准。

```rust
// src/transaction/wal/engine.rs
fn verify_header(storage: &dyn Storage, expected: WalHeader) -> Result<()> {
    let mut raw = [0u8; WAL_HEADER_SIZE];
    storage.read_at(0, &mut raw)?;
    if raw != expected.encode() {
        return Err(Error::Corrupt(
            "WAL header changed after validation; preserving log".into(),
        ));
    }
    Ok(())
}

fn read_verified_frame(storage: &dyn Storage, entry: FrameEntry) -> Result<PageBuf> {
    if entry.file_offset != frame_offset(entry.frame_no) {
        return Err(Error::Corrupt("invalid WAL frame offset in index".into()));
    }
    let mut raw = [0u8; WAL_FRAME_SIZE];
    storage.read_at(entry.file_offset, &mut raw)?;
    if raw[..WAL_FRAME_HEADER_SIZE] != entry.header.encode() {
        return Err(Error::Corrupt(format!(
            "WAL frame {} metadata changed after validation; preserving log",
            entry.frame_no
        )));
    }
    let page = &raw[WAL_FRAME_HEADER_SIZE..];
    let h = entry.header;
    let crc = WalFrameHeader::compute_cumulative_crc(
        entry.previous_crc,
        h.page_id,
        h.db_pages_on_commit,
        h.salt1,
        h.salt2,
        page,
    );
    if crc != h.cumulative_crc {
        return Err(Error::Corrupt(format!(
            "WAL frame {} payload checksum mismatch after validation; preserving log",
            entry.frame_no
        )));
    }
    Ok(page.try_into().expect("fixed-size WAL page payload"))
}
```

即便介质上的新 CRC 与新 payload 自洽，当前进程仍会拒绝其与已知 FrameEntry 不一致的头；验证并不是只检查“自己是否能解释自己”。正常磁盘位翻转、元数据修改以及当前进程的不同代际内容都无法通过这两层身份核对。CRC32 只是非加密完整性校验，明确不能用于对抗能制造校验碰撞的恶意写入者；对于重启前就被外部完整重写成一条自洽日志且没有其他持久可信状态的场景，本教学格式也无法做认证。

缓存同样不可以跳过验证。第 23.5 节将讲解为何仍保留版本感知 Arc 缓存，却在命中时也必须核实真正的 WAL 存储字节。本章另一处整改是在任何新 WAL 追加前重新验证当前所有已提交前缀，包含被后续帧覆盖的旧页版本。否则即使当前最新 SELECT 正常，也可能在下次重启时由于旧链损坏导致新确认事务不可恢复。

```bash
cargo test --offline --locked --test v4_review checkpoint_must_not_publish_corruption_after_recovery_scan
cargo test --offline --locked --test wal_live_integrity
```

这两个测试入口分别保留独立审核的精确反例和新的回归集。扩展测试有 26 个冷、暖缓存组合的现场破坏变体（WAL 文件头、帧头各字段、保留区和实际 payload），另外检查重算有效 CRC 后仍与过去身份不同的头/帧、被覆盖版本、旧读快照缓存、Checkpoint 验证读失败以及截断同步错误后的切模式。测试使用隔离可模拟持久介质，不操作读者的真实数据库。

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
> cargo test --offline --locked --test wal_recovery_extended
> ```
> 注意 `reopened_wal_must_not_overwrite_next_commit` 最后会调用真实的官方 `sqlite3` 读取经 `prepare_for_sqlite3()` 交接后的 `.db` 文件，确保最终结果为 `2`！

---

## 22.8 本章小结与关键不变量

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-22.1** | 事务中间帧 `db_pages_on_commit == 0`，仅最后一帧填新总页数（`> 0`）作为原子提交边界 | `src/transaction/wal/format.rs`, `engine.rs` |
| **I-22.2** | `cumulative_crc` 必须链式纳入 `prev_crc`，检测乱序或中间帧撕裂；完整性校验不是纠错码 | `src/transaction/wal/format.rs` |
| **I-22.3** | `commit_pages` 必须在 `wal_storage.sync()?` 成功后才能更新内存 `WalState::index` | `src/transaction/wal/engine.rs` |
| **I-22.4** | 打开数据库若 WAL 恢复出 `committed_frame > 0`，必须自动保持 `JournalMode::Wal`（P0-1） | `src/database.rs` |
| **I-22.5** | WAL 恢复遇到 I/O 错误、非空短头、完整坏头或坏帧，直接报错并保留日志；只截断已确认未提交/不完整的末尾 | `src/transaction/wal/recovery.rs` |
| **I-22.6** | 先恢复 WAL 再验证合并视图；缺失或不完整的主库页必须全部由已提交帧覆盖 | `src/database.rs`、`src/transaction/wal/engine.rs` |

本章对应教学标签：`ch22`。现在我们的 WAL 已经能高速顺序写入并防断电崩溃了，但还有一个重要问题：**当多个读线程、一个写线程、以及显式 Checkpoint 同时运转时，如何保证旧读者永远不会被 Checkpoint 踩踏？** 这正是第 23 章的重头戏！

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

<!-- measured:22 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
PRAGMA journal_mode=WAL;
CREATE TABLE t(x); INSERT INTO t VALUES(1),(2);
SELECT SUM(x) AS total FROM t;
```

```text
total
3
```

<!-- end:22 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch22`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch22
cargo test --offline --locked --test chapter_22
cargo test --offline --locked
```

下面是 `ch22` 中的 `tests/chapter_22.rs` 全文。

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

#[test]
fn frame_crc_includes_commit_count_and_page_bytes() {
    use mini_sqlite::{transaction::wal::WalFrameHeader, types::PageId};
    let payload = [0; 4096];
    let page = PageId::ROOT;
    let crc = WalFrameHeader::compute_cumulative_crc(0, page, 1, 3, 4, &payload);
    assert_ne!(
        crc,
        WalFrameHeader::compute_cumulative_crc(0, page, 0, 3, 4, &payload)
    );
    let mut changed = payload;
    changed[100] = 1;
    assert_ne!(
        crc,
        WalFrameHeader::compute_cumulative_crc(0, page, 1, 3, 4, &changed)
    );
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
