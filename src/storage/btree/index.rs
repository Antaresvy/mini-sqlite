use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use crate::catalog::SortOrder;
use crate::error::{Error, Result};
use crate::format::header::HEADER_SIZE;
use crate::format::record::{decode_record, encode_record};
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_index_key_slices;
use crate::storage::btree::cell::{
    IndexInteriorCellRef, IndexLeafCellRef, encode_index_interior_cell, encode_index_leaf_cell,
};
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_index_page};
use crate::storage::freelist::{allocate_page, free_page};
use crate::storage::io::PageBuf;
use crate::storage::overflow::free_overflow_chain;
use crate::storage::pager::{PageReader, PageWriter};
use crate::storage::slotted::{
    BtreePageType, build_compacted_page, cell_slot_footprint, cells_fit_in_page,
};
use crate::types::{PageId, RowId, Value};

/// Create a brand-new empty SQLite Index B-Tree root leaf (`0x0A`).
pub fn init_empty_index_root(tx: &mut impl PageWriter) -> Result<PageId> {
    let pid = allocate_page(tx)?;
    let empty: &[Bytes] = &[];
    let buf = build_compacted_page(pid, BtreePageType::IndexLeaf, None, empty, None)?
        .expect("empty index leaf always fits");
    tx.write_page(pid, buf)?;
    Ok(pid)
}

/// Encode a composite index entry `[col_0, ..., col_{k-1}, rowid]` as a SQLite Record payload.
pub fn encode_index_key(cols: &[Value], rowid: RowId) -> Result<Bytes> {
    let mut all = Vec::with_capacity(cols.len() + 1);
    all.extend_from_slice(cols);
    all.push(Value::Integer(rowid.get()));
    encode_record(&all)
}

/// Decode a composite index entry payload, splitting trailing `rowid` from indexed column values.
pub fn decode_index_key(payload: &[u8]) -> Result<(Vec<Value>, RowId)> {
    let mut vals = decode_record(payload)?;
    let rowid_val = vals
        .pop()
        .ok_or_else(|| Error::Corrupt("index key record missing trailing rowid".into()))?;
    let rowid = match rowid_val {
        Value::Integer(r) => RowId(r),
        other => {
            return Err(Error::Corrupt(format!(
                "index key trailing rowid must be INTEGER, found {other:?}"
            )));
        }
    };
    Ok((vals, rowid))
}

#[derive(Debug)]
struct IndexStackFrame {
    page_id: PageId,
    buf: Arc<PageBuf>,
    page_type: BtreePageType,
    cell_count: u16,
    /// For `IndexLeaf`: index of current cell (`0..cell_count`).
    /// For `IndexInterior`: index of the cell we are currently positioned AT (after finishing its `left_child`),
    /// OR `cell_count` when finished descending `right_most_child`.
    slot_idx: u16,
}

/// Explicit-stack **in-order** cursor over a SQLite Index B-Tree (`0x0A` / `0x02`).
///
/// Unlike a Table B+Tree (where all records live in `0x0D` leaves), SQLite's Index B-Tree
/// stores **real index entries inside `0x02` interior nodes** without duplicating them in children.
/// A leaf-only scan would silently drop interior keys (e.g. `998 + 2 = 1000` in our reference test!).
/// This cursor visits every entry in strict sorted order: `left_child -> cell[i] -> next child`.
pub struct IndexBtreeCursor {
    root_page: PageId,
    orders: Vec<SortOrder>,
    stack: Vec<IndexStackFrame>,
    visited_pages: HashSet<PageId>,
    exhausted: bool,
}

impl IndexBtreeCursor {
    pub fn new(root_page: PageId, orders: Vec<SortOrder>) -> Self {
        Self {
            root_page,
            orders,
            stack: Vec::with_capacity(8),
            visited_pages: HashSet::new(),
            exhausted: false,
        }
    }

    /// Position at the smallest entry in the entire Index B-Tree.
    pub fn rewind(&mut self, reader: &impl PageReader) -> Result<bool> {
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;
        self.descend_leftmost(reader, self.root_page)
    }

