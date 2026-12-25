# 第 23 章：MVCC 快照隔离、活跃读者注册表与安全 Checkpoint

> **运行版本**　章末独立实验使用 `ch23`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **本章目标**：在上一章打通 WAL 顺序追加写与崩溃恢复之后，我们终于来到了全书并发架构的巅峰——**MVCC（多版本并发控制）快照隔离与安全 Checkpoint**。本章将先用一个令人拍案叫绝的 4 步反例，揭露“只记 `read_mark` 却不管活跃读者”的朴素 WAL 实现为何会在并发 Checkpoint 下彻底击穿快照隔离；接着一步步构建原子 `SnapshotRegistry`、RAII `WalReadSnapshot`、安全水位计算 `safe_limit = min(readers)`、三层版本感知缓存与 `BusySnapshot` 写升级冲突检测；最后复盘真实的 **P0-4 级漏洞**，并用零 `thread::sleep` 的 `Barrier` 确定性多线程测试将其一锤定音。

---

## 23.1 全书最隐蔽的并发漏洞：Checkpoint 踩踏旧读者

许多自研 WAL 数据库在写完第 22 章后，会觉得实现 MVCC 快照隔离轻而易举：
- 内存里维护一个多版本索引 `index: BTreeMap<PageId, Vec<FrameEntry>>`（按 `frame_no` 升序排列）；
- 读事务开启时，顺手记下当前的 `read_mark = committed_frame`；
- 读任意页 `pid` 时，在 `index[pid]` 里二分查找满足 `frame_no <= read_mark` 的最大帧；**如果找不到，就回退去读主 `.db` 文件！**

听起来天衣无缝，对吧？**错！只要后台（或另一线程）触发了一次 Checkpoint，这套朴素实现就会当场击穿快照隔离（Snapshot Isolation）！**

来看下面这个只需 4 步就能复现的致命反例。假设初始时主库 `Page 5` 的内容是 **`A`（例如 `x = 1`）**，WAL 为空（`committed_frame = 0`）：

| 步骤 | 角色 | 动作 | 主库 `Page 5` | WAL 帧 |
| :---: | :---: | :--- | :---: | :--- |
| **t1** | 读事务 `R` | 开启快照，记录 `read_mark = 0`（注意：`R` **尚未**读取 `Page 5`！） | `A` | 空 |
| **t2** | 写事务 `W` | 将 `Page 5` 改为 `B`（`x = 2`），提交为 **Frame 1** | `A` | `Frame 1: Page 5 = B` |
| **t3** | Checkpoint | **朴素 Checkpoint 把 `Frame 1 (B)` 回写覆写进了主库 `Page 5`！** | **`B`（已被踩踏！）** | `Frame 1: Page 5 = B` |
| **t4** | 读事务 `R` | `R` 首次读取 `Page 5`：查 WAL `frame_no <= 0` → **找不到！** → 回退读主库 `Page 5` | **`B`** | — |

**灾难发生**：持有 `read_mark = 0` 的旧读者 `R`，竟然凭空读到了“未来”的 **`B`**！如果 `R` 在 `t1` 之后先读了 `Page 4` 的旧值、又在 `t4` 读到了 `Page 5` 的新值，它看到的甚至是一棵**跨版本撕裂的 B-Tree**（指针指向一个已被释放或重排的页），轻则查错数据，重则直接报 `Corrupt`！

[[DIAGRAM:wal_mvcc_timeline]]

这个反例揭示了 WAL-MVCC 中最核心的一条并发铁律：
> **只要还有任何一个活跃读事务的 `read_mark < F`，Checkpoint 就绝对不能把帧号 `> read_mark` 的任何修改回写覆盖主 `.db` 文件！**

---

## 23.2 活跃读者注册表与 RAII `WalReadSnapshot`

怎么确保这条铁律在多线程交错下 100% 不被打破？我们需要两个相互咬合的机制：
1. **原子注册（Atomic Registration）**：捕获 `read_mark = committed_frame`、对应逻辑页数、进程内提交版本 `committed_version`，以及将读者登记到活跃读者表 `readers` 必须发生在**同一把状态写锁临界区内**——绝不能先读出 `committed_frame = 0`，释放锁，再去登记！否则在两步的缝隙之间，Checkpoint 可能已经把 Frame 1 刷进主库并清空 WAL 了！
2. **RAII 自动注销（Automatic Unregistration）**：读者无论是正常查询结束、提前 `?` 返回错误、还是所在线程发生 `panic`，离开作用域时必须自动从 `readers` 中注销——否则一个泄漏的幽灵读者会永久卡死 Checkpoint，导致 `-mini-wal` 无限膨胀撑爆磁盘！

来看 `src/transaction/wal/state.rs` 与 `src/transaction/wal/snapshot.rs` 中的精确建模：

```rust
// src/transaction/wal/state.rs
/// In-memory WAL frame index & **Snapshot Registry** protected by `parking_lot::RwLock`.
pub struct WalState {
    pub generation: u64,
    pub salt1: u32,
    pub salt2: u32,
    pub last_crc: u32,
    /// Highest frame number belonging to a **committed** transaction (`db_pages_on_commit > 0`).
    pub committed_frame: FrameNo,
    /// In-process commit epoch shared by WAL and rollback-journal modes.
    /// Unlike frame numbers, this is not reset by checkpoint/truncate.
    pub committed_version: u64,
    /// Highest frame number already written back & synced to the main `.db` file.
    pub checkpointed_frame: FrameNo,
    /// Main database page count visible at `committed_frame`.
    pub db_pages_at_commit: u32,
    /// Per-commit snapshot of `db_pages` so older readers see exact page bounds.
    pub commit_db_pages: BTreeMap<FrameNo, u32>,
    /// Multi-version frame index: `PageId -> Vec<FrameEntry>` sorted ascending by `frame_no`.
    pub index: WalIndex,
    /// Active reader Snapshot Registry (`SnapshotId -> read_mark`).
    ///
    /// Checkpoint MUST NEVER overwrite main `.db` pages with frames `> min(readers.values())`!
    pub readers: SnapshotRegistry,
}
```

以及 `WalState` 上最关键的四个方法：

```rust
// src/transaction/wal/state.rs（WalState 的方法节选）
pub fn register_reader(&mut self) -> (SnapshotId, FrameNo, u32) {
    let mark = self.committed_frame;
    let id = self.readers.register(mark);
    let db_pages = self
        .commit_db_pages
        .range(..=mark)
        .next_back()
        .map(|(_, &p)| p)
        .unwrap_or(self.db_pages_at_commit);
    (id, mark, db_pages)
}

pub fn unregister_reader(&mut self, id: SnapshotId) {
    self.readers.unregister(id);
}

pub fn lookup_frame(&self, page_id: PageId, read_mark: FrameNo) -> Option<(u64, FrameEntry)> {
    self.index
        .lookup(page_id, read_mark)
        .map(|entry| (self.generation, entry))
}

pub fn checkpoint_safe_limit(&self) -> FrameNo {
    self.readers.min_read_mark().unwrap_or(self.committed_frame)
}

// src/transaction/wal/index.rs（WalIndex 的方法节选）
pub fn lookup(&self, page_id: PageId, read_mark: FrameNo) -> Option<FrameEntry> {
    let entries = self.pages.get(&page_id)?;
    let pos = entries.partition_point(|e| e.frame_no <= read_mark);
    if pos == 0 {
        None
    } else {
        Some(entries[pos - 1])
    }
}

pub fn latest_frames_in_range(
    &self,
    after_frame: FrameNo,
    up_to_frame: FrameNo,
) -> BTreeMap<PageId, FrameEntry> {
    let mut out = BTreeMap::new();
    for (&pid, entries) in &self.pages {
        let pos = entries.partition_point(|e| e.frame_no <= up_to_frame);
        if pos > 0 {
            let entry = entries[pos - 1];
            if entry.frame_no > after_frame {
                out.insert(pid, entry);
            }
        }
    }
    out
}
```

