use mini_sqlite::{
    catalog::Catalog,
    storage::{FileStorage, Pager},
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn load_named_schema() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE people(id INTEGER PRIMARY KEY,name TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    assert_eq!(Catalog::load(&p).unwrap().tables[0].name, "people");
}

#[test]
fn ordinary_index_name_does_not_imply_unique() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER); CREATE INDEX nonunique_idx ON t(a); INSERT INTO t VALUES(1),(1)").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let catalog = Catalog::load(&p).unwrap();
    assert_eq!(catalog.indexes[0].name, "nonunique_idx");
    assert!(!catalog.indexes[0].unique);
}

#[test]
fn catalog_materializes_short_records_after_add_column() {
    use mini_sqlite::{storage::btree::scan_table_all, types::Value};
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let rows = scan_table_all(&p, table.root_page).unwrap();
    let raw = rows[0].1.clone();
    assert_eq!(raw.len(), 1, "ALTER TABLE need not rewrite old records");
    let logical = table.materialize_row(raw).unwrap();
    assert_eq!(logical.len(), 2);
    assert!(logical[0].bit_identical(&Value::Integer(1)));
    assert!(logical[1].is_null());
    assert!(table.materialize_row(vec![Value::Null; 3]).is_err());
}

#[test]
fn table_catalog_lookup_is_ascii_case_insensitive() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE People(Name TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let catalog = Catalog::load(&p).unwrap();
    assert!(
        catalog
            .find_table("people")
            .unwrap()
            .find_column("name")
            .is_some()
    );
}
