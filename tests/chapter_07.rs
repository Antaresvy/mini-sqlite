use mini_sqlite::{
    storage::{FileStorage, Pager, btree::scan_table_all},
    types::PageId,
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn read_sqlite_table() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(a); INSERT INTO t VALUES(12),(15);")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    assert_eq!(
        scan_table_all(&p, PageId::new(2).unwrap()).unwrap().len(),
        2
    );
}

#[test]
fn allocate_after_max_rowid_finds_positive_gap() {
    use mini_sqlite::storage::btree::table::{allocate_table_rowid, seek_table_rowid};
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(1),(9223372036854775807)").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let root = PageId::new(2).unwrap();
    let chosen = allocate_table_rowid(&p, root).unwrap();
    assert!(chosen.get() > 0);
    assert!(seek_table_rowid(&p, root, chosen).unwrap().is_none());
}

#[test]
fn rowid_seek_respects_signed_bounds() {
    use mini_sqlite::{
        storage::btree::table::seek_table_rowid,
        types::{RowId, Value},
    };
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v);INSERT INTO t(rowid,v) VALUES(-7,'old'),(8,'new')")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let root = PageId::new(2).unwrap();
    assert!(
        seek_table_rowid(&p, root, RowId(-7)).unwrap().unwrap()[0]
            .bit_identical(&Value::Text("old".into()))
    );
    assert!(seek_table_rowid(&p, root, RowId(0)).unwrap().is_none());
}
