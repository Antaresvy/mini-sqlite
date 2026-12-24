use bytes::Bytes;

use crate::error::{Error, Result};
use crate::format::header::HEADER_SIZE;
use crate::storage::btree::cell::{
    TableInteriorCellRef, TableLeafCellRef, encode_table_interior_cell, encode_table_leaf_cell,
};
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_table_page};
use crate::storage::btree::table::max_table_rowid;
use crate::storage::freelist::{allocate_page, free_page};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::overflow::free_overflow_chain;
use crate::storage::pager::PageWriter;
use crate::storage::slotted::{
    BtreePageType, build_compacted_page, cell_slot_footprint, cells_fit_in_page,
    required_page_bytes,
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

/// Delete `target` from the Table B+Tree rooted at `root_page`, freeing any overflow chain,
/// coalescing empty/underfull sibling pages back to the Freelist, and collapsing an empty root.
///
/// Returns `Ok(true)` if the row existed and was deleted, or `Ok(false)` if not found.
pub fn table_btree_delete(
    tx: &mut impl PageWriter,
    root_page: PageId,
    target: RowId,
) -> Result<bool> {
    let deleted = delete_recursive(tx, root_page, target, 0)?;
    if !deleted {
        return Ok(false);
    }

    // Check if `root_page` is an interior node that shrank to 0 cells (only `right_most_child` left)
    // and can collapse its sole child back into `root_page` (shrinking tree height!).
    let root_buf = tx.read_page(root_page)?;
    let root_view = parse_table_page(root_page, &root_buf)?;
    if root_view.page_type() == BtreePageType::TableInterior && root_view.cell_count() == 0 {
        let sole_child = root_view.right_most_child().unwrap();
        let child_buf = tx.read_page(sole_child)?;
        let child_view = parse_table_page(sole_child, &child_buf)?;

        let mut raw_cells: Vec<Bytes> = Vec::with_capacity(child_view.cell_count() as usize);
        for i in 0..child_view.cell_count() {
            let slice = child_view.cell_slice_from_offset(i)?;
            let raw = match child_view.page_type() {
                BtreePageType::TableLeaf => TableLeafCellRef::parse(slice)?.raw_cell,
                BtreePageType::TableInterior => TableInteriorCellRef::parse(slice)?.raw_cell,
                _ => unreachable!(),
            };
            raw_cells.push(Bytes::copy_from_slice(raw));
        }

        if cells_fit_in_page(root_page, child_view.page_type(), &raw_cells) {
            write_compacted_with_page1_guard(
                tx,
                root_page,
                child_view.page_type(),
                child_view.right_most_child(),
                &raw_cells,
            )?;
            free_page(tx, sole_child)?;
        }
    }

    Ok(true)
}

fn delete_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    target: RowId,
    depth: usize,
) -> Result<bool> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Table B-Tree exceeded MAX_BTREE_DEPTH on delete".into(),
        ));
    }

    let page_arc = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &page_arc)?;

    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut entries: Vec<(RowId, Bytes, Option<PageId>)> =
                Vec::with_capacity(view.cell_count() as usize);
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                entries.push((
                    c.rowid,
                    Bytes::copy_from_slice(c.raw_cell),
                    c.first_overflow,
                ));
            }
            let Ok(pos) = entries.binary_search_by_key(&target, |(r, _, _)| *r) else {
                return Ok(false);
            };
            let (_, _, old_ovf) = entries.remove(pos);
            free_overflow_chain(tx, old_ovf)?;

            let remaining: Vec<Bytes> = entries.into_iter().map(|(_, b, _)| b).collect();
            write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::TableLeaf,
                None,
                &remaining,
            )?;
            Ok(true)
        }

        BtreePageType::TableInterior => {
            let count = view.cell_count() as usize;
            let mut children = Vec::with_capacity(count + 1);
            let mut keys = Vec::with_capacity(count);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
                keys.push(c.key);
            }
            children.push(view.right_most_child().unwrap());

            let child_idx = keys.partition_point(|&k| k < target);
            let child_pid = children[child_idx];
            if !delete_recursive(tx, child_pid, target, depth + 1)? {
                return Ok(false);
            }

            // Rebalance `child_pid` if it became empty or underfull (< 35% full).
            rebalance_table_child(tx, page_id, &mut children, &mut keys, child_idx)?;

            let int_cells: Vec<Bytes> = children[..keys.len()]
                .iter()
                .zip(keys.iter())
                .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                .collect();
            let rmc = *children.last().unwrap();
            write_compacted_with_page1_guard(
                tx,
                page_id,
                BtreePageType::TableInterior,
                Some(rmc),
                &int_cells,
            )?;
            Ok(true)
        }
        _ => unreachable!(),
    }
}

