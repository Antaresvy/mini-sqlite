use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use crate::error::{Error, Result};
use crate::format::record::decode_record;
use crate::storage::btree::cell::{TableInteriorCellRef, TableLeafCellRef};
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_table_page};
use crate::storage::io::PageBuf;
use crate::storage::pager::PageReader;
use crate::storage::slotted::BtreePageType;
use crate::types::{PageId, RowId, Value};

#[derive(Debug)]
struct StackFrame {
    page_id: PageId,
    buf: Arc<PageBuf>,
    /// For `TableInterior`: `0..cell_count` means currently descending into `cell[idx].left_child`,
    /// `cell_count` means descending into `right_most_child`.
    /// For `TableLeaf`: index of the current cell (`0..cell_count`).
    slot_idx: u16,
    cell_count: u16,
    is_leaf: bool,
}

/// Explicit-stack forward cursor over a SQLite Table B+Tree (`0x0D` / `0x05`).
///
/// Using an explicit `Vec<StackFrame>` owning `Arc<PageBuf>` decouples cursor lifetime
/// from temporary borrows of `Pager` or `Transaction`, and prevents stack overflow or
/// infinite loops on corrupted circular B-Tree files.
pub struct TableBtreeCursor {
    root_page: PageId,
    stack: Vec<StackFrame>,
    visited_pages: HashSet<PageId>,
    exhausted: bool,
}

impl TableBtreeCursor {
    pub fn new(root_page: PageId) -> Self {
        Self {
            root_page,
            stack: Vec::with_capacity(8),
            visited_pages: HashSet::new(),
            exhausted: false,
        }
    }

    /// Position cursor at the very first (smallest `rowid`) record in the Table B+Tree.
    pub fn rewind(&mut self, reader: &impl PageReader) -> Result<bool> {
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;
        self.descend_leftmost(reader, self.root_page)
    }

