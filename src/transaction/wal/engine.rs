use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::{Mutex, MutexGuard, RwLock};

use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::storage::cache::{MainDbCache, WalFrameCache};
use crate::storage::io::{PAGE_SIZE, PageBuf, Storage};
use crate::storage::pager::PageReader;
use crate::transaction::wal::format::{
    WAL_FRAME_HEADER_SIZE, WAL_FRAME_SIZE, WalFrameHeader, WalHeader, frame_offset,
};
use crate::transaction::wal::state::{
    CheckpointMode, CheckpointResult, FrameEntry, FrameNo, SnapshotId, WalState,
};
use crate::types::PageId;

/// Thread-safe single-process WAL engine supporting multi-reader MVCC snapshot isolation
/// with single-writer serialization and active-reader-protected Checkpoint.
///
/// Concurrency note: Uses `parking_lot` short critical sections (NOT lock-free/wait-free).
pub struct WalEngine {
    main_db: Arc<dyn Storage>,
    wal_storage: Arc<dyn Storage>,
    main_cache: Arc<MainDbCache>,
    wal_cache: Arc<WalFrameCache>,
    state: Arc<RwLock<WalState>>,
    write_lock: Mutex<()>,
}

impl WalEngine {
    /// Open/recover a `WalEngine` on `(main_db, wal_storage)`.
    ///
    /// Replays all valid committed WAL frame prefixes matching the header's `generation`/`salt`
    /// and ignores any uncommitted or torn trailing frames.
    pub fn open(
        main_db: Arc<dyn Storage>,
        wal_storage: Arc<dyn Storage>,
        main_cache: Arc<MainDbCache>,
        wal_cache: Arc<WalFrameCache>,
        main_db_pages: u32,
    ) -> Result<Self> {
        let mut state = WalState::new(main_db_pages);
        // Single source of truth for WAL crash recovery (`src/transaction/wal/recovery.rs`).
        crate::transaction::wal::recovery::recover_wal_into_state(
            wal_storage.as_ref(),
            &mut state,
        )?;

        Ok(Self {
            main_db,
            wal_storage,
            main_cache,
            wal_cache,
            state: Arc::new(RwLock::new(state)),
            write_lock: Mutex::new(()),
        })
    }

    /// Validate the recovered storage overlay BEFORE the normal standalone
    /// Pager validates a physically incomplete main file. A checkpoint may
    /// durably write Page 1 before extending the rest of the main database.
    /// Only a committed WAL frame can supply a missing (or partial) page.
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

    /// Begin an isolated MVCC read transaction, atomically registering its snapshot `read_mark`
    /// inside `WalState::readers` so concurrent Checkpoints cannot overwrite its required base pages.
    pub fn begin_read(&self) -> Result<WalReadSnapshot> {
        // Serialize registration with rollback-mode in-place writes and WAL checkpoint reset.
        let _wg = self.write_lock.lock();
        let (snapshot_id, read_mark, db_pages) = self.state.write().register_reader();
        let header = match self.read_header_at_mark(read_mark, db_pages) {
            Ok(header) => header,
            Err(error) => {
                self.state.write().unregister_reader(snapshot_id);
                return Err(error);
            }
        };
        Ok(WalReadSnapshot {
            snapshot_id,
            read_mark,
            db_pages,
            header,
            main_db: Arc::clone(&self.main_db),
            wal_storage: Arc::clone(&self.wal_storage),
            main_cache: Arc::clone(&self.main_cache),
            wal_cache: Arc::clone(&self.wal_cache),
            state: Arc::clone(&self.state),
        })
    }