    /// Position at the first index entry whose leading columns are `>= key_prefix` (or `> key_prefix`).
    pub fn seek_prefix(
        &mut self,
        reader: &impl PageReader,
        key_prefix: &[Value],
        inclusive: bool,
    ) -> Result<bool> {
        if key_prefix.len() > self.orders.len() {
            return Err(Error::Execution(
                "index seek prefix exceeds indexed columns".into(),
            ));
        }
        self.stack.clear();
        self.visited_pages.clear();
        self.exhausted = false;

        let mut cur_id = self.root_page;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_index_page(cur_id, &buf)?;
            let page_type = view.page_type();
            let count = view.cell_count();

            // Binary search for first cell where `cell_prefix >= (or >) key_prefix`.
            let mut lo = 0u16;
            let mut hi = count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let payload = match page_type {
                    BtreePageType::IndexLeaf => {
                        IndexLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?
                            .read_full_payload(reader)?
                    }
                    BtreePageType::IndexInterior => {
                        IndexInteriorCellRef::parse(view.cell_slice_from_offset(mid)?)?
                            .read_full_payload(reader)?
                    }
                    _ => unreachable!(),
                };
                let (vals, _) = decode_index_key(&payload)?;
                if vals.len() != self.orders.len() {
                    return Err(Error::Corrupt("index key arity mismatch in seek".into()));
                }
                let prefix_len = key_prefix.len();
                let ord = compare_index_key_slices(
                    &vals[..prefix_len],
                    key_prefix,
                    &self.orders,
                    Collation::Binary,
                );
                let go_right = if inclusive {
                    ord == Ordering::Less
                } else {
                    ord != Ordering::Greater
                };
                if go_right {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }

            if page_type == BtreePageType::IndexLeaf {
                self.stack.push(IndexStackFrame {
                    page_id: cur_id,
                    buf,
                    page_type,
                    cell_count: count,
                    slot_idx: lo,
                });
                if lo >= count {
                    return self.advance_after_current(reader);
                }
                return Ok(true);
            } else {
                let next_child = if lo < count {
                    IndexInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(IndexStackFrame {
                    page_id: cur_id,
                    buf,
                    page_type,
                    cell_count: count,
                    slot_idx: lo,
                });
                cur_id = next_child;
            }
        }
    }

