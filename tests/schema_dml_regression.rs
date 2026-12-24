//! Schema and INSERT semantics against the installed official sqlite3 oracle.
use mini_sqlite::{catalog::Catalog, database::Database};
use std::{path::Path, process::Command};

fn oracle(path: &Path, sql: &str) -> std::process::Output {
    Command::new("sqlite3")
        .args(["-batch", "-bail"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap()
}

fn sqlite(path: &Path, sql: &str) -> String {
    let out = oracle(path, sql);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

#[test]
fn table_and_index_names_share_one_case_insensitive_namespace() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("mini.db");
    let refp = tmp.path().join("sqlite.db");
    let db = Database::open(&p).unwrap();
    let setup = "CREATE TABLE t(a INTEGER); CREATE INDEX ix ON t(a); INSERT INTO t VALUES(1);";
    db.execute(setup).unwrap();
    sqlite(&refp, setup);
    // IF NOT EXISTS skips an existing object of the requested kind, not an object of another kind.
    for sql in [
        "CREATE TABLE IX(b INTEGER)",
        "CREATE TABLE IF NOT EXISTS iX(b INTEGER)",
        "CREATE INDEX T ON t(a)",
        "CREATE INDEX IF NOT EXISTS t ON t(a)",
        "CREATE INDEX IF NOT EXISTS ix ON missing(a)",
    ] {
        assert!(!oracle(&refp, sql).status.success(), "{sql}");
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    db.execute("CREATE TABLE IF NOT EXISTS T(a TEXT); CREATE INDEX IF NOT EXISTS IX ON t(a)")
        .unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(
            &p,
            "PRAGMA integrity_check; SELECT type,name FROM sqlite_schema ORDER BY type,name; SELECT a FROM t"
        ),
        sqlite(
            &refp,
            "PRAGMA integrity_check; SELECT type,name FROM sqlite_schema ORDER BY type,name; SELECT a FROM t"
        )
    );
}

#[test]
fn primary_key_occurrences_are_counted_across_columns_and_table_constraints() {
    for sql in [
        "CREATE TABLE t(a INTEGER PRIMARY KEY PRIMARY KEY)",
        "CREATE TABLE t(a INTEGER PRIMARY KEY,b INTEGER PRIMARY KEY)",
        "CREATE TABLE t(a INTEGER PRIMARY KEY,PRIMARY KEY(a))",
        "CREATE TABLE t(a INTEGER PRIMARY KEY,b INTEGER,PRIMARY KEY(b))",
        "CREATE TABLE t(a INTEGER,PRIMARY KEY(a),PRIMARY KEY(a))",
        "CREATE TABLE t(a INTEGER,PRIMARY KEY(a),PRIMARY KEY(no_such_column))",
    ] {
        assert!(
            !oracle(Path::new(":memory:"), sql).status.success(),
            "{sql}"
        );
        let db = Database::open_in_memory().unwrap();
        assert!(db.execute(sql).is_err(), "{sql}");
        let snap = db.begin_read_snapshot().unwrap();
        assert!(Catalog::load(&snap).unwrap().tables.is_empty());
    }
}

#[test]
fn table_level_integer_primary_key_stays_a_rowid_alias_after_reopening() {
    for ddl in [
        "CREATE TABLE t(id INTEGER, v TEXT, PRIMARY KEY(id))",
        "CREATE TABLE t(id INTEGER, v TEXT, PRIMARY KEY(id DESC))",
        "CREATE TABLE t(id INTEGER PRIMARY KEY ASC, v TEXT)",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.db");
        let db = Database::open(&p).unwrap();
        db.execute(ddl).unwrap();
        db.execute("INSERT INTO t VALUES(7,'a'),(NULL,'b')")
            .unwrap();
        assert_eq!(
            db.execute("SELECT id,v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "7|a\n8|b"
        );
        db.prepare_for_sqlite3().unwrap();
        drop(db);
        assert_eq!(
            sqlite(
                &p,
                "PRAGMA integrity_check; SELECT id,rowid,v FROM t ORDER BY id"
            ),
            "ok\n7|7|a\n8|8|b"
        );
        let reopen = Database::open(&p).unwrap();
        assert_eq!(
            reopen
                .execute("SELECT id,v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "7|a\n8|b"
        );
    }
}

#[test]
fn index_type_is_parsed_from_header_tokens_not_name_or_comment() {
    for (table, index) in [
        ("t", "nonunique_idx"),
        ("unique_table", "ordinary"),
        ("named", "\"UNIQUE\""),
        ("t", "\"paren(index) UNIQUE\""),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.db");
        sqlite(
            &p,
            &format!(
                "CREATE TABLE {table}(a INTEGER);CREATE /* UNIQUE */ INDEX {index} ON {table}(a);INSERT INTO {table} VALUES(1),(1);"
            ),
        );
        let db = Database::open(&p).unwrap();
        db.execute(&format!("INSERT INTO {table} VALUES(1)"))
            .unwrap();
        db.prepare_for_sqlite3().unwrap();
        drop(db);
        assert_eq!(
            sqlite(
                &p,
                &format!("PRAGMA integrity_check;SELECT a FROM {table} ORDER BY a")
            ),
            "ok\n1\n1\n1"
        );
    }
    let db = Database::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE t(a INTEGER);CREATE UNIQUE INDEX ordinary ON t(a); INSERT INTO t VALUES(1)",
    )
    .unwrap();
    assert!(db.execute("INSERT INTO t VALUES(1)").is_err());
}

#[test]
fn duplicate_insert_target_matches_sqlite_for_columns_and_rowid_aliases() {
    let db = Database::open_in_memory().unwrap();
    let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER NOT NULL, b TEXT); INSERT INTO t(A,a,ID,id,b,B) VALUES(2,NULL,NULL,99,'first','last'),(4,5,1,77,'x','y'); SELECT id,a,b FROM t ORDER BY id";
    assert_eq!(
        db.execute(sql).unwrap().to_sqlite_list(),
        sqlite(Path::new(":memory:"), sql)
    );
    // Values rejected at binding time must still fail even if their destination is a duplicate.
    assert!(
        db.execute("INSERT INTO t(a,a) VALUES(1,no_such_column)")
            .is_err()
    );
    // First column's NULL must not be silently replaced by a later non-NULL.
    assert!(db.execute("INSERT INTO t(a,a) VALUES(NULL,1)").is_err());
    assert_eq!(
        db.execute("SELECT id,a,b FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "77|4|x\n99|2|first"
    );
}

#[test]
fn catalog_refuses_malformed_or_uninterpreted_schema_without_mutating_files() {
    let cases = [
        "UPDATE sqlite_schema SET name='ix',sql='CREATE TABLE ix(a INTEGER)' WHERE type='table'",
        "UPDATE sqlite_schema SET sql='CREATE TABLE other(a INTEGER)' WHERE type='table'",
        "UPDATE sqlite_schema SET tbl_name='other' WHERE type='table'",
        "UPDATE sqlite_schema SET rootpage=4294967298 WHERE type='table'",
        "UPDATE sqlite_schema SET rootpage=1 WHERE type='table'",
        "UPDATE sqlite_schema SET rootpage=9999 WHERE type='table'",
        "UPDATE sqlite_schema SET rootpage=2 WHERE type='index'",
        "UPDATE sqlite_schema SET sql='CREATE INDEX ix ON other(a)' WHERE type='index'",
        "UPDATE sqlite_schema SET sql='CREATE TABLE t(a INTEGER PRIMARY KEY PRIMARY KEY)' WHERE type='table'",
        "UPDATE sqlite_schema SET sql='CREATE TABLE t(a INTEGER, PRIMARY KEY(a), PRIMARY KEY(a))' WHERE type='table'",
        "UPDATE sqlite_schema SET sql='CREATE TABLE t(a INTEGER, PRIMARY KEY(missing))' WHERE type='table'",
        "UPDATE sqlite_schema SET sql='CREATE TABLE t(a INTEGER DEFAULT 5)' WHERE type='table'",
        "UPDATE sqlite_schema SET sql='CREATE INDEX ix ON t(a) WHERE a>0' WHERE type='index'",
        "UPDATE sqlite_schema SET sql='CREATE INDEX ix ON t(a COLLATE NOCASE)' WHERE type='index'",
    ];
    for alter in cases {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.db");
        let out = Command::new("sqlite3")
            .args(["-batch", "-bail"])
            .arg(&p)
            .arg(".dbconfig defensive off")
            .arg(format!("CREATE TABLE t(a INTEGER); CREATE INDEX ix ON t(a); PRAGMA writable_schema=ON; {alter};"))
            .output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let before = std::fs::read(&p).unwrap();
        // Open might defer validation; the first attempted write must still reject.
        if let Ok(db) = Database::open(&p) {
            assert!(db.execute("INSERT INTO t VALUES(1)").is_err(), "{alter}");
        }
        assert_eq!(std::fs::read(&p).unwrap(), before, "{alter}");
    }
}

#[test]
fn missing_expected_index_entry_aborts_all_changes_in_the_statement() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("t.db");
    sqlite(
        &p,
        "PRAGMA page_size=4096;CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT);INSERT INTO t VALUES(1,'good'),(2,'original');CREATE INDEX ix_good ON t(v);CREATE INDEX ix_bad ON t(v);",
    );
    let root: usize = sqlite(&p, "SELECT rootpage FROM sqlite_schema WHERE name='ix_bad'")
        .parse()
        .unwrap();
    let mut data = std::fs::read(&p).unwrap();
    let page = &mut data[4096 * (root - 1)..4096 * root];
    let offset = page
        .windows(8)
        .position(|bytes| bytes == b"original")
        .unwrap();
    page[offset] = b'x';
    std::fs::write(&p, &data).unwrap();
    let db = Database::open(&p).unwrap();
    assert!(db.execute("DELETE FROM t").is_err());
    assert_eq!(
        db.execute("SELECT id,v FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "1|good\n2|original"
    );
    assert_eq!(
        db.execute("SELECT id FROM t WHERE v='good'")
            .unwrap()
            .to_sqlite_list(),
        "1"
    );
    drop(db);
    assert_eq!(std::fs::read(&p).unwrap(), data);
}
