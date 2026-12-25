use mini_sqlite::Database;
use mini_sqlite::storage::btree::cell::{TableLeafCellRef, encode_table_interior_cell};
use mini_sqlite::storage::slotted::{BtreePageType, SlottedPageRef, build_compacted_page};
use mini_sqlite::types::PageId;
use std::{fs, path::Path, process::Command};

const PAGE_SIZE: usize = 4096;

fn sqlite(path: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-bail")
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3 rejected database: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

fn many_rows(path: &Path, multiplier: i64) {
    sqlite(
        path,
        &format!(
            "PRAGMA page_size=4096;
            CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT);
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20)
            INSERT INTO t SELECT i*{multiplier}, printf('%01000d',i) FROM n;"
        ),
    );
    assert_eq!(sqlite(path, "PRAGMA integrity_check"), "ok");
}

fn check_not_ok(path: &Path) {
    let out = Command::new("sqlite3")
        .arg("-bail")
        .arg(path)
        .arg("PRAGMA integrity_check")
        .output()
        .unwrap();
    let oracle = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() || oracle.trim() != "ok",
        "fixture must actually be corrupt"
    );
    let db = Database::open(path).unwrap();
    match db.execute("PRAGMA integrity_check") {
        Ok(v) => assert_ne!(
            v.to_sqlite_list(),
            "ok",
            "mini integrity missed corruption detected by SQLite: {oracle}"
        ),
        // A corruption error also rejects the malformed file, but an
        // unrelated execution or I/O error must not count as detection.
        Err(e) => assert!(matches!(e, mini_sqlite::error::Error::Corrupt(_)), "{e}"),
    }
}

fn first_divider_offset(bytes: &[u8]) -> usize {
    let root = PAGE_SIZE; // The first user table is rooted on Page 2.
    assert_eq!(bytes[root], 5);
    let off = u16::from_be_bytes(bytes[root + 12..root + 14].try_into().unwrap()) as usize;
    root + off + 4
}

#[test]
fn corrupt_table_divider_must_not_pass_integrity_check() {
    for replacement in [3, 5] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        many_rows(&path, 1);
        let mut bytes = fs::read(&path).unwrap();
        let offset = first_divider_offset(&bytes);
        assert_eq!(bytes[offset], 4); // Left leaf max=4, right leaf min=5.
        bytes[offset] = replacement;
        fs::write(&path, bytes).unwrap();
        check_not_ok(&path);
    }
}

#[test]
fn table_divider_need_not_equal_left_subtree_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    many_rows(&path, 2);
    let mut bytes = fs::read(&path).unwrap();
    let offset = first_divider_offset(&bytes);
    assert_eq!(bytes[offset], 8); // Left leaf max=8, right leaf min=10.
    // Divider 9 routes every surviving record correctly, despite not being
    // equal to the maximum rowid of its left subtree.
    bytes[offset] = 9;
    fs::write(&path, bytes).unwrap();
    assert_eq!(sqlite(&path, "PRAGMA integrity_check"), "ok");
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    assert_eq!(
        db.execute("SELECT id FROM t WHERE id=8")
            .unwrap()
            .to_sqlite_list(),
        "8"
    );
    assert_eq!(
        db.execute("SELECT id FROM t WHERE id=10")
            .unwrap()
            .to_sqlite_list(),
        "10"
    );
    db.close_for_handoff().unwrap();
}