请注意 `WalIndex::lookup` 里用到的标准库方法 `slice::partition_point`：因为每个页的 `Vec<FrameEntry>` 严格按 `frame_no` 升序追加，`partition_point(|e| e.frame_no <= read_mark)` 会以 O(log K) 的二分查找找到第一个大于 `read_mark` 的位置 `pos`：
- 若 `pos == 0`，说明该页在 `read_mark` 及之前从未在 WAL 中修改过，安全回退主库；
- 若 `pos > 0`，`entries[pos - 1]` 就是 `read_mark` 时刻所能看到的**最新历史版本**！

而 RAII 快照句柄 `WalReadSnapshot`（位于 `src/transaction/wal/engine.rs`）在 `Drop` 中自动注销读者：

```rust
// src/transaction/wal/engine.rs
pub struct WalReadSnapshot {
    _lease: Arc<StorageLease>,
    snapshot_id: SnapshotId,
    read_mark: FrameNo,
    db_pages: u32,
    committed_version: u64,
    header: DatabaseHeader,
    main_db: Arc<dyn Storage>,
    wal_storage: Arc<dyn Storage>,
    main_cache: Arc<MainDbCache>,
    wal_cache: Arc<WalFrameCache>,
    state: Arc<RwLock<WalState>>,
}

impl WalReadSnapshot {
    pub fn snapshot_id(&self) -> SnapshotId {
        self.snapshot_id
    }

    pub fn read_mark(&self) -> FrameNo {
        self.read_mark
    }

    /// Commit epoch captured atomically with this snapshot's read mark.
    pub fn committed_version(&self) -> u64 {
        self.committed_version
    }
}

impl Drop for WalReadSnapshot {
    fn drop(&mut self) {
        self.state.write().unregister_reader(self.snapshot_id);
    }
}
```

`register_reader` 返回的三元组本身仍是注册号、读水位和页数。`WalEngine::begin_read` 在同一个 `state.write()` 作用域读取 `state.committed_version`，将四项一并交给快照，而不是另读一份不受提交锁协调的版本计数器。

快照不只拥有读者登记，还持有 _lease: Arc<StorageLease>，使三个存储的文件锁/底层身份租约直到最后快照释放才被归还。若 Database 先析构，旧快照仍可能依赖私有 WAL；仅保存 main 和 WAL 的 Arc 并不足以保持 journal 的独占所有权。此边界由 v6_independent_storage 回归验证。

> **💡 SQLite 内核揭秘：`wal-index`（`-shm` 共享内存文件）中的 5 个 `aReadMark` 槽位**
> 官方 SQLite 因为要支持**跨进程**并发读写，把我们内存里的 `WalState::index` 和 `readers` 放进了 mmap 映射的 `-shm` 共享内存文件里，并用 5 个固定读水位槽位 `aReadMark[0..5]` 配合 OS 文件字节范围锁来追踪跨进程活跃读者。我们的 `mini-sqlite` 在单进程多线程内用 `BTreeMap<SnapshotId, FrameNo>` 支持按实际会话数动态增长的读快照注册表，跨进程则通过 `FileStorage` 的 OS `flock` 独占锁保护，因此只允许遵守本项目锁协议的进程独占访问；官方 SQLite 不参与该 flock 协议，必须离线交接。

---

## 23.3 安全 Checkpoint：`safe_limit`、`Passive` 与 `Truncate`

有了 `checkpoint_safe_limit()`，现在看 `WalEngine::checkpoint`（位于 `src/transaction/wal/engine.rs`）如何安全地把 WAL 帧回写到主 `.db`：

```rust
// src/transaction/wal/engine.rs：WalEngine 方法原文
    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        let _wg = self.write_lock.lock();

        self.lease.verify()?;
        let (committed, already_cp, safe_limit, to_flush, no_readers, db_pages) = {
            let st = self.state.read();
            let safe_limit = st.checkpoint_safe_limit();
            let latest_per_page = st
                .index
                .latest_frames_in_range(st.checkpointed_frame, safe_limit);
            (
                st.committed_frame,
                st.checkpointed_frame,
                safe_limit,
                latest_per_page,
                st.readers.is_empty(),
                st.commit_db_pages
                    .range(..=safe_limit)
                    .next_back()
                    .map(|(_, &p)| p)
                    .unwrap_or(st.db_pages_at_commit),
            )
        };

        let target_cp = safe_limit.max(already_cp);
        // Validate the whole committed prefix before ANY main-file writes,
        // even if the requested operation only truncates an already
        // checkpointed log. An older overwritten frame may still poison
        // restart or be needed by a snapshot. Retain exactly the verified
        // page images we intend to write, avoiding a second unchecked read.
        let mut wanted = to_flush;
        wanted.retain(|pid, _| pid.get() <= db_pages);
        let verified = self.verify_committed_prefix(Some(&wanted))?;
        if !verified.is_empty() || target_cp > already_cp {
            for (pid, page) in verified {
                self.main_db
                    .write_at(pid.file_offset(PAGE_SIZE), page.as_ref())?;
                self.main_cache.put_clean(pid, page);
            }
            self.main_db
                .set_len((db_pages as u64) * (PAGE_SIZE as u64))?;
            self.main_db.sync()?;

            self.state.write().checkpointed_frame = target_cp;
        }

        let blocked = target_cp < committed;
        if mode == CheckpointMode::Truncate && !blocked && no_readers {
            let mut st = self.state.write();
            // Double-check under write lock that no new reader registered concurrently.
            if st.readers.is_empty() && st.checkpointed_frame == st.committed_frame {
                self.wal_storage.set_len(0)?;
                // Once the volatile WAL is truncated, never leave the index
                // pointing at missing bytes, even if the following sync fails.
                // The main database is already durable. On power loss, the
                // previous durable WAL is safe to replay against it.
                self.wal_cache.clear();
                let final_pages = st.db_pages_at_commit;
                st.reset_after_full_checkpoint(final_pages);
                self.wal_storage.sync()?;
                return Ok(CheckpointResult {
                    busy: false,
                    log_frames: 0,
                    checkpointed_frames: 0,
                });
            }
        }

        Ok(CheckpointResult {
            busy: blocked || (mode == CheckpointMode::Truncate && !no_readers),
            log_frames: committed,
            checkpointed_frames: target_cp,
        })
    }
```

请细品这段代码中两处堪称教科书级的并发防错设计：

1. **只刷 `(checkpointed_frame ..= safe_limit]` 内每页的最新版本**：
   假设当前 `committed_frame = 8`，有 3 个并发读者分别停在 `R1(mark=0)`、`R2(mark=3)`、`R3(mark=5)`，下表展示了随着读者逐个 `Drop`，`safe_limit` 如何步步安全推进：

   | 活跃读者集合 `readers` | `safe_limit = min(readers)` | `Passive` Checkpoint 动作 | 返回值 `(busy, log, cp)` |
   | :--- | :---: | :--- | :---: |
   | `{R1:0, R2:3, R3:5}` | `0` | 什么都不写（保护 `R1` 回退主库！） | `(true, 8, 0)` |
   | `R1` Drop → `{R2:3, R3:5}` | `3` | 安全回写 Frame `1..=3` 最新页到主库 | `(true, 8, 3)` |
   | `R2` Drop → `{R3:5}` | `5` | 安全回写 Frame `4..=5` 最新页到主库 | `(true, 8, 5)` |
   | `R3` Drop → `{}` | `8` | 回写 Frame `6..=8`；Passive 保留日志，仅 Truncate 截断 WAL 归零 | Passive: `(false, 8, 8)`；Truncate: `(false, 0, 0)` |

2. **写锁下的 Double-Check（二次确认）与代际盐值轮换**：
   Checkpoint 和读者注册现在共享 `write_lock`，避免 rollback 原地提交或代际切换时插入新读者。已注册读者仍可读取历史快照，且析构注销不需等待该门闩。截断 WAL 前在 `state.write()` 锁内再次确认 `st.readers.is_empty() && st.checkpointed_frame == st.committed_frame`。随后调用 `reset_after_full_checkpoint` 递增 `generation` 并使用黄金比例常数轮换 `salt1`/`salt2`。帧号及页版本索引回到新一代，但是 `committed_version` 不归零：Checkpoint 只搬运已提交数据，不能被 SQL 写升级机制误认为一次逻辑提交或使版本号重用。