/// Rebalance `children[child_idx]` after a deletion so:
/// 1. Empty or sparse leaves merge with an adjacent sibling and return freed pages to Freelist.
/// 2. Non-root interior pages NEVER remain with 0 cells (`SQLite PRAGMA integrity_check` invariant!).
/// 3. `PageId::ROOT` (`Page 1`) only merges its last two children if the merged result fits inside `Page 1` (3996B).
fn rebalance_table_child(
    tx: &mut impl PageWriter,
    parent_id: PageId,
    children: &mut Vec<PageId>,
    keys: &mut Vec<RowId>,
    child_idx: usize,
) -> Result<()> {
    let child_pid = children[child_idx];
    let child_buf = tx.read_page(child_pid)?;
    let child_view = parse_table_page(child_pid, &child_buf)?;

    match child_view.page_type() {
        BtreePageType::TableLeaf => {
            let child_cells = extract_leaf_raw_cells(&child_view)?;
            let used = required_page_bytes(child_pid, BtreePageType::TableLeaf, &child_cells);
            if !child_cells.is_empty() && used >= PAGE_SIZE / 3 {
                return Ok(());
            }

            // Pick an adjacent sibling to attempt merging (`left_idx, right_idx`).
            let (left_idx, right_idx) = if child_idx > 0 {
                (child_idx - 1, child_idx)
            } else if children.len() >= 2 {
                (0, 1)
            } else {
                return Ok(());
            };

            let left_pid = children[left_idx];
            let right_pid = children[right_idx];
            let left_buf = tx.read_page(left_pid)?;
            let right_buf = tx.read_page(right_pid)?;
            let left_view = parse_table_page(left_pid, &left_buf)?;
            let right_view = parse_table_page(right_pid, &right_buf)?;
            if left_view.page_type() != BtreePageType::TableLeaf
                || right_view.page_type() != BtreePageType::TableLeaf
            {
                return Ok(());
            }

            let mut merged = extract_leaf_raw_cells(&left_view)?;
            let right_cells = extract_leaf_raw_cells(&right_view)?;
            merged.extend(right_cells.iter().cloned());

            // Guard for Page 1: if merging the last 2 children of Page 1, ensure the merged leaf can collapse into Page 1!
            let collapsing_into_page1 = parent_id.is_root_page() && children.len() == 2;
            let capacity_target = if collapsing_into_page1 {
                PageId::ROOT
            } else {
                left_pid
            };

            if cells_fit_in_page(capacity_target, BtreePageType::TableLeaf, &merged) {
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableLeaf,
                    None,
                    &merged,
                )?;
                free_page(tx, right_pid)?;
                children.remove(right_idx);
                keys.remove(left_idx);
                // Refresh separator key for `left_pid` if `left_idx < keys.len()`.
                if left_idx < keys.len()
                    && let Some(max_k) = max_table_rowid(tx, left_pid)?
                {
                    keys[left_idx] = max_k;
                }
            } else if child_cells.is_empty() {
                // `child_pid` had 0 cells, yet `collapsing_into_page1` prevented merging into Page 1 because sibling > 3988B:
                // redistribute half of sibling's cells so neither leaf is empty!
                let all_keyed: Vec<(RowId, Bytes)> = merged
                    .into_iter()
                    .map(|b| {
                        let c = TableLeafCellRef::parse(&b).unwrap();
                        (c.rowid, b)
                    })
                    .collect();
                let split = partition_table_leaf_cells(&all_keyed)?;
                if split.len() == 2 {
                    let l_raw: Vec<Bytes> = split[0].iter().map(|(_, b)| b.clone()).collect();
                    let r_raw: Vec<Bytes> = split[1].iter().map(|(_, b)| b.clone()).collect();
                    write_compacted_with_page1_guard(
                        tx,
                        left_pid,
                        BtreePageType::TableLeaf,
                        None,
                        &l_raw,
                    )?;
                    write_compacted_with_page1_guard(
                        tx,
                        right_pid,
                        BtreePageType::TableLeaf,
                        None,
                        &r_raw,
                    )?;
                    keys[left_idx] = split[0].last().unwrap().0;
                }
            }
            Ok(())
        }

        BtreePageType::TableInterior => {
            if child_view.cell_count() > 0 {
                return Ok(());
            }
            // Non-root interior child reached 0 cells (only `sole_grandchild` left).
            // Merge or borrow with an adjacent interior sibling so NO interior page ever stays at 0 cells!
            let (left_idx, right_idx) = if child_idx > 0 {
                (child_idx - 1, child_idx)
            } else if children.len() >= 2 {
                (0, 1)
            } else {
                return Ok(());
            };

            let left_pid = children[left_idx];
            let right_pid = children[right_idx];
            let left_buf = tx.read_page(left_pid)?;
            let right_buf = tx.read_page(right_pid)?;
            let left_view = parse_table_page(left_pid, &left_buf)?;
            let right_view = parse_table_page(right_pid, &right_buf)?;
            let (mut l_ch, mut l_keys) = extract_interior_children_keys(&left_view)?;
            let (r_ch, r_keys) = extract_interior_children_keys(&right_view)?;

            // Separator key between `l_ch.last()` and `r_ch.first()` is `max_table_rowid(l_ch.last())`.
            let bridge_key = max_table_rowid(tx, *l_ch.last().unwrap())?.unwrap_or(keys[left_idx]);
            l_keys.push(bridge_key);
            l_keys.extend(r_keys);
            l_ch.extend(r_ch);

            let merged_cells: Vec<Bytes> = l_ch[..l_keys.len()]
                .iter()
                .zip(l_keys.iter())
                .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                .collect();
            let collapsing_into_page1 = parent_id.is_root_page() && children.len() == 2;
            let cap_target = if collapsing_into_page1 {
                PageId::ROOT
            } else {
                left_pid
            };

            if cells_fit_in_page(cap_target, BtreePageType::TableInterior, &merged_cells) {
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableInterior,
                    Some(*l_ch.last().unwrap()),
                    &merged_cells,
                )?;
                free_page(tx, right_pid)?;
                children.remove(right_idx);
                keys.remove(left_idx);
                if left_idx < keys.len()
                    && let Some(max_k) = max_table_rowid(tx, left_pid)?
                {
                    keys[left_idx] = max_k;
                }
            } else {
                // Redistribute `l_ch` / `l_keys` evenly across `left_pid` and `right_pid`!
                let (parts, pulled) = partition_table_interior(&l_ch, &l_keys)?;
                let (lc, lk) = &parts[0];
                let (rc, rk) = &parts[1];
                let l_cells: Vec<Bytes> = lc[..lk.len()]
                    .iter()
                    .zip(lk.iter())
                    .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                    .collect();
                let r_cells: Vec<Bytes> = rc[..rk.len()]
                    .iter()
                    .zip(rk.iter())
                    .map(|(&ch, &k)| encode_table_interior_cell(ch, k))
                    .collect();
                write_compacted_with_page1_guard(
                    tx,
                    left_pid,
                    BtreePageType::TableInterior,
                    Some(*lc.last().unwrap()),
                    &l_cells,
                )?;
                write_compacted_with_page1_guard(
                    tx,
                    right_pid,
                    BtreePageType::TableInterior,
                    Some(*rc.last().unwrap()),
                    &r_cells,
                )?;
                keys[left_idx] = pulled[0];
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

fn extract_leaf_raw_cells(
    view: &crate::storage::slotted::SlottedPageRef<'_>,
) -> Result<Vec<Bytes>> {
    let mut out = Vec::with_capacity(view.cell_count() as usize);
    for i in 0..view.cell_count() {
        let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
        out.push(Bytes::copy_from_slice(c.raw_cell));
    }
    Ok(out)
}

fn extract_interior_children_keys(
    view: &crate::storage::slotted::SlottedPageRef<'_>,
) -> Result<(Vec<PageId>, Vec<RowId>)> {
    let n = view.cell_count() as usize;
    let mut ch = Vec::with_capacity(n + 1);
    let mut ks = Vec::with_capacity(n);
    for i in 0..view.cell_count() {
        let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
        ch.push(c.left_child);
        ks.push(c.key);
    }
    ch.push(view.right_most_child().unwrap());
    Ok((ch, ks))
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

/// Recursively free EVERY page and overflow chain belonging to a Table B+Tree (`DROP TABLE`).
pub fn free_table_btree(tx: &mut impl PageWriter, root_page: PageId) -> Result<()> {
    free_table_btree_recursive(tx, root_page, 0)
}

fn free_table_btree_recursive(
    tx: &mut impl PageWriter,
    page_id: PageId,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        return Err(Error::Corrupt(
            "Table B-Tree cycle during DROP TABLE".into(),
        ));
    }
    let buf = tx.read_page(page_id)?;
    let view = parse_table_page(page_id, &buf)?;
    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut ovfs = Vec::new();
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if c.first_overflow.is_some() {
                    ovfs.push(c.first_overflow);
                }
            }
            for ovf in ovfs {
                free_overflow_chain(tx, ovf)?;
            }
        }
        BtreePageType::TableInterior => {
            let mut children = Vec::with_capacity(view.cell_count() as usize + 1);
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                children.push(c.left_child);
            }
            children.push(view.right_most_child().unwrap());
            for ch in children {
                free_table_btree_recursive(tx, ch, depth + 1)?;
            }
        }
        _ => {}
    }
    free_page(tx, page_id)
}
