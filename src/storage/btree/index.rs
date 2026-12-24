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
                let prefix_len = key_prefix.len().min(vals.len());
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
/// (never duplicated in children) and supports variable-length multi-way (`K >= 2`) splits.
pub fn index_btree_insert(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
    unique: bool,
) -> Result<()> {
    let mut full_key = Vec::with_capacity(cols.len() + 1);
    full_key.extend_from_slice(cols);
    full_key.push(Value::Integer(rowid.get()));
    let encoded_payload = encode_record(&full_key)?;
    let new_leaf_body = encode_index_leaf_cell(tx, &encoded_payload)?;

    match index_insert_recursive(tx, root_page, &full_key, &new_leaf_body, orders, unique, 0)? {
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
    unique: bool,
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
                entries.push((decoded, Bytes::copy_from_slice(c.raw_cell)));
            }

            let pos = entries.partition_point(|(k, _)| {
                compare_index_key_slices(k, full_key, orders, Collation::Binary) == Ordering::Less
            });
            if unique && pos < entries.len() {
                let existing = &entries[pos].0;
                let prefix_len = full_key.len() - 1;
                if has_no_nulls(&full_key[..prefix_len])
                    && compare_index_key_slices(
                        &existing[..prefix_len],
                        &full_key[..prefix_len],
                        orders,
                        Collation::Binary,
                    ) == Ordering::Equal
                {
                    return Err(Error::Constraint(
                        "UNIQUE constraint failed on index".into(),
                    ));
                }
            }
            if pos > 0 && unique {
                let existing = &entries[pos - 1].0;
                let prefix_len = full_key.len() - 1;
                if has_no_nulls(&full_key[..prefix_len])
                    && compare_index_key_slices(
                        &existing[..prefix_len],
                        &full_key[..prefix_len],
                        orders,
                        Collation::Binary,
                    ) == Ordering::Equal
                {
                    return Err(Error::Constraint(
                        "UNIQUE constraint failed on index".into(),
                    ));
                }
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
                children.push(c.left_child);
                leaf_bodies.push(Bytes::copy_from_slice(c.leaf_body));
                decoded_keys.push(decoded);
            }
            children.push(view.right_most_child().unwrap());

            let child_idx = decoded_keys.partition_point(|k| {
                compare_index_key_slices(k, full_key, orders, Collation::Binary) == Ordering::Less
            });
            if unique && child_idx < decoded_keys.len() {
                let prefix_len = full_key.len() - 1;
                if has_no_nulls(&full_key[..prefix_len])
                    && compare_index_key_slices(
                        &decoded_keys[child_idx][..prefix_len],
                        &full_key[..prefix_len],
                        orders,
                        Collation::Binary,
                    ) == Ordering::Equal
                {
                    return Err(Error::Constraint(
                        "UNIQUE constraint failed on index".into(),
                    ));
                }
            }

            let target_child = children[child_idx];
            match index_insert_recursive(
                tx,
                target_child,
                full_key,
                new_leaf_body,
                orders,
                unique,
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
                    let mid = leaf_bodies.len() / 2;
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

/// Partition an overflowing list of `IndexLeaf` cells into `K >= 2` leaf groups plus `K - 1`
/// **moved** pivot cells promoted up to the parent `0x02` interior node.
fn partition_index_leaf_promote(cells: &[Bytes]) -> Result<(Vec<Vec<Bytes>>, Vec<Bytes>)> {
    let max_cap = crate::storage::io::PAGE_SIZE - BtreePageType::IndexLeaf.header_size();
    if cells.len() >= 3 {
        let mid = cells.len() / 2;
        let left = &cells[..mid];
        let right = &cells[mid + 1..];
        let l_cost: usize = left.iter().map(|b| 2 + cell_slot_footprint(b.len())).sum();
        let r_cost: usize = right.iter().map(|b| 2 + cell_slot_footprint(b.len())).sum();
        if l_cost <= max_cap && r_cost <= max_cap {
            return Ok((
                vec![left.to_vec(), right.to_vec()],
                vec![cells[mid].clone()],
            ));
        }
    }

    // Variable-length multi-way fallback: `[g0], promoted[0], [g1], promoted[1], [g2], ...`
    let mut groups: Vec<Vec<Bytes>> = Vec::new();
    let mut promoted: Vec<Bytes> = Vec::new();
    let mut cur: Vec<Bytes> = Vec::new();
    let mut cur_cost = 0usize;

    for (idx, cell) in cells.iter().enumerate() {
        let cost = 2 + cell_slot_footprint(cell.len());
        if !cur.is_empty() && cur_cost + cost > max_cap {
            groups.push(std::mem::take(&mut cur));
            cur_cost = 0;
            if idx + 1 < cells.len() {
                promoted.push(cell.clone());
                continue;
            }
        }
        cur.push(cell.clone());
        cur_cost += cost;
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    if groups.len() != promoted.len() + 1 {
        // Ensure strict invariant: `groups.len() == promoted.len() + 1`
        while promoted.len() + 1 > groups.len() {
            let p = promoted.pop().unwrap();
            groups.push(vec![p]);
        }
    }
    Ok((groups, promoted))
}

/// Delete a composite index entry `[col_0, ..., col_{k-1}, rowid]` from the Index B-Tree.
///
/// Handles the critical SQLite Index B-Tree case where the deleted entry resides inside an
/// **`0x02` interior node**: extracts the maximum predecessor entry from `left_child`'s
/// rightmost leaf, replaces the interior slot with it, and removes the predecessor from the leaf!
pub fn index_btree_delete(
    tx: &mut impl PageWriter,
    root_page: PageId,
    cols: &[Value],
    rowid: RowId,
    orders: &[SortOrder],
) -> Result<bool> {
    let mut full_key = Vec::with_capacity(cols.len() + 1);
    full_key.extend_from_slice(cols);
    full_key.push(Value::Integer(rowid.get()));

    let removed = index_delete_recursive(tx, root_page, &full_key, orders, 0)?;
    if !removed {
        return Ok(false);
    }

    // Collapse empty root interior node if it shrank to 0 cells.
    let root_buf = tx.read_page(root_page)?;
    let root_view = parse_index_page(root_page, &root_buf)?;
    if root_view.page_type() == BtreePageType::IndexInterior && root_view.cell_count() == 0 {
        let child = root_view.right_most_child().unwrap();
        let child_buf = tx.read_page(child)?;
        let child_view = parse_index_page(child, &child_buf)?;
        let mut raw_cells = Vec::with_capacity(child_view.cell_count() as usize);
        for i in 0..child_view.cell_count() {
            let slice = child_view.cell_slice_from_offset(i)?;
            let raw = match child_view.page_type() {
                BtreePageType::IndexLeaf => IndexLeafCellRef::parse(slice)?.raw_cell,
                BtreePageType::IndexInterior => IndexInteriorCellRef::parse(slice)?.raw_cell,
                _ => unreachable!(),
            };
            raw_cells.push(Bytes::copy_from_slice(raw));
        }
        if cells_fit_in_page(root_page, child_view.page_type(), &raw_cells) {
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                root_page,
                child_view.page_type(),
                child_view.right_most_child(),
                &raw_cells,
            )?;
            free_page(tx, child)?;
        }
    }

    Ok(true)
}

fn index_delete_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    target_key: &[Value],
    orders: &[SortOrder],
    depth: usize,
) -> Result<bool> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Index B-Tree depth exceeded on delete".into(),
        ));
    }
    let page_arc = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::IndexLeaf => {
            let mut entries = Vec::with_capacity(view.cell_count() as usize);
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                let payload = c.read_full_payload(tx)?;
                let decoded = decode_record(&payload)?;
                entries.push((
                    decoded,
                    Bytes::copy_from_slice(c.raw_cell),
                    c.first_overflow,
                ));
            }
            let Some(pos) = entries.iter().position(|(k, _, _)| {
                compare_index_key_slices(k, target_key, orders, Collation::Binary)
                    == Ordering::Equal
            }) else {
                return Ok(false);
            };
            let (_, _, old_ovf) = entries.remove(pos);
            free_overflow_chain(tx, old_ovf)?;
            let remaining: Vec<Bytes> = entries.into_iter().map(|(_, b, _)| b).collect();
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::IndexLeaf,
                None,
                &remaining,
            )?;
            Ok(true)
        }
        BtreePageType::IndexInterior => {
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 1);
            let mut leaf_bodies = Vec::with_capacity(count);
            let mut ovf_ptrs = Vec::with_capacity(count);
            let mut keys = Vec::with_capacity(count);

            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                let payload = c.read_full_payload(tx)?;
                let decoded = decode_record(&payload)?;
                children.push(c.left_child);
                leaf_bodies.push(Bytes::copy_from_slice(c.leaf_body));
                ovf_ptrs.push(c.first_overflow);
                keys.push(decoded);
            }
            children.push(view.right_most_child().unwrap());

            let idx = keys.partition_point(|k| {
                compare_index_key_slices(k, target_key, orders, Collation::Binary) == Ordering::Less
            });

            if idx < keys.len()
                && compare_index_key_slices(&keys[idx], target_key, orders, Collation::Binary)
                    == Ordering::Equal
            {
                // Target lives directly inside THIS `0x02` interior node!
                // Replace with rightmost predecessor from `children[idx]`.
                let Some((pred_body, _pred_key)) =
                    pop_rightmost_entry(tx, children[idx], depth + 1)?
                else {
                    return Ok(false);
                };
                free_overflow_chain(tx, ovf_ptrs[idx])?;
                leaf_bodies[idx] = pred_body;

                let int_cells: Vec<Bytes> = children[..leaf_bodies.len()]
                    .iter()
                    .zip(leaf_bodies.iter())
                    .map(|(&ch, b)| encode_index_interior_cell(ch, b))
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
                }
                return Ok(true);
            }

            index_delete_recursive(tx, children[idx], target_key, orders, depth + 1)
        }
        _ => unreachable!(),
    }
}

fn pop_rightmost_entry(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<Option<(Bytes, Vec<Value>)>> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Index B-Tree cycle in pop_rightmost_entry".into(),
        ));
    }
    let page_arc = tx.read_page(page_id)?;
    let view = parse_index_page(page_id, &page_arc)?;
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            if view.cell_count() == 0 {
                return Ok(None);
            }
            let last_idx = view.cell_count() - 1;
            let last_cell = IndexLeafCellRef::parse(view.cell_slice_from_offset(last_idx)?)?;
            let payload = last_cell.read_full_payload(tx)?;
            let decoded = decode_record(&payload)?;
            let body = Bytes::copy_from_slice(last_cell.raw_cell);

            let mut remaining = Vec::with_capacity(last_idx as usize);
            for i in 0..last_idx {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                remaining.push(Bytes::copy_from_slice(c.raw_cell));
            }
            crate::storage::btree::balance::write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::IndexLeaf,
                None,
                &remaining,
            )?;
            Ok(Some((body, decoded)))
        }
        BtreePageType::IndexInterior => {
            let rmc = view.right_most_child().unwrap();
            pop_rightmost_entry(tx, rmc, depth + 1)
        }
        _ => unreachable!(),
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
