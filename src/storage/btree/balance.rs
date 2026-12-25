use bytes::Bytes;

use crate::error::{Error, Result};
use crate::format::header::HEADER_SIZE;
use crate::storage::btree::cell::{
    TableInteriorCellRef, TableLeafCellRef, encode_table_interior_cell, encode_table_leaf_cell,
};
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_table_page};
use crate::storage::freelist::allocate_page;
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::overflow::free_overflow_chain;
use crate::storage::pager::PageWriter;
use crate::storage::slotted::{
    BtreePageType, build_compacted_page, cell_slot_footprint, cells_fit_in_page,
};
use crate::types::{PageId, RowId};

/// Result of splitting an overflowing B-Tree node into `K >= 2` sibling pages.
///
/// Using variable-length `Vec` instead of a fixed binary pair `(left, right)` allows
/// clean handling of legal variable-length records such as `[1800B, 3000B, 1800B]`
/// that require a 3-way leaf split on 4096-byte pages.
#[derive(Debug)]
pub struct TableSplitResult {
    /// `K` sibling pages in ascending key order (`pages.len() >= 2`).
    pub pages: Vec<PageId>,
    /// `K - 1` separator `RowId`s separating `pages[i]` from `pages[i + 1]`.
    pub separators: Vec<RowId>,
}

enum InsertOutcome {
    FitInPlace,
    Split(TableSplitResult),
}

/// Create a brand-new empty Table B+Tree root leaf page (for `CREATE TABLE`).
pub fn init_empty_table_root(tx: &mut impl PageWriter) -> Result<PageId> {
    let page_id = allocate_page(tx)?;
    let empty: &[Bytes] = &[];
    let buf = build_compacted_page(page_id, BtreePageType::TableLeaf, None, empty, None)?
        .expect("empty leaf always fits");
    tx.write_page(page_id, buf)?;
    Ok(page_id)
}

/// Insert or replace `(rowid, record_payload)` in the Table B+Tree rooted at `root_page`.
///
/// If `replace_existing` is `false` and `rowid` already exists, returns `Err(Error::Constraint)`.
/// Note: `root_page`'s `PageId` NEVER changes even when the root splits downward!
pub fn table_btree_insert(
    tx: &mut impl PageWriter,
    root_page: PageId,
    rowid: RowId,
    record_payload: &[u8],
    replace_existing: bool,
) -> Result<()> {
    match insert_recursive(tx, root_page, rowid, record_payload, replace_existing, 0)? {
        InsertOutcome::FitInPlace => Ok(()),
        InsertOutcome::Split(split) => {
            // Root split: `split.pages` already reside on newly allocated child pages!
            // Rewrite `root_page` itself as the new `TableInterior` parent pointing to `split.pages`.
            let int_cells: Vec<Bytes> = split
                .pages
                .iter()
                .zip(split.separators.iter())
                .map(|(&child, &sep)| encode_table_interior_cell(child, sep))
                .collect();
            let right_most = *split.pages.last().unwrap();
            write_compacted_with_page1_guard(
                tx,
                root_page,
                BtreePageType::TableInterior,
                Some(right_most),
                &int_cells,
            )?;
            Ok(())
        }
    }
}