    fn descend_leftmost(&mut self, reader: &impl PageReader, start: PageId) -> Result<bool> {
        let mut cur_id = start;
        loop {
            self.push_guard(cur_id)?;
            let buf = reader.read_page(cur_id)?;
            let view = parse_index_page(cur_id, &buf)?;
            let page_type = view.page_type();
            let count = view.cell_count();

            if page_type == BtreePageType::IndexLeaf {
                if count == 0 {
                    self.stack.push(IndexStackFrame {
                        page_id: cur_id,
                        buf,
                        page_type,
                        cell_count: 0,
                        slot_idx: 0,
                    });
                    return self.advance_after_current(reader);
                }
                self.stack.push(IndexStackFrame {
                    page_id: cur_id,
                    buf,
                    page_type,
                    cell_count: count,
                    slot_idx: 0,
                });
                return Ok(true);
            } else {
                let child = if count > 0 {
                    IndexInteriorCellRef::parse(view.cell_slice_from_offset(0)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
                self.stack.push(IndexStackFrame {
                    page_id: cur_id,
                    buf,
                    page_type,
                    cell_count: count,
                    slot_idx: 0,
                });
                cur_id = child;
            }
        }
    }

    /// Move to the next index entry in strict in-order traversal order.
    pub fn advance(&mut self, reader: &impl PageReader) -> Result<bool> {
        if self.exhausted || self.stack.is_empty() {
            self.exhausted = true;
            return Ok(false);
        }
        self.advance_after_current(reader)
    }

    fn advance_after_current(&mut self, reader: &impl PageReader) -> Result<bool> {
        let Some(top) = self.stack.last_mut() else {
            self.exhausted = true;
            return Ok(false);
        };

        if top.page_type == BtreePageType::IndexLeaf {
            top.slot_idx += 1;
            if top.slot_idx < top.cell_count {
                return Ok(true);
            }
            // Exhausted this leaf: pop it and yield the parent interior cell immediately to its right!
            self.stack.pop();
            while let Some(parent) = self.stack.last() {
                if parent.slot_idx < parent.cell_count {
                    // We just returned from `parent.cell[slot_idx].left_child`,
                    // so `parent.cell[slot_idx]` itself is the next in-order entry!
                    return Ok(true);
                }
                // Returned from `parent.right_most_child`: keep unwinding upward.
                self.stack.pop();
            }
            self.exhausted = true;
            Ok(false)
        } else {
            // Currently yielded `interior.cell[slot_idx]`: now descend into its RIGHT neighbor child!
            let frame = self.stack.pop().unwrap();
            let next_slot = frame.slot_idx + 1;
            let view = parse_index_page(frame.page_id, &frame.buf)?;
            let right_child = if next_slot < frame.cell_count {
                IndexInteriorCellRef::parse(view.cell_slice_from_offset(next_slot)?)?.left_child
            } else {
                view.right_most_child().unwrap()
            };
            self.stack.push(IndexStackFrame {
                slot_idx: next_slot,
                ..frame
            });
            self.descend_leftmost(reader, right_child)
        }
    }

    /// Return `(indexed_column_values, rowid)` at the current cursor position (leaf OR interior!).
    pub fn current_entry(&self, reader: &impl PageReader) -> Result<(Vec<Value>, RowId)> {
        let top = self
            .stack
            .last()
            .filter(|f| f.slot_idx < f.cell_count)
            .ok_or_else(|| {
                Error::Execution("IndexBtreeCursor not positioned on a valid entry".into())
            })?;
        let view = parse_index_page(top.page_id, &top.buf)?;
        let payload = match top.page_type {
            BtreePageType::IndexLeaf => {
                IndexLeafCellRef::parse(view.cell_slice_from_offset(top.slot_idx)?)?
                    .read_full_payload(reader)?
            }
            BtreePageType::IndexInterior => {
                IndexInteriorCellRef::parse(view.cell_slice_from_offset(top.slot_idx)?)?
                    .read_full_payload(reader)?
            }
            _ => unreachable!(),
        };
        decode_index_key(&payload)
    }

    fn push_guard(&mut self, pid: PageId) -> Result<()> {
        if self.stack.len() >= MAX_BTREE_DEPTH {
            return Err(Error::Corrupt(format!(
                "Index B-Tree depth exceeded {MAX_BTREE_DEPTH} at {pid}"
            )));
        }
        if self.stack.iter().any(|f| f.page_id == pid) || !self.visited_pages.insert(pid) {
            return Err(Error::Corrupt(format!(
                "cycle or duplicate page {pid} in Index B-Tree"
            )));
        }
        Ok(())
    }
}

/// Scan ALL entries `(indexed_cols, rowid)` from an Index B-Tree in sorted order
/// (covering BOTH `0x0A` leaves AND `0x02` interior nodes!).
pub fn scan_index_all(
    reader: &impl PageReader,
    root_page: PageId,
    orders: &[SortOrder],
) -> Result<Vec<(Vec<Value>, RowId)>> {
    let mut cursor = IndexBtreeCursor::new(root_page, orders.to_vec());
    let mut out = Vec::new();
    if cursor.rewind(reader)? {
        loop {
            out.push(cursor.current_entry(reader)?);
            if !cursor.advance(reader)? {
                break;
            }
        }
    }
    Ok(out)
}

/// Count `(leaf_cells, interior_cells)` inside an Index B-Tree (useful for physical layout verification).
pub fn count_index_cells_by_level(
    reader: &impl PageReader,
    root_page: PageId,
) -> Result<(usize, usize)> {
    fn walk(
        reader: &impl PageReader,
        pid: PageId,
        depth: usize,
        leaf_total: &mut usize,
        interior_total: &mut usize,
    ) -> Result<()> {
        if depth >= MAX_BTREE_DEPTH {
            return Err(Error::Corrupt("Index B-Tree cycle".into()));
        }
        let buf = reader.read_page(pid)?;
        let view = parse_index_page(pid, &buf)?;
        match view.page_type() {
            BtreePageType::IndexLeaf => {
                *leaf_total += view.cell_count() as usize;
                Ok(())
            }
            BtreePageType::IndexInterior => {
                *interior_total += view.cell_count() as usize;
                for i in 0..view.cell_count() {
                    let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                    walk(reader, c.left_child, depth + 1, leaf_total, interior_total)?;
                }
                walk(
                    reader,
                    view.right_most_child().unwrap(),
                    depth + 1,
                    leaf_total,
                    interior_total,
                )
            }
            _ => unreachable!(),
        }
    }
    let mut leaf = 0;
    let mut interior = 0;
    walk(reader, root_page, 0, &mut leaf, &mut interior)?;
    Ok((leaf, interior))
}

struct IndexSplitResult {
    pages: Vec<PageId>,
    /// Promoted FULL index leaf bodies (`[payload_len: varint][local][overflow?]`),
    /// **moved** out of child nodes so keys are NEVER duplicated across levels!
    promoted_leaf_bodies: Vec<Bytes>,
}

enum IndexInsertOutcome {
    FitInPlace,
    Split(IndexSplitResult),
}

/// Insert a composite index record `[col_0, ..., col_{k-1}, rowid]` into the Index B-Tree.
///
/// Correctly handles SQLite's rule that promoted keys are **moved** into `0x02` interior nodes
/// (never duplicated in children) and chooses a byte-balanced two-way split.
pub fn index_btree_insert(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
    unique: bool,
) -> Result<()> {
    if cols.len() != orders.len() {
        return Err(Error::Corrupt(
            "index key arity disagrees with index metadata".into(),
        ));
    }

    // UNIQUE compares only indexed columns, not rowid. Lower-bound search
    // across the whole B-Tree visits an interior pivot as well as its leaves.
    // Do this before allocating any overflow pages for the new record.
    if unique && has_no_nulls(cols) {
        let mut cursor = IndexBtreeCursor::new(root_page, orders.to_vec());
        if cursor.seek_prefix(tx, cols, true)? {
            let (existing, _) = cursor.current_entry(tx)?;
            if existing.len() != cols.len() {
                return Err(Error::Corrupt("index key arity mismatch".into()));
            }
            if compare_index_key_slices(&existing, cols, orders, Collation::Binary)
                == Ordering::Equal
            {
                return Err(Error::Constraint(
                    "UNIQUE constraint failed on index".into(),
                ));
            }
        }
    }

    let mut full_key = cols.to_vec();
    full_key.push(Value::Integer(rowid.get()));
    let encoded_payload = encode_record(&full_key)?;
    let new_leaf_body = encode_index_leaf_cell(tx, &encoded_payload)?;
    insert_raw_entry(tx, root_page, &full_key, &new_leaf_body, orders)
}

// Insert an already encoded leaf body. Used by the structural rebuild path;
// ownership of its existing overflow chain moves with the body.
fn insert_raw_entry(
    tx: &mut impl PageWriter,
    root_page: PageId,
    full_key: &[Value],
    new_leaf_body: &Bytes,
    orders: &[SortOrder],
) -> Result<()> {
    match index_insert_recursive(tx, root_page, full_key, new_leaf_body, orders, 0)? {
        IndexInsertOutcome::FitInPlace => Ok(()),
        IndexInsertOutcome::Split(split) => {
            let int_cells: Vec<Bytes> = split
                .pages
                .iter()
                .zip(split.promoted_leaf_bodies.iter())
                .map(|(&child, body)| encode_index_interior_cell(child, body))
                .collect();
            let rmc = *split.pages.last().unwrap();
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                root_page,
                BtreePageType::IndexInterior,
                Some(rmc),
                &int_cells,
            )?;
            Ok(())
        }
    }
}

fn index_insert_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    full_key: &[Value],
    new_leaf_body: &Bytes,
    orders: &[SortOrder],
    depth: usize,
) -> Result<IndexInsertOutcome> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Index B-Tree depth exceeded on insert".into(),
        ));
    }

    let page_arc = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::IndexLeaf => {
            let mut entries: Vec<(Vec<Value>, Bytes)> =
                Vec::with_capacity(view.cell_count() as usize + 1);
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                let payload = c.read_full_payload(tx)?;
                let decoded = decode_record(&payload)?;
                if decoded.len() != full_key.len()
                    || !matches!(decoded.last(), Some(Value::Integer(_)))
                {
                    return Err(Error::Corrupt("invalid existing leaf index key".into()));
                }
                entries.push((decoded, Bytes::copy_from_slice(c.raw_cell)));
            }

            let pos = entries.partition_point(|(k, _)| {
                compare_index_key_slices(k, full_key, orders, Collation::Binary) == Ordering::Less
            });
            if pos < entries.len()
                && compare_index_key_slices(&entries[pos].0, full_key, orders, Collation::Binary)
                    == Ordering::Equal
            {
                return Err(Error::Corrupt(
                    "duplicate full index key (including rowid)".into(),
                ));
            }

            entries.insert(pos, (full_key.to_vec(), new_leaf_body.clone()));
            let raw_cells: Vec<Bytes> = entries.iter().map(|(_, b)| b.clone()).collect();
            if cells_fit_in_page(page_id, BtreePageType::IndexLeaf, &raw_cells) {
                crate::storage::btree::balance::write_compacted_with_page1_guard(
                    tx,
                    page_id,
                    BtreePageType::IndexLeaf,
                    None,
                    &raw_cells,
                )?;
                return Ok(IndexInsertOutcome::FitInPlace);
            }

            // Split leaf moving pivot entries UP into parent `0x02` (NO duplication in leaves!).
            let (groups, promoted) = partition_index_leaf_promote(&raw_cells)?;
            let is_root = depth == 0;
            let mut result_pages = Vec::with_capacity(groups.len());
            for (g_idx, grp) in groups.into_iter().enumerate() {
                let pid = if !is_root && g_idx == 0 {
                    page_id
                } else {
                    allocate_page(tx)?
                };
                crate::storage::btree::balance::write_compacted_with_page1_guard(
                    tx,
                    pid,
                    BtreePageType::IndexLeaf,
                    None,
                    &grp,
                )?;
                result_pages.push(pid);
            }
            Ok(IndexInsertOutcome::Split(IndexSplitResult {
                pages: result_pages,
                promoted_leaf_bodies: promoted,
            }))
        }

        BtreePageType::IndexInterior => {
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 3);
            let mut leaf_bodies = Vec::with_capacity(count + 2);
            let mut decoded_keys = Vec::with_capacity(count);

            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                let payload = c.read_full_payload(tx)?;
                let decoded = decode_record(&payload)?;
                if decoded.len() != full_key.len()
                    || !matches!(decoded.last(), Some(Value::Integer(_)))
                {
                    return Err(Error::Corrupt("invalid existing interior index key".into()));
                }
                children.push(c.left_child);
                leaf_bodies.push(Bytes::copy_from_slice(c.leaf_body));
                decoded_keys.push(decoded);
            }
            children.push(view.right_most_child().unwrap());

            let child_idx = decoded_keys.partition_point(|k| {
                compare_index_key_slices(k, full_key, orders, Collation::Binary) == Ordering::Less
            });
            if child_idx < decoded_keys.len()
                && compare_index_key_slices(
                    &decoded_keys[child_idx],
                    full_key,
                    orders,
                    Collation::Binary,
                ) == Ordering::Equal
            {
                return Err(Error::Corrupt(
                    "duplicate full index key (including rowid)".into(),
                ));
            }

            let target_child = children[child_idx];
            match index_insert_recursive(
                tx,
                target_child,
                full_key,
                new_leaf_body,
                orders,
                depth + 1,
            )? {
                IndexInsertOutcome::FitInPlace => Ok(IndexInsertOutcome::FitInPlace),
                IndexInsertOutcome::Split(child_split) => {
                    children.splice(child_idx..=child_idx, child_split.pages);
                    leaf_bodies.splice(child_idx..child_idx, child_split.promoted_leaf_bodies);

                    let int_cells: Vec<Bytes> = children[..leaf_bodies.len()]
                        .iter()
                        .zip(leaf_bodies.iter())
                        .map(|(&ch, body)| encode_index_interior_cell(ch, body))
                        .collect();
                    let rmc = *children.last().unwrap();

                    if cells_fit_in_page(page_id, BtreePageType::IndexInterior, &int_cells) {
                        crate::storage::btree::balance::write_compacted_with_page1_guard(
                            tx,
                            page_id,
                            BtreePageType::IndexInterior,
                            Some(rmc),
                            &int_cells,
                        )?;
                        return Ok(IndexInsertOutcome::FitInPlace);
                    }

                    // Split interior node promoting middle leaf body upward without duplication.
                    let is_root = depth == 0;
                    let mid = choose_split_pivot(&leaf_bodies, BtreePageType::IndexInterior)?;
                    let promoted = vec![leaf_bodies[mid].clone()];
                    let l_bodies = &leaf_bodies[..mid];
                    let l_ch = &children[..=mid];
                    let r_bodies = &leaf_bodies[mid + 1..];
                    let r_ch = &children[mid + 1..];

                    let l_pid = if !is_root {
                        page_id
                    } else {
                        allocate_page(tx)?
                    };
                    let r_pid = allocate_page(tx)?;

                    let l_cells: Vec<Bytes> = l_ch[..l_bodies.len()]
                        .iter()
                        .zip(l_bodies.iter())
                        .map(|(&ch, b)| encode_index_interior_cell(ch, b))
                        .collect();
                    let r_cells: Vec<Bytes> = r_ch[..r_bodies.len()]
                        .iter()
                        .zip(r_bodies.iter())
                        .map(|(&ch, b)| encode_index_interior_cell(ch, b))
                        .collect();

                    crate::storage::btree::balance::write_compacted_with_page1_guard(
                        tx,
                        l_pid,
                        BtreePageType::IndexInterior,
                        Some(*l_ch.last().unwrap()),
                        &l_cells,
                    )?;
                    crate::storage::btree::balance::write_compacted_with_page1_guard(
                        tx,
                        r_pid,
                        BtreePageType::IndexInterior,
                        Some(*r_ch.last().unwrap()),
                        &r_cells,
                    )?;

                    Ok(IndexInsertOutcome::Split(IndexSplitResult {
                        pages: vec![l_pid, r_pid],
                        promoted_leaf_bodies: promoted,
                    }))
                }
            }
        }
        _ => unreachable!(),
    }
}