```rust
// src/transaction/wal/state.rs
pub fn reset_after_full_checkpoint(&mut self, final_db_pages: u32) {
    self.generation += 1;
    self.salt1 = self.salt1.wrapping_add(0x9E37_79B9);
    self.salt2 = self.salt2.wrapping_add(0x85EB_CA6B);
    self.last_crc = 0;
    self.committed_frame = 0;
    self.checkpointed_frame = 0;
    self.db_pages_at_commit = final_db_pages;
    self.commit_db_pages.clear();
    self.commit_db_pages.insert(0, final_db_pages);
    self.index.clear();
}
```

### 第五轮补强：先完整预检，再回写，不以缓存或曾经回写成功为校验凭据

注意修订后 Checkpoint 中 `to_flush` 与 `verified` 不再混为一谈。to_flush 只描述安全水位内每一页的最新待回写版本，它不是完整 WAL 日志。假设 Frame 2 的 Page 5 已被 Frame 8 覆盖，且没有需要 Frame 2 的旧读者，照常 SELECT 能读取 Frame 8；如果 Frame 2 发生介质损坏，单看 to_flush 就可能完全漏掉这一损坏。但重启 scanner 仍需遍历 Frame 2，Truncate 若直接销毁该日志，将悄悄丢掉损坏证据。我们要求 Checkpoint 验证所有已经确认的完整帧，包含被覆盖的帧，甚至此前已经 Passive 同步到主库且本次仅需 Truncate 的日志。

做法是在 `write_lock` 门闩内先获取预期头、提交上界以及 WalIndex 中按 frame_no 重新排列的全部 FrameEntry，验证其数量连续、不重复并且 previous_crc、salt、累计 CRC 与预期状态一致；读取并验证当前日志每一个帧的真正存储字节。在同一趟扫描中，只保留本次 to_flush 需要的页镜像（Arc<PageBuf>），其余页不占长驻内存。只有整个预检成功，才允许从这些已验证的缓冲区回写主库。这里故意避免“验证一次，再进行第二次未检查的 I/O”。

```rust
// src/transaction/wal/engine.rs
    fn verify_committed_prefix(
        &self,
        retain: Option<&BTreeMap<PageId, FrameEntry>>,
    ) -> Result<BTreeMap<PageId, Arc<PageBuf>>> {
        let (expected_header, committed, last_crc, entries) = {
            let st = self.state.read();
            (
                WalHeader {
                    generation: st.generation,
                    page_size: PAGE_SIZE as u32,
                    salt1: st.salt1,
                    salt2: st.salt2,
                },
                st.committed_frame,
                st.last_crc,
                st.index.entries_through(st.committed_frame),
            )
        };
        let mut verified = BTreeMap::new();
        if committed == 0 {
            return Ok(verified);
        }
        if entries.len() as u64 != committed {
            return Err(Error::Corrupt(
                "WAL in-memory index has missing or duplicate frames".into(),
            ));
        }
        if self.wal_storage.len()? < frame_offset(committed + 1) {
            return Err(Error::Corrupt(
                "truncated committed WAL; preserving remaining log".into(),
            ));
        }
        verify_header(self.wal_storage.as_ref(), expected_header)?;
        let mut previous_crc = 0;
        for (pos, entry) in entries.into_iter().enumerate() {
            if entry.frame_no != pos as u64 + 1
                || entry.previous_crc != previous_crc
                || entry.header.salt1 != expected_header.salt1
                || entry.header.salt2 != expected_header.salt2
            {
                return Err(Error::Corrupt("WAL in-memory frame chain mismatch".into()));
            }
            let page = read_verified_frame(self.wal_storage.as_ref(), entry)?;
            previous_crc = entry.header.cumulative_crc;
            let pid = entry.header.page_id;
            if retain.is_some_and(|entries| {
                entries
                    .get(&pid)
                    .is_some_and(|e| e.frame_no == entry.frame_no)
            }) {
                verified.insert(pid, Arc::new(page));
            }
        }
        if previous_crc != last_crc || retain.is_some_and(|wanted| verified.len() != wanted.len()) {
            return Err(Error::Corrupt(
                "WAL committed state disagrees with frame index".into(),
            ));
        }
        Ok(verified)
    }
```

所以即使验证最后一帧时发生 transient I/O error，主库也尚未发生任何回写，WAL 原字节和内存水位均保留。这项原子门禁不同于真正的主库写入阶段：如果后者在已经通过验证后遇到硬件 I/O 失败，仍可能留下未同步的主库部分修改；完整 WAL 保留，启动时通过第 22.5 节的合并视图恢复。但在已知损坏 WAL 或读取验证失败时，不应该连主库的一页都发布出去。

主库全部写入并 sync 成功后才推进 `checkpointed_frame`。当安全允许 Truncate，volatile 文件截断成功时内存索引已经不能继续指向不存在的帧，因此先重置代际和索引，再对空 WAL 进行 sync。若最后一次 sync 失败，旧 durable WAL 可能在重启后出现，但其数据已同步到主库；在当前进程中切换到 Rollback Journal **仍须重新 Truncate 并确认 sync 成功**（即使 committed_frame 已经是 0）。否则旧 durable WAL 可能覆盖之后已确认的原地提交。专项测试连续两次模拟截断 sync 失败，要求切模式拒绝，直到第三次同步真正成功；再提交 Rollback Journal 更新、断电并重启，结果仍为最后一次更新。

```bash
cargo test --offline --locked --test wal_live_integrity checkpoint_validates_superseded_frames_even_if_previously_checkpointed
cargo test --offline --locked --test wal_live_integrity checkpoint_preflight_read_error_has_no_partial_main_writes_and_can_retry
cargo test --offline --locked --test wal_live_integrity wal_truncate_sync_failure_cannot_replay_over_acknowledged_rollback_commit
```

代价要如实说明：每次非空 WAL 提交与 Checkpoint 预检当前完整提交前缀，需要重读 O(F) 个历史帧，并为索引序列排序（F 为当前代际提交帧数）；长时间不 Checkpoint 时累计开销显著。本教学实现选择确定性的保守校验，而非宣称已有生产级快速完整性保障。缓存仍能支持版本隔离和相同 Arc 复用，但不能代替持久介质检查。真实系统可以讨论周期性 scrub、带可信介质校验的数据布局、日志生命周期管理或更高级错误检测策略，不应在未建立正确性边界前简单删掉预检。

### Checkpoint 的另一个崩溃窗口：Page 1 已落盘，物理文件还没长大

考虑新建的主库只有 1 页，而 WAL 里已经提交了表及长文本记录，需要 6 页。Checkpoint 以页号升序写回；假设 Page 1 写入成功，Page 2 写入报错。断电时可能恰好只有新 Page 1 的头部或整页已经落盘。此时物理主库仍只有一页，却宣称总页数为 6。此前打开路径先调用独立 `Pager::open`，因此误判正常可恢复的数据库为损坏。WAL 里虽然全是已提交帧，却永远没有机会参与恢复。

修复不是让 Pager 无条件容忍文件长度不符。数据库打开时先扫描、验证完整 WAL，再决定验证对象：

- 无已提交 WAL 时使用独立 Pager，空库可初始化；文件长度须为页大小整数倍。头部页数非零且 version_valid_for 等于 change_counter 才具有权威性，此时声明页数超出物理完整页数报错；无效/过时页数则采用物理完整页数。
- 有已提交 WAL 时，以 WAL 最近的提交页数为逻辑总页数，以物理文件长度整除 4096 得到完整的主库页数（不足一页的末尾不算完整）。针对物理完整页数之后直到逻辑末尾的范围，检查每一页是否有已提交的 WAL 版本，而不是用 `set_len` 生造空白页。
- 合并视图中读取 Page 1，解析真实数据库头并核对提交页数。最后加载合并视图的 schema，确认兼容性。只要缺页没有 WAL 版本，即报损坏；绝不退回旧状态静默打开。

