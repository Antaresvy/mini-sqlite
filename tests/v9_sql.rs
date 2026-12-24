//! SQL regressions from the tenth independent SQLite 3.55 audit.
use mini_sqlite::Database;
use std::path::Path;
use std::process::{Command, Output};

fn oracle(path: &Path, sql: &str) -> Output {
    Command::new("sqlite3")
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
        .unwrap()
}

fn oracle_result(path: &Path, sql: &str) -> String {
    let out = oracle(path, sql);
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

fn compare(sql: &str) {
    let reference = oracle_result(Path::new(":memory:"), sql);
    let db = Database::open_in_memory().unwrap();
    assert_eq!(
        db.execute(sql).unwrap().to_sqlite_list(),
        reference,
        "{sql}"
    );
}

fn both_reject(sql: &str) {
    assert!(
        !oracle(Path::new(":memory:"), sql).status.success(),
        "oracle should reject {sql}"
    );
    let db = Database::open_in_memory().unwrap();
    assert!(db.execute(sql).is_err(), "mini must reject {sql}");
}

#[test]
fn rowid_rejects_negative_zero_text_without_rejecting_real() {
    for value in ["'-0.0'", "'-0e6'", "'-1e-999'", "' -0.00 '"] {
        both_reject(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES({value})"
        ));
    }
    compare("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(-0.0); SELECT id FROM t");
}

#[test]
fn rowid_rejects_min_boundary_decimal_text_but_accepts_exact_int_and_real() {
    for value in ["'-9223372036854775808.0'", "'-9.223372036854776e18'"] {
        both_reject(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES({value})"
        ));
    }
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES('-9223372036854775808'),('0.0'),('1e0'); SELECT id FROM t ORDER BY id",
    );
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(-9223372036854775808.0); SELECT id FROM t",
    );
}

#[test]
fn ordinary_numeric_affinity_preserves_negative_zero_and_min_real_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mini.db");
    let oracle_path = dir.path().join("oracle.db");
    let setup = "CREATE TABLE t(n NUMERIC); INSERT INTO t VALUES('-0.0'),('-1e-999'),('-9223372036854775808.0'),(-0.0),(-9223372036854775808.0);";
    oracle_result(&oracle_path, setup);
    let db = Database::open(&path).unwrap();
    db.execute(setup).unwrap();
    db.close_for_handoff().unwrap();
    let query = "PRAGMA integrity_check; SELECT typeof(n),quote(n) FROM t ORDER BY rowid";
    assert_eq!(
        oracle_result(&path, query),
        oracle_result(&oracle_path, query)
    );
}

#[test]
fn invalid_text_rowid_aborts_multirow_insert_and_preserves_indexes_after_handoff() {
    for journal in ["DELETE", "WAL"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mini.db");
        let oracle_path = dir.path().join("oracle.db");
        let setup = format!(
            "PRAGMA journal_mode={journal}; CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); CREATE UNIQUE INDEX iv ON t(v); INSERT INTO t VALUES(1,'original')"
        );
        let mutation = "INSERT INTO t VALUES(2,'good'),(' -0.0 ','bad')";
        let query = "PRAGMA integrity_check; SELECT id,v FROM t ORDER BY id";
        oracle_result(&oracle_path, &setup);
        assert!(!oracle(&oracle_path, mutation).status.success());
        let db = Database::open(&path).unwrap();
        db.execute(&setup).unwrap();
        let failed = db.execute(mutation).is_err();
        db.close_for_handoff().unwrap();
        let actual = oracle_result(&path, query);
        let reference = oracle_result(&oracle_path, query);
        assert_eq!(
            actual, reference,
            "persisted partial/invalid insert in {journal}"
        );
        assert!(failed, "{journal}: must report datatype mismatch");
    }
}