/// Choose a byte-balanced promoted entry, never leaving an empty child.
/// Local index payload is bounded (~1/4 of a page); insertion introduces
/// one new entry. Search every possible pivot instead of assuming the median
/// by entry count will fit both variable-width child pages.
fn choose_split_pivot(bodies: &[Bytes], page_type: BtreePageType) -> Result<usize> {
    let ptr_bytes = if page_type == BtreePageType::IndexInterior {
        4
    } else {
        0
    };
    let capacity = crate::storage::io::PAGE_SIZE - page_type.header_size();
    let cost = |body: &Bytes| 2 + cell_slot_footprint(body.len() + ptr_bytes);
    let total: usize = bodies.iter().map(cost).sum();
    let mut left = 0usize;
    let mut best: Option<(usize, usize)> = None;
    for (i, body) in bodies.iter().enumerate() {
        let pivot_cost = cost(body);
        let right = total - left - pivot_cost;
        if i > 0 && i + 1 < bodies.len() && left <= capacity && right <= capacity {
            let imbalance = left.abs_diff(right);
            if best.is_none_or(|(old, _)| imbalance < old) {
                best = Some((imbalance, i));
            }
        }
        left += pivot_cost;
    }
    best.map(|(_, i)| i)
        .ok_or_else(|| Error::Corrupt("no legal byte-balanced index split".into()))
}

