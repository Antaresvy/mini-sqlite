//! Regression tests for the v7 SQL compatibility fixes.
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

fn compare(sql: &str) {
    let reference = oracle(sql);
    assert!(
        reference.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let db = Database::open_in_memory().unwrap();
    let got = db.execute(sql).unwrap().to_sqlite_list();
    assert_eq!(
        got,
        String::from_utf8(reference.stdout)
            .unwrap()
            .trim_end_matches('\n'),
        "{sql}"
    );
}

fn both_reject(sql: &str) {
    assert!(!oracle(sql).status.success(), "{sql}");
    let db = Database::open_in_memory().unwrap();
    assert!(db.execute(sql).is_err(), "{sql}");
}

#[test]
fn integer_affinity_converts_direct_min_real_but_not_min_real_text() {
    compare(
        "CREATE TABLE t(x INTEGER);
         INSERT INTO t VALUES(-9223372036854775808.0),('-9223372036854775808.0');
         SELECT x,x/2 FROM t ORDER BY rowid",
    );
}

#[test]
fn numeric_affinity_update_converts_direct_min_real_but_not_min_real_text() {
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x NUMERIC);
         INSERT INTO t VALUES(1,0),(2,0),(3,0);
         UPDATE t SET x=0.0-9223372036854775808.0 WHERE id=1;
         UPDATE t SET x='-9.223372036854776e18' WHERE id=2;
         UPDATE t SET x=9223372036854775808.0 WHERE id=3;
         SELECT x,x/2 FROM t ORDER BY id",
    );
}

#[test]
fn actual_true_false_columns_override_boolean_literals() {
    compare(
        r#"CREATE TABLE t("true","false");
           INSERT INTO t VALUES(5,9);
           SELECT true,false, TRUE, FaLsE FROM t"#,
    );
}

#[test]
fn boolean_spellings_are_valid_names_and_qualifiers() {
    compare(
        "CREATE TABLE true(true INTEGER, false INTEGER);
         INSERT INTO true(true,false) VALUES(5,9);
         CREATE INDEX false ON true(false);
         SELECT false.true, false.false, false.* FROM true AS false",
    );
}

#[test]
fn boolean_spellings_resolve_aliases_with_clause_precedence() {
    compare(
        "CREATE TABLE t(x);
         INSERT INTO t VALUES(1),(3),(2);
         SELECT x AS true FROM t WHERE true>1 ORDER BY true DESC",
    );
    compare(
        r#"CREATE TABLE t(x,"true");
           INSERT INTO t VALUES(3,0),(2,1),(1,1);
           SELECT -x AS true FROM t WHERE true ORDER BY true DESC"#,
    );
}

#[test]
fn actual_boolean_columns_bind_in_update_and_delete() {
    compare(
        r#"CREATE TABLE t("true","false",x);
           INSERT INTO t VALUES(0,7,1),(1,8,2),(1,0,3);
           UPDATE t SET x=false WHERE true;
           SELECT * FROM t ORDER BY rowid"#,
    );
    compare(
        r#"CREATE TABLE t("true","false",x);
           INSERT INTO t VALUES(0,7,1),(1,8,2),(1,0,3);
           DELETE FROM t WHERE false;
           SELECT * FROM t ORDER BY rowid"#,
    );
}

#[test]
fn ambiguous_boolean_columns_are_not_literals() {
    both_reject(
        r#"CREATE TABLE t("true");
           INSERT INTO t VALUES(1);
           CREATE TABLE s("true");
           INSERT INTO s VALUES(2);
           SELECT true FROM t JOIN s ON 1"#,
    );
}

#[test]
fn boolean_literals_remain_available_without_a_visible_name() {
    compare("SELECT TRUE,FALSE, NOT true, true+false");
    compare(
        "CREATE TABLE t(x);
         INSERT INTO t VALUES(true),(false);
         UPDATE t SET x=true WHERE false;
         SELECT x FROM t ORDER BY rowid",
    );
    both_reject(r#"SELECT "true""#);
    both_reject(r#"CREATE TABLE t(x); SELECT t.true FROM t"#);
}