    /// Position cursor at the first entry with `rowid >= target` (for `SeekGE` range scans).
    pub fn seek_ge(&mut self, reader: &impl PageReader, target: RowId) -> Result<bool> {
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;

        let mut cur_id = self.root_page;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_table_page(cur_id, &buf)?;
            let count = view.cell_count();

            match view.page_type() {
                BtreePageType::TableLeaf => {
                    if count == 0 {
                        self.exhausted = true;
                        return Ok(false);
                    }
                    // Binary search first leaf cell with `cell.rowid >= target`.
                    let mut lo = 0u16;
                    let mut hi = count;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                        if cell.rowid < target {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: lo,
                        cell_count: count,
                        is_leaf: true,
                    });
                    if lo >= count {
                        return self.advance(reader);
                    }
                    return Ok(true);
                }
                BtreePageType::TableInterior => {
                    // In Table B+Tree interior page, `cell[i].left_child` holds keys `<= cell[i].key`.
                    let mut lo = 0u16;
                    let mut hi = count;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        let cell = TableInteriorCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                        if cell.key < target {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let next_child = if lo < count {
                        TableInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
                    } else {
                        view.right_most_child().unwrap()
                    };
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: lo,
                        cell_count: count,
                        is_leaf: false,
                    });
                    cur_id = next_child;
                }
                _ => unreachable!(),
            }
        }
    }

    fn descend_leftmost(&mut self, reader: &impl PageReader, start_page: PageId) -> Result<bool> {
        let mut cur_id = start_page;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_table_page(cur_id, &buf)?;
            let count = view.cell_count();

            if view.page_type() == BtreePageType::TableLeaf {
                if count == 0 {
                    // An empty leaf (e.g. empty root table, or after deletions): advance to next sibling if any.
                    self.stack.push(StackFrame {
                        page_id: cur_id,
                        buf,
                        slot_idx: 0,
                        cell_count: 0,
                        is_leaf: true,
                    });
                    return self.advance_from_exhausted_leaf(reader);
                }
                self.stack.push(StackFrame {
                    page_id: cur_id,
                    buf,
                    slot_idx: 0,
                    cell_count: count,
                    is_leaf: true,
                });
                return Ok(true);
            } else {
                let first_child = if count > 0 {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(0)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(StackFrame {
                    page_id: cur_id,
                    buf,
                    slot_idx: 0,
                    cell_count: count,
                    is_leaf: false,
                });
                cur_id = first_child;
            }
        }
    }

    /// Move cursor to the next row in ascending `rowid` order; returns `Ok(false)` at EOF.
    pub fn advance(&mut self, reader: &impl PageReader) -> Result<bool> {
        if self.exhausted || self.stack.is_empty() {
            self.exhausted = true;
            return Ok(false);
        }

        if let Some(top) = self.stack.last_mut()
            && top.is_leaf
        {
            top.slot_idx += 1;
            if top.slot_idx < top.cell_count {
                return Ok(true);
            }
        }
        self.advance_from_exhausted_leaf(reader)
    }

    fn advance_from_exhausted_leaf(&mut self, reader: &impl PageReader) -> Result<bool> {
        // Pop finished leaf (and any finished interior ancestors).
        while let Some(frame) = self.stack.pop() {
            if frame.is_leaf {
                continue;
            }
            let next_slot = frame.slot_idx + 1;
            if next_slot <= frame.cell_count {
                let view = parse_table_page(frame.page_id, &frame.buf)?;
                let child = if next_slot < frame.cell_count {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(next_slot)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(StackFrame {
                    slot_idx: next_slot,
                    ..frame
                });
                return self.descend_leftmost(reader, child);
            }
        }

        self.exhausted = true;
        Ok(false)
    }

    pub fn is_valid(&self) -> bool {
        !self.exhausted
            && self
                .stack
                .last()
                .is_some_and(|f| f.is_leaf && f.slot_idx < f.cell_count)
    }

    /// Return `(RowId, raw_record_payload)` at the current cursor position.
    pub fn current_raw(&self, reader: &impl PageReader) -> Result<(RowId, Bytes)> {
        let top = self
            .stack
            .last()
            .filter(|f| f.is_leaf && f.slot_idx < f.cell_count)
            .ok_or_else(|| {
                Error::Execution("TableBtreeCursor is not positioned on a valid row".into())
            })?;
        let view = parse_table_page(top.page_id, &top.buf)?;
        let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(top.slot_idx)?)?;
        let payload = cell.read_full_payload(reader)?;
        Ok((cell.rowid, payload))
    }

    /// Return `(RowId, Vec<Value>)` at the current cursor position.
    pub fn current_row(&self, reader: &impl PageReader) -> Result<(RowId, Vec<Value>)> {
        let (rowid, payload) = self.current_raw(reader)?;
        let values = decode_record(&payload)?;
        Ok((rowid, values))
    }

    pub fn current_rowid(&self) -> Result<RowId> {
        let top = self
            .stack
            .last()
            .filter(|f| f.is_leaf && f.slot_idx < f.cell_count)
            .ok_or_else(|| {
                Error::Execution("TableBtreeCursor is not positioned on a valid row".into())
            })?;
        let view = parse_table_page(top.page_id, &top.buf)?;
        let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(top.slot_idx)?)?;
        Ok(cell.rowid)
    }

    fn push_guard(&mut self, pid: PageId) -> Result<()> {
        if self.stack.len() >= MAX_BTREE_DEPTH {
            return Err(Error::Corrupt(format!(
                "B-Tree depth exceeded {MAX_BTREE_DEPTH} (possible cycle at {pid})"
            )));
        }
        // Check active ancestor stack for direct cycle AND total visited B-Tree nodes!
        if self.stack.iter().any(|f| f.page_id == pid) || !self.visited_pages.insert(pid) {
            return Err(Error::Corrupt(format!(
                "cycle or duplicate page reference {pid} detected in Table B-Tree"
            )));
        }
        Ok(())
    }
}