fn partition_index_leaf_promote(cells: &[Bytes]) -> Result<(Vec<Vec<Bytes>>, Vec<Bytes>)> {
    let mid = choose_split_pivot(cells, BtreePageType::IndexLeaf)?;
    Ok((
        vec![cells[..mid].to_vec(), cells[mid + 1..].to_vec()],
        vec![cells[mid].clone()],
    ))
}

struct RawIndexEntry {
    key: Vec<Value>,
    body: Bytes,
    overflow: Option<PageId>,
}

fn read_raw_entry(
    reader: &impl PageReader,
    page_type: BtreePageType,
    slice: &[u8],
) -> Result<RawIndexEntry> {
    let (payload, body, overflow) = match page_type {
        BtreePageType::IndexLeaf => {
            let c = IndexLeafCellRef::parse(slice)?;
            (
                c.read_full_payload(reader)?,
                Bytes::copy_from_slice(c.raw_cell),
                c.first_overflow,
            )
        }
        BtreePageType::IndexInterior => {
            let c = IndexInteriorCellRef::parse(slice)?;
            (
                c.read_full_payload(reader)?,
                Bytes::copy_from_slice(c.leaf_body),
                c.first_overflow,
            )
        }
        _ => return Err(Error::Corrupt("invalid index page type".into())),
    };
    let key = decode_record(&payload)?;
    if !matches!(key.last(), Some(Value::Integer(_))) {
        return Err(Error::Corrupt("invalid rowid in index record".into()));
    }
    Ok(RawIndexEntry {
        key,
        body,
        overflow,
    })
}

