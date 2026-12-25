use crate::error::{Error, Result};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::types::PageId;

/// SQLite B-Tree page type tag stored at byte 0 (or byte 100 on Page 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtreePageType {
    IndexInterior = 0x02,
    TableInterior = 0x05,
    IndexLeaf = 0x0A,
    TableLeaf = 0x0D,
}

impl BtreePageType {
    pub fn from_byte(b: u8) -> Result<Self> {
        match b {
            0x02 => Ok(Self::IndexInterior),
            0x05 => Ok(Self::TableInterior),
            0x0A => Ok(Self::IndexLeaf),
            0x0D => Ok(Self::TableLeaf),
            other => Err(Error::Corrupt(format!(
                "unknown B-Tree page type flag {other:#04x}"
            ))),
        }
    }

    #[inline]
    pub const fn is_leaf(self) -> bool {
        matches!(self, Self::TableLeaf | Self::IndexLeaf)
    }

    #[inline]
    pub const fn is_interior(self) -> bool {
        !self.is_leaf()
    }

    #[inline]
    pub const fn is_table(self) -> bool {
        matches!(self, Self::TableLeaf | Self::TableInterior)
    }

    #[inline]
    pub const fn is_index(self) -> bool {
        matches!(self, Self::IndexLeaf | Self::IndexInterior)
    }

    #[inline]
    pub const fn header_size(self) -> usize {
        if self.is_leaf() { 8 } else { 12 }
    }
}

/// Validated zero-copy read view over a 4096-byte SQLite B-Tree slotted page.
#[derive(Debug, Clone, Copy)]
pub struct SlottedPageRef<'a> {
    page_id: PageId,
    buf: &'a PageBuf,
    base: usize,
    page_type: BtreePageType,
    first_freeblock: u16,
    cell_count: u16,
    cell_content_area: usize,
    fragmented_free_bytes: u8,
    right_most_child: Option<PageId>,
}

