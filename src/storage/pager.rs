use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::storage::cache::{MainDbCache, WalFrameCache};
use crate::storage::io::{PAGE_SIZE, PageBuf, Storage};
use crate::types::PageId;

pub const DEFAULT_CACHE_PAGES: usize = 512;

/// Unified read interface consumed by B-Trees, Overflow chains, and Schema readers.
///
/// By coding all storage structures against `PageReader`, the exact same B-Tree cursor
/// runs seamlessly on a direct read-only `Pager`, an MVCC `ReadTransaction` snapshot,
/// or a `WriteTransaction` reading its own uncommitted `dirty_pages`.
pub trait PageReader {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>>;
    fn page_count(&self) -> u32;
    fn header(&self) -> &DatabaseHeader;
}

/// Unified page mutation boundary ensuring all page writes stay inside a transaction's
/// private write-set until committed through the active journal/WAL protocol.
pub trait PageWriter: PageReader {
    fn write_page(&mut self, id: PageId, page: PageBuf) -> Result<()>;
    fn extend_new_page(&mut self) -> Result<PageId>;
    fn set_page_count(&mut self, count: u32);
    fn header_mut(&mut self) -> &mut DatabaseHeader;
}

/// Low-level page manager coordinating `Storage` and version-safe clean page caches.
pub struct Pager {
    storage: Arc<dyn Storage>,
    main_cache: MainDbCache,
    wal_cache: WalFrameCache,
    header: DatabaseHeader,
}

impl Pager {
    /// Open an existing SQLite database or initialize a fresh empty Page 1 if storage is empty.
    pub fn open(storage: Arc<dyn Storage>) -> Result<Self> {
        let file_len = storage.len()?;
        let main_cache = MainDbCache::new(DEFAULT_CACHE_PAGES);
        let wal_cache = WalFrameCache::new(DEFAULT_CACHE_PAGES);

        if file_len == 0 {
            let mut page1 = [0u8; PAGE_SIZE];
            let header = DatabaseHeader::new_default(1);
            header.encode(&mut page1[..HEADER_SIZE])?;
            // Initialize an empty Table Leaf B-Tree header at offset 100 on Page 1 (`sqlite_schema`).
            page1[100] = 0x0D; // Table B-Tree Leaf
            page1[101..103].copy_from_slice(&0u16.to_be_bytes()); // first freeblock = 0
            page1[103..105].copy_from_slice(&0u16.to_be_bytes()); // cell count = 0
            page1[105..107].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes()); // cell content start = 4096
            page1[107] = 0; // fragmented free bytes = 0

            storage.write_at(0, &page1)?;
            storage.sync()?;
            main_cache.put_clean(PageId::ROOT, Arc::new(page1));

            return Ok(Self {
                storage,
                main_cache,
                wal_cache,
                header,
            });
        }

        if file_len < HEADER_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "file size {file_len} is smaller than 100-byte SQLite header"
            )));
        }
        if file_len % (PAGE_SIZE as u64) != 0 {
            return Err(Error::Corrupt(format!(
                "file size {file_len} is not a multiple of {PAGE_SIZE}-byte page size"
            )));
        }

        let mut page1 = [0u8; PAGE_SIZE];
        storage.read_at(0, &mut page1)?;
        let mut header = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
        let physical_pages = u32::try_from(file_len / PAGE_SIZE as u64)
            .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
        // An absent or stale in-header size is not authoritative. SQLite
        // derives the size from physical length in either case.
        if !header.has_valid_db_size() {
            header.db_size_pages = physical_pages;
        } else if header.db_size_pages > physical_pages {
            return Err(Error::Corrupt(format!(
                "header declares {} pages, but file only holds {} pages",
                header.db_size_pages, physical_pages
            )));
        }

        main_cache.put_clean(PageId::ROOT, Arc::new(page1));
        Ok(Self {
            storage,
            main_cache,
            wal_cache,
            header,
        })
    }

    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    pub fn main_cache(&self) -> &MainDbCache {
        &self.main_cache
    }

    pub fn wal_cache(&self) -> &WalFrameCache {
        &self.wal_cache
    }

    pub fn reload_header_from_main(&mut self) -> Result<()> {
        let len = self.storage.len()?;
        if len < PAGE_SIZE as u64 {
            return Err(Error::Corrupt("main database missing Page 1".into()));
        }
        let mut page1 = [0u8; PAGE_SIZE];
        self.storage.read_at(0, &mut page1)?;
        let mut hdr = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
        if len % PAGE_SIZE as u64 != 0 {
            return Err(Error::Corrupt(format!(
                "file size {len} is not a multiple of {PAGE_SIZE}-byte page size"
            )));
        }
        let phys = u32::try_from(len / PAGE_SIZE as u64)
            .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
        if !hdr.has_valid_db_size() {
            hdr.db_size_pages = phys;
        } else if hdr.db_size_pages > phys {
            return Err(Error::Corrupt(format!(
                "header declares {} pages, but file only holds {} pages",
                hdr.db_size_pages, phys
            )));
        }
        self.header = hdr;
        self.main_cache.clear();
        self.main_cache.put_clean(PageId::ROOT, Arc::new(page1));
        Ok(())
    }

    pub fn set_committed_header(&mut self, header: DatabaseHeader) {
        self.header = header;
    }

    /// Read a clean page directly from `MainDbCache` or underlying main `Storage`
    /// given an explicit `max_pages` bound.
    pub fn read_main_page_bounded(&self, id: PageId, max_pages: u32) -> Result<Arc<PageBuf>> {
        if id.get() > max_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds database page count {max_pages}"
            )));
        }
        if let Some(cached) = self.main_cache.get(id) {
            return Ok(cached);
        }
        let mut buf = [0u8; PAGE_SIZE];
        self.storage.read_at(id.file_offset(PAGE_SIZE), &mut buf)?;
        let arc = Arc::new(buf);
        self.main_cache.put_clean(id, Arc::clone(&arc));
        Ok(arc)
    }
}

