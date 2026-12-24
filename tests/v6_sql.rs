//! Read-only review of 09e77e6. Uses the sqlite3 CLI and temporary databases.
use mini_sqlite::database::Database;
use std::{path::Path, process::Command};
fn sqlite(path: &Path, sql: &str) -> String {
    let output = Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-nullvalue",
            "NULL",
        ])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}
fn compare(sql: &str) {
    let db = Database::open_in_memory().unwrap();
    let got = db.execute(sql).unwrap().to_sqlite_list();
    let expected = sqlite(Path::new(":memory:"), sql);
    assert_eq!(got, expected, "{sql}");
}
#[test]
fn quoted_type_with_trailing_space_must_not_create_invalid_db() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.db");
    let db = Database::open(&p).unwrap();
    if db
        .execute(r#"CREATE TABLE t(x "INTEGER " PRIMARY KEY, y)"#)
        .is_err()
    {
        db.close_for_handoff().unwrap();
        assert_eq!(
            sqlite(&p, "SELECT count(*) FROM sqlite_schema WHERE name='t'"),
            "0"
        );
        return;
    }
    db.execute("INSERT INTO t VALUES(7,99)").unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(sqlite(&p, "PRAGMA integrity_check"), "ok");
    assert_eq!(sqlite(&p, "SELECT x,rowid FROM t"), "7|1");
}
#[test]
fn percent_in_data_must_not_disable_wildcard() {
    compare(
        "CREATE TABLE t(x TEXT); INSERT INTO t VALUES('%abc'),('x'); DELETE FROM t WHERE NOT x LIKE '%'; SELECT count(*) FROM t",
    );
}
#[test]
fn alias_must_hide_original_table_name() {
    compare(
        "CREATE TABLE t(x TEXT); INSERT INTO t VALUES('a'),('b'); SELECT a.x,t.x FROM t a JOIN t ON a.x<t.x",
    );
}
#[test]
fn single_max_uses_its_own_row() {
    compare(
        "CREATE TABLE t(x TEXT,y INT); INSERT INTO t VALUES('a',2),('b',5); SELECT x,max(y) FROM t",
    );
}
#[test]
fn concat_uses_blob_bytes() {
    compare("CREATE TABLE t(x TEXT); INSERT INTO t VALUES(X'4142'||'c'); SELECT x FROM t");
}
