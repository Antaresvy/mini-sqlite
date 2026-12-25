use crate::error::{Error, Result};
use crate::format::record::decode_record;
use crate::storage::btree::cell::{TableInteriorCellRef, TableLeafCellRef};
use crate::storage::btree::cursor::TableBtreeCursor;
use crate::storage::btree::page::{MAX_BTREE_DEPTH, parse_table_page};
use crate::storage::pager::PageReader;
use crate::storage::slotted::BtreePageType;
use crate::types::{PageId, RowId, Value};

/// O(log N) binary-search point lookup by `RowId` on a SQLite Table B+Tree.
pub fn seek_table_rowid(
    reader: &impl PageReader,
    root_page: PageId,
    target: RowId,
) -> Result<Option<Vec<Value>>> {
    let mut cur_id = root_page;
    for _depth in 0..MAX_BTREE_DEPTH {
        let buf = reader.read_page(cur_id)?;
        let view = parse_table_page(cur_id, &buf)?;
        let count = view.cell_count();

        match view.page_type() {
            BtreePageType::TableLeaf => {
                let mut lo = 0u16;
                let mut hi = count;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let cell = TableLeafCellRef::parse(view.cell_slice_from_offset(mid)?)?;
                    match cell.rowid.cmp(&target) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => {
                            let payload = cell.read_full_payload(reader)?;
                            return Ok(Some(decode_record(&payload)?));
                        }
                    }
                }
                return Ok(None);
            }
            BtreePageType::TableInterior => {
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
                cur_id = if lo < count {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(lo)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
            }
            _ => unreachable!(),
        }
    }
    Err(Error::Corrupt(format!(
        "Table B-Tree depth exceeded {MAX_BTREE_DEPTH} during seek_rowid"
    )))
}

/// Read all `(RowId, Vec<Value>)` rows from a Table B+Tree in ascending `RowId` order.
pub fn scan_table_all(
    reader: &impl PageReader,
    root_page: PageId,
) -> Result<Vec<(RowId, Vec<Value>)>> {
    let mut cursor = TableBtreeCursor::new(root_page);
    let mut rows = Vec::new();
    if cursor.rewind(reader)? {
        loop {
            rows.push(cursor.current_row(reader)?);
            if !cursor.advance(reader)? {
                break;
            }
        }
    }
    Ok(rows)
}

/// Fast O(log N) lookup of the maximum `RowId` currently stored in a Table B+Tree (for auto-rowid allocation).
pub fn max_table_rowid(reader: &impl PageReader, root_page: PageId) -> Result<Option<RowId>> {
    let mut cur_id = root_page;
    for _depth in 0..MAX_BTREE_DEPTH {
        let buf = reader.read_page(cur_id)?;
        let view = parse_table_page(cur_id, &buf)?;
        let count = view.cell_count();
        match view.page_type() {
            BtreePageType::TableLeaf => {
                if count == 0 {
                    return Ok(None);
                }
                let last = TableLeafCellRef::parse(view.cell_slice_from_offset(count - 1)?)?;
                return Ok(Some(last.rowid));
            }
            BtreePageType::TableInterior => {
                cur_id = view.right_most_child().unwrap();
            }
            _ => unreachable!(),
        }
    }
    Err(Error::Corrupt(
        "Table B-Tree cycle in max_table_rowid".into(),
    ))
}

const MAX_ROWID_PROBES: usize = 100;

/// Allocate an SQLite-compatible automatic rowid without AUTOINCREMENT.
/// Normally the maximum rowid plus one is used (including negative and zero
/// results), or 1 for an empty table. At i64::MAX, use up to 100 random
/// positive candidates as SQLite does; an occupied candidate is never used.
/// Exhausted probes produce an error rather than wrapping or overwriting.
pub fn allocate_table_rowid(reader: &impl PageReader, root_page: PageId) -> Result<RowId> {
    let Some(max) = max_table_rowid(reader, root_page)? else {
        return Ok(RowId::FIRST);
    };
    if let Some(next) = max.next_after() {
        return Ok(next);
    }

    // RandomState seeds its hash function independently for each allocation.
    // This is a collision-probing policy, not a security token generator.
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new();
    let candidates = (0..MAX_ROWID_PROBES)
        .map(|attempt| RowId(((random.hash_one(attempt) & i64::MAX as u64).max(1)) as i64));
    probe_positive_rowid(reader, root_page, candidates)
}

fn probe_positive_rowid(
    reader: &impl PageReader,
    root_page: PageId,
    candidates: impl IntoIterator<Item = RowId>,
) -> Result<RowId> {
    let mut cursor = TableBtreeCursor::new(root_page);
    for candidate in candidates.into_iter().take(MAX_ROWID_PROBES) {
        if candidate.get() > 0
            && (!cursor.seek_ge(reader, candidate)? || cursor.current_rowid()? != candidate)
        {
            return Ok(candidate);
        }
    }
    Err(Error::Execution(
        "database or disk is full: automatic rowid probes exhausted".into(),
    ))
}

