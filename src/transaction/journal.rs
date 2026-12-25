use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crc32fast::Hasher;

use crate::error::{Error, Result};
use crate::storage::io::{PAGE_SIZE, PageBuf, Storage};
use crate::types::PageId;

/// 24-byte header at offset 0 of `-mini-journal`.
pub const JOURNAL_MAGIC: &[u8; 8] = b"MSJRN001";
pub const JOURNAL_HEADER_SIZE: usize = 24;
/// Each record = `page_id: u32 BE` + `crc32: u32 BE` + `4096B original page`.
pub const JOURNAL_RECORD_SIZE: usize = 8 + PAGE_SIZE;

/// 11-step durable Rollback Journal commit & idempotent crash recovery engine.
///
/// Protocol order:
/// 1. Write zeroed header + all original pre-transaction page records (`page_id`, `crc32`, `bytes`).
/// 2. `journal.sync()` (persists all backup images).
/// 3. Write valid `JOURNAL_MAGIC` header + `page_count` + `orig_db_pages` + header CRC32.
/// 4. `journal.sync()` (Hot-Journal commit point).
/// 5. Write modified dirty pages to main `.db` and truncate if database shrank.
/// 6. `main_db.sync()` (ensures new main DB state is durable).
/// 7. Zero out journal header & truncate to 0 + `journal.sync()` (invalidates journal cleanly).
pub fn commit_with_rollback_journal(
    main_db: &dyn Storage,
    journal: &dyn Storage,
    orig_db_pages: u32,
    original_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    new_db_pages: u32,
) -> Result<()> {
    commit_with_rollback_journal_staged(
        main_db,
        journal,
        orig_db_pages,
        original_pages,
        dirty_pages,
        new_db_pages,
    )
    .map_err(RollbackCommitFailure::into_error)
}

/// Distinguish failures where a newly prepared journal can still be safely
/// recovered from failures where durable invalidation is not known.
#[derive(Debug)]
pub(crate) enum RollbackCommitFailure {
    BeforeInvalidation(Error),
    RequiresRecovery(Error),
}

impl RollbackCommitFailure {
    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::BeforeInvalidation(error) | Self::RequiresRecovery(error) => error,
        }
    }
}

impl From<Error> for RollbackCommitFailure {
    fn from(error: Error) -> Self {
        Self::BeforeInvalidation(error)
    }
}

pub(crate) fn commit_with_rollback_journal_staged(
    main_db: &dyn Storage,
    journal: &dyn Storage,
    orig_db_pages: u32,
    original_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    new_db_pages: u32,
) -> std::result::Result<(), RollbackCommitFailure> {
    // Never overwrite previous recovery evidence. A Ready database should
    // have a durably empty journal from open/recovery or the previous commit.
    if journal
        .len()
        .map_err(RollbackCommitFailure::RequiresRecovery)?
        != 0
    {
        return Err(RollbackCommitFailure::RequiresRecovery(Error::Transaction(
            "rollback journal is not empty; recovery required before commit".into(),
        )));
    }
    // Step 1: Write placeholder zeroed header (not yet hot) + all original page records.
    journal.set_len(0)?;
    let zeros = [0u8; JOURNAL_HEADER_SIZE];
    journal.write_at(0, &zeros)?;

    let mut offset = JOURNAL_HEADER_SIZE as u64;
    let mut written_records = 0u32;
    for (&pid, orig_buf) in original_pages {
        if pid.get() > orig_db_pages {
            continue;
        }
        let mut rec = vec![0u8; JOURNAL_RECORD_SIZE];
        rec[0..4].copy_from_slice(&pid.get().to_be_bytes());
        let crc = crc32_page(pid, orig_buf);
        rec[4..8].copy_from_slice(&crc.to_be_bytes());
        rec[8..8 + PAGE_SIZE].copy_from_slice(orig_buf.as_ref());
        journal.write_at(offset, &rec)?;
        offset += JOURNAL_RECORD_SIZE as u64;
        written_records += 1;
    }

    // Step 2: Sync backup records BEFORE marking journal magic valid.
    journal.sync()?;

    // Step 3: Write valid magic header (makes journal "hot" and recoverable).
    let hdr = encode_journal_header(written_records, orig_db_pages);
    journal.write_at(0, &hdr)?;

    // Step 4: Sync valid header — from this moment onward, any crash restores `orig_db_pages`!
    journal.sync()?;

    // Step 5: Write dirty pages into main `.db` and adjust file length.
    for (&pid, page_buf) in dirty_pages {
        if pid.get() <= new_db_pages {
            main_db.write_at(pid.file_offset(PAGE_SIZE), page_buf.as_ref())?;
        }
    }
    main_db.set_len((new_db_pages as u64) * (PAGE_SIZE as u64))?;

    // Step 6: Sync main `.db` so new state is durable BEFORE invalidating journal.
    main_db.sync()?;

    // Step 7: Invalidate the journal only after the new main image is durable.
    // If any invalidation operation fails, volatile header/length can appear
    // clear while the old HOT journal is still durable. Do not run online
    // recovery on that ambiguous view or allow another transaction.
    invalidate_journal(journal).map_err(RollbackCommitFailure::RequiresRecovery)?;
    Ok(())
}

fn invalidate_journal(journal: &dyn Storage) -> Result<()> {
    journal.write_at(0, &[0u8; JOURNAL_HEADER_SIZE])?;
    journal.set_len(0)?;
    journal.sync()
}

