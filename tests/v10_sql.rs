use mini_sqlite::{
    Database,
    catalog::schema::{parse_create_index_ddl, parse_create_table_ddl},
    types::{PageId, RowId},
};
use std::process::Command;

fn compare(sql: &str, valid: bool) {
    let oracle = Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-list",
            ":memory:",
            sql,
        ])
        .output()
        .unwrap();
    assert_eq!(
        oracle.status.success(),
        valid,
        "unexpected SQLite result: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    let actual = Database::open_in_memory().unwrap().execute(sql);
    if valid {
        assert_eq!(
            actual.unwrap().to_sqlite_list(),
            String::from_utf8(oracle.stdout)
                .unwrap()
                .trim_end_matches('\n'),
            "{sql}"
        );
    } else {
        assert!(
            actual.is_err(),
            "accepted invalid SQL: {}",
            &sql[..sql.len().min(100)]
        );
    }
}

#[test]
fn numeric_tokens_preserve_value_and_type() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(1),(2); SELECT x>0x10, x<1_000 FROM t ORDER BY x",
        true,
    );
    compare(
        "SELECT 0x10,0Xffff_ffff_ffff_ffff,1_000,1e1_0,1.0_9,.1_2,-9_223_372_036_854_775_808",
        true,
    );
}

#[test]
fn numeric_suffix_is_not_an_alias() {
    for lit in [
        "1abc",
        "1.0abc",
        "1e2abc",
        "0x10g",
        "0x",
        "1__0",
        "1_",
        "1_.2",
        "1._2",
        "1e_2",
        "0x_1",
        "0x10000000000000000",
    ] {
        compare(&format!("SELECT {lit}"), false);
    }
}

#[test]
fn column_limit_applies_to_live_and_stored_tables() {
    for n in [2000, 2001] {
        let ddl = format!(
            "CREATE TABLE t({})",
            (0..n)
                .map(|i| format!("c{i}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        compare(&ddl, n == 2000);
        assert_eq!(
            parse_create_table_ddl("t", PageId::new(2).unwrap(), &ddl, RowId(1)).is_ok(),
            n == 2000
        );
    }
}

#[test]
fn column_limit_applies_to_live_and_stored_indexes() {
    let setup = "CREATE TABLE t(x)";
    let table = parse_create_table_ddl("t", PageId::new(2).unwrap(), setup, RowId(1)).unwrap();
    for n in [2000, 2001] {
        let ddl = format!("CREATE INDEX i ON t({})", vec!["x"; n].join(","));
        compare(&format!("{setup};{ddl}"), n == 2000);
        assert_eq!(
            parse_create_index_ddl("i", &table, PageId::new(3).unwrap(), &ddl, RowId(2)).is_ok(),
            n == 2000
        );
    }
}

const SETUP: &str = "CREATE TABLE t(x); INSERT INTO t VALUES(2),(1);";

#[test]
fn order_by_uses_first_matching_star_or_explicit_alias() {
    for projection in ["*, -x AS x", "t.*, -x AS x", "-x AS x, *", "x, -x AS x"] {
        compare(
            &format!("{SETUP} SELECT {projection} FROM t ORDER BY x LIMIT 1"),
            true,
        );
    }
    compare(
        &format!("{SETUP} SELECT * FROM t a JOIN t b ON a.x!=b.x ORDER BY x LIMIT 1"),
        true,
    );
}

#[test]
fn only_small_signed_literals_are_ordinals() {
    for clause in ["GROUP BY", "ORDER BY"] {
        for term in ["2147483648", "-2147483648", "-9223372036854775808"] {
            compare(
                &format!("{SETUP} SELECT count(*) FROM t {clause} {term}"),
                true,
            );
        }
        for term in ["2147483647", "-2147483647", "0"] {
            compare(&format!("{SETUP} SELECT x FROM t {clause} {term}"), false);
        }
    }
    compare(&format!("{SETUP} SELECT x FROM t LIMIT 2147483648"), true);
}

#[test]
fn count_without_arguments_includes_null_rows() {
    compare(
        &format!("{SETUP} INSERT INTO t VALUES(NULL); SELECT count(),count(*),count(x) FROM t"),
        true,
    );
    compare(&format!("{SETUP} SELECT count() FROM t WHERE x=0"), true);
    compare("SELECT sum()", false);
}

#[test]
fn high_bit_hex_is_not_an_ordinal() {
    for term in ["0xffffffffffffffff", "-0xffffffffffffffff", "0x1"] {
        compare(
            &format!("{SETUP} SELECT x FROM t ORDER BY {term},x DESC"),
            true,
        );
    }
    compare("SELECT 0x8000000000000000", true);
}
#[test]
fn negating_min_hex_is_rejected() {
    compare("SELECT -(+0x8000000000000000)", false);
}
