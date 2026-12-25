use std::collections::BTreeMap;

use crate::transaction::wal::index::WalIndex;
use crate::transaction::wal::snapshot::SnapshotRegistry;
use crate::types::PageId;

pub use crate::transaction::wal::index::{FrameEntry, FrameNo};
pub use crate::transaction::wal::snapshot::SnapshotId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMode {
    /// Writes back as many committed frames as safely allowed by active readers without blocking them.
    Passive,
    /// Writes back all committed frames and resets/truncates `-mini-wal` when no readers remain.
    Truncate,
}

/// Result matching SQLite's `PRAGMA wal_checkpoint` tuple `(busy, total_log_frames, checkpointed_frames)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointResult {
    pub busy: bool,
    pub log_frames: u64,
    pub checkpointed_frames: u64,
}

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

impl WalState {
    pub fn new(initial_db_pages: u32) -> Self {
        let mut commit_db_pages = BTreeMap::new();
        commit_db_pages.insert(0, initial_db_pages);
        Self {
            generation: 1,
            salt1: 0x51A1_0001,
            salt2: 0xCAFE_1001,
            last_crc: 0,
            committed_frame: 0,
            committed_version: 0,
            checkpointed_frame: 0,
            db_pages_at_commit: initial_db_pages,
            commit_db_pages,
            index: WalIndex::new(),
            readers: SnapshotRegistry::new(),
        }
    }

    /// Atomically capture `read_mark = committed_frame` and register the active reader.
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

    /// Locate the latest frame entry for `page_id` visible to snapshot `read_mark` (`frame_no <= read_mark`).
    pub fn lookup_frame(&self, page_id: PageId, read_mark: FrameNo) -> Option<(u64, FrameEntry)> {
        self.index
            .lookup(page_id, read_mark)
            .map(|entry| (self.generation, entry))
    }

    /// Safe upper bound of frames that Checkpoint may write back to main `.db`
    /// without destroying older page images still required by active readers.
    pub fn checkpoint_safe_limit(&self) -> FrameNo {
        self.readers.min_read_mark().unwrap_or(self.committed_frame)
    }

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
}
