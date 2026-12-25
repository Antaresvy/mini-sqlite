use std::collections::BTreeMap;

use crate::transaction::wal::index::FrameNo;

pub type SnapshotId = u64;

/// Active reader Snapshot Registry guaranteeing Checkpoint never overwrites
/// main-DB base pages still needed by any live `ReadTransaction`.
#[derive(Debug)]
pub struct SnapshotRegistry {
    readers: BTreeMap<SnapshotId, FrameNo>,
    next_id: SnapshotId,
}

impl SnapshotRegistry {
    pub fn new() -> Self {
        Self {
            readers: BTreeMap::new(),
            next_id: 1,
        }
    }

    pub fn register(&mut self, read_mark: FrameNo) -> SnapshotId {
        let id = self.next_id;
        self.next_id += 1;
        self.readers.insert(id, read_mark);
        id
    }

    pub fn unregister(&mut self, id: SnapshotId) {
        self.readers.remove(&id);
    }

    pub fn min_read_mark(&self) -> Option<FrameNo> {
        self.readers.values().copied().min()
    }

    pub fn is_empty(&self) -> bool {
        self.readers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.readers.len()
    }
}

impl Default for SnapshotRegistry {
    fn default() -> Self {
        Self::new()
    }
}