/// Measure height of the Table B+Tree rooted at `root_page` (leaf-only = 1, root + leaves = 2, etc.).
pub fn table_tree_height(reader: &impl PageReader, root_page: PageId) -> Result<usize> {
    let mut cur_id = root_page;
    let mut height = 0usize;
    for _ in 0..MAX_BTREE_DEPTH {
        height += 1;
        let buf = reader.read_page(cur_id)?;
        let view = parse_table_page(cur_id, &buf)?;
        match view.page_type() {
            BtreePageType::TableLeaf => return Ok(height),
            BtreePageType::TableInterior => {
                cur_id = if view.cell_count() > 0 {
                    TableInteriorCellRef::parse(view.cell_slice_from_offset(0)?)?.left_child
                } else {
                    view.right_most_child().unwrap()
                };
            }
            _ => unreachable!(),
        }
    }
    Err(Error::Corrupt(
        "Table B-Tree cycle in table_tree_height".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use tempfile::NamedTempFile;

    use super::*;
    use crate::storage::io::FileStorage;
    use crate::storage::pager::Pager;

    #[test]
    fn random_rowid_probe_budget_and_collision_are_enforced() {
        let tmp = NamedTempFile::new().unwrap();
        let status = Command::new("sqlite3")
            .arg(tmp.path())
            .arg("PRAGMA page_size=4096;CREATE TABLE t(id INTEGER PRIMARY KEY);INSERT INTO t VALUES(1),(9223372036854775807)")
            .status().unwrap();
        assert!(status.success());
        let pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let rows = scan_table_all(&pager, PageId::ROOT).unwrap();
        let Value::Integer(root) = rows[0].1[3] else {
            panic!("missing test table root");
        };
        let root = PageId::new(root as u32).unwrap();
        assert_eq!(
            probe_positive_rowid(&pager, root, [RowId(1), RowId(i64::MAX), RowId(2)]).unwrap(),
            RowId(2)
        );
        let probes = std::iter::repeat_n(RowId(1), MAX_ROWID_PROBES).chain([RowId(2)]);
        assert!(matches!(
            probe_positive_rowid(&pager, root, probes),
            Err(Error::Execution(_))
        ));
        assert!(seek_table_rowid(&pager, root, RowId(2)).unwrap().is_none());
    }

    #[test]
    fn read_multilevel_official_sqlite3_table_with_overflow_and_negative_rowids() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path();
        let sql = "
            PRAGMA page_size=4096;
            CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT, blob_data BLOB);
            INSERT INTO items VALUES(-9999999999, 'negative-rowid', X'CAFEBABE');
            INSERT INTO items VALUES(0, 'zero-rowid', X'');
            WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<300)
              INSERT INTO items SELECT i, printf('item-%04d-%0800d', i, i), zeroblob(600) FROM seq;
            INSERT INTO items VALUES(5000, printf('%06000d', 7), zeroblob(10));
        ";
        let status = Command::new("sqlite3").arg(path).arg(sql).status().unwrap();
        assert!(status.success());

        let pager = Pager::open(Arc::new(FileStorage::open_main_db(path).unwrap())).unwrap();
        // Root page 1 is sqlite_schema; read first schema entry to get `items` rootpage!
        let schema_rows = scan_table_all(&pager, PageId::ROOT).unwrap();
        assert_eq!(schema_rows.len(), 1);
        let root_page_num = match &schema_rows[0].1[3] {
            Value::Integer(n) => *n as u32,
            other => panic!("unexpected rootpage value: {other:?}"),
        };
        let items_root = PageId::new(root_page_num).unwrap();
        let height = table_tree_height(&pager, items_root).unwrap();
        assert!(
            height >= 2,
            "expected multi-level B-Tree, got height={height}"
        );

        let all = scan_table_all(&pager, items_root).unwrap();
        assert_eq!(all.len(), 303);
        assert_eq!(all[0].0, RowId(-9_999_999_999));
        assert_eq!(all[1].0, RowId(0));
        assert_eq!(all.last().unwrap().0, RowId(5000));

        // Verify 6000-byte overflow record decoded byte-for-byte accurately!
        let big_row = seek_table_rowid(&pager, items_root, RowId(5000))
            .unwrap()
            .unwrap();
        match &big_row[1] {
            Value::Text(s) => {
                assert_eq!(s.len(), 6000);
                assert!(s.ends_with('7'));
            }
            other => panic!("expected 6000-byte overflow text, got {other:?}"),
        }
        assert_eq!(
            max_table_rowid(&pager, items_root).unwrap(),
            Some(RowId(5000))
        );
    }
}