```rust
// src/transaction/wal/engine.rs
pub(crate) fn validate_recovered_overlay(&self) -> Result<()> {
    let physical_pages = self.main_db.len()? / PAGE_SIZE as u64;
    let (mark, pages) = {
        let state = self.state.read();
        let pages = state.db_pages_at_commit;
        if state.committed_frame == 0 {
            return Ok(());
        }
        if physical_pages < u64::from(pages) {
            let first = PageId::new((physical_pages + 1) as u32).unwrap();
            let last = PageId::new(pages).unwrap();
            if !state.index.covers_range(first, last, state.committed_frame) {
                return Err(Error::Corrupt(format!(
                    "recovered WAL does not cover missing main pages {}..={}",
                    first.get(),
                    last.get()
                )));
            }
        }
        (state.committed_frame, pages)
    };
    let root = self.read_page_at_mark(PageId::ROOT, mark, pages)?;
    // Do not normalize a zero declared page count here. Legacy standalone
    // SQLite files can infer it from physical length, but mini-sqlite WAL
    // commits carry an explicit count and a finalized Page 1 image.
    let header = DatabaseHeader::parse(&root[..HEADER_SIZE])?;
    if header.db_size_pages != pages {
        return Err(Error::Corrupt(format!(
            "recovered Page 1 declares {} pages but WAL commits {pages}",
            header.db_size_pages
        )));
    }
    Ok(())
}
```

`WalIndex::covers_range` 依赖 BTreeMap 的实际索引键，不按照不可信的 32 位页数逐页进行数十亿次循环。范围两端对应的应有页数可以用 64 位整数直接计算，再对实际有已提交版本的键计数。

```rust
// src/transaction/wal/index.rs
pub fn covers_range(&self, first: PageId, last: PageId, read_mark: FrameNo) -> bool {
    if first > last {
        return true;
    }
    let expected = u64::from(last.get()) - u64::from(first.get()) + 1;
    let covered = self
        .pages
        .range(first..=last)
        .filter(|(_, entries)| entries.first().is_some_and(|e| e.frame_no <= read_mark))
        .count();
    covered as u64 == expected
}
```

第七轮修复还覆盖独立主库的陈旧非零页数字段。仅在 Pager 修正页数是不够的：创建写事务时会从快照 Page 1 再解析一次头，必须在 mark 等于 0 的独立主库路径补上相同的有效性归一化。真实方法如下：

```rust
fn read_header_at_mark(&self, mark: FrameNo, db_pages: u32) -> Result<DatabaseHeader> {
    let page1 = self.read_page_at_mark(PageId::ROOT, mark, db_pages)?;
    let mut hdr = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
    // For the standalone base image, Pager::open already determined
    // the physical page count when the header count was absent or stale.
    // Re-parsing the original bytes must not reintroduce the stale size
    // into a write transaction. A committed WAL is validated separately
    // against its explicit commit count, without legacy normalization.
    if hdr.db_size_pages == 0 || (mark == 0 && !hdr.has_valid_db_size()) {
        hdr.db_size_pages = db_pages;
    }
    Ok(hdr)
}
```

`tests/v7_page_count.rs` 用官方 SQLite 建立包含 20,000 字节 overflow payload 的库，仅在临时副本制造 change_counter 与 version_valid_for 不同、非零页数字段陈旧的情形；Rollback Journal 与 WAL 写入普通表后显式交接，必须同时保留原 payload 与官方 integrity_check 的 ok。它说明不能错误地将老式合法文件当作短文件截断。

执行 `cargo test --offline --locked --test v3_review wal_reopen_after_first_page_only_checkpoint` 可复现本次修复的原始验收；更广的 `wal_recovery_extended` 使用两个溢出文本记录制造增长，并模拟逐次主库写失败、长度调整失败和 sync 失败后不同字节前缀/页面片段实际落盘。每个恢复分支使用新存储实例，验证两条记录的逐字符值与完整性检查；前缀实验还执行完整 Truncate 并再次重启，验证主库独立可读。

---

## 23.4 真实踩坑复盘（P0-4）：`prepare_for_sqlite3()` 与切模式竟静默忽略了 `busy` Checkpoint！

即使 `WalEngine::checkpoint()` 本身写得滴水不漏，只要上层调用者**忘了检查它返回的 `CheckpointResult.busy`**，依然会酿成严重的 **P0 级数据丢失与一致性事故**！

来看外部验收测试 `tests/acceptance_review.rs` 中的两个真实用例：

```rust
// tests/acceptance_review.rs
#[test]
fn handoff_must_report_blocked_checkpoint() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let old = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    // 仍有读者阻止回写时，成功的交接信号会误导调用方。
    let res = db.prepare_for_sqlite3();
    if res.is_ok() {
        let published = _dir.path().join("published.db");
        std::fs::copy(&path, &published).unwrap();
        assert_eq!(
            official(&published, "SELECT v FROM t;"),
            "1",
            "交接报告成功，但主库副本仍是旧值"
        );
    }
    drop(old);
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "1");
}

#[test]
fn switch_mode_must_not_lose_commits() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let old = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    let switch = db.set_journal_mode(JournalMode::RollbackJournal);
    drop(old);
    if switch.is_err() {
        db.set_journal_mode(JournalMode::RollbackJournal).unwrap();
    }
    db.execute("UPDATE t SET v=2;").unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "2");
}
```

### 根因与修复

旧版 `Database::prepare_for_sqlite3()` 和 `Database::set_journal_mode()` 里，都只写了短短一行：
```rust
// ❌ 旧版代码：忽略了 CheckpointResult 中的 busy 和 log_frames！
let _ = self.inner.wal.checkpoint(CheckpointMode::Truncate)?;
```
当有活跃读者 `old` 挡路时，`checkpoint(Truncate)` 忠实地返回了 `Ok(CheckpointResult { busy: true, log_frames: 2, checkpointed_frames: 0 })`——没有报 `Err`，因为被活跃读者阻塞是 Checkpoint 的正常返回值！结果：
1. `prepare_for_sqlite3()` 误报 `Ok(())`，调用方满心欢喜地把主库 `.db` 拷贝给官方 `sqlite3`，读出来的却是过时的 `0`；
2. `set_journal_mode(RollbackJournal)` 在 WAL 还没清空的情况下强行切回了 RollbackJournal，导致后续 `UPDATE t SET v=2` 绕过 WAL 写主库，最后被残留 WAL 覆盖丢失！

修复后的入口持有写者门闩、检查恢复状态和活跃读写者，准备交接时复核三文件身份；凡是需要保证 WAL 彻底清空的入口，只要 res.busy 或 res.log_frames 大于 0 就拒绝。准备屏障不是最终所有权释放。

