use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use crate::catalog::{Catalog, IndexMeta, SortOrder, TableMeta};
use crate::error::Result;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_index_key_slices;
use crate::storage::btree::cell::{
    IndexInteriorCellRef, IndexLeafCellRef, TableInteriorCellRef, TableLeafCellRef,
};
use crate::storage::btree::index::scan_index_all;
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_index_page, parse_table_page};
use crate::storage::btree::table::scan_table_all;
use crate::storage::freelist::collect_freelist_pages;
use crate::storage::pager::PageReader;
use crate::storage::slotted::BtreePageType;
use crate::types::{PageId, RowId, Value};

/// Full-database structural & semantic integrity verifier checking:
/// 1. `sqlite_schema` readability & Catalog invariants
/// 2. Freelist chain validity & absence of cycles
/// 3. Exhaustive page ownership (orphan detection + duplicate page ref short-circuit guard)
/// 4. Table B+Tree rowid bounds/shape, Index B-Tree ordering/shape, full key/rowid bijection,
///    and independent UNIQUE prefix verification of both index entries and table-derived keys.
pub fn run_integrity_check(reader: &impl PageReader) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let total_pages = reader.page_count();
    let mut owners: BTreeMap<u32, String> = BTreeMap::new();

    // 1. Walk `sqlite_schema` (rooted at Page 1)
    walk_table_pages(
        reader,
        PageId::ROOT,
        "sqlite_schema",
        TableBounds::default(),
        &mut None,
        &mut owners,
        &mut problems,
    )?;

    // 2. Walk Freelist
    match collect_freelist_pages(reader) {
        Ok(free_pages) => {
            for pid in free_pages {
                let _ = claim_page(&mut owners, pid, "freelist", &mut problems);
            }
        }
        Err(e) => problems.push(format!("freelist error: {e}")),
    }

    // 3. Load Catalog and verify every Table & Index B-Tree + full index key/rowid consistency
    let catalog = Catalog::load(reader)?;
    for tbl in &catalog.tables {
        let tag = format!("table '{}'", tbl.name);
        walk_table_pages(
            reader,
            tbl.root_page,
            &tag,
            TableBounds::default(),
            &mut None,
            &mut owners,
            &mut problems,
        )?;
        let table_rows = scan_table_all(reader, tbl.root_page)?
            .into_iter()
            .map(|(rid, values)| Ok((rid, tbl.materialize_row(values)?)))
            .collect::<Result<Vec<_>>>()?;
        if table_rows.windows(2).any(|w| w[0].0 >= w[1].0) {
            problems.push(format!(
                "out-of-order or duplicate rowid in table {}",
                tbl.name
            ));
        }
        let row_map: BTreeMap<RowId, Vec<Value>> = table_rows.iter().cloned().collect();

        for ix in catalog.indexes_for_table(&tbl.name) {
            let ix_tag = format!("index '{}'", ix.name);
            let mut leaf_depth = None;
            walk_index_pages(
                reader,
                ix.root_page,
                &ix_tag,
                0,
                &mut leaf_depth,
                &mut owners,
                &mut problems,
            )?;

            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let ix_entries = scan_index_all(reader, ix.root_page, &orders)?;

            // Full keys include rowid as the final ascending tie breaker.
            // Their strict order and uniqueness are independent of SQL UNIQUE.
            for w in ix_entries.windows(2) {
                let ord = compare_index_key_slices(&w[0].0, &w[1].0, &orders, Collation::Binary)
                    .then_with(|| w[0].1.cmp(&w[1].1));
                if ord != Ordering::Less {
                    problems.push(format!(
                        "out-of-order or duplicate full key in index {}",
                        ix.name
                    ));
                    break;
                }
            }
            if ix.unique && has_duplicate_unique_prefix(&ix_entries, &orders) {
                problems.push(format!("non-unique entry in index {}", ix.name));
            }

            // Derive keys independently from each physical table row instead
            // of assuming that a row count match proves index correctness.
            let expected: BTreeMap<RowId, Vec<Value>> = row_map
                .iter()
                .map(|(rid, vals)| (*rid, expected_index_key(tbl, ix, *rid, vals)))
                .collect();
            if ix.unique {
                let mut table_keys = expected
                    .iter()
                    .map(|(r, v)| (v.clone(), *r))
                    .collect::<Vec<_>>();
                table_keys.sort_by(|a, b| {
                    compare_index_key_slices(&a.0, &b.0, &orders, Collation::Binary)
                        .then_with(|| a.1.cmp(&b.1))
                });
                if has_duplicate_unique_prefix(&table_keys, &orders) {
                    problems.push(format!(
                        "duplicate table keys violate UNIQUE index {}",
                        ix.name
                    ));
                }
            }

            let mut seen_rowids = HashSet::new();
            for (idx_cols, rid) in &ix_entries {
                if idx_cols.len() != ix.columns.len() {
                    problems.push(format!("wrong key arity in index {}", ix.name));
                }
                if !seen_rowids.insert(*rid) {
                    problems.push(format!("duplicate row {} in index {}", rid.get(), ix.name));
                }
                let Some(tbl_key) = expected.get(rid) else {
                    problems.push(format!(
                        "row {} in index {} missing from table {}",
                        rid.get(),
                        ix.name,
                        tbl.name
                    ));
                    continue;
                };
                if compare_index_key_slices(idx_cols, tbl_key, &orders, Collation::Binary)
                    != Ordering::Equal
                {
                    problems.push(format!(
                        "row {} missing from index {} (key mismatch)",
                        rid.get(),
                        ix.name
                    ));
                }
            }
            for (rid, _) in &table_rows {
                if !seen_rowids.contains(rid) {
                    problems.push(format!("row {} missing from index {}", rid.get(), ix.name));
                }
            }
            if ix_entries.len() != table_rows.len() {
                problems.push(format!(
                    "wrong # of entries in index {}: found {}, expected {}",
                    ix.name,
                    ix_entries.len(),
                    table_rows.len()
                ));
            }
        }
    }

    // 4. Verify EVERY physical page `1..=total_pages` is accounted for!
    for pno in 1..=total_pages {
        if !owners.contains_key(&pno) {
            problems.push(format!("Page {pno}: never used"));
        }
    }

    Ok(problems)
}

