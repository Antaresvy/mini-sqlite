//! Row-shape evolution, duplicate assignments, and exhausted rowid boundary.
use mini_sqlite::{
    catalog::Catalog,
    database::{Database, JournalMode},
    storage::btree::table::scan_table_all,
    types::Value,
};
use std::{path::Path, process::Command};

fn oracle(path: &Path, sql: &str) -> std::process::Output {
    Command::new("sqlite3")
        .args([
            "-init",
            "/dev/null",
            "-batch",
            "-bail",
            "-nullvalue",
            "NULL",
        ])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap()
}
fn sqlite(path: &Path, sql: &str) -> String {
    let result = oracle(path, sql);
    assert!(
        result.status.success(),
        "SQLite rejected {sql}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_string()
}
fn query(db: &Database, sql: &str) -> String {
    db.execute(sql).unwrap().to_sqlite_list()
}

#[test]
fn short_records_are_semantic_rows_across_scan_seek_index_update_and_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("short.db");
    let reference = tmp.path().join("reference.db");
    let schema = "
        CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT NOT NULL);
        INSERT INTO t VALUES (1,'old'),(2,'other');
        ALTER TABLE t ADD COLUMN b TEXT;
        INSERT INTO t VALUES (3,'mid','old-b');
        ALTER TABLE t ADD COLUMN c INTEGER;
        INSERT INTO t VALUES (4,'latest','new-b',40);
        CREATE INDEX ix_b ON t(b);
    ";
    sqlite(&p, schema);
    sqlite(&reference, schema);
    let db = Database::open(&p).unwrap();
    for sql in [
        "SELECT * FROM t ORDER BY id",
        "SELECT * FROM t WHERE id=1",
        "SELECT * FROM t WHERE b='old-b'",
        "SELECT id,b,c FROM t WHERE b IS NULL ORDER BY id",
        "SELECT count(b),count(c) FROM t",
        "PRAGMA integrity_check",
    ] {
        assert_eq!(query(&db, sql), sqlite(&reference, sql), "{sql}");
    }
    // A backfill must also consume logical values of the short rows.
    let mutate = "
        CREATE INDEX ix_c ON t(c);
        UPDATE t SET b='hello', c=id+10 WHERE id<=2;
        UPDATE t SET c=25 WHERE id=3;
        DELETE FROM t WHERE id=2;
        INSERT INTO t(a) VALUES('new');
    ";
    db.execute(mutate).unwrap();
    sqlite(&reference, mutate);
    for sql in [
        "SELECT * FROM t ORDER BY id",
        "SELECT id,b,c FROM t WHERE b='hello'",
        "SELECT id,b,c FROM t WHERE c=25",
        "PRAGMA integrity_check",
    ] {
        assert_eq!(query(&db, sql), sqlite(&reference, sql), "{sql}");
    }
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check;SELECT * FROM t ORDER BY id"),
        sqlite(
            &reference,
            "PRAGMA integrity_check;SELECT * FROM t ORDER BY id"
        )
    );
}

#[test]
fn short_record_snapshot_isolation_preserves_old_missing_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("snapshot.db");
    sqlite(
        &p,
        "CREATE TABLE t(id INTEGER PRIMARY KEY,v);INSERT INTO t VALUES(1,'old');ALTER TABLE t ADD COLUMN extra TEXT;CREATE INDEX ix ON t(v);",
    );
    let db = Database::open(&p).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let reader = db.connect();
    reader.execute("BEGIN").unwrap();
    let read = || {
        reader
            .execute("SELECT id,extra FROM t WHERE v='old'")
            .unwrap()
            .to_sqlite_list()
    };
    assert_eq!(read(), "1|NULL");
    db.execute("UPDATE t SET extra='new' WHERE id=1").unwrap();
    assert_eq!(read(), "1|NULL");
    assert_eq!(query(&db, "SELECT id,extra FROM t WHERE v='old'"), "1|new");
    reader.execute("COMMIT").unwrap();
    assert_eq!(read(), "1|new");
    drop(reader);
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check;SELECT * FROM t"),
        "ok\n1|old|new"
    );
}

#[test]
fn unsupported_tail_defaults_are_rejected_without_modifying_the_main_db() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("defaults.db");
    sqlite(
        &p,
        "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(2);ALTER TABLE t ADD COLUMN b TEXT NOT NULL DEFAULT 'x';",
    );
    let before = std::fs::read(&p).unwrap();
    if let Ok(db) = Database::open(&p) {
        assert!(db.execute("SELECT * FROM t").is_err());
        assert!(db.execute("UPDATE t SET v=3").is_err());
    }
    assert_eq!(std::fs::read(&p).unwrap(), before);
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check;SELECT * FROM t"),
        "ok\n2|x"
    );
}