```rust
// src/database.rs：Database::set_journal_mode 与 DbInner::prepare_handoff，及 Database 交接 API 的节选。
pub fn set_journal_mode(&self, mode: JournalMode) -> Result<()> {
    // Check RecoveryRequired while holding the writer gate. Otherwise a
    // failed commit could change state between the check and acquiring it.
    let writer_busy = self.inner.writer_busy.lock();
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database requires recovery; journal mode switch blocked".into(),
        ));
    }
    if *writer_busy {
        return Err(Error::DatabaseLocked);
    }
    let mut cur = self.inner.mode.lock();
    if *cur != mode {
        if self.inner.wal.active_reader_count() > 0 {
            return Err(Error::DatabaseLocked);
        }
        // Mode switching must never carry a previous HOT rollback log
        // into a new persistence protocol.
        let clean = self.inner.journal_storage.len().and_then(|len| {
            if len != 0 {
                Err(Error::Transaction(
                    "rollback journal requires recovery".into(),
                ))
            } else {
                self.inner.journal_storage.sync()
            }
        });
        if let Err(error) = clean {
            *self.inner.db_state.lock() = DatabaseState::RecoveryRequired;
            return Err(error);
        }
    }
    if *cur == JournalMode::Wal && mode == JournalMode::RollbackJournal {
        // P0-4 fix: NEVER switch away from WAL while active readers block Truncate Checkpoint!
        let res = self.inner.wal.checkpoint(CheckpointMode::Truncate)?;
        if res.busy || res.log_frames > 0 {
            return Err(Error::DatabaseLocked);
        }
    }
    *cur = mode;
    Ok(())
}

fn prepare_handoff(&self) -> Result<()> {
    let writer_busy = self.writer_busy.lock();
    // Check recovery state under the writer gate: an earlier writer may
    // have failed while we were waiting to acquire it.
    if *self.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database requires recovery; handoff blocked".into(),
        ));
    }
    if *writer_busy || self.wal.active_reader_count() > 0 {
        return Err(Error::DatabaseLocked);
    }
    self.main_db.verify_identity()?;
    self.journal_storage.verify_identity()?;
    self.wal_storage.verify_identity()?;
    // An observed zero-length rollback journal alone does not prove the
    // truncation reached durable media. Never hand off if a hot journal
    // remains, and sync the empty log before any competing log protocol.
    if self.journal_storage.len()? != 0 {
        return Err(Error::Transaction(
            "rollback journal is not empty; reopen mini-sqlite for recovery".into(),
        ));
    }
    self.journal_storage.sync()?;
    let res = self.wal.checkpoint(CheckpointMode::Truncate)?;
    if res.busy || res.log_frames > 0 || self.wal.active_reader_count() > 0 {
        return Err(Error::DatabaseLocked);
    }
    self.main_db.sync()?;
    if let Some(ref p) = self.db_path {
        sync_parent_dir(p)?;
    }
    Ok(())
}

pub fn prepare_for_sqlite3(&self) -> Result<()> {
    self.inner.prepare_handoff()
}

pub fn close_for_handoff(self) -> Result<()> {
    let mut inner = Arc::try_unwrap(self.inner).map_err(|_| Error::DatabaseLocked)?;
    // Do not silently retry a failed explicit close in Drop. Reopening
    // mini-sqlite later will recover its private logs.
    inner.auto_handoff_on_drop = false;
    if inner.active_tx.get_mut().is_some() {
        return Err(Error::DatabaseLocked);
    }
    inner.prepare_handoff()
}
```


### 为什么普通 Drop 不能作为交接成功的凭据？

第五轮审查还发现：在 WAL 模式已经确认提交后只调用 `drop(db)`，官方 SQLite 可能只读到旧主库。提交所持久化的是私有 WAL；关闭 Rust 对象不天然代表 Checkpoint、日志失效和文件同步都成功。

当前文件-backed 最后所有者析构会回滚未提交的默认事务，并尝试交接清理。故障注入及自定义 Storage 则明确保持 Drop 不自动 Checkpoint；这样模拟断电的测试不会意外变成正常关闭。由于析构函数不能携带 I/O Result，正确的跨引擎调用方式必须检查 `close_for_handoff(self)`；仅需准备文件时可以检查 `prepare_for_sqlite3()`，但之后须释放所有连接与快照，并确保没有后续写入。发生 RecoveryRequired、坏日志、忙快照或同步失败，要保留日志并在 mini-sqlite 中重新恢复，不能直接打开主库。

### 可运行的关闭与重启实验

```bash
cargo test --offline --locked --test close_handoff_v4
cargo test --offline --locked --test v4_review documented_normal_close_must_handoff_or_require_explicit_close
```

前一个测试组不仅检查显式 close 之后的 SQLite 完整性，还启动独立子进程，在 WAL 提交后直接退出进程，绕过 Rust Drop。父进程先确认私有 WAL 尚有数据，再重开数据库、提交新值、显式交接，并让官方 SQLite 检查结果。再通过持有旧快照、额外连接、故意失败的 journal sync 验证拒绝路径。只有调用者收到成功结果才授权对外交接。


---

## 23.5 三层版本感知缓存与 `BusySnapshot` 写升级检测

### 1. 为什么 MVCC 绝不能把未提交脏页或 WAL 帧塞进全局 `MainDbCache`？

设想一下：如果我们只有一个按 `PageId` 索引的全局 LRU 缓存，写事务一改 `Page 5` 就放进缓存，或者新读者把 `Frame 1` 的 `Page 5` 放进全局 `MainDbCache`，那么旧读者查 `MainDbCache.get(PageId(5))` 瞬间就会读到错误版本！

因此在 `src/storage/cache.rs` 与 `src/transaction/` 中，我们严格实行 **三层隔离的版本感知缓存架构**：

| 缓存层级 | 数据结构 | 缓存键 | 存放内容与不变量 |
| :---: | :--- | :--- | :--- |
| **L1：事务私有写集** | `WriteTransaction::dirty_pages` | `PageId` | 仅当前未提交写事务可见；事务回滚直接丢弃，**永不污染全局缓存** |
| **L2：WAL 帧缓存** | `WalFrameCache` | **`(wal_generation, frame_no)`** | 正常引擎操作中某代已发布帧不会被覆盖；不同 read_mark 共享版本，介质字节仍可能损坏，必须重新读取校验 |
| **L3：主库净页缓存** | `MainDbCache` | `PageId` | **仅存主 `.db` 中已提交的干净页**；驱逐（Eviction）永不触发写盘，绝不破坏事务原子性 |

来看 `src/storage/cache.rs` 中 `MainDbCache` 与 `WalFrameCache` 的极简高效实现——两者均以 `Arc<PageBuf>` 为值，主库缓存可以直接复用 Arc；WAL 缓存命中时也要核验当前磁盘字节，只有相等才复用 Arc：

```rust
// src/storage/cache.rs
pub struct MainDbCache {
    inner: Mutex<LruCache<PageId, Arc<PageBuf>>>,
}

impl MainDbCache {
    pub fn get(&self, id: PageId) -> Option<Arc<PageBuf>> {
        self.inner.lock().get(&id).cloned()
    }
    pub fn put_clean(&self, id: PageId, page: Arc<PageBuf>) {
        self.inner.lock().put(id, page);
    }
    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

pub struct WalFrameCache {
    inner: Mutex<LruCache<(u64, u64), Arc<PageBuf>>>,
}

impl WalFrameCache {
    pub fn get(&self, generation: u64, frame_no: u64) -> Option<Arc<PageBuf>> {
        self.inner.lock().get(&(generation, frame_no)).cloned()
    }
    pub fn put(&self, generation: u64, frame_no: u64, page: Arc<PageBuf>) {
        self.inner.lock().put((generation, frame_no), page);
    }
    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}
```

看看 `WalReadSnapshot::read_page`（位于 `src/transaction/wal/engine.rs`）如何按 `WAL Index -> 真实 wal_storage 完整验证 -> 相等的 WalFrameCache Arc -> 无 WAL 版本时才回退 MainDbCache / main_db` 的清晰层次穿透读取：

```rust
// src/transaction/wal/engine.rs
impl PageReader for WalReadSnapshot {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        if id.get() > self.db_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds snapshot page count {}",
                self.db_pages
            )));
        }
        let found = self.state.read().lookup_frame(id, self.read_mark);
        if let Some((wal_gen, entry)) = found {
            if entry.header.page_id != id {
                return Err(Error::Corrupt("WAL frame index page id mismatch".into()));
            }
            return read_verified_cached_frame(
                self.wal_storage.as_ref(),
                self.wal_cache.as_ref(),
                wal_gen,
                entry,
            );
        }
        if let Some(cached) = self.main_cache.get(id) {
            return Ok(cached);
        }
        let mut buf = [0u8; PAGE_SIZE];
        self.main_db.read_at(id.file_offset(PAGE_SIZE), &mut buf)?;
        let arc = Arc::new(buf);
        self.main_cache.put_clean(id, Arc::clone(&arc));
        Ok(arc)
    }

    fn page_count(&self) -> u32 {
        self.db_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}
```

修订后的共享入口验证实际存储并处理缓存复用，完整源码如下：