fn write_index_leaf(
    tx: &mut impl PageWriter,
    page: PageId,
    entries: &[RawIndexEntry],
) -> Result<()> {
    let bodies = entries.iter().map(|e| e.body.clone()).collect::<Vec<_>>();
    crate::storage::btree::balance::write_compacted_with_page1_guard(
        tx,
        page,
        BtreePageType::IndexLeaf,
        None,
        &bodies,
    )
}

enum DeleteOutcome {
    Missing,
    Done,
    Rebuild,
}

// Find the smallest/largest *leaf* entry of a subtree. A move may only
// remove a cell from a leaf with >1 entries, so it cannot create an empty
// non-root child. Otherwise the caller can try the other side or rebuild.
fn movable_extreme(
    tx: &impl PageReader,
    start: PageId,
    largest: bool,
    ancestors: &HashSet<PageId>,
) -> Result<Option<(PageId, Vec<RawIndexEntry>, usize)>> {
    let mut page = start;
    let mut seen = ancestors.clone();
    loop {
        if seen.len() >= MAX_BTREE_DEPTH || !seen.insert(page) {
            return Err(Error::Corrupt("index cycle/depth during deletion".into()));
        }
        let buf = tx.read_page(page)?;
        let view = parse_index_page(page, &buf)?;
        let count = view.cell_count();
        if view.page_type() == BtreePageType::IndexLeaf {
            if count < 2 {
                return Ok(None);
            }
            let mut entries = Vec::with_capacity(count as usize);
            for i in 0..count {
                entries.push(read_raw_entry(
                    tx,
                    view.page_type(),
                    view.cell_slice_from_offset(i)?,
                )?);
            }
            let idx = if largest { entries.len() - 1 } else { 0 };
            return Ok(Some((page, entries, idx)));
        }
        page = if largest || count == 0 {
            view.right_most_child().unwrap()
        } else {
            IndexInteriorCellRef::parse(view.cell_slice_from_offset(0)?)?.left_child
        };
    }
}