impl<'a> SlottedPageRef<'a> {
    pub fn parse(page_id: PageId, buf: &'a PageBuf) -> Result<Self> {
        let base = page_id.btree_header_offset();
        let page_type = BtreePageType::from_byte(buf[base])?;
        let first_freeblock = u16::from_be_bytes([buf[base + 1], buf[base + 2]]);
        let cell_count = u16::from_be_bytes([buf[base + 3], buf[base + 4]]);
        let raw_content = u16::from_be_bytes([buf[base + 5], buf[base + 6]]);
        let cell_content_area = if raw_content == 0 {
            65536
        } else {
            raw_content as usize
        };
        let fragmented_free_bytes = buf[base + 7];

        let right_most_child = if page_type.is_interior() {
            let raw_child =
                u32::from_be_bytes([buf[base + 8], buf[base + 9], buf[base + 10], buf[base + 11]]);
            Some(PageId::try_from_u32(
                raw_child,
                "B-Tree interior right_most_child",
            )?)
        } else {
            None
        };

        let ptr_array_start = base + page_type.header_size();
        let ptr_array_end = ptr_array_start + (cell_count as usize) * 2;
        if ptr_array_end > PAGE_SIZE || cell_content_area > PAGE_SIZE {
            return Err(Error::Corrupt(format!(
                "corrupt slotted page header on {page_id}: ptr_end={ptr_array_end}, content_start={cell_content_area}"
            )));
        }
        if ptr_array_end > cell_content_area {
            return Err(Error::Corrupt(format!(
                "cell pointer array ({ptr_array_end}) overlaps cell content area ({cell_content_area}) on {page_id}"
            )));
        }

        let view = Self {
            page_id,
            buf,
            base,
            page_type,
            first_freeblock,
            cell_count,
            cell_content_area,
            fragmented_free_bytes,
            right_most_child,
        };

        // Validate every cell pointer offset lies inside `[cell_content_area, PAGE_SIZE)`.
        for idx in 0..cell_count {
            let off = view.cell_offset(idx);
            if off < cell_content_area || off >= PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "cell pointer #{idx} offset {off} out of bounds [{cell_content_area}..{PAGE_SIZE}) on {page_id}"
                )));
            }
        }

        // Validate freeblock linked list against cycles or out-of-bounds offsets.
        view.validate_freeblock_chain(|_, _| {})?;
        Ok(view)
    }

    /// The integrity walker already decodes each cell, so it supplies the
    /// encoded lengths in pointer order. Sort by physical offset because
    /// adjacent keys need not occupy adjacent bytes.
    pub(crate) fn validate_space(&self, cell_lengths: &[usize]) -> Result<()> {
        debug_assert_eq!(cell_lengths.len(), self.cell_count as usize);
        let mut spans: Vec<_> = cell_lengths
            .iter()
            .enumerate()
            .map(|(i, &len)| (self.cell_offset(i as u16), cell_slot_footprint(len)))
            .collect();
        self.validate_freeblock_chain(|offset, size| spans.push((offset, size)))?;
        spans.sort_unstable();
        // The gap before the content area is unallocated, not fragmented.
        let mut cursor = self.cell_content_area;
        let mut fragments = 0;
        for (start, size) in spans {
            if start < cursor || start + size > PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "overlapping or out-of-bounds cell/freeblock at {start} on {}",
                    self.page_id
                )));
            }
            fragments += start - cursor;
            cursor = start + size;
        }
        fragments += PAGE_SIZE - cursor;
        if fragments > 60 || fragments != usize::from(self.fragmented_free_bytes) {
            return Err(Error::Corrupt(format!(
                "invalid fragment count on {}: header {}, found {fragments}",
                self.page_id, self.fragmented_free_bytes
            )));
        }
        Ok(())
    }

    fn validate_freeblock_chain(&self, mut visit: impl FnMut(usize, usize)) -> Result<()> {
        let mut cur = self.first_freeblock as usize;
        let mut prev_end = self.cell_content_area;
        let mut steps = 0usize;

        while cur != 0 {
            steps += 1;
            if steps > PAGE_SIZE / 4 {
                return Err(Error::Corrupt(format!(
                    "freeblock cycle detected on {}",
                    self.page_id
                )));
            }
            if cur < prev_end || cur + 4 > PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "invalid freeblock offset {cur} on {}",
                    self.page_id
                )));
            }
            let next = u16::from_be_bytes([self.buf[cur], self.buf[cur + 1]]) as usize;
            let size = u16::from_be_bytes([self.buf[cur + 2], self.buf[cur + 3]]) as usize;
            if size < 4 || cur + size > PAGE_SIZE {
                return Err(Error::Corrupt(format!(
                    "invalid freeblock size {size} at offset {cur} on {}",
                    self.page_id
                )));
            }
            if next != 0 && next < cur + size {
                return Err(Error::Corrupt(format!(
                    "non-monotonic or overlapping freeblock list ({cur}+{size} -> {next}) on {}",
                    self.page_id
                )));
            }
            visit(cur, size);
            prev_end = cur + size;
            cur = next;
        }
        Ok(())
    }

    #[inline]
    pub fn page_id(&self) -> PageId {
        self.page_id
    }

    #[inline]
    pub fn page_type(&self) -> BtreePageType {
        self.page_type
    }

    #[inline]
    pub fn cell_count(&self) -> u16 {
        self.cell_count
    }

    #[inline]
    pub fn first_freeblock(&self) -> u16 {
        self.first_freeblock
    }

    #[inline]
    pub fn cell_content_area(&self) -> usize {
        self.cell_content_area
    }

    #[inline]
    pub fn fragmented_free_bytes(&self) -> u8 {
        self.fragmented_free_bytes
    }

    #[inline]
    pub fn right_most_child(&self) -> Option<PageId> {
        self.right_most_child
    }

    #[inline]
    pub fn raw_page(&self) -> &'a PageBuf {
        self.buf
    }

    #[inline]
    pub fn cell_offset(&self, index: u16) -> usize {
        debug_assert!(index < self.cell_count);
        let pos = self.base + self.page_type.header_size() + (index as usize) * 2;
        u16::from_be_bytes([self.buf[pos], self.buf[pos + 1]]) as usize
    }

    /// Return the slice from the cell's offset to the end of the page; callers parse
    /// the self-delimiting varint/fixed fields at the start of the slice.
    #[inline]
    pub fn cell_slice_from_offset(&self, index: u16) -> Result<&'a [u8]> {
        if index >= self.cell_count {
            return Err(Error::Corrupt(format!(
                "cell index {index} >= cell_count {} on {}",
                self.cell_count, self.page_id
            )));
        }
        let off = self.cell_offset(index);
        Ok(&self.buf[off..PAGE_SIZE])
    }
}

/// Physical slot size occupied in the cell content area for an encoded cell.
/// SQLite mandates a minimum 4-byte slot per cell so deleted cells can hold a 4-byte freeblock header.
#[inline]
pub const fn cell_slot_footprint(encoded_len: usize) -> usize {
    if encoded_len < 4 { 4 } else { encoded_len }
}