```rust
// src/transaction/wal/engine.rs
fn read_verified_cached_frame(
    storage: &dyn Storage,
    cache: &WalFrameCache,
    generation: u64,
    entry: FrameEntry,
) -> Result<Arc<PageBuf>> {
    verify_header(
        storage,
        WalHeader {
            generation,
            page_size: PAGE_SIZE as u32,
            salt1: entry.header.salt1,
            salt2: entry.header.salt2,
        },
    )?;
    let page = read_verified_frame(storage, entry)?;
    if let Some(cached) = cache.get(generation, entry.frame_no) {
        // Reuse an Arc only when it equals the freshly verified bytes.
        if cached.as_ref() == &page {
            return Ok(cached);
        }
    }
    let page = Arc::new(page);
    cache.put(generation, entry.frame_no, Arc::clone(&page));
    Ok(page)
}
```

本次验收专门让旧快照先读取 v=1 以填充缓存，新事务提交 v=2，然后损坏第一笔提交的旧表页。最新快照仍可正常读 v=2（当前帧有效），旧快照不能用缓存掩盖已损坏的历史帧，查询必须明确失败；Checkpoint 也不得销毁这条已发现损坏的历史。

```bash
cargo test --offline --locked --test wal_live_integrity old_snapshot_cache_cannot_bypass_validation_after_durable_damage
```

### 2. `Error::BusySnapshot`：防止“陈旧读快照升级写入”引发写偏斜与覆盖丢失

假设事务 A 在 `read_mark = 0` 时开启 `BEGIN;`，读到 `val = 100`；随后事务 B 把 `val` 改成了 `200` 并提交（`committed_frame = 2`）；现在事务 A 试图基于 `mark = 0` 的过时快照提交 `UPDATE state SET val = 150`！如果放行，事务 B 的修改就会被静默覆盖（Lost Update）！

底层 `WalEngine::validate_write_upgrade` 与 `commit_pages` 校验快照基准帧；SQL 会话第一次 DML 还通过数据库级 `writer_busy` 与 `base_version` 验证升级（第 20 章）。第九版把 `base_version` 从快照的 `committed_version()` 取得，并在写者门闩内与 `WalEngine::committed_version()` 比较：它不会因 WAL 截断变回零，也覆盖没有 WAL 帧的 Rollback Journal 提交。两种模式都在成功持久化、发布可读数据的同一注册边界内递增。这样既拒绝真正过时的读事务，也不会把已经看见新数据的快照错误标记成旧版本。

```rust
// src/transaction/wal/engine.rs
pub fn validate_write_upgrade(&self, snapshot_read_mark: FrameNo) -> Result<()> {
    let cur = self.state.read().committed_frame;
    if snapshot_read_mark != cur {
        return Err(Error::BusySnapshot);
    }
    Ok(())
}
```

同时在 `commit_pages` 持有 `write_lock` 后，还会再次检查 `if let Some(base) = expected_base_frame && base < st.committed_frame { return Err(Error::BusySnapshot); }`——对应官方 SQLite 著名的 `SQLITE_BUSY_SNAPSHOT` 错误码！

> **🦀 Rust 惯用法与避坑：诚实准确的并发模型声明**
> 在工程文档与代码注释中，切忌把所有高并发设计都盲目吹嘘为“无锁（Lock-Free）”。我们在 `src/transaction/wal/engine.rs` 的文档注释中明确声明：**`WalEngine` 采用 `parking_lot::RwLock` 与 `Mutex` 的短临界区协调单进程内多读者与单写者的 MVCC 快照隔离，而非学术意义上的 Lock-Free / Wait-Free 算法；大部分页读写 I/O 不持有状态读写锁；新读者注册可能等待写者或 Checkpoint 的门闩，最终 Truncate 过程中状态锁保证代际切换的一致性；跨进程则通过 OS `flock` 保障独占访问。**

---

## 23.6 零 `thread::sleep` 的确定性并发测试与 `sqlite3` 互测

很多并发测试喜欢用 `thread::sleep(Duration::from_millis(50))` 来碰运气制造线程交错——这在 CI 负载波动时极易变成随机抖动的 Flaky Test。在 `tests/concurrency.rs` 中，我们用 `std::sync::Barrier` 实现了 **100% 确定性**的三线程（2 读者 + 1 写者/Checkpoint）并发交错测试：

```rust
// tests/concurrency.rs
#[test]
fn deterministic_mvcc_readers_writer_and_checkpoint_protection() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("mvcc.db")).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE state(id INTEGER PRIMARY KEY, val INTEGER); INSERT INTO state VALUES(1, 100);")
        .unwrap();
    let _ = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();

    // Deterministic barrier schedule (NO thread::sleep!).
    let b_snap_taken = Arc::new(Barrier::new(3));
    let b_writer_done = Arc::new(Barrier::new(3));
    let b_readers_verified = Arc::new(Barrier::new(3));

    let db_r1 = db.clone();
    let (bs1, bw1, br1) = (b_snap_taken.clone(), b_writer_done.clone(), b_readers_verified.clone());
    let r1 = thread::spawn(move || {
        let snap = db_r1.begin_read_snapshot().unwrap();
        assert_eq!(snap.read_mark(), 0);
        bs1.wait();
        bw1.wait();
        // Old snapshot MUST still read 100 even after writer committed 200 AND ran PASSIVE checkpoint!
        let cat = mini_sqlite::catalog::Catalog::load(&snap).unwrap();
        let stmt = match mini_sqlite::sql::parse_one_statement("SELECT val FROM state WHERE id = 1").unwrap() {
            mini_sqlite::sql::Statement::Select(s) => s,
            _ => unreachable!(),
        };
        let bound = mini_sqlite::sql::binder::bind_select(&cat, &stmt).unwrap();
        let plan = mini_sqlite::planner::build_physical_plan(&cat, &bound);
        let got = mini_sqlite::vdbe::execute_physical_plan(&snap, &plan, bound.tables.len()).unwrap();
        assert_eq!(got.to_sqlite_list(), "100");
        br1.wait();
        drop(snap);
    });

    let db_r2 = db.clone();
    let (bs2, bw2, br2) = (b_snap_taken.clone(), b_writer_done.clone(), b_readers_verified.clone());
    let r2 = thread::spawn(move || {
        let snap = db_r2.begin_read_snapshot().unwrap();
        assert_eq!(snap.read_mark(), 0);
        bs2.wait();
        bw2.wait();
        // Verify stale-snapshot write upgrade raises Error::BusySnapshot!
        assert!(matches!(
            db_r2.check_snapshot_upgrade(&snap),
            Err(Error::BusySnapshot)
        ));
        br2.wait();
        drop(snap);
    });

    b_snap_taken.wait();
    db.execute("UPDATE state SET val = 200 WHERE id = 1;").unwrap();
    let cp_mid = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
    assert!(cp_mid.busy, "checkpoint must stop before overwriting active readers' base pages");
    b_writer_done.wait();

    // New reader outside old snapshots sees 200 immediately!
    assert_eq!(
        db.execute("SELECT val FROM state WHERE id = 1;").unwrap().to_sqlite_list(),
        "200"
    );
    b_readers_verified.wait();

    r1.join().unwrap();
    r2.join().unwrap();

    // Once all readers drop (via RAII Drop), TRUNCATE checkpoint resets WAL to 0!
    assert_eq!(db.active_reader_count(), 0);
    let cp_final = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    assert!(!cp_final.busy);
    assert_eq!(cp_final.log_frames, 0);
    assert_eq!(
        db.execute("SELECT val FROM state WHERE id = 1;").unwrap().to_sqlite_list(),
        "200"
    );
}
```

