use crate::error::Result;
use crate::storage::io::Storage;
use crate::transaction::wal::format::{
    WAL_FRAME_HEADER_SIZE, WAL_FRAME_SIZE, WAL_HEADER_SIZE, WalFrameHeader, WalHeader,
    frame_offset,
};
use crate::transaction::wal::state::{FrameEntry, WalState};
use crate::types::PageId;

/// Recover a `WalState` by scanning `-mini-wal`, validating cumulative CRC32 and salts,
/// committing only frame prefixes ending at `db_pages_on_commit > 0`, and truncating any
/// uncommitted or torn trailing bytes.
pub fn recover_wal_into_state(wal_storage: &dyn Storage, state: &mut WalState) -> Result<()> {
    let wal_len = wal_storage.len()?;
    if wal_len < WAL_HEADER_SIZE as u64 {
        if wal_len > 0 {
            wal_storage.set_len(0)?;
            wal_storage.sync()?;
        }
        return Ok(());
    }

    let mut hbuf = [0u8; WAL_HEADER_SIZE];
    wal_storage.read_at(0, &mut hbuf)?;
    let Some(wh) = WalHeader::decode(&hbuf) else {
        wal_storage.set_len(0)?;
        wal_storage.sync()?;
        return Ok(());
    };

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
        let Ok(fhdr) = WalFrameHeader::decode(&fhdr_arr) else {
            break;
        };
        if fhdr.salt1 != wh.salt1 || fhdr.salt2 != wh.salt2 {
            break;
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
            break;
        }
        prev_crc = expected_crc;
        pending.push((
            fhdr.page_id,
            FrameEntry {
                frame_no: fno,
                file_offset: off,
            },
            fhdr.db_pages_on_commit,
        ));

        if fhdr.db_pages_on_commit > 0 {
            let new_pages = fhdr.db_pages_on_commit;
            for (pid, entry, _) in pending.drain(..) {
                state.index.entry(pid).or_default().push(entry);
            }
            state.committed_frame = fno;
            state.last_crc = prev_crc;
            state.db_pages_at_commit = new_pages;
            state.commit_db_pages.insert(fno, new_pages);
            valid_tail_frames = fno;
        }
    }

    let valid_len = (WAL_HEADER_SIZE as u64) + valid_tail_frames * (WAL_FRAME_SIZE as u64);
    if wal_len > valid_len {
        wal_storage.set_len(valid_len)?;
        wal_storage.sync()?;
    }
    Ok(())
}