fn insert_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    rowid: RowId,
    record_payload: &[u8],
    replace_existing: bool,
    depth: usize,
) -> Result<InsertOutcome> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Table B-Tree exceeded MAX_BTREE_DEPTH on insert".into(),
        ));
    }

    let page_arc = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut entries: Vec<(RowId, Bytes, Option<PageId>)> =
                Vec::with_capacity(view.cell_count() as usize + 1);
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                entries.push((
                    c.rowid,
                    Bytes::copy_from_slice(c.raw_cell),
                    c.first_overflow,
                ));
            }

            match entries.binary_search_by_key(&rowid, |(r, _, _)| *r) {
                Ok(pos) => {
                    if !replace_existing {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: duplicate rowid {rowid}"
                        )));
                    }
                    let old_ovf = entries[pos].2;
                    free_overflow_chain(tx, old_ovf)?;
                    let new_cell = encode_table_leaf_cell(tx, rowid, record_payload)?;
                    entries[pos] = (rowid, new_cell, None);
                }
                Err(pos) => {
                    let new_cell = encode_table_leaf_cell(tx, rowid, record_payload)?;
                    entries.insert(pos, (rowid, new_cell, None));
                }
            }

            let raw_cells: Vec<Bytes> = entries.iter().map(|(_, b, _)| b.clone()).collect();
            if cells_fit_in_page(page_id, BtreePageType::TableLeaf, &raw_cells) {
                write_compacted_with_page1_guard(
                    tx,
                    page_id,
                    BtreePageType::TableLeaf,
                    None,
                    &raw_cells,
                )?;
                return Ok(InsertOutcome::FitInPlace);
            }

            // Overflowing leaf: partition into `K >= 2` balanced leaf groups!
            let keyed: Vec<(RowId, Bytes)> = entries.into_iter().map(|(k, b, _)| (k, b)).collect();
            let groups = partition_table_leaf_cells(&keyed)?;
            let is_root = depth == 0;
            let mut result_pages = Vec::with_capacity(groups.len());
            let mut separators = Vec::with_capacity(groups.len() - 1);

            for (g_idx, group) in groups.iter().enumerate() {
                let target_pid = if !is_root && g_idx == 0 {
                    // Reuse `page_id` for the leftmost sibling when splitting a non-root leaf.
                    page_id
                } else {
                    allocate_page(tx)?
                };
                let group_cells: Vec<&[u8]> = group.iter().map(|(_, b)| b.as_ref()).collect();
                write_compacted_with_page1_guard(
                    tx,
                    target_pid,
                    BtreePageType::TableLeaf,
                    None,
                    &group_cells,
                )?;
                result_pages.push(target_pid);
                if g_idx + 1 < groups.len() {
                    // SQLite Table B+Tree separator key is the maximum `rowid` in the left child!
                    separators.push(group.last().unwrap().0);
                }
            }

            Ok(InsertOutcome::Split(TableSplitResult {
                pages: result_pages,
                separators,
            }))
        }

        BtreePageType::TableInterior => {
            // Decode full child list `[c_0, ..., c_n]` and separator keys `[k_0, ..., k_{n-1}]`.
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 3);
            let mut keys = Vec::with_capacity(count + 2);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
                keys.push(c.key);
            }
            children.push(view.right_most_child().unwrap());

            // Locate target child index via binary search on `keys` (`rowid <= keys[idx]` goes to `children[idx]`).
            let child_idx = keys.partition_point(|&k| k < rowid);
            let target_child = children[child_idx];

            match insert_recursive(
                tx,
                target_child,
                rowid,
                record_payload,
                replace_existing,
                depth + 1,
            )? {
                InsertOutcome::FitInPlace => Ok(InsertOutcome::FitInPlace),
                InsertOutcome::Split(child_split) => {
                    // Splice `child_split.pages` in place of `children[child_idx]`
                    // and `child_split.separators` at `keys[child_idx..child_idx]`.
                    children.splice(child_idx..=child_idx, child_split.pages);
                    keys.splice(child_idx..child_idx, child_split.separators);

                    let int_cells: Vec<Bytes> = children[..keys.len()]
                        .iter()
                        .zip(keys.iter())
                        .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                        .collect();
                    let rmc = *children.last().unwrap();

                    if cells_fit_in_page(page_id, BtreePageType::TableInterior, &int_cells) {
                        write_compacted_with_page1_guard(
                            tx,
                            page_id,
                            BtreePageType::TableInterior,
                            Some(rmc),
                            &int_cells,
                        )?;
                        return Ok(InsertOutcome::FitInPlace);
                    }

                    // Interior node split! Partition `(children, keys)` into `K >= 2` interior nodes,
                    // pulling up `K - 1` pivot separator keys between adjacent interior siblings.
                    let is_root = depth == 0;
                    let (groups, pulled_separators) = partition_table_interior(&children, &keys)?;
                    let mut result_pages = Vec::with_capacity(groups.len());

                    for (g_idx, (g_children, g_keys)) in groups.into_iter().enumerate() {
                        let target_pid = if !is_root && g_idx == 0 {
                            page_id
                        } else {
                            allocate_page(tx)?
                        };
                        let g_cells: Vec<Bytes> = g_children[..g_keys.len()]
                            .iter()
                            .zip(g_keys.iter())
                            .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                            .collect();
                        let g_rmc = *g_children.last().unwrap();
                        write_compacted_with_page1_guard(
                            tx,
                            target_pid,
                            BtreePageType::TableInterior,
                            Some(g_rmc),
                            &g_cells,
                        )?;
                        result_pages.push(target_pid);
                    }

                    Ok(InsertOutcome::Split(TableSplitResult {
                        pages: result_pages,
                        separators: pulled_separators,
                    }))
                }
            }
        }
        _ => unreachable!(),
    }
}

