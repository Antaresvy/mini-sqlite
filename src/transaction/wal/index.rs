use std::collections::BTreeMap;

use crate::transaction::wal::format::WalFrameHeader;
use crate::types::PageId;

pub type FrameNo = u64;

#[derive(Debug, Clone, Copy)]
pub struct FrameEntry {
    pub frame_no: FrameNo,
    pub file_offset: u64,
    /// Previously validated frame metadata, including cumulative CRC and salts.
    /// It is retained even after recovery so a later disk read cannot silently
    /// substitute a different page, commit marker, or self-consistent CRC.
    pub header: WalFrameHeader,
    /// Cumulative CRC of the preceding frame (0 for the first frame).
    pub previous_crc: u32,
}

/// Multi-version in-memory WAL frame index mapping `PageId -> ascending Vec<FrameEntry>`.
#[derive(Debug, Default)]
pub struct WalIndex {
    pages: BTreeMap<PageId, Vec<FrameEntry>>,
}

impl WalIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, page_id: PageId, entry: FrameEntry) {
        self.pages.entry(page_id).or_default().push(entry);
    }

    /// Locate the latest frame for `page_id` with `frame_no <= read_mark`.
    pub fn lookup(&self, page_id: PageId, read_mark: FrameNo) -> Option<FrameEntry> {
        let entries = self.pages.get(&page_id)?;
        let pos = entries.partition_point(|e| e.frame_no <= read_mark);
        if pos == 0 {
            None
        } else {
            Some(entries[pos - 1])
        }
    }

    /// Collect the latest frame per page in `(after_frame ..= up_to_frame]` for Checkpoint writeback.
    pub fn latest_frames_in_range(
        &self,
        after_frame: FrameNo,
        up_to_frame: FrameNo,
    ) -> BTreeMap<PageId, FrameEntry> {
        let mut out = BTreeMap::new();
        for (&pid, entries) in &self.pages {
            let pos = entries.partition_point(|e| e.frame_no <= up_to_frame);
            if pos > 0 {
                let entry = entries[pos - 1];
                if entry.frame_no > after_frame {
                    out.insert(pid, entry);
                }
            }
        }
        out
    }

    /// Enumerate the complete committed history, including superseded versions.
    /// Checkpoint and append must verify these before destroying/reusing the WAL.
    pub fn entries_through(&self, mark: FrameNo) -> Vec<FrameEntry> {
        let mut out: Vec<_> = self
            .pages
            .values()
            .flat_map(|entries| entries.iter().take_while(|e| e.frame_no <= mark).copied())
            .collect();
        out.sort_unstable_by_key(|e| e.frame_no);
        out
    }

    /// Every page in a missing suffix must have a committed WAL version.
    /// Iterate actual index keys, not an untrusted on-disk page count.
    pub fn covers_range(&self, first: PageId, last: PageId, read_mark: FrameNo) -> bool {
        if first > last {
            return true;
        }
        let expected = u64::from(last.get()) - u64::from(first.get()) + 1;
        let covered = self
            .pages
            .range(first..=last)
            .filter(|(_, entries)| entries.first().is_some_and(|e| e.frame_no <= read_mark))
            .count();
        covered as u64 == expected
    }

    pub fn clear(&mut self) {
        self.pages.clear();
    }
}