/// Inspect `journal` on open and idempotently roll back any valid Hot Journal left by a crash.
///
/// Returns `Ok(true)` if recovery rolled back uncommitted changes, or `Ok(false)` if clean.
pub fn recover_hot_journal(main_db: &dyn Storage, journal: &dyn Storage) -> Result<bool> {
    let jlen = journal.len()?;
    if jlen < JOURNAL_HEADER_SIZE as u64 {
        // Supported interrupted first-header case. There is no complete HOT
        // header to validate; a short initial journal never authorizes main
        // writes in this protocol. External truncation below header size is
        // not detectable by the format (the legacy short-header test relies
        // on this startup recovery policy).
        if jlen > 0 {
            journal.set_len(0)?;
        }
        // Even a zero *volatile* length must be synced before accepting a
        // new Ready handle: failed final invalidation may have left an old
        // HOT image on durable storage.
        journal.sync()?;
        return Ok(false);
    }

    let mut hdr = [0u8; JOURNAL_HEADER_SIZE];
    journal.read_at(0, &mut hdr)?;
    if hdr == [0u8; JOURNAL_HEADER_SIZE] {
        // A zero placeholder was never hot, or was invalidated after
        // syncing main. In either case establish durable emptiness.
        journal.set_len(0)?;
        journal.sync()?;
        return Ok(false);
    }
    let (page_count, orig_db_pages) = decode_journal_header(&hdr).ok_or_else(|| {
        Error::Corrupt("ambiguous nonzero rollback journal header; preserving journal".into())
    })?;

    let expected_len =
        (JOURNAL_HEADER_SIZE as u64) + (page_count as u64) * (JOURNAL_RECORD_SIZE as u64);
    if jlen != expected_len || orig_db_pages == 0 || page_count > orig_db_pages {
        // A valid HOT header proves main writes may already have occurred.
        // Missing records (or impossible metadata) are not a cold journal.
        return Err(Error::Corrupt(format!(
            "inconsistent HOT rollback journal: length {jlen}, expected {expected_len}, records {page_count}, original pages {orig_db_pages}; preserving journal"
        )));
    }

    // Validate ALL records' CRC32 checksums before modifying main `.db` (idempotent recovery).
    let mut verified_pages: Vec<(PageId, PageBuf)> = Vec::with_capacity(page_count as usize);
    let mut seen = BTreeSet::new();
    let mut offset = JOURNAL_HEADER_SIZE as u64;
    for _ in 0..page_count {
        let mut rec = vec![0u8; JOURNAL_RECORD_SIZE];
        journal.read_at(offset, &mut rec)?;
        offset += JOURNAL_RECORD_SIZE as u64;

        let raw_pid = u32::from_be_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let stored_crc = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let pid = PageId::try_from_u32(raw_pid, "rollback journal record")?;
        if pid.get() > orig_db_pages || !seen.insert(pid) {
            return Err(Error::Corrupt(format!(
                "invalid or duplicate rollback journal page {pid}; preserving journal"
            )));
        }
        let mut page = [0u8; PAGE_SIZE];
        page.copy_from_slice(&rec[8..8 + PAGE_SIZE]);
        if crc32_page(pid, &page) != stored_crc {
            return Err(Error::Corrupt(format!(
                "CRC32 mismatch in rollback journal for {pid}"
            )));
        }
        verified_pages.push((pid, page));
    }

    // Never synthesize missing original pages by extending with zeroes.
    // Any incomplete physical suffix must be represented in the backup.
    let physical_pages = main_db.len()? / PAGE_SIZE as u64;
    if physical_pages < u64::from(orig_db_pages) {
        let covered = seen
            .iter()
            .filter(|pid| u64::from(pid.get()) > physical_pages)
            .count();
        let missing = u64::from(orig_db_pages) - physical_pages;
        if covered as u64 != missing {
            return Err(Error::Corrupt(
                "HOT rollback journal does not cover missing original main pages; preserving journal".into()
            ));
        }
    }

    // Replay original page images back onto main `.db`.
    for (pid, page) in &verified_pages {
        main_db.write_at(pid.file_offset(PAGE_SIZE), page)?;
    }
    main_db.set_len((orig_db_pages as u64) * (PAGE_SIZE as u64))?;
    main_db.sync()?;

    // Cleanly invalidate journal only AFTER main `.db` is synced.
    invalidate_journal(journal)?;
    Ok(true)
}

fn encode_journal_header(page_count: u32, orig_db_pages: u32) -> [u8; JOURNAL_HEADER_SIZE] {
    let mut h = [0u8; JOURNAL_HEADER_SIZE];
    h[0..8].copy_from_slice(JOURNAL_MAGIC);
    h[8..12].copy_from_slice(&page_count.to_be_bytes());
    h[12..16].copy_from_slice(&orig_db_pages.to_be_bytes());
    let mut hasher = Hasher::new();
    hasher.update(&h[0..16]);
    h[16..20].copy_from_slice(&hasher.finalize().to_be_bytes());
    h[20..24].fill(0);
    h
}

fn decode_journal_header(h: &[u8; JOURNAL_HEADER_SIZE]) -> Option<(u32, u32)> {
    if &h[0..8] != JOURNAL_MAGIC || h[20..24] != [0; 4] {
        return None;
    }
    let stored_crc = u32::from_be_bytes([h[16], h[17], h[18], h[19]]);
    let mut hasher = Hasher::new();
    hasher.update(&h[0..16]);
    if hasher.finalize() != stored_crc {
        return None;
    }
    let page_count = u32::from_be_bytes([h[8], h[9], h[10], h[11]]);
    let orig_db_pages = u32::from_be_bytes([h[12], h[13], h[14], h[15]]);
    Some((page_count, orig_db_pages))
}

fn crc32_page(pid: PageId, page: &PageBuf) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(&pid.get().to_be_bytes());
    hasher.update(page);
    hasher.finalize()
}
