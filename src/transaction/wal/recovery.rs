use crate::error::{Error, Result};
use crate::storage::io::Storage;
use crate::transaction::wal::format::{
    WAL_FRAME_HEADER_SIZE, WAL_FRAME_SIZE, WAL_HEADER_SIZE, WalFrameHeader, WalHeader, frame_offset,
};
use crate::transaction::wal::state::{FrameEntry, WalState};
use crate::types::PageId;

/// Recover a `WalState` by scanning `-mini-wal`, validating cumulative CRC32 and salts,
/// committing only frame prefixes ending at `db_pages_on_commit > 0`, and truncating any
/// validated uncommitted frames or incomplete trailing bytes. Any malformed
/// *complete* frame (or full invalid header) is ambiguous: it may belong to a
/// previously confirmed commit. Fail closed and preserve the original log.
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
