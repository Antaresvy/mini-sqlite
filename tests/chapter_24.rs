use mini_sqlite::{Database, JournalMode};
use std::process::Command;

#[test]
fn end_to_end_sqlite_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE items(id INTEGER PRIMARY KEY, qty INTEGER); INSERT INTO items VALUES(1,4),(2,7)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let a = db.connect();
    let b = db.connect();
    a.execute("BEGIN").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "4"
    );
    b.execute("UPDATE items SET qty=9 WHERE id=1").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "4"
    );
    a.execute("COMMIT").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "9"
    );
    drop(a);
    drop(b);
    db.close_for_handoff().unwrap();

    let out = Command::new("sqlite3")
        .args(["-init", "/dev/null", "-bail", "-batch"])
        .arg(&path)
        .arg("PRAGMA integrity_check; SELECT id,qty FROM items ORDER BY id;")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "ok\n1|9\n2|7\n");
}

#[test]
fn handoff_keeps_blob_concatenation_as_text() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("blob.db");
    let db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE t(v TEXT);INSERT INTO t VALUES(X'4142'||'c')")
        .unwrap();
    db.close_for_handoff().unwrap();
    let out = Command::new("sqlite3")
        .arg(p)
        .arg("SELECT v FROM t")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        out.stdout,
        b"ABc
"
    );
}

#[test]
fn transaction_batch_keeps_last_query_result_through_commit() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(v);INSERT INTO t VALUES(42)")
        .unwrap();
    let result = db.execute("BEGIN;SELECT v FROM t;COMMIT").unwrap();
    assert_eq!(result.columns, ["v"]);
    assert_eq!(result.to_sqlite_list(), "42");
    let result = db
        .execute("SELECT v FROM t;SELECT v AS empty FROM t WHERE v=0;BEGIN;ROLLBACK")
        .unwrap();
    assert_eq!(result.columns, ["empty"]);
    assert!(result.rows.is_empty());
}

#[test]
fn full_dml_rejects_invalid_text_rowid_atomically_and_keeps_epoch() {
    let db = Database::open_in_memory().unwrap();
    for mode in [JournalMode::RollbackJournal, JournalMode::Wal] {
        db.set_journal_mode(mode).unwrap();
        db.execute(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'original')",
        )
        .unwrap();
        let version = db.begin_read_snapshot().unwrap().committed_version();
        assert!(
            db.execute("INSERT INTO t VALUES(2,'good'),('-0.0','bad')")
                .is_err()
        );
        assert_eq!(
            db.begin_read_snapshot().unwrap().committed_version(),
            version
        );
        assert_eq!(
            db.execute("SELECT id,v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "1|original"
        );
        db.execute("INSERT INTO t VALUES(-0.0,'real')").unwrap();
        assert_eq!(
            db.begin_read_snapshot().unwrap().committed_version(),
            version + 1
        );
        db.execute("DROP TABLE t").unwrap();
    }
}
