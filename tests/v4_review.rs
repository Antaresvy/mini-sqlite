//! Run in the candidate repository using cargo test --offline --locked --test v4_review.
//! Needs sqlite3 on PATH. Uses temporary databases and simulated disks only.
use mini_sqlite::{
    database::{Database, JournalMode},
    storage::io::{FaultInjectionStorage, Storage},
    transaction::CheckpointMode,
};
use std::{path::Path, process::Command, sync::Arc};
type Disk = Arc<FaultInjectionStorage>;
fn disks() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}
fn open(d: &[Disk; 3], mode: JournalMode) -> mini_sqlite::error::Result<Database> {
    Database::open_with_storages(d[0].clone(), d[1].clone(), d[2].clone(), mode)
}
fn crash(d: &[Disk; 3]) {
    for s in d {
        s.simulate_power_loss();
    }
}
fn query(db: &Database, sql: &str) -> String {
    db.execute(sql).unwrap().to_sqlite_list()
}
fn sqlite(p: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3").arg(p).arg(sql).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}
const BASE: &str = "CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0);";
#[test]
fn journal_invalidation_failure_must_not_undo_later_acknowledged_wal_commit() {
    let d = disks();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute(BASE).unwrap();
    d[1].set_fail_on_sync(Some(3));
    assert!(db.execute("UPDATE t SET v=1").is_err());
    // Refusing a mode switch or further writes until recovery is also safe.
    if let Err(e) = db.set_journal_mode(JournalMode::Wal) {
        assert!(
            matches!(
                e,
                mini_sqlite::error::Error::Transaction(_)
                    | mini_sqlite::error::Error::DatabaseLocked
                    | mini_sqlite::error::Error::Io(_)
            ),
            "{e}"
        );
        return;
    }
    db.execute("UPDATE t SET v=2").unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "2");
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    crash(&d);
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "2");
}
#[test]
fn incomplete_hot_journal_must_not_expose_half_a_transaction() {
    let d = disks();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute("CREATE TABLE a(v INTEGER); CREATE TABLE b(v INTEGER); INSERT INTO a VALUES(0); INSERT INTO b VALUES(0);").unwrap();
    // Prevent online rollback by failing the first journal read after page 3 fails.
    d[0].set_fail_on_write(Some(3));
    d[1].set_fail_on_read(Some(1));
    assert!(
        db.execute("BEGIN; UPDATE a SET v=1; UPDATE b SET v=1; COMMIT;")
            .is_err()
    );
    drop(db);
    d[0].simulate_torn_write_and_power_loss(0, 8192);
    d[1].simulate_power_loss();
    let n = d[1].len().unwrap();
    assert!(n > 24);
    assert_eq!(&d[1].durable_bytes()[..8], b"MSJRN001");
    // Independent damage to the hot journal: valid header, one missing byte.
    d[1].set_len(n - 1).unwrap();
    d[1].sync().unwrap();
    match open(&d, JournalMode::RollbackJournal) {
        Ok(db) => {
            let a = query(&db, "SELECT v FROM a");
            let b = query(&db, "SELECT v FROM b");
            assert_eq!(
                a,
                b,
                "partially applied transaction exposed, journal now {} bytes",
                d[1].len().unwrap()
            );
        }
        Err(_) => assert_eq!(d[1].len().unwrap(), n - 1),
    }
}
#[test]
fn checkpoint_must_not_publish_corruption_after_recovery_scan() {
    let d = disks();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute(BASE).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=2").unwrap();
    drop(db);
    crash(&d);
    let db = open(&d, JournalMode::Wal).unwrap();
    let w = &d[2];
    let n = w.len().unwrap();
    assert_eq!(w.durable_bytes().last(), Some(&2));
    // Simulate a bit error on persistent storage AFTER startup, before a cold page read.
    w.write_at(n - 1, &[3]).unwrap();
    w.sync().unwrap();
    if db.wal_checkpoint(CheckpointMode::Truncate).is_err() {
        assert_eq!(w.len().unwrap(), n);
        return;
    }
    drop(db);
    crash(&d);
    let db = open(&d, JournalMode::Wal).unwrap();
    assert_eq!(
        query(&db, "SELECT v FROM t"),
        "2",
        "WAL now {} bytes",
        w.len().unwrap()
    );
}
#[test]
fn documented_normal_close_must_handoff_or_require_explicit_close() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("handoff.db");
    let db = Database::open(&p).unwrap();
    db.execute(BASE).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=2").unwrap();
    drop(db);
    // docs/file-compatibility.md currently promises normal close OR explicit handoff.
    assert_eq!(sqlite(&p, "SELECT v FROM t"), "2");
}
#[test]
fn valid_short_record_after_sqlite_add_column() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("alter.db");
    sqlite(
        &p,
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT;",
    );
    let db = Database::open(&p).unwrap();
    db.execute("UPDATE t SET b='hello'").unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(sqlite(&p, "SELECT * FROM t"), "1|hello");
}
fn check_ddl(sql: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("schema.db");
    let db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE existing(v INTEGER); INSERT INTO existing VALUES(42);")
        .unwrap();
    let _ = db.execute(sql);
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check; SELECT v FROM existing"),
        "ok\n42"
    );
}
#[test]
fn unquoted_keyword_column_cannot_poison_schema() {
    check_ddl("CREATE TABLE t(default TEXT)");
}
#[test]
fn unquoted_keyword_index_cannot_poison_schema() {
    check_ddl("CREATE INDEX between ON existing(v)");
}
#[test]
fn update_last_assignment_wins_before_not_null_check() {
    let sql = "CREATE TABLE t(a INT NOT NULL);INSERT INTO t VALUES(1);UPDATE t SET a=NULL,a=3;SELECT a FROM t;";
    let oracle = sqlite(Path::new(":memory:"), sql);
    assert_eq!(query(&Database::open_in_memory().unwrap(), sql), oracle);
}
#[test]
fn auto_rowid_when_highest_and_one_are_taken() {
    let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT);INSERT INTO t VALUES(1,'a'),(9223372036854775807,'b');INSERT INTO t(v) VALUES('c');SELECT count(*) FROM t;";
    let oracle = sqlite(Path::new(":memory:"), sql);
    assert_eq!(query(&Database::open_in_memory().unwrap(), sql), oracle);
}
