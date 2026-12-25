use mini_sqlite::Database;
use std::{path::Path, process::Command};

fn sqlite(path: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-list",
            "-nullvalue",
            "NULL",
        ])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .into()
}

fn compare(setup: &str, query: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mini.db");
    let check = format!("PRAGMA integrity_check; {query}");
    let reference = sqlite(Path::new(":memory:"), &format!("{setup} {check}"));
    let db = Database::open(&path).unwrap();
    db.execute(setup).unwrap();
    assert_eq!(
        db.execute(query).unwrap().to_sqlite_list(),
        reference.strip_prefix("ok\n").unwrap()
    );
    db.close_for_handoff().unwrap();
    assert_eq!(sqlite(&path, &check), reference);
}

#[test]
fn implicit_insert_uses_last_rowid_and_allocates_for_null() {
    compare(
        "CREATE TABLE t(v TEXT);
        INSERT INTO t(rowid,OiD,v,v) VALUES('ignored','42','a','b'),(7,NULL,'c','d');",
        "SELECT _rowid_,v FROM t ORDER BY rowid",
    );
}

#[test]
fn implicit_update_moves_secondary_index_and_reads_original_row() {
    compare(
        "CREATE TABLE t(v INTEGER); CREATE UNIQUE INDEX ix ON t(v);
        INSERT INTO t VALUES(12),(13);
        UPDATE t SET rowid=NULL,_ROWID_=oid+10,v=rowid WHERE rowid=1;",
        "SELECT oid,v FROM t ORDER BY oid",
    );
}

#[test]
fn integer_primary_key_and_implicit_names_share_a_target() {
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); CREATE INDEX ix ON t(id,v);
        INSERT INTO t(id,_rowid_,v) VALUES(1,20,'a');
        INSERT INTO t(oid,id,v) VALUES(2,30,'b');
        UPDATE t SET id=NULL,rowid=oid+2 WHERE id=20;
        UPDATE t SET oid=NULL,id=rowid+3 WHERE id=30;",
        "SELECT id,rowid,v FROM t ORDER BY id",
    );
}

#[test]
fn declared_columns_shadow_only_their_own_spelling() {
    compare(
        "CREATE TABLE t(rowid TEXT,oid TEXT);
        INSERT INTO t(rowid,oid,_rowid_) VALUES('one','two',50);
        UPDATE t SET rowid=oid,oid=rowid,_rowid_=_rowid_+1;",
        "SELECT rowid,oid,_rowid_ FROM t",
    );
}