#[test]
fn invalid_text_rowid_aborts_multirow_update_and_preserves_indexes_after_handoff() {
    for journal in ["DELETE", "WAL"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mini.db");
        let oracle_path = dir.path().join("oracle.db");
        let setup = format!(
            "PRAGMA journal_mode={journal}; CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); CREATE UNIQUE INDEX iv ON t(v); INSERT INTO t VALUES(1,'3'),(2,'-9223372036854775808.0')"
        );
        let mutation = "UPDATE t SET id=v";
        let query = "PRAGMA integrity_check; SELECT id,v FROM t ORDER BY id";
        oracle_result(&oracle_path, &setup);
        assert!(!oracle(&oracle_path, mutation).status.success());
        let db = Database::open(&path).unwrap();
        db.execute(&setup).unwrap();
        let failed = db.execute(mutation).is_err();
        db.close_for_handoff().unwrap();
        let actual = oracle_result(&path, query);
        let reference = oracle_result(&oracle_path, query);
        assert_eq!(
            actual, reference,
            "persisted partial/invalid update in {journal}"
        );
        assert!(failed, "{journal}: must report datatype mismatch");
    }
}

#[test]
fn invalid_text_rowid_abort_leaves_explicit_transaction_usable() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY); BEGIN; INSERT INTO t VALUES(1)")
        .unwrap();
    assert!(db.execute("INSERT INTO t VALUES(2),('-0.0')").is_err());
    db.execute("INSERT INTO t VALUES(3); COMMIT").unwrap();
    assert_eq!(
        db.execute("SELECT id FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "1\n3"
    );
}

#[test]
fn hidden_rowid_spellings_preempt_result_alias_in_where() {
    for alias in ["_rowid_", "oid", "ROWID", "_RoWiD_", "OID"] {
        compare(&format!(
            "CREATE TABLE t(x); INSERT INTO t VALUES(1),(2); SELECT 7 AS {alias},x FROM t WHERE {alias}=7 ORDER BY x"
        ));
    }
}

#[test]
fn hidden_rowid_spellings_resolve_to_true_rowid_in_both_table_kinds() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(9),(8); SELECT t.oid,t._rowid_,t.rowid,x FROM t ORDER BY rowid",
    );
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,x); INSERT INTO t VALUES(7,9),(8,8); SELECT t.oid,t._rowid_,t.rowid,id,x FROM t ORDER BY rowid",
    );
}

#[test]
fn declared_oid_and_rowid_spellings_shadow_hidden_columns() {
    compare(
        "CREATE TABLE t(oid TEXT,_rowid_ TEXT); INSERT INTO t VALUES('a','b'); SELECT t.oid,t._rowid_,t.rowid FROM t",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(1); CREATE TABLE s(oid TEXT,_rowid_ TEXT); INSERT INTO s VALUES('a','b'); SELECT oid,_rowid_,t.oid,t._rowid_ FROM t JOIN s ON 1",
    );
}

#[test]
fn ambiguous_hidden_rowids_do_not_fall_back_to_result_alias() {
    for alias in ["oid", "_rowid_"] {
        both_reject(&format!(
            "CREATE TABLE t(a); CREATE TABLE s(b); SELECT 1 AS {alias} FROM t JOIN s ON {alias}=1"
        ));
    }
}

#[test]
fn hidden_rowid_spellings_participate_in_join_and_delete_filter() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(5),(6); CREATE TABLE s(y INTEGER); INSERT INTO s VALUES(1),(2); SELECT 9 AS oid,x,y FROM t JOIN s ON t.oid=y ORDER BY x",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(5),(6),(7); DELETE FROM t WHERE _rowid_=2; UPDATE t SET x=8 WHERE oid=3; SELECT rowid,x FROM t ORDER BY rowid",
    );
}

#[test]
fn order_by_still_prefers_output_alias_and_no_from_alias_remains_valid() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(5),(6),(7); SELECT -x AS oid,x FROM t ORDER BY oid",
    );
    compare("SELECT 7 AS _rowid_ WHERE _rowid_=7");
}

#[test]
fn joins_require_a_from_clause_even_for_constant_projection() {
    for sql in [
        "SELECT 1 JOIN missing_table ON 0",
        "SELECT 1 INNER JOIN missing_table ON 1",
        "SELECT 1 LEFT JOIN missing_table ON 1",
        "CREATE TABLE t(x); SELECT 1 JOIN t ON 1",
    ] {
        both_reject(sql);
    }
}

#[test]
fn offset_requires_a_limit_clause() {
    for sql in [
        "SELECT 1 OFFSET 1",
        "SELECT 1 OFFSET -1",
        "CREATE TABLE t(x); SELECT x FROM t OFFSET 1",
    ] {
        both_reject(sql);
    }
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(1),(2); SELECT x FROM t ORDER BY x LIMIT -1 OFFSET 1",
    );
}