#[test]
fn deleting_schema_row_can_leave_one_oversized_child_under_page_one() {
    for big_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let big = format!("CREATE TABLE big(v TEXT{});", " ".repeat(4000));
        let small = "CREATE TABLE small(a);";
        let init = if big_first {
            format!("{big}{small}")
        } else {
            format!("{small}{big}")
        };
        sqlite(&path, &init);
        assert_eq!(sqlite(&path, "PRAGMA integrity_check"), "ok");
        assert_eq!(
            sqlite(
                &path,
                "SELECT ncell FROM dbstat WHERE name='sqlite_schema' AND pageno=1"
            ),
            "1"
        );
        let db = Database::open(&path).unwrap();
        db.execute("DROP TABLE small").unwrap();
        assert_eq!(
            db.execute("PRAGMA integrity_check")
                .unwrap()
                .to_sqlite_list(),
            "ok"
        );
        db.close_for_handoff().unwrap();
        // A successful handoff must yield a valid SQLite file, not an empty
        // non-root leaf. The surviving schema row fits on an ordinary page
        // but not on Page 1, whose first 100 bytes are the database header.
        assert_eq!(sqlite(&path, "PRAGMA integrity_check"), "ok");
        assert_eq!(sqlite(&path, "SELECT name FROM sqlite_schema"), "big");
        assert_eq!(
            sqlite(
                &path,
                "SELECT ncell FROM dbstat WHERE name='sqlite_schema' AND pageno=1"
            ),
            "0"
        );
        // A virtual root must accept subsequent writes and collapse back to
        // a normal leaf when the surviving oversized schema row is dropped.
        let db = Database::open(&path).unwrap();
        db.execute("INSERT INTO big VALUES('works'); CREATE TABLE again(v); DROP TABLE again")
            .unwrap();
        assert_eq!(
            db.execute("SELECT v FROM big").unwrap().to_sqlite_list(),
            "works"
        );
        assert_eq!(
            db.execute("PRAGMA integrity_check")
                .unwrap()
                .to_sqlite_list(),
            "ok"
        );
        db.execute("DROP TABLE big").unwrap();
        db.close_for_handoff().unwrap();
        assert_eq!(sqlite(&path, "PRAGMA integrity_check"), "ok");
        assert_eq!(sqlite(&path, "SELECT count(*) FROM sqlite_schema"), "0");
    }
}

#[test]
fn integrity_check_rejects_an_unbalanced_table_tree_with_ordered_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    many_rows(&path, 1);
    let mut bytes = fs::read(&path).unwrap();
    let offset = first_divider_offset(&bytes);
    let first_leaf = PageId::new(u32::from_be_bytes(
        bytes[offset - 4..offset].try_into().unwrap(),
    ))
    .unwrap();
    let leaf_start = first_leaf.file_offset(PAGE_SIZE) as usize;
    let leaf_page = bytes[leaf_start..leaf_start + PAGE_SIZE]
        .try_into()
        .unwrap();
    let leaf = SlottedPageRef::parse(first_leaf, leaf_page).unwrap();
    assert_eq!(leaf.cell_count(), 4);
    let cells: Vec<_> = (0..4)
        .map(|i| TableLeafCellRef::parse(leaf.cell_slice_from_offset(i).unwrap()).unwrap())
        .collect();
    // Put two ordered, nonempty leaves under a new interior page at the
    // former leaf location. All records and ownership are intact; only
    // the leaf depth differs between the first and remaining root children.
    let left = PageId::new((bytes.len() / PAGE_SIZE + 1) as u32).unwrap();
    let right = PageId::new(left.get() + 1).unwrap();
    let left_page = build_compacted_page(
        left,
        BtreePageType::TableLeaf,
        None,
        &[cells[0].raw_cell, cells[1].raw_cell],
        None,
    )
    .unwrap()
    .unwrap();
    let right_page = build_compacted_page(
        right,
        BtreePageType::TableLeaf,
        None,
        &[cells[2].raw_cell, cells[3].raw_cell],
        None,
    )
    .unwrap()
    .unwrap();
    let interior = build_compacted_page(
        first_leaf,
        BtreePageType::TableInterior,
        Some(right),
        &[encode_table_interior_cell(left, cells[1].rowid)],
        None,
    )
    .unwrap()
    .unwrap();
    bytes[leaf_start..leaf_start + PAGE_SIZE].copy_from_slice(&interior);
    bytes.extend_from_slice(&left_page);
    bytes.extend_from_slice(&right_page);
    bytes[28..32].copy_from_slice(&right.get().to_be_bytes());
    fs::write(&path, bytes).unwrap();
    check_not_ok(&path);
}

#[test]
fn integrity_check_rejects_empty_nonroot_table_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    many_rows(&path, 1);
    let mut bytes = fs::read(&path).unwrap();
    let offset = first_divider_offset(&bytes);
    let first_leaf = PageId::new(u32::from_be_bytes(
        bytes[offset - 4..offset].try_into().unwrap(),
    ))
    .unwrap();
    let leaf_start = first_leaf.file_offset(PAGE_SIZE) as usize;
    let empty =
        build_compacted_page::<&[u8]>(first_leaf, BtreePageType::TableLeaf, None, &[], None)
            .unwrap()
            .unwrap();
    bytes[leaf_start..leaf_start + PAGE_SIZE].copy_from_slice(&empty);
    fs::write(&path, bytes).unwrap();
    check_not_ok(&path);
}