/// Partition sorted `(RowId, encoded_cell_bytes)` into `K >= 2` non-empty leaf groups,
/// each guaranteed to fit inside a standard 4096-byte `TableLeaf` page (`4088` usable bytes).
fn partition_table_leaf_cells(cells: &[(RowId, Bytes)]) -> Result<Vec<Vec<(RowId, Bytes)>>> {
    let max_cap = PAGE_SIZE - BtreePageType::TableLeaf.header_size(); // 4088
    let costs: Vec<usize> = cells
        .iter()
        .map(|(_, b)| 2 + cell_slot_footprint(b.len()))
        .collect();
    let total_cost: usize = costs.iter().sum();

    // Fast & optimal 2-way split when possible: pick split point closest to half byte weight.
    if cells.len() >= 2 {
        let mut prefix = 0usize;
        let mut best_split: Option<(usize, usize)> = None;
        for split_at in 1..cells.len() {
            prefix += costs[split_at - 1];
            let suffix = total_cost - prefix;
            if prefix <= max_cap && suffix <= max_cap {
                let diff = prefix.abs_diff(suffix);
                if best_split.is_none_or(|(_, best_diff)| diff < best_diff) {
                    best_split = Some((split_at, diff));
                }
            }
        }
        if let Some((split_at, _)) = best_split {
            return Ok(vec![cells[..split_at].to_vec(), cells[split_at..].to_vec()]);
        }
    }

    // 3-way (or K-way) variable-length fallback (e.g., `[1800B, 3000B, 1800B]` -> 3 leaves!).
    let mut groups: Vec<Vec<(RowId, Bytes)>> = Vec::new();
    let mut cur_group: Vec<(RowId, Bytes)> = Vec::new();
    let mut cur_cost = 0usize;

    for (item, &cost) in cells.iter().zip(costs.iter()) {
        if cost > max_cap {
            return Err(Error::Corrupt(format!(
                "single table leaf cell cost {cost} exceeds page capacity {max_cap}"
            )));
        }
        if !cur_group.is_empty() && cur_cost + cost > max_cap {
            groups.push(std::mem::take(&mut cur_group));
            cur_cost = 0;
        }
        cur_group.push(item.clone());
        cur_cost += cost;
    }
    if !cur_group.is_empty() {
        groups.push(cur_group);
    }
    Ok(groups)
}

type InteriorPartition = (Vec<(Vec<PageId>, Vec<RowId>)>, Vec<RowId>);

/// Partition `(children, keys)` (`children.len() == keys.len() + 1`) into `K >= 2` valid interior nodes,
/// where every resulting interior node has at least 1 key (`>= 2` children) and fits in 4096 bytes.
fn partition_table_interior(children: &[PageId], keys: &[RowId]) -> Result<InteriorPartition> {
    debug_assert_eq!(children.len(), keys.len() + 1);
    if keys.len() < 3 {
        return Err(Error::Corrupt(
            "cannot split TableInterior page with fewer than 3 keys".into(),
        ));
    }

    let mid = keys.len() / 2;
    let pulled_key = keys[mid];
    let left_keys = keys[..mid].to_vec();
    let left_children = children[..=mid].to_vec();
    let right_keys = keys[mid + 1..].to_vec();
    let right_children = children[mid + 1..].to_vec();

    Ok((
        vec![(left_children, left_keys), (right_children, right_keys)],
        vec![pulled_key],
    ))
}

pub(crate) fn write_compacted_with_page1_guard<S: AsRef<[u8]>>(
    tx: &mut impl PageWriter,
    page_id: PageId,
    page_type: BtreePageType,
    right_most_child: Option<PageId>,
    cells: &[S],
) -> Result<()> {
    let mut p1_hdr = [0u8; HEADER_SIZE];
    let hdr_opt = if page_id.is_root_page() {
        tx.header().encode(&mut p1_hdr)?;
        Some(&p1_hdr)
    } else {
        None
    };

    let buf: PageBuf = build_compacted_page(page_id, page_type, right_most_child, cells, hdr_opt)?
        .ok_or_else(|| {
            Error::Execution(format!(
                "compacted cells unexpectedly exceeded 4096-byte page capacity on {page_id}"
            ))
        })?;
    tx.write_page(page_id, buf)
}
