use std::collections::BTreeMap;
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

    // Step 7: Invalidate journal by zeroing & truncating + sync.
    journal.write_at(0, &zeros)?;
    journal.set_len(0)?;
    journal.sync()?;
    Ok(())
}

/// Inspect `journal` on open and idempotently roll back any valid Hot Journal left by a crash.
///
/// Returns `Ok(true)` if recovery rolled back uncommitted changes, or `Ok(false)` if clean.
pub fn recover_hot_journal(main_db: &dyn Storage, journal: &dyn Storage) -> Result<bool> {
    let jlen = journal.len()?;
    if jlen < JOURNAL_HEADER_SIZE as u64 {
        if jlen > 0 {
            journal.set_len(0)?;
            journal.sync()?;
        }
        return Ok(false);
    }

    let mut hdr = [0u8; JOURNAL_HEADER_SIZE];
    journal.read_at(0, &mut hdr)?;
    let Some((page_count, orig_db_pages)) = decode_journal_header(&hdr) else {
        // Invalid/zeroed/torn header => journal never crossed step 4 (Hot-Journal point).
        journal.set_len(0)?;
        journal.sync()?;
        return Ok(false);
    };

    let expected_len =
        (JOURNAL_HEADER_SIZE as u64) + (page_count as u64) * (JOURNAL_RECORD_SIZE as u64);
    if jlen < expected_len {
        // Truncated journal body => ignore safely.
        journal.set_len(0)?;
        journal.sync()?;
        return Ok(false);
    }

    // Validate ALL records' CRC32 checksums before modifying main `.db` (idempotent recovery).
    let mut verified_pages: Vec<(PageId, PageBuf)> = Vec::with_capacity(page_count as usize);
    let mut offset = JOURNAL_HEADER_SIZE as u64;
    for _ in 0..page_count {
        let mut rec = vec![0u8; JOURNAL_RECORD_SIZE];
        journal.read_at(offset, &mut rec)?;
        offset += JOURNAL_RECORD_SIZE as u64;

        let raw_pid = u32::from_be_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let stored_crc = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let pid = PageId::try_from_u32(raw_pid, "rollback journal record")?;
        let mut page = [0u8; PAGE_SIZE];
        page.copy_from_slice(&rec[8..8 + PAGE_SIZE]);
        if crc32_page(pid, &page) != stored_crc {
            return Err(Error::Corrupt(format!(
                "CRC32 mismatch in rollback journal for {pid}"
            )));
        }
        verified_pages.push((pid, page));
    }

    // Replay original page images back onto main `.db`.
    for (pid, page) in &verified_pages {
        main_db.write_at(pid.file_offset(PAGE_SIZE), page)?;
    }
    main_db.set_len((orig_db_pages as u64) * (PAGE_SIZE as u64))?;
    main_db.sync()?;

    // Cleanly invalidate journal only AFTER main `.db` is synced.
    let zeros = [0u8; JOURNAL_HEADER_SIZE];
    journal.write_at(0, &zeros)?;
    journal.set_len(0)?;
    journal.sync()?;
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
    if &h[0..8] != JOURNAL_MAGIC {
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