    /// Reserve the main database for an in-place rollback-journal commit.
    ///
    /// The committing transaction owns one registered base snapshot. Any other
    /// snapshot still requires the old page versions, so return busy. Holding
    /// this guard also prevents registration of a reader until the main pages
    /// and cache are fully published (or recovery finishes).
    pub(crate) fn lock_main_db_for_commit(&self) -> Result<MutexGuard<'_, ()>> {
        let guard = self.write_lock.lock();
        if self.state.read().readers.len() > 1 {
            return Err(Error::DatabaseLocked);
        }
        Ok(guard)
    }

    /// Check whether a read snapshot can legally upgrade to a write transaction.
    /// Returns `Err(Error::BusySnapshot)` if another writer committed after `snapshot.read_mark`.
    pub fn validate_write_upgrade(&self, snapshot_read_mark: FrameNo) -> Result<()> {
        let cur = self.state.read().committed_frame;
        if snapshot_read_mark < cur {
            return Err(Error::BusySnapshot);
        }
        Ok(())
    }

    /// Serialize and append a committed transaction's dirty pages as WAL frames,
    /// marking ONLY the final frame with `db_pages_on_commit = new_db_pages` and calling `wal.sync()`.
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

    /// Safely checkpoint committed WAL frames back to `main_db`, strictly respecting
    /// every active reader's `read_mark` in `WalState::readers`!
    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        let _wg = self.write_lock.lock();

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
        if !to_flush.is_empty() || target_cp > already_cp {
            let wal_gen = self.state.read().generation;
            for (&pid, entry) in &to_flush {
                if pid.get() > db_pages {
                    continue;
                }
                let page = self.read_wal_frame_page(wal_gen, *entry)?;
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

    pub fn active_reader_count(&self) -> usize {
        self.state.read().readers.len()
    }

    pub fn committed_frame(&self) -> FrameNo {
        self.state.read().committed_frame
    }

    /// Update the base `db_pages` metadata in `WalState` after a direct Rollback-Journal commit
    /// modifies `main_db`'s page count.
    pub fn sync_main_db_pages(&self, new_pages: u32) {
        let mut st = self.state.write();
        st.db_pages_at_commit = new_pages;
        let mark = st.committed_frame;
        st.commit_db_pages.insert(mark, new_pages);
    }

    fn read_header_at_mark(&self, mark: FrameNo, db_pages: u32) -> Result<DatabaseHeader> {
        let page1 = self.read_page_at_mark(PageId::ROOT, mark, db_pages)?;
        let mut hdr = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
        if hdr.db_size_pages == 0 {
            hdr.db_size_pages = db_pages;
        }
        Ok(hdr)
    }

    fn read_page_at_mark(&self, id: PageId, mark: FrameNo, max_pages: u32) -> Result<Arc<PageBuf>> {
        if id.get() > max_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds snapshot page count {max_pages}"
            )));
        }
        let found = self.state.read().lookup_frame(id, mark);
        if let Some((wal_gen, entry)) = found {
            return self.read_wal_frame_page(wal_gen, entry);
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

    fn read_wal_frame_page(&self, generation: u64, entry: FrameEntry) -> Result<Arc<PageBuf>> {
        if let Some(cached) = self.wal_cache.get(generation, entry.frame_no) {
            return Ok(cached);
        }
        let mut buf = [0u8; PAGE_SIZE];
        self.wal_storage
            .read_at(entry.file_offset + (WAL_FRAME_HEADER_SIZE as u64), &mut buf)?;
        let arc = Arc::new(buf);
        self.wal_cache
            .put(generation, entry.frame_no, Arc::clone(&arc));
        Ok(arc)
    }
}

/// RAII MVCC read snapshot that automatically unregisters from `WalState::readers` on `Drop`.
pub struct WalReadSnapshot {
    snapshot_id: SnapshotId,
    pub read_mark: FrameNo,
    db_pages: u32,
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
}

impl Drop for WalReadSnapshot {
    fn drop(&mut self) {
        self.state.write().unregister_reader(self.snapshot_id);
    }
}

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
            if let Some(cached) = self.wal_cache.get(wal_gen, entry.frame_no) {
                return Ok(cached);
            }
            let mut buf = [0u8; PAGE_SIZE];
            self.wal_storage
                .read_at(entry.file_offset + (WAL_FRAME_HEADER_SIZE as u64), &mut buf)?;
            let arc = Arc::new(buf);
            self.wal_cache
                .put(wal_gen, entry.frame_no, Arc::clone(&arc));
            return Ok(arc);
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