/// Compute total bytes required on `page_id` to store `cells` (including header + 2B pointers + slots).
pub fn required_page_bytes<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    cells: &[S],
) -> usize {
    let overhead = page_id.btree_header_offset() + page_type.header_size() + cells.len() * 2;
    let payload: usize = cells
        .iter()
        .map(|c| cell_slot_footprint(c.as_ref().len()))
        .sum();
    overhead + payload
}

/// Check whether `cells` fit inside a single 4096-byte page of `(page_id, page_type)`.
#[inline]
pub fn cells_fit_in_page<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    cells: &[S],
) -> bool {
    required_page_bytes(page_id, page_type, cells) <= PAGE_SIZE
}

/// Pack an ordered slice of encoded cells into a compact, defragmented 4096-byte B-Tree page.
///
/// Preserves bytes `0..100` from `existing_page1_prefix` when building `PageId::ROOT`.
/// Returns `None` if the cells exceed the 4096-byte page capacity (signaling the caller to split).
pub fn build_compacted_page<S: AsRef<[u8]>>(
    page_id: PageId,
    page_type: BtreePageType,
    right_most_child: Option<PageId>,
    cells: &[S],
    existing_page1_header: Option<&[u8; 100]>,
) -> Result<Option<PageBuf>> {
    if page_type.is_interior() && right_most_child.is_none() {
        return Err(Error::Corrupt(
            "interior B-Tree page requires right_most_child".into(),
        ));
    }
    if !cells_fit_in_page(page_id, page_type, cells) {
        return Ok(None);
    }

    let mut buf = [0u8; PAGE_SIZE];
    if page_id.is_root_page()
        && let Some(hdr) = existing_page1_header
    {
        buf[..100].copy_from_slice(hdr);
    }

    let base = page_id.btree_header_offset();
    let ptr_base = base + page_type.header_size();
    let mut write_cursor = PAGE_SIZE;

    for (idx, cell) in cells.iter().enumerate() {
        let bytes = cell.as_ref();
        let slot_len = cell_slot_footprint(bytes.len());
        write_cursor -= slot_len;
        buf[write_cursor..write_cursor + bytes.len()].copy_from_slice(bytes);

        let ptr_pos = ptr_base + idx * 2;
        buf[ptr_pos..ptr_pos + 2].copy_from_slice(&(write_cursor as u16).to_be_bytes());
    }

    buf[base] = page_type as u8;
    buf[base + 1..base + 3].copy_from_slice(&0u16.to_be_bytes()); // first_freeblock = 0 (defragmented)
    buf[base + 3..base + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    let content_field = if write_cursor == 65536 {
        0u16
    } else {
        write_cursor as u16
    };
    buf[base + 5..base + 7].copy_from_slice(&content_field.to_be_bytes());
    buf[base + 7] = 0; // fragmented_free_bytes = 0
    if let Some(rmc) = right_most_child {
        buf[base + 8..base + 12].copy_from_slice(&rmc.get().to_be_bytes());
    }

    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slotted_page_build_parse_and_detect_corrupt_freeblock_cycle() {
        let cells: Vec<Vec<u8>> = vec![
            vec![0x04, 0x01, 0x02, 0x08],
            vec![0x05, 0x02, 0x02, 0x09, 0x00],
            vec![0x02, 0x03], // < 4 bytes: must be padded to 4-byte slot!
        ];
        let pid = PageId::new(2).unwrap();
        let page = build_compacted_page(pid, BtreePageType::TableLeaf, None, &cells, None)
            .unwrap()
            .unwrap();

        let view = SlottedPageRef::parse(pid, &page).unwrap();
        assert_eq!(view.page_type(), BtreePageType::TableLeaf);
        assert_eq!(view.cell_count(), 3);
        assert_eq!(view.cell_content_area(), PAGE_SIZE - (4 + 5 + 4));
        assert_eq!(&view.cell_slice_from_offset(0).unwrap()[..4], &cells[0][..]);
        assert_eq!(&view.cell_slice_from_offset(1).unwrap()[..5], &cells[1][..]);
        assert_eq!(&view.cell_slice_from_offset(2).unwrap()[..2], &cells[2][..]);

        // Inject a self-referencing freeblock cycle and verify Corrupt error (no infinite loop!)
        let mut corrupt = page;
        corrupt[1..3].copy_from_slice(&4000u16.to_be_bytes());
        corrupt[4000..4002].copy_from_slice(&4000u16.to_be_bytes()); // points to itself!
        corrupt[4002..4004].copy_from_slice(&8u16.to_be_bytes());
        assert!(matches!(
            SlottedPageRef::parse(pid, &corrupt),
            Err(Error::Corrupt(_))
        ));
    }
}
