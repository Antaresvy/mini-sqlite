use std::collections::BTreeMap;

use crate::types::PageId;

pub type FrameNo = u64;

#[derive(Debug, Clone, Copy)]
pub struct FrameEntry {
    pub frame_no: FrameNo,
    pub file_offset: u64,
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

    pub fn clear(&mut self) {
        self.pages.clear();
    }
}
