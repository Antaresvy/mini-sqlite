use std::collections::{BTreeMap, HashSet};

use crate::catalog::Catalog;
use crate::error::Result;
use crate::storage::btree::cell::{
    IndexInteriorCellRef, IndexLeafCellRef, TableInteriorCellRef, TableLeafCellRef,
};
use crate::storage::btree::index::count_index_cells_by_level;
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_index_page, parse_table_page};
use crate::storage::btree::table::scan_table_all;
use crate::storage::freelist::collect_freelist_pages;
use crate::storage::pager::PageReader;
use crate::storage::slotted::BtreePageType;
use crate::types::PageId;

/// Full-database structural integrity verifier checking:
/// 1. `sqlite_schema` readability & Catalog invariants
/// 2. Freelist chain validity & absence of cycles
/// 3. Exhaustive page ownership: every page `1..=db_pages` must be owned by EXACTLY ONE owner
///    (detects orphan "never used" pages left by buggy `DROP TABLE` and duplicate page refs!)
/// 4. Index entry count == Table row count for every secondary index.
pub fn run_integrity_check(reader: &impl PageReader) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let total_pages = reader.page_count();
    let mut owners: BTreeMap<u32, String> = BTreeMap::new();

    let mut claim = |pid: PageId, owner: &str, problems: &mut Vec<String>| {
        if let Some(prev) = owners.insert(pid.get(), owner.to_string()) {
            problems.push(format!(
                "Page {}: referenced multiple times (by '{}' and '{}')",
                pid.get(),
                prev,
                owner
            ));
        }
    };

    // 1. Walk `sqlite_schema` (rooted at Page 1)
    walk_table_pages(reader, PageId::ROOT, "sqlite_schema", 0, &mut claim, &mut problems)?;

    // 2. Walk Freelist
    match collect_freelist_pages(reader) {
        Ok(free_pages) => {
            for pid in free_pages {
                claim(pid, "freelist", &mut problems);
            }
        }
        Err(e) => problems.push(format!("freelist error: {e}")),
    }

    // 3. Load Catalog and walk every Table & Index B-Tree + Overflow chains
    let catalog = Catalog::load(reader)?;
    for tbl in &catalog.tables {
        let tag = format!("table '{}'", tbl.name);
        walk_table_pages(reader, tbl.root_page, &tag, 0, &mut claim, &mut problems)?;
        let table_rows = scan_table_all(reader, tbl.root_page)?.len();

        for ix in catalog.indexes_for_table(&tbl.name) {
            let ix_tag = format!("index '{}'", ix.name);
            walk_index_pages(reader, ix.root_page, &ix_tag, 0, &mut claim, &mut problems)?;
            let (leaf, interior) = count_index_cells_by_level(reader, ix.root_page)?;
            if leaf + interior != table_rows {
                problems.push(format!(
                    "wrong # of entries in index {}: found {}, expected {}",
                    ix.name,
                    leaf + interior,
                    table_rows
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

fn walk_overflow_pages(
    reader: &impl PageReader,
    first: Option<PageId>,
    owner: &str,
    claim: &mut impl FnMut(PageId, &str, &mut Vec<String>),
    problems: &mut Vec<String>,
) -> Result<()> {
    let mut cur = first;
    let mut seen = HashSet::new();
    while let Some(pid) = cur {
        if !seen.insert(pid) {
            problems.push(format!("overflow cycle at {pid} in {owner}"));
            break;
        }
        claim(pid, owner, problems);
        let page = reader.read_page(pid)?;
        cur = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
    }
    Ok(())
}

fn walk_table_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    depth: usize,
    claim: &mut impl FnMut(PageId, &str, &mut Vec<String>),
    problems: &mut Vec<String>,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Table B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    claim(pid, owner, problems);
    let buf = reader.read_page(pid)?;
    let view = parse_table_page(pid, &buf)?;
    match view.page_type() {
        BtreePageType::TableLeaf => {
            let mut prev_rowid = None;
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if let Some(prev) = prev_rowid
                    && c.rowid <= prev
                {
                    problems.push(format!("out-of-order rowid on {pid} in {owner}"));
                }
                prev_rowid = Some(c.rowid);
                walk_overflow_pages(reader, c.first_overflow, owner, claim, problems)?;
            }
        }
        BtreePageType::TableInterior => {
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                walk_table_pages(reader, c.left_child, owner, depth + 1, claim, problems)?;
            }
            walk_table_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                depth + 1,
                claim,
                problems,
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn walk_index_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    depth: usize,
    claim: &mut impl FnMut(PageId, &str, &mut Vec<String>),
    problems: &mut Vec<String>,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Index B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    claim(pid, owner, problems);
    let buf = reader.read_page(pid)?;
    let view = parse_index_page(pid, &buf)?;
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                walk_overflow_pages(reader, c.first_overflow, owner, claim, problems)?;
            }
        }
        BtreePageType::IndexInterior => {
            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                walk_overflow_pages(reader, c.first_overflow, owner, claim, problems)?;
                walk_index_pages(reader, c.left_child, owner, depth + 1, claim, problems)?;
            }
            walk_index_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                depth + 1,
                claim,
                problems,
            )?;
        }
        _ => {}
    }
    Ok(())
}
