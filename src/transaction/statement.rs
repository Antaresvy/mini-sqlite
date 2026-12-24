use std::collections::BTreeMap;
use std::sync::Arc;

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::pager::{PageReader, PageWriter};
use crate::types::PageId;

/// Snapshot of a transaction's write-set and catalog captured before a single SQL statement begins.
#[derive(Debug, Clone)]
pub struct Savepoint {
    header: DatabaseHeader,
    dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
    catalog: Catalog,
}

/// Self-contained write transaction staging all dirty pages and schema updates in memory.
///
/// Supports nested statement-level rollback via `StatementGuard` (`ABORT` conflict semantics)
/// and clean handoff to either `RollbackJournal` or `WalEngine` on commit.
pub struct WriteTransaction {
    base_header: DatabaseHeader,
    base_reader: Arc<dyn PageReader + Send + Sync>,
    pub header: DatabaseHeader,
    pub dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
    pub catalog: Catalog,
    /// Original pre-transaction page images for existing pages (`pid <= orig_db_pages`)
    /// recorded on FIRST mutation of each page (for Rollback Journal).
    pub original_pages: BTreeMap<PageId, Arc<PageBuf>>,
}

impl WriteTransaction {
    pub fn new(
        base_reader: Arc<dyn PageReader + Send + Sync>,
        catalog: Catalog,
    ) -> Self {
        let header = base_reader.header().clone();
        Self {
            base_header: header.clone(),
            base_reader,
            header,
            dirty_pages: BTreeMap::new(),
            catalog,
            original_pages: BTreeMap::new(),
        }
    }

    pub fn orig_db_pages(&self) -> u32 {
        self.base_header.db_size_pages
    }

    /// Capture a savepoint before executing a SQL statement.
    pub fn savepoint(&self) -> Savepoint {
        Savepoint {
            header: self.header.clone(),
            dirty_pages: self.dirty_pages.clone(),
            catalog: self.catalog.clone(),
        }
    }

    /// Restore the transaction write-set and catalog back to `sp`, discarding partial statement mutations.
    pub fn rollback_to(&mut self, sp: Savepoint) {
        self.header = sp.header;
        self.dirty_pages = sp.dirty_pages;
        self.catalog = sp.catalog;
    }

    /// Produce final dirty page set including updated Page 1 header (with incremented `change_counter`).
    pub fn finalize_dirty_pages(&mut self) -> Result<BTreeMap<PageId, Arc<PageBuf>>> {
        self.header.change_counter = self.header.change_counter.wrapping_add(1);
        self.header.version_valid_for = self.header.change_counter;

        let mut page1 = match self.dirty_pages.get(&PageId::ROOT) {
            Some(p) => **p,
            None => *self.read_page(PageId::ROOT)?,
        };
        if !self.original_pages.contains_key(&PageId::ROOT) && self.orig_db_pages() >= 1 {
            let orig = self.base_reader.read_page(PageId::ROOT)?;
            self.original_pages.insert(PageId::ROOT, orig);
        }
        self.header.encode(&mut page1[..HEADER_SIZE])?;
        self.dirty_pages.insert(PageId::ROOT, Arc::new(page1));
        Ok(self.dirty_pages.clone())
    }
}

impl PageReader for WriteTransaction {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds tx page count {}",
                self.header.db_size_pages
            )));
        }
        if let Some(dirty) = self.dirty_pages.get(&id) {
            return Ok(Arc::clone(dirty));
        }
        self.base_reader.read_page(id)
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

impl PageWriter for WriteTransaction {
    fn write_page(&mut self, id: PageId, mut page: PageBuf) -> Result<()> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "cannot write {id} beyond tx page count {}",
                self.header.db_size_pages
            )));
        }
        // Record the pre-transaction original image ONCE per existing page for Rollback Journal.
        if id.get() <= self.base_header.db_size_pages && !self.original_pages.contains_key(&id) {
            let orig = self.base_reader.read_page(id)?;
            self.original_pages.insert(id, orig);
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
        let pid = PageId::new(next).unwrap();
        self.header.db_size_pages = next;
        self.dirty_pages.insert(pid, Arc::new([0u8; PAGE_SIZE]));
        Ok(pid)
    }

    fn set_page_count(&mut self, count: u32) {
        self.header.db_size_pages = count;
        self.dirty_pages.retain(|pid, _| pid.get() <= count);
    }

    fn header_mut(&mut self) -> &mut DatabaseHeader {
        &mut self.header
    }
}

/// RAII guard enforcing statement-level atomicity (`ABORT` conflict resolution).
///
/// If a multi-row `INSERT` or `UPDATE` fails mid-way (e.g. duplicate primary key),
/// dropping `StatementGuard` without calling `commit()` automatically rolls back
/// ONLY that statement's changes while keeping prior statements in the same transaction!
pub struct StatementGuard<'tx> {
    tx: &'tx mut WriteTransaction,
    savepoint: Option<Savepoint>,
    committed: bool,
}

impl<'tx> StatementGuard<'tx> {
    pub fn begin(tx: &'tx mut WriteTransaction) -> Self {
        let savepoint = tx.savepoint();
        Self {
            tx,
            savepoint: Some(savepoint),
            committed: false,
        }
    }

    pub fn tx(&self) -> &WriteTransaction {
        self.tx
    }

    pub fn tx_mut(&mut self) -> &mut WriteTransaction {
        self.tx
    }

    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for StatementGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(sp) = self.savepoint.take()
        {
            self.tx.rollback_to(sp);
        }
    }
}
