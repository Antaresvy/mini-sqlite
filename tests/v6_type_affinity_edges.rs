//! Type declaration regression tests against SQLite's actual on-disk schema.
use mini_sqlite::Database;
use std::{path::Path, process::Command};

fn sqlite(path: &Path, sql: &str) -> String {
    let output = Command::new("sqlite3")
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
        output.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

fn type_handoff(ty: &str, may_reject: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("mini.db");
    let create = format!("CREATE TABLE t(x {ty});INSERT INTO t VALUES('001')");
    let db = Database::open(&p).unwrap();
    if let Err(error) = db.execute(&create) {
        assert!(may_reject, "supported type {ty:?}: {error}");
        db.close_for_handoff().unwrap();
        assert_eq!(
            sqlite(&p, "SELECT count(*) FROM sqlite_schema WHERE name='t'"),
            "0"
        );
        return;
    }
    db.close_for_handoff().unwrap();
    let query = "SELECT typeof(x),quote(x),rowid FROM t; PRAGMA integrity_check";
    let oracle = sqlite(Path::new(":memory:"), &format!("{create};{query}"));
    assert_eq!(sqlite(&p, query), oracle, "type {ty:?}");
}

#[test]
fn comments_inside_type_affect_sqlite_affinity() {
    for ty in [
        "FOO /* TEXT */ BAR",
        "FOO /* BLOB */ BAR",
        "FOO /* REAL */ BAR",
        "FLOAT /* INT */ POINT",
        "FOO /* TEXT */ (1)",
        "FOO(1 /* TEXT */)",
        "FOO -- TEXT\n BAR",
        "FOO /* TEXT */", // comment beyond end of type must not participate
    ] {
        type_handoff(ty, false);
    }
}

#[test]
fn complex_quoted_type_must_match_sqlite_or_fail_closed() {
    for ty in [
        r#""FOO" "TEXT""#,
        r#""FOO" /* TEXT */ BAR"#,
        r#""INTEGER" (2) PRIMARY KEY"#,
        r#""INTEGER" "" PRIMARY KEY"#,
    ] {
        type_handoff(ty, true);
    }
}

#[test]
fn empty_quoted_type_is_not_same_as_omitted_type() {
    for ty in [r#""""#, r#"" ""#, "[]", "``"] {
        type_handoff(ty, true);
    }
    type_handoff("", false);
}

#[test]
fn single_quoted_identifier_type_keeps_exact_spelling_semantics() {
    for ty in [
        r#""TEXT""#,
        r#""INTEGER" PRIMARY KEY"#,
        "[REAL]",
        "`BLOB`",
        "FOO \"TEXT\"",
    ] {
        type_handoff(ty, false);
    }
}

#[test]
fn external_comment_type_is_interpreted_identically_for_writes() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("external.db");
    sqlite(
        &p,
        "CREATE TABLE t(x FOO /* TEXT */ BAR); INSERT INTO t VALUES('001')",
    );
    let db = Database::open(&p).unwrap();
    assert_eq!(
        db.execute("SELECT x FROM t WHERE x=1")
            .unwrap()
            .to_sqlite_list(),
        ""
    );
    db.execute("INSERT INTO t VALUES(2);CREATE UNIQUE INDEX ix ON t(x)")
        .unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(
            &p,
            "SELECT typeof(x),quote(x) FROM t ORDER BY rowid;PRAGMA integrity_check"
        ),
        "text|'001'\ntext|'2'\nok"
    );
}