impl PageReader for Pager {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        self.read_main_page_bounded(id, self.header.db_size_pages)
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

/// Lightweight write-set transaction staging dirty pages in memory before flushing.
///
/// Introduced in Chapter 3 so early B-Tree and CRUD chapters already isolate uncommitted
/// writes inside a transaction write-set rather than mutating or evicting from `MainDbCache`.
/// Chapters 20–23 extend this exact boundary with Savepoints, Rollback Journal, and WAL.
pub struct InMemoryWriteTx<'p> {
    pager: &'p mut Pager,
    header: DatabaseHeader,
    dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
}

impl<'p> InMemoryWriteTx<'p> {
    pub fn begin(pager: &'p mut Pager) -> Self {
        let header = pager.header().clone();
        Self {
            pager,
            header,
            dirty_pages: BTreeMap::new(),
        }
    }

    pub fn dirty_pages(&self) -> &BTreeMap<PageId, Arc<PageBuf>> {
        &self.dirty_pages
    }

    /// Flush buffered dirty pages to `Pager`'s storage and update `MainDbCache`.
    pub fn commit_in_place(mut self) -> Result<()> {
        self.header.change_counter = self.header.change_counter.wrapping_add(1);
        self.header.version_valid_for = self.header.change_counter;

        let mut page1 = match self.dirty_pages.get(&PageId::ROOT) {
            Some(p) => **p,
            None => *self.pager.read_page(PageId::ROOT)?,
        };
        self.header.encode(&mut page1[..HEADER_SIZE])?;
        self.dirty_pages.insert(PageId::ROOT, Arc::new(page1));

        for (&pid, page) in &self.dirty_pages {
            if pid.get() <= self.header.db_size_pages {
                self.pager
                    .storage()
                    .write_at(pid.file_offset(PAGE_SIZE), page.as_ref())?;
            }
        }
        let target_len = (self.header.db_size_pages as u64) * (PAGE_SIZE as u64);
        self.pager.storage().set_len(target_len)?;
        self.pager.storage().sync()?;

        for (pid, page) in self.dirty_pages {
            if pid.get() <= self.header.db_size_pages {
                self.pager.main_cache().put_clean(pid, page);
            } else {
                self.pager.main_cache().invalidate(pid);
            }
        }
        self.pager.set_committed_header(self.header);
        Ok(())
    }

    /// Explicitly discard all uncommitted page mutations without touching main storage.
    pub fn rollback(self) {
        drop(self);
    }
}

impl PageReader for InMemoryWriteTx<'_> {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds transaction page count {}",
                self.header.db_size_pages
            )));
        }
        if let Some(dirty) = self.dirty_pages.get(&id) {
            return Ok(Arc::clone(dirty));
        }
        self.pager
            .read_main_page_bounded(id, self.pager.page_count())
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

impl PageWriter for InMemoryWriteTx<'_> {
    fn write_page(&mut self, id: PageId, mut page: PageBuf) -> Result<()> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "cannot write {id} beyond current page count {}",
                self.header.db_size_pages
            )));
        }
        if id.is_root_page() {
            self.header.encode(&mut page[..HEADER_SIZE])?;
        }
        self.dirty_pages.insert(id, Arc::new(page));
        Ok(())
    }

    fn extend_new_page(&mut self) -> Result<PageId> {
        let next = self
            .header
            .db_size_pages
            .checked_add(1)
            .ok_or_else(|| Error::Execution("database page count overflow".into()))?;
        let id = PageId::new(next).unwrap();
        self.header.db_size_pages = next;
        self.dirty_pages.insert(id, Arc::new([0u8; PAGE_SIZE]));
        Ok(id)
    }

    fn set_page_count(&mut self, count: u32) {
        self.header.db_size_pages = count;
        self.dirty_pages.retain(|pid, _| pid.get() <= count);
    }

    fn header_mut(&mut self) -> &mut DatabaseHeader {
        &mut self.header
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::io::FaultInjectionStorage;

    #[test]
    fn pager_clean_cache_never_leaks_uncommitted_dirty_pages() {
        let fault = Arc::new(FaultInjectionStorage::new());
        let mut pager = Pager::open(fault.clone()).unwrap();
        assert_eq!(pager.page_count(), 1);

        // Start a write transaction, allocate 20 pages, modify Page 1, then drop/rollback.
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            for _ in 0..20 {
                let pid = tx.extend_new_page().unwrap();
                let mut buf = [0xABu8; PAGE_SIZE];
                buf[0] = 0x0D;
                tx.write_page(pid, buf).unwrap();
            }
            assert_eq!(tx.page_count(), 21);
            tx.rollback();
        }

        // Underlying storage and Pager clean cache must remain completely untouched at 1 page!
        assert_eq!(pager.page_count(), 1);
        assert_eq!(fault.durable_bytes().len(), PAGE_SIZE);
    }
}