#[test]
fn materializer_rejects_impossible_width_and_required_tail_without_guessing() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY,a INTEGER NOT NULL,b TEXT);INSERT INTO t VALUES(1,2,'three')").unwrap();
    let snap = db.begin_read_snapshot().unwrap();
    let catalog = Catalog::load(&snap).unwrap();
    let table = catalog.find_table("t").unwrap();
    let physical = scan_table_all(&snap, table.root_page).unwrap().remove(0).1;
    let mut overlong = physical.clone();
    overlong.push(Value::Null);
    assert!(table.materialize_row(overlong).is_err());
    assert!(table.materialize_row(vec![Value::Null]).is_err());
    assert!(table.materialize_row(vec![]).is_err());
    assert!(
        table
            .materialize_row(vec![Value::Null, Value::Null])
            .is_err()
    );
    let logical = table.materialize_row(physical[..2].to_vec()).unwrap();
    assert_eq!(logical.len(), 3);
    assert!(logical[2].is_null());
}

#[test]
fn update_duplicate_assignments_use_final_values_but_original_rhs_row() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY,a INTEGER NOT NULL,b INTEGER NOT NULL);INSERT INTO t VALUES(1,2,8);CREATE UNIQUE INDEX ix ON t(a);";
    let db = Database::open_in_memory().unwrap();
    db.execute(setup).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let reference = tmp.path().join("u.db");
    sqlite(&reference, setup);
    for update in [
        "UPDATE t SET a=NULL,A=a+1,b=a",
        "UPDATE t SET id='bad',ID=9,b=NULL,B=b+1",
        "UPDATE t SET a=b,a=a+1,b=a",
        "UPDATE t SET a=missing,a=5",
        "UPDATE t SET a=SUM(a),A=5",
        "UPDATE t SET a=7,a=NULL",
        "UPDATE t SET id=1,id=NULL",
    ] {
        let official = oracle(&reference, update);
        let result = db.execute(update);
        assert_eq!(
            result.is_ok(),
            official.status.success(),
            "{update} {result:?}"
        );
        assert_eq!(
            query(&db, "SELECT * FROM t"),
            sqlite(&reference, "SELECT * FROM t")
        );
        assert_eq!(query(&db, "PRAGMA integrity_check"), "ok");
    }
}

#[test]
fn automatic_rowids_follow_signed_maximum_until_saturation() {
    for initial in [
        "(-5,1),(-3,2)",
        "(-1,1)",
        "(0,1)",
        "(1,1)",
        "(-9223372036854775808,1)",
    ] {
        let sql = format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,a INTEGER);INSERT INTO t VALUES {initial};INSERT INTO t(a) VALUES(8),(9);SELECT id,a FROM t ORDER BY id"
        );
        let db = Database::open_in_memory().unwrap();
        assert_eq!(query(&db, &sql), sqlite(Path::new(":memory:"), &sql));
    }
    let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY);INSERT INTO t VALUES(-9223372036854775808.0);INSERT INTO t VALUES(1.0);SELECT id FROM t ORDER BY id";
    assert_eq!(
        query(&Database::open_in_memory().unwrap(), sql),
        sqlite(Path::new(":memory:"), sql)
    );
}

#[test]
fn saturated_rowid_allocator_probes_positive_holes_and_keeps_indexes_consistent() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("rowid.db");
    sqlite(
        &p,
        "
        CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT UNIQUE);
    ",
    );
    // Implicit UNIQUE indexes are excluded from this teaching engine, so use
    // a standard explicit unique secondary index instead.
    sqlite(
        &p,
        "
        DROP TABLE t;
        CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT);
        CREATE UNIQUE INDEX ix ON t(v);
        WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<250)
          INSERT INTO t SELECT n,'v'||n FROM ids;
        INSERT INTO t VALUES (9223372036854775807,'maximum'),(-2,'negative');
        DELETE FROM t WHERE id=139;
    ",
    );
    let db = Database::open(&p).unwrap();
    db.execute("INSERT INTO t(v) VALUES('first'),('second'),('third')")
        .unwrap();
    let inserted = ["first", "second", "third"].map(|v| {
        query(&db, &format!("SELECT id FROM t WHERE v='{v}'"))
            .parse::<i64>()
            .unwrap()
    });
    for (i, id) in inserted.iter().enumerate() {
        assert!(*id > 0 && *id != i64::MAX && (*id > 250 || *id == 139));
        assert!(!inserted[..i].contains(id));
    }
    assert_eq!(
        query(&db, "SELECT id FROM t WHERE v='maximum'"),
        i64::MAX.to_string()
    );
    assert_eq!(query(&db, "PRAGMA integrity_check"), "ok");
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(
            &p,
            "PRAGMA integrity_check;SELECT count(*),min(id),max(id) FROM t"
        ),
        format!("ok\n254|-2|{}", i64::MAX)
    );
}
