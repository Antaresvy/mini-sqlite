//! Regression tests for ninth-round SQL semantics (SQLite 3.55 oracle).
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
        "{sql}"
    );
    let db = Database::open_in_memory().unwrap();
    assert!(db.execute(sql).is_err(), "{sql}");
}

const JOIN_SETUP: &str = "CREATE TABLE t(a); CREATE TABLE s(b); INSERT INTO t VALUES(0),(1); INSERT INTO s VALUES(0),(1);";

#[test]
fn join_on_resolves_boolean_result_alias_before_boolean_literal() {
    compare(&format!(
        "{JOIN_SETUP} SELECT a AS true,b FROM t JOIN s ON true=b ORDER BY a,b"
    ));
    compare(&format!(
        "{JOIN_SETUP} SELECT a AS false,b FROM t LEFT JOIN s ON false=b AND b=1 ORDER BY a,b"
    ));
}

#[test]
fn join_on_resolves_scalar_alias_references() {
    compare(&format!(
        "{JOIN_SETUP} SELECT a+1 AS k,b FROM t JOIN s ON k=b ORDER BY a,b"
    ));
    compare(&format!(
        "{JOIN_SETUP} SELECT a-b AS k,b FROM t JOIN s ON k=0 ORDER BY a,b"
    ));
}

#[test]
fn join_on_rejects_aggregate_via_boolean_alias() {
    both_reject(&format!(
        "{JOIN_SETUP} SELECT COUNT(*) AS true FROM t JOIN s ON true"
    ));
}

#[test]
fn join_on_retains_input_column_precedence() {
    compare(&format!(
        "{JOIN_SETUP} SELECT a+1 AS b,s.b FROM t JOIN s ON a=b ORDER BY a,s.b"
    ));
    compare(
        "CREATE TABLE t(a,true); CREATE TABLE s(b); INSERT INTO t VALUES(4,0),(5,1); INSERT INTO s VALUES(0),(1); SELECT a AS true,b FROM t JOIN s ON true=b ORDER BY a,b",
    );
}

#[test]
fn join_on_rejects_alias_to_unavailable_right_table() {
    // SQLite also rejects references beyond an outer join's right table.
    both_reject(&format!(
        "{JOIN_SETUP} CREATE TABLE u(c); SELECT c AS true,b FROM t LEFT JOIN s ON true=b LEFT JOIN u ON 1"
    ));
    both_reject(&format!(
        "{JOIN_SETUP} CREATE TABLE u(true); SELECT a,b FROM t LEFT JOIN s ON true=b LEFT JOIN u ON 1"
    ));
}

#[test]
fn unsupported_inner_join_forward_alias_does_not_fall_back_to_constant() {
    // SQLite can reorder inner joins; this subset evaluates them left-to-right.
    let sql = format!(
        "{JOIN_SETUP} CREATE TABLE u(c); INSERT INTO u VALUES(0),(1); SELECT c AS true,a,b FROM t JOIN s ON true=b JOIN u ON a=c"
    );
    assert!(oracle(Path::new(":memory:"), &sql).status.success());
    let db = Database::open_in_memory().unwrap();
    assert!(
        db.execute(&sql).is_err(),
        "must not silently treat unavailable alias as TRUE"
    );
}

#[test]
fn signed_minimum_literal_retains_integer_through_parentheses_and_unary_plus() {
    compare(
        "SELECT -9223372036854775808, -(9223372036854775808), - +9223372036854775808, -((+((9223372036854775808)))), -( +0009223372036854775808 ), -(9223372036854775808.0), -(9223372036854775809), -(9223372036854775808+0), -(-9223372036854775808)",
    );
}

#[test]
fn signed_minimum_literal_type_survives_checked_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mini.db");
    let oracle_path = dir.path().join("oracle.db");
    let setup = "CREATE TABLE t(n BLOB); INSERT INTO t VALUES(-9223372036854775808),(-(9223372036854775808)),(- +9223372036854775808),(-9223372036854775808.0); UPDATE t SET n=-(+9223372036854775808) WHERE rowid=4;";
    let query = "PRAGMA integrity_check; SELECT rowid,typeof(n),quote(n),n/3 FROM t ORDER BY rowid";
    oracle_result(&oracle_path, setup);
    let db = Database::open(&path).unwrap();
    db.execute(setup).unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(
        oracle_result(&path, query),
        oracle_result(&oracle_path, query)
    );
}

#[test]
fn negative_zero_preserves_numeric_storage_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mini.db");
    let oracle_path = dir.path().join("oracle.db");
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY,n NUMERIC,i INTEGER);
        INSERT INTO t VALUES(1,'-0.0','-0.0'),(2,'-0e6','-0e6'),(3,'-1e-999','-1e-999'),(4,-0.0,-0.0),(5,'0.0','0.0'),(6,-1*0.0,-1*0.0),(7,0.0,0.0),(8,'-0','-0');
        UPDATE t SET n='-0.0',i=-0.0 WHERE id=5;";
    let db = Database::open(&path).unwrap();
    db.execute(setup).unwrap();
    db.close_for_handoff().unwrap();
    oracle_result(&oracle_path, setup);
    let query = "PRAGMA integrity_check; SELECT id,typeof(n),quote(n),n/2,typeof(i),quote(i),i/2 FROM t ORDER BY id";
    assert_eq!(
        oracle_result(&path, query),
        oracle_result(&oracle_path, query)
    );
}

#[test]
fn negative_zero_round_trips_from_official_record_then_reapplies_affinity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("official-mini.db");
    let oracle_path = dir.path().join("official-oracle.db");
    let setup = "CREATE TABLE t(n NUMERIC); INSERT INTO t VALUES(-0.0)";
    oracle_result(&path, setup);
    oracle_result(&oracle_path, setup);
    let db = Database::open(&path).unwrap();
    db.execute("UPDATE t SET n=n").unwrap();
    db.close_for_handoff().unwrap();
    oracle_result(&oracle_path, "UPDATE t SET n=n");
    let query = "PRAGMA integrity_check; SELECT typeof(n),quote(n) FROM t";
    assert_eq!(
        oracle_result(&path, query),
        oracle_result(&oracle_path, query)
    );
}

#[test]
fn signed_zero_remains_numerically_equal_even_with_unique_index() {
    compare("SELECT -0.0=0.0, -0.0=0, -0.0<0, -0.0>0");
    both_reject(
        "CREATE TABLE t(n NUMERIC); CREATE UNIQUE INDEX i ON t(n); INSERT INTO t VALUES(-0.0),(0.0)",
    );
}

#[test]
fn signed_negative_limit_is_unlimited_and_offset_clamped() {
    compare(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3); SELECT a FROM t ORDER BY a LIMIT -1 OFFSET -1",
    );
    compare(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3); SELECT a FROM t ORDER BY a LIMIT -9223372036854775808 OFFSET 1",
    );
}

#[test]
fn signed_positive_limit_and_negative_offset_work() {
    compare(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3); SELECT a FROM t ORDER BY a LIMIT +2 OFFSET -(+1)",
    );
    compare(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3); SELECT a FROM t LIMIT -1 OFFSET +1",
    );
}

#[test]
fn out_of_range_signed_limit_is_not_wrapped() {
    both_reject("SELECT 1 LIMIT -(-9223372036854775808)");
    both_reject("SELECT 1 LIMIT -9223372036854775809.0-10000");
}