fn index_delete_local(
    tx: &mut impl PageWriter,
    root: PageId,
    target: &[Value],
    orders: &[SortOrder],
) -> Result<DeleteOutcome> {
    let mut page = root;
    let mut ancestors = HashSet::new();
    loop {
        if ancestors.len() >= MAX_BTREE_DEPTH || !ancestors.insert(page) {
            return Err(Error::Corrupt("index cycle/depth while deleting".into()));
        }
        let buf = tx.read_page(page)?;
        let view = parse_index_page(page, &buf)?;
        let mut entries = Vec::with_capacity(view.cell_count() as usize);
        for i in 0..view.cell_count() {
            let entry = read_raw_entry(tx, view.page_type(), view.cell_slice_from_offset(i)?)?;
            if entry.key.len() != target.len() {
                return Err(Error::Corrupt("index key arity mismatch".into()));
            }
            entries.push(entry);
        }
        let i = entries.partition_point(|e| {
            compare_index_key_slices(&e.key, target, orders, Collation::Binary) == Ordering::Less
        });
        let found = i < entries.len()
            && compare_index_key_slices(&entries[i].key, target, orders, Collation::Binary)
                == Ordering::Equal;
        if view.page_type() == BtreePageType::IndexLeaf {
            if !found {
                return Ok(DeleteOutcome::Missing);
            }
            if page != root && entries.len() == 1 {
                // No empty leaf may remain attached to a parent.
                return Ok(DeleteOutcome::Rebuild);
            }
            let removed = entries.remove(i);
            write_index_leaf(tx, page, &entries)?;
            free_overflow_chain(tx, removed.overflow)?;
            return Ok(DeleteOutcome::Done);
        }

        let mut children = Vec::with_capacity(entries.len() + 1);
        for j in 0..view.cell_count() {
            children.push(IndexInteriorCellRef::parse(view.cell_slice_from_offset(j)?)?.left_child);
        }
        children.push(view.right_most_child().unwrap());
        if !found {
            page = children[i];
            continue;
        }

        // Interior cells are real entries, not separator copies. Prefer
        // the predecessor, then successor. Only move if the source leaf
        // remains occupied AND the new parent cell list fits in bytes.
        for (child, largest) in [(children[i], true), (children[i + 1], false)] {
            let Some((leaf, mut source, k)) = movable_extreme(tx, child, largest, &ancestors)?
            else {
                continue;
            };
            let candidate = &source[k];
            if candidate.key.len() != target.len() {
                return Err(Error::Corrupt(
                    "index replacement key arity mismatch".into(),
                ));
            }
            let order = compare_index_key_slices(&candidate.key, target, orders, Collation::Binary);
            if order
                != if largest {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            {
                return Err(Error::Corrupt("index replacement key out of order".into()));
            }
            let cells = entries
                .iter()
                .enumerate()
                .map(|(j, e)| {
                    encode_index_interior_cell(
                        children[j],
                        if j == i { &candidate.body } else { &e.body },
                    )
                })
                .collect::<Vec<_>>();
            if !cells_fit_in_page(page, BtreePageType::IndexInterior, &cells) {
                continue;
            }
            // No fall-back after mutation: any write/free failure is an
            // error, rolled back by the encompassing StatementGuard.
            let _moved = source.remove(k);
            write_index_leaf(tx, leaf, &source)?;
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                page,
                BtreePageType::IndexInterior,
                children.last().copied(),
                &cells,
            )?;
            free_overflow_chain(tx, entries[i].overflow)?;
            return Ok(DeleteOutcome::Done);
        }
        // Both replacements unavailable (or too large) / an emptied
        // predecessor/successor leaf would require rebalancing. The
        // conservative teaching engine rebuilds the remaining index in
        // the same statement, preserving the catalog's root page.
        return Ok(DeleteOutcome::Rebuild);
    }
}

fn collect_raw_index(
    tx: &impl PageReader,
    page: PageId,
    depth: usize,
    pages: &mut HashSet<PageId>,
    entries: &mut Vec<RawIndexEntry>,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH || !pages.insert(page) {
        return Err(Error::Corrupt(
            "duplicate/cyclic page during index rebuild".into(),
        ));
    }
    let buf = tx.read_page(page)?;
    let view = parse_index_page(page, &buf)?;
    for i in 0..view.cell_count() {
        let slice = view.cell_slice_from_offset(i)?;
        if view.page_type() == BtreePageType::IndexInterior {
            let child = IndexInteriorCellRef::parse(slice)?.left_child;
            collect_raw_index(tx, child, depth + 1, pages, entries)?;
        }
        entries.push(read_raw_entry(tx, view.page_type(), slice)?);
    }
    if let Some(child) = view.right_most_child() {
        collect_raw_index(tx, child, depth + 1, pages, entries)?;
    }
    Ok(())
}

fn rebuild_without_entry(
    tx: &mut impl PageWriter,
    root: PageId,
    target: &[Value],
    orders: &[SortOrder],
) -> Result<bool> {
    let mut pages = HashSet::new();
    let mut entries = Vec::new();
    collect_raw_index(tx, root, 0, &mut pages, &mut entries)?;

    // Validate all full keys and all overflow chain ownership before freeing
    // a page. Moving raw bodies keeps surviving overflow pages allocated.
    if entries.iter().any(|e| e.key.len() != target.len())
        || entries.windows(2).any(|w| {
            compare_index_key_slices(&w[0].key, &w[1].key, orders, Collation::Binary)
                != Ordering::Less
        })
    {
        return Err(Error::Corrupt(
            "invalid key arity/order during index rebuild".into(),
        ));
    }
    let mut all_occupied = pages.clone();
    for entry in &entries {
        let mut cur = entry.overflow;
        while let Some(pid) = cur {
            if !all_occupied.insert(pid) {
                return Err(Error::Corrupt("shared/cyclic index overflow page".into()));
            }
            let page = tx.read_page(pid)?;
            cur = PageId::from_be_bytes_opt(page[..4].try_into().unwrap());
        }
    }
    let pos = entries.partition_point(|e| {
        compare_index_key_slices(&e.key, target, orders, Collation::Binary) == Ordering::Less
    });
    if pos == entries.len()
        || compare_index_key_slices(&entries[pos].key, target, orders, Collation::Binary)
            != Ordering::Equal
    {
        return Ok(false);
    }
    let removed = entries.remove(pos);
    // Deterministic page recycling (and hence deterministic physical layout).
    for page in crate::storage::freelist::collect_freelist_pages(tx)? {
        if all_occupied.contains(&page) {
            return Err(Error::Corrupt(
                "index tree or overflow page on freelist".into(),
            ));
        }
    }
    let mut obsolete = pages.into_iter().filter(|p| *p != root).collect::<Vec<_>>();
    obsolete.sort();
    for page in obsolete {
        free_page(tx, page)?;
    }
    free_overflow_chain(tx, removed.overflow)?;
    write_index_leaf(tx, root, &[])?;
    for entry in entries {
        insert_raw_entry(tx, root, &entry.key, &entry.body, orders)?;
    }
    Ok(true)
}