fn expected_index_key(tbl: &TableMeta, ix: &IndexMeta, rid: RowId, vals: &[Value]) -> Vec<Value> {
    ix.columns
        .iter()
        .map(|ic| {
            if tbl.rowid_alias_col == Some(ic.table_col_idx) {
                Value::Integer(rid.get())
            } else {
                vals.get(ic.table_col_idx).cloned().unwrap_or(Value::Null)
            }
        })
        .collect()
}

fn has_duplicate_unique_prefix(keys: &[(Vec<Value>, RowId)], orders: &[SortOrder]) -> bool {
    keys.windows(2).any(|w| {
        !w[0].0.iter().any(Value::is_null)
            && !w[1].0.iter().any(Value::is_null)
            && compare_index_key_slices(&w[0].0, &w[1].0, orders, Collation::Binary)
                == Ordering::Equal
    })
}

/// Returns `true` if `pid` was newly claimed, or `false` if already visited (caller MUST stop recursing!).
fn claim_page(
    owners: &mut BTreeMap<u32, String>,
    pid: PageId,
    owner: &str,
    problems: &mut Vec<String>,
) -> bool {
    if let Some(prev) = owners.get(&pid.get()) {
        problems.push(format!(
            "Page {}: referenced multiple times (by '{}' and '{}')",
            pid.get(),
            prev,
            owner
        ));
        return false;
    }
    owners.insert(pid.get(), owner.to_string());
    true
}

fn walk_overflow_pages(
    reader: &impl PageReader,
    first: Option<PageId>,
    owner: &str,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let mut cur = first;
    while let Some(pid) = cur {
        if !claim_page(owners, pid, owner, problems) {
            break;
        }
        let page = reader.read_page(pid)?;
        cur = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
    }
    Ok(())
}

/// Bounds inherited from all ancestors. Table dividers route rowids
/// `<= key` to the left and `> key` to the right. A divider need not
/// equal the surviving left subtree's maximum after deletion.
#[derive(Clone, Copy, Default)]
struct TableBounds {
    depth: usize,
    lower_exclusive: Option<RowId>,
    upper_inclusive: Option<RowId>,
}

