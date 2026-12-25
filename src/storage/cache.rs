use std::num::NonZeroUsize;
use std::sync::Arc;

use lru::LruCache;
use parking_lot::Mutex;

use crate::storage::io::PageBuf;
use crate::types::PageId;

/// Cache of clean, committed pages residing in the main `.db` file.
///
/// Invariant: Never holds uncommitted dirty pages. Eviction from `MainDbCache`
/// never performs disk writes and can never violate transaction atomicity.
pub struct MainDbCache {
    inner: Mutex<LruCache<PageId, Arc<PageBuf>>>,
}

impl MainDbCache {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(16)).unwrap();
        Self {
            inner: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn get(&self, id: PageId) -> Option<Arc<PageBuf>> {
        self.inner.lock().get(&id).cloned()
    }

    pub fn put_clean(&self, id: PageId, page: Arc<PageBuf>) {
        self.inner.lock().put(id, page);
    }

    pub fn invalidate(&self, id: PageId) {
        self.inner.lock().pop(&id);
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

/// Version-aware cache of committed WAL frame pages indexed by `(wal_generation, frame_no)`.
///
/// Because a WAL frame within a given `generation` is immutable once written,
/// concurrent MVCC readers at different `read_mark` snapshots can safely share
/// `WalFrameCache` without ever seeing each other's wrong page version.
pub struct WalFrameCache {
    inner: Mutex<LruCache<(u64, u64), Arc<PageBuf>>>,
}

impl WalFrameCache {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(16)).unwrap();
        Self {
            inner: Mutex::new(LruCache::new(cap)),
        }
    }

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