> **🔬 动手与 sqlite3 互测：验证 MVCC、Checkpoint 保护与 P0-4 回归**
> 在终端运行以下 8 条测试命令，亲眼见证 3 线程确定性交错与官方 `sqlite3` 双向校验全绿通过：
> ```bash
> cargo test --test concurrency
> cargo test --test review_reference_cases review_case_4
> cargo test --test acceptance_review handoff_must_report_blocked_checkpoint
> cargo test --offline --locked --test acceptance_review switch_mode_must_not_lose_commits
> cargo test --offline --locked --test durability_matrix connection_barrier_schedule_rejects_stale_wal_upgrade
> cargo test --offline --locked --test durability_matrix failed_snapshot_header_read_releases_registration
> cargo test --offline --locked --test durability_matrix failed_checkpoint_wal_truncate_sync_does_not_leave_dangling_frame_index
> cargo test --offline --locked --test durability_matrix journal_mode_switch_and_handoff_are_blocked_by_active_writer
> ```
> 下面是 `tests/review_reference_cases.rs` 中 `review_case_4` 的核心验证步骤，完整覆盖了本章开场反例（旧读者首次读 `target` 看到 `1`、新读者看到 `2`、旧读者 `Drop` 后 `Truncate` Checkpoint 归零、最后交由官方 `sqlite3` 校验 `PRAGMA integrity_check == ok`）：
>
> ```rust
> // tests/review_reference_cases.rs (节选)
> let old_snap = db.begin_read_snapshot().unwrap();
> assert_eq!(old_snap.read_mark(), 0);
> db.execute("UPDATE target SET x = 2;").unwrap();
>
> // PASSIVE Checkpoint MUST NOT overwrite main DB pages needed by `old_snap`!
> let cp_during = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
> assert!(cp_during.busy);
> assert!(cp_during.log_frames > cp_during.checkpointed_frames);
>
> // Old reader reads `target` for the VERY FIRST TIME and MUST still see `1`!
> let old_val = execute_physical_plan(&old_snap, &plan, bound.tables.len()).unwrap();
> assert_eq!(old_val.to_sqlite_list(), "1");
> assert_eq!(db.execute("SELECT x FROM target;").unwrap().to_sqlite_list(), "2");
>
> drop(old_snap);
> let cp_done = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
> assert!(!cp_done.busy && cp_done.log_frames == 0 && cp_done.checkpointed_frames == 0);
> db.prepare_for_sqlite3().unwrap();
> ```

### 一次失败的注册，为什么会永久阻塞 Checkpoint？

RAII 注销依赖成功创建 `WalReadSnapshot`。但是 `begin_read` 在登记读者后需要读取并解析根页；如果第一张页读失败，RAII 对象尚未构建，简单写成 `let header = ...?;` 会遗留一个幽灵读者。实际实现的错误分支需要显式注销：

```rust
// src/transaction/wal/engine.rs（生产路径）
pub fn begin_read(&self) -> Result<WalReadSnapshot> {
    // Serialize registration with rollback-mode in-place writes and WAL checkpoint reset.
    let _wg = self.write_lock.lock();
    let (snapshot_id, read_mark, db_pages, committed_version) = {
        let mut state = self.state.write();
        let (id, mark, pages) = state.register_reader();
        (id, mark, pages, state.committed_version)
    };
    let header = match self.read_header_at_mark(read_mark, db_pages) {
        Ok(header) => header,
        Err(error) => {
            self.state.write().unregister_reader(snapshot_id);
            return Err(error);
        }
    };
    Ok(WalReadSnapshot {
        snapshot_id,
        _lease: Arc::clone(&self.lease),
        read_mark,
        db_pages,
        committed_version,
        header,
        main_db: Arc::clone(&self.main_db),
        wal_storage: Arc::clone(&self.wal_storage),
        main_cache: Arc::clone(&self.main_cache),
        wal_cache: Arc::clone(&self.wal_cache),
        state: Arc::clone(&self.state),
    })
}
```

回归 `failed_snapshot_header_read_releases_registration` 使用一个空缓存的底层 `WalEngine`，在第一次 `read_at` 注入瞬时 I/O 错误。它检查 `begin_read` 报错后 `active_reader_count() == 0`，接着再次成功注册并通过 RAII 注销。另一个回归 `failed_checkpoint_wal_truncate_sync_does_not_leave_dangling_frame_index` 使用 24 个 WAL 帧和容量仅 16 页的缓存。它令 `set_len(0)` 成功、紧随其后的 WAL flush 报错，再读已经被换出缓存的页。旧顺序会通过索引读取一个已被截断的文件；新顺序在主库同步成功之后、截断 WAL 后先清除当前代际索引，再尝试同步 WAL 文件长度。如果最终同步失败，主库已持久化，新读者仍可正确读取；若突然断电导致旧 WAL 重现，其完整前缀仍可安全回放。

在实际 `Connection` 层的 Barrier 实验中，旧读者 `BEGIN; SELECT` 看到 10，新写者独立提交后看到 11；旧读者再次 SELECT 必须仍为 10；试图升级 UPDATE 时得到 `Error::BusySnapshot`，纯读 COMMIT 正常结束；释放最后一个读者后才能完成 Truncate。没有用 sleep 猜测顺序。第十轮的新反例与这个正确的拒绝路径不同：在 COMMIT 过程中发起 BEGIN，若得到的是已经提交的新值，就不能因为登记前的旧版本采样而拒绝升级。`tests/v9_snapshot.rs` 在两种日志模式用可暂停的同步屏障固定提交边界，并以等待信号确认 BEGIN 尚未完成；新快照随后可以写入，真正旧快照、读者阻塞原地提交、恢复熔断与版本跨 Checkpoint 保持不变等控制组仍通过。需要注意，当前数据库采用数据库级写者版本而非行级冲突检测，真正过时的快照即使尝试修改一条无关记录也会被保守拒绝。

---

## 23.7 本章小结与关键不变量

至此，**Part 5：事务、崩溃恢复与并发控制** 圆满收官！我们借助可审阅的 Rust 模块，把工业界嵌入式数据库最难啃的语句级保存点、11 步 Rollback Journal、WAL 顺序日志、MVCC 快照隔离与安全 Checkpoint 全部打通并通过了严苛的故障注入与并发验证。

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-23.1** | `begin_read` 必须在同一把 `state.write()` 锁内登记 `readers`、原子捕获 `read_mark`、页数及 `committed_version` | `src/transaction/wal/state.rs`, `engine.rs` |
| **I-23.2** | Checkpoint 绝不向主 `.db` 回写任何 `frame_no > safe_limit`（`min(readers)`）的帧 | `src/transaction/wal/engine.rs` |
| **I-23.3** | WalReadSnapshot 经 RAII Drop 注销登记，并持有三存储租约到最后快照释放 | `src/transaction/wal/engine.rs` |
| **I-23.4** | `prepare_for_sqlite3()` 与切回 `RollbackJournal` 必须拦截 `busy \|\| log_frames > 0` 并返回 `DatabaseLocked`（P0-4） | `src/database.rs` |
| **I-23.5** | 三层缓存严格隔离：`dirty_pages`（未提交）→ `WalFrameCache(gen, frame)` → `MainDbCache(pid)` | `src/storage/cache.rs`, `engine.rs` |
| **I-23.6** | 过时版本升级必须拒绝；SQL 首次 DML 可能因其他写者持租约而 DatabaseLocked，或快照的 base_version 过时而 BusySnapshot；两种日志协议的数据与提交版本同一发布边界更新，Checkpoint 不递增也不重置版本 | `src/database.rs`, `src/transaction/wal/engine.rs` |

本章对应教学标签：`ch23`。下一章（第 24 章）将是全书的终章：我们将汇总差分测试、属性测试（Proptest）、破坏性 Fuzzing 与面向未来的架构演进路线图！

---

## 23.8 思考题与动手练习