impl TableBounds {
    fn contains(self, rowid: RowId) -> bool {
        self.lower_exclusive.is_none_or(|lower| rowid > lower)
            && self.upper_inclusive.is_none_or(|upper| rowid <= upper)
    }

    fn child(self, lower_exclusive: Option<RowId>, upper_inclusive: Option<RowId>) -> Self {
        Self {
            depth: self.depth + 1,
            lower_exclusive,
            upper_inclusive,
        }
    }
}

fn walk_table_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    bounds: TableBounds,
    leaf_depth: &mut Option<usize>,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let depth = bounds.depth;
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Table B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    if !claim_page(owners, pid, owner, problems) {
        return Ok(());
    }
    let buf = reader.read_page(pid)?;
    let view = parse_table_page(pid, &buf)?;
    let mut cell_lengths = Vec::with_capacity(view.cell_count() as usize);
    // Empty root leaves are legitimate. Page 1 alone may also be a
    // zero-key interior virtual root, because its 100-byte database
    // header leaves less space than its ordinary-page child.
    if view.cell_count() == 0
        && (depth > 0 || (view.page_type().is_interior() && !pid.is_root_page()))
    {
        problems.push(format!("invalid empty table page {pid} in {owner}"));
    }
    match view.page_type() {
        BtreePageType::TableLeaf => {
            if let Some(expected_depth) = *leaf_depth {
                if depth != expected_depth {
                    problems.push(format!("unbalanced table leaf at {pid} in {owner}"));
                }
            } else {
                *leaf_depth = Some(depth);
            }
            let mut prev_rowid = None;
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                cell_lengths.push(c.raw_cell.len());
                if let Some(prev) = prev_rowid
                    && c.rowid <= prev
                {
                    problems.push(format!("out-of-order rowid on {pid} in {owner}"));
                }
                if !bounds.contains(c.rowid) {
                    problems.push(format!(
                        "rowid {} outside table separator bounds on {pid} in {owner}",
                        c.rowid
                    ));
                }
                prev_rowid = Some(c.rowid);
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
            }
        }
        BtreePageType::TableInterior => {
            let mut lower = bounds.lower_exclusive;
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                cell_lengths.push(c.raw_cell.len());
                if !bounds.contains(c.key) || lower.is_some_and(|l| c.key <= l) {
                    problems.push(format!(
                        "out-of-order or out-of-bounds table separator {} on {pid} in {owner}",
                        c.key
                    ));
                }
                walk_table_pages(
                    reader,
                    c.left_child,
                    owner,
                    bounds.child(lower, Some(c.key)),
                    leaf_depth,
                    owners,
                    problems,
                )?;
                lower = Some(c.key);
            }
            walk_table_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                bounds.child(lower, bounds.upper_inclusive),
                leaf_depth,
                owners,
                problems,
            )?;
        }
        _ => {}
    }
    view.validate_space(&cell_lengths)
}

fn walk_index_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    depth: usize,
    leaf_depth: &mut Option<usize>,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Index B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    if !claim_page(owners, pid, owner, problems) {
        return Ok(());
    }
    let buf = reader.read_page(pid)?;
    let view = parse_index_page(pid, &buf)?;
    let mut cell_lengths = Vec::with_capacity(view.cell_count() as usize);
    if depth > 0 && view.cell_count() == 0 {
        problems.push(format!("empty non-root index page {pid} in {owner}"));
    }
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            if let Some(expected_depth) = *leaf_depth {
                if depth != expected_depth {
                    problems.push(format!("unbalanced index leaf at {pid} in {owner}"));
                }
            } else {
                *leaf_depth = Some(depth);
            }
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                cell_lengths.push(c.raw_cell.len());
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
            }
        }
        BtreePageType::IndexInterior => {
            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                cell_lengths.push(c.raw_cell.len());
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
                walk_index_pages(
                    reader,
                    c.left_child,
                    owner,
                    depth + 1,
                    leaf_depth,
                    owners,
                    problems,
                )?;
            }
            walk_index_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                depth + 1,
                leaf_depth,
                owners,
                problems,
            )?;
        }
        _ => {}
    }
    view.validate_space(&cell_lengths)
}