/// Delete a full index entry. Ordinary leaf edits and safe interior pivot
/// replacement are local. When an empty non-root leaf or oversized replacement
/// needs structural rebalancing, rebuild with the same root page, release all
/// obsolete tree pages, and preserve surviving overflow chains. The fallback is
/// O(n log n), intentionally simpler than SQLite's production sibling balancing.
/// Callers MUST wrap this mutation in a statement savepoint.
pub fn index_btree_delete(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
) -> Result<bool> {
    if cols.len() != orders.len() {
        return Err(Error::Corrupt("index delete key arity mismatch".into()));
    }
    let mut full_key = cols.to_vec();
    full_key.push(Value::Integer(rowid.get()));
    match index_delete_local(tx, root_page, &full_key, orders)? {
        DeleteOutcome::Missing => Ok(false),
        DeleteOutcome::Done => Ok(true),
        DeleteOutcome::Rebuild => rebuild_without_entry(tx, root_page, &full_key, orders),
    }
}

fn has_no_nulls(vals: &[Value]) -> bool {
    !vals.iter().any(Value::is_null)
}

/// Recursively free EVERY page and overflow chain belonging to an Index B-Tree (`DROP TABLE`/`DROP INDEX`).
pub fn free_index_btree(tx: &mut impl PageWriter, root_page: PageId) -> Result<()> {
    free_index_btree_recursive(tx, root_page, 0)
}

fn free_index_btree_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt("Index B-Tree cycle during DROP".into()));
    }
    let buf = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &buf)?;
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
            }
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
        }
        BtreePageType::IndexInterior => {
            let mut children = Vec::with_capacity(view.cell_count() as usize + 1);
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
                children.push(c.left_child);
            }
            children.push(view.right_most_child().unwrap());
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
            for ch in children {
                free_index_btree_recursive(tx, ch, depth + 1)?;
            }
        }
        _ => {}
    }
    free_page(tx, page_id)
}

#[allow(dead_code)]
fn _keep_header_size_used() -> usize {
    HEADER_SIZE
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use tempfile::NamedTempFile;

    use super::*;
    use crate::catalog::Catalog;
    use crate::storage::io::FileStorage;
    use crate::storage::pager::Pager;

    #[test]
    fn read_official_sqlite3_1000_row_index_including_interior_keys_and_overflow() {
        let tmp = NamedTempFile::new().unwrap();
        let sql = "
            PRAGMA page_size=4096;
            CREATE TABLE a(v TEXT);
            INSERT INTO a VALUES(printf('%01200d', 0));
            CREATE INDEX ix_a ON a(v);

            CREATE TABLE b(v INTEGER);
            WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<1000)
              INSERT INTO b SELECT i FROM seq;
            CREATE INDEX ix_b ON b(v);
        ";
        assert!(
            Command::new("sqlite3")
                .arg(tmp.path())
                .arg(sql)
                .status()
                .unwrap()
                .success()
        );

        let pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let catalog = Catalog::load(&pager).unwrap();

        // 1. 1200-byte text index with Overflow Page MUST decode cleanly!
        let ix_a = catalog.indexes.iter().find(|i| i.name == "ix_a").unwrap();
        let entries_a = scan_index_all(&pager, ix_a.root_page, &[SortOrder::Asc]).unwrap();
        assert_eq!(entries_a.len(), 1);
        match &entries_a[0].0[0] {
            Value::Text(s) => assert_eq!(s.len(), 1200),
            other => panic!("expected 1200B text key, got {other:?}"),
        }

        // 2. 1000-row index MUST have `leaf_cells + interior_cells == 1000` with `interior_cells > 0`
        //    and in-order scan MUST return ALL 1000 entries without dropping interior keys!
        let ix_b = catalog.indexes.iter().find(|i| i.name == "ix_b").unwrap();
        let (leaf, interior) = count_index_cells_by_level(&pager, ix_b.root_page).unwrap();
        assert!(
            interior > 0,
            "expected interior keys in ix_b, got leaf={leaf}, interior={interior}"
        );
        assert_eq!(leaf + interior, 1000);

        let entries_b = scan_index_all(&pager, ix_b.root_page, &[SortOrder::Asc]).unwrap();
        assert_eq!(entries_b.len(), 1000);
        for (idx, (cols, _rid)) in entries_b.iter().enumerate() {
            assert_eq!(cols[0], Value::Integer((idx + 1) as i64));
        }
    }
}
