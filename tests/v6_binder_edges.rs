//! Independent name-resolution and wildcard regression tests against SQLite.
use mini_sqlite::Database;
use std::process::{Command, Output};

fn oracle(sql: &str) -> Output {
    Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-list",
            "-nullvalue",
            "NULL",
            ":memory:",
            sql,
        ])
        .output()
        .unwrap()
}

fn same_sql(sql: &str) {
    let want = oracle(sql);
    assert!(
        want.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&want.stderr)
    );
    let db = Database::open_in_memory().unwrap();
    assert_eq!(
        db.execute(sql).unwrap().to_sqlite_list(),
        String::from_utf8(want.stdout)
            .unwrap()
            .trim_end_matches('\n'),
        "{sql}"
    );
}

fn both_reject(sql: &str) {
    assert!(!oracle(sql).status.success(), "{sql}");
    let db = Database::open_in_memory().unwrap();
    assert!(db.execute(sql).is_err(), "unexpected acceptance: {sql}");
}

#[test]
fn explicit_rowid_column_shadows_other_sources_implicit_rowid() {
    let prefix = "CREATE TABLE t(x);INSERT INTO t VALUES('x');CREATE TABLE s(rowid);INSERT INTO s VALUES('y');";
    for query in [
        "SELECT a.rowid,a.* FROM t a JOIN s a ON 1",
        "SELECT rowid,t.rowid,s.rowid FROM t JOIN s ON 1",
        "SELECT rowid,b.x,a.rowid FROM s a JOIN t b ON 1",
        "SELECT a.ROWID,a.* FROM s A JOIN t a ON 1",
    ] {
        same_sql(&format!("{prefix}{query}"));
    }

    // A rowid alias is explicit under its *declared* name but implicit
    // under the magic spelling rowid. The latter must not shadow a real
    // rowid-named column in a different source.
    same_sql(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,x);INSERT INTO t VALUES(42,'x');
              CREATE TABLE s(\"ROWID\" TEXT);INSERT INTO s VALUES('y');
              SELECT a.rowid,a.id,a.* FROM t a JOIN s a ON 1",
    );
}

#[test]
fn explicit_rowid_priority_is_not_ambiguous_name_suppression() {
    let prefix = "CREATE TABLE t(rowid);INSERT INTO t VALUES('x');
                  CREATE TABLE s(ROWID);INSERT INTO s VALUES('y');";
    both_reject(&format!("{prefix}SELECT rowid FROM t JOIN s ON 1"));
    both_reject(&format!("{prefix}SELECT a.rowid FROM t a JOIN s a ON 1"));

    let hidden = "CREATE TABLE t(x);INSERT INTO t VALUES('x');
                  CREATE TABLE s(y);INSERT INTO s VALUES('y');";
    both_reject(&format!("{hidden}SELECT rowid FROM t JOIN s ON 1"));
    both_reject(&format!("{hidden}SELECT a.rowid FROM t a JOIN s a ON 1"));
    same_sql(&format!(
        "{hidden}SELECT t.rowid,s.rowid,t.x,s.y FROM t JOIN s ON 1"
    ));
}

#[test]
fn wildcard_without_table_source_is_rejected_even_if_other_results_exist() {
    for query in ["SELECT *,1", "SELECT 1,*", "SELECT *", "SELECT t.*,1"] {
        both_reject(query);
    }
    same_sql("SELECT 1");
    same_sql("SELECT COUNT(*)");
    same_sql("CREATE TABLE t(x,y);INSERT INTO t VALUES(1,2);SELECT *,3 FROM t");
}