1. **长事务导致 WAL 无限膨胀（Checkpoint Starvation）**：
   假设后台有一个分析报表线程开启了 `WalReadSnapshot` 并一连跑了 30 分钟，期间前台每秒提交 1000 笔写事务。按照本章的安全规则，-mini-wal 会不断增长。SQLite 官方 FULL 会等待无写者且读者使用最新快照，RESTART 还等待读者不再依赖 WAL；两者阻止新写者而不禁止新读者。参见 [SQLite Checkpoint API](https://www.sqlite.org/c3ref/wal_checkpoint_v2.html)。本项目仅提供 PASSIVE/TRUNCATE，思考如何增加 busy-handler 等待机制。
2. **为什么 `WalState::commit_db_pages` 要按 `FrameNo` 记录历史页数？**
   设想 `read_mark = 2` 时数据库只有 4 页，随后 Frame 3 执行 `DROP TABLE` 并把数据库截断收缩到了 3 页（或扩展到了 6 页）。如果 `WalReadSnapshot` 只读取最新的 `db_pages_at_commit` 而不是 `commit_db_pages.range(..=mark).next_back()`，旧读者在访问第 4 页时会发生什么？
3. **验证 `WalFrameCache` 为什么必须带上 `wal_generation`**：
   假设 `WalFrameCache` 的键只有 `frame_no: u64`（没有 `generation`），请构造一个 3 步复现序列：先读 `Frame 1`，触发一次 `Truncate` Checkpoint 后忘记清空 `wal_cache`，新写入下一代的 `Frame 1`——会发生什么灾难？有了 `(generation, frame_no)` 作为复合键后，即使不立刻清空缓存，旧代的缓存项还会被误命中吗？
4. **多写者冲突与 `BUSY` 重试策略**：
   两个 Connection 都 BEGIN 并读完快照后，A 先 UPDATE 持有写者租约；B 此时 UPDATE 收到 DatabaseLocked。若 A 已 COMMIT，B 仍使用旧基线则在 UPDATE 升级阶段收到 BusySnapshot；不是两个都写完以后等待 COMMIT 才发现冲突。思考仿照 SQLite BEGIN IMMEDIATE 把首次写者竞争提前到 BEGIN。

### 从失败的交接重新进入引擎

`close_for_handoff()` 消费最后一个所有者。若它返回错误，先用同一真实文件重新打开 mini-sqlite，等恢复与同步完成，再发出新的写入。把“立刻重开”与“断电后重开”都放进测试，才能分别观察缓存中的零长度和介质上残留的旧帧。下方阶段实验在空日志的同步位置注入一次错误，要求第一次打开失败而第二次成功。

<!-- measured:23 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
PRAGMA journal_mode=WAL; CREATE TABLE t(v);
INSERT INTO t VALUES(1); UPDATE t SET v=v+1;
SELECT v FROM t;
```

```text
v
2
```

<!-- end:23 -->

### 帧号相同，快照也相同吗？

两个独立数据库都可能停在第 0 帧。回滚日志模式下，两次提交之间帧号也可能一直是 0。因此完整引擎的 `Database::check_snapshot_upgrade` 在同一读锁下检查状态对象归属、提交版本和帧号。登记后的水位只能通过 `read_mark()` 读取，否则读取边界可能与 Checkpoint 保护的边界分离。

```rust
pub(crate) fn validate_snapshot_upgrade(&self, snapshot: &WalReadSnapshot) -> Result<()> {
    let state = self.state.read();
    if !Arc::ptr_eq(&self.state, &snapshot.state)
        || snapshot.committed_version != state.committed_version
        || snapshot.read_mark != state.committed_frame
    {
        return Err(Error::BusySnapshot);
    }
    Ok(())
}
```

## 阶段源码实验

在干净的学习副本内切换到 `ch23`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch23
cargo test --offline --locked --test chapter_23
cargo test --offline --locked
```

下面是 `ch23` 中的 `tests/chapter_23.rs` 全文。

```rust
use mini_sqlite::transaction::wal::SnapshotRegistry;
#[test]
fn oldest_snapshot_watermark() {
    let mut r = SnapshotRegistry::new();
    let first = r.register(2);
    let _second = r.register(9);
    assert_eq!(r.min_read_mark(), Some(2));
    r.unregister(first);
    assert_eq!(r.min_read_mark(), Some(9));
}

#[test]
fn damaged_committed_frame_never_truncates_wal() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::WalEngine,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let engine = open().unwrap();
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    engine.commit_pages(None, &pages, 1).unwrap();
    engine.commit_pages(None, &pages, 1).unwrap();
    drop(engine);
    let len = wal.len().unwrap();
    let off = 32 + 24 + 100;
    let mut b = [0u8; 1];
    wal.read_at(off, &mut b).unwrap();
    b[0] ^= 1;
    wal.write_at(off, &b).unwrap();
    wal.sync().unwrap();
    assert!(
        open().is_err(),
        "damaged committed frame must not look like a torn uncommitted tail"
    );
    assert_eq!(wal.len().unwrap(), len);
}

#[test]
fn checkpoint_revalidates_cold_wal_after_startup() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::{CheckpointMode, WalEngine},
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let e = open().unwrap();
    let mut page = *p.read_page(PageId::ROOT).unwrap();
    page[1000] = 5;
    let pages = BTreeMap::from([(PageId::ROOT, Arc::new(page))]);
    e.commit_pages(None, &pages, 1).unwrap();
    drop(e);
    let e = open().unwrap();
    let n = wal.len().unwrap();
    let mut byte = [0];
    wal.read_at(n - 1, &mut byte).unwrap();
    byte[0] ^= 1;
    wal.write_at(n - 1, &byte).unwrap();
    wal.sync().unwrap();
    let before = main.snapshot_bytes();
    let wbefore = wal.snapshot_bytes();
    assert!(e.checkpoint(CheckpointMode::Truncate).is_err());
    assert_eq!(main.snapshot_bytes(), before);
    assert_eq!(wal.snapshot_bytes(), wbefore);
}

#[test]
fn zero_length_is_not_a_durability_barrier() {
    use mini_sqlite::{
        storage::FaultInjectionStorage,
        transaction::{WalState, wal::recovery::recover_wal_into_state},
    };
    let disk = FaultInjectionStorage::new();
    disk.set_fail_on_sync(Some(1));
    assert!(recover_wal_into_state(&disk, &mut WalState::new(1)).is_err());
    recover_wal_into_state(&disk, &mut WalState::new(1)).unwrap();
}

#[test]
fn reopen_requires_a_durable_wal_prefix() {
    use mini_sqlite::{
        storage::{
            FaultInjectionStorage, MainDbCache, MemoryStorage, PageReader, Pager, WalFrameCache,
        },
        transaction::WalEngine,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(FaultInjectionStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let engine = open().unwrap();
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    engine.commit_pages(None, &pages, 1).unwrap();
    drop(engine);
    wal.set_fail_on_sync(Some(1));
    assert!(open().is_err());
    open().unwrap();
}

#[test]
fn wal_snapshot_uses_physical_size_when_standalone_header_is_stale() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::WalEngine,
    };
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let mut h = p.header().clone();
    main.set_len(3 * 4096).unwrap();
    h.db_size_pages = 1;
    h.version_valid_for = h.change_counter.wrapping_add(1);
    let mut raw = [0; 100];
    h.encode(&mut raw).unwrap();
    main.write_at(0, &raw).unwrap();
    drop(p);
    let p = Pager::open(main.clone()).unwrap();
    assert_eq!(p.page_count(), 3);
    let engine = WalEngine::open(
        main,
        wal,
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        p.page_count(),
    )
    .unwrap();
    let snap = engine.begin_read().unwrap();
    assert_eq!(snap.header().db_size_pages, 3);
    assert_eq!(snap.page_count(), 3);
}

#[test]
fn snapshot_epoch_is_captured_with_mark_and_survives_truncate() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, WalFrameCache},
        transaction::{CheckpointMode, WalEngine},
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let engine = WalEngine::open(
        main,
        wal,
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        1,
    )
    .unwrap();
    let old = engine.begin_read().unwrap();
    assert_eq!(old.committed_version(), engine.committed_version());
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    let previous = old.committed_version();
    engine.commit_pages(None, &pages, 1).unwrap();
    let new = engine.begin_read().unwrap();
    assert_eq!(old.committed_version(), previous);
    assert_eq!(new.committed_version(), previous + 1);
    assert_eq!(new.committed_version(), engine.committed_version());
    assert!(new.read_mark() > old.read_mark());
    drop(new);
    drop(old);
    assert!(!engine.checkpoint(CheckpointMode::Truncate).unwrap().busy);
    let after = engine.begin_read().unwrap();
    assert_eq!(after.read_mark(), 0);
    assert_eq!(after.committed_version(), previous + 1);
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
