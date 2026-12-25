//! Explicit handoff has a checked result; last-owner file Drop is best effort.
use std::{path::Path, process::Command, sync::Arc};

use mini_sqlite::{
    database::{Database, JournalMode},
    error::Error,
    storage::{
        MemoryStorage,
        io::{FaultInjectionStorage, Storage},
    },
};

const INIT: &str = "CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0);";

fn sqlite(path: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3")
        .args(["-batch", "-bail", "-init", "/dev/null"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().into()
}

#[test]
fn checked_close_hands_latest_acknowledged_commit_to_sqlite() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("handoff.db");
    let db = Database::open(&p).unwrap();
    db.execute(INIT).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=7").unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check;SELECT v FROM t;"),
        "ok\n7"
    );
}

#[test]
fn close_rejects_additional_handles_and_active_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("shared.db");
    let db = Database::open(&p).unwrap();
    db.execute(INIT).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let clone = db.clone();
    let session = db.connect();
    assert!(matches!(
        clone.close_for_handoff(),
        Err(Error::DatabaseLocked)
    ));
    let reader = session.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=9").unwrap();
    assert!(db.prepare_for_sqlite3().is_err());
    drop(session);
    let wal_len = db.wal_storage().len().unwrap();
    assert!(wal_len > 32);
    assert!(db.close_for_handoff().is_err());
    // Snapshot owns file storage and blocks handoff. On dropping it,
    // raw WAL remains recoverable by mini-sqlite.
    drop(reader);
    let reopened = Database::open(&p).unwrap();
    assert_eq!(
        reopened
            .execute("SELECT v FROM t")
            .unwrap()
            .to_sqlite_list(),
        "9"
    );
    reopened.close_for_handoff().unwrap();
    assert_eq!(sqlite(&p, "SELECT v FROM t"), "9");
}

#[test]
fn final_file_drop_rolls_back_uncommitted_default_session_and_handoffs_prior_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("rollback_drop.db");
    let db = Database::open(&p).unwrap();
    db.execute(INIT).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=4; BEGIN; UPDATE t SET v=99;")
        .unwrap();
    drop(db);
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check; SELECT v FROM t;"),
        "ok\n4"
    );
}

#[test]
fn custom_storage_drop_does_not_mask_crash_and_explicit_close_reports_barrier_errors() {
    let main = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(FaultInjectionStorage::new());
    let db =
        Database::open_with_storages(main.clone(), journal.clone(), wal.clone(), JournalMode::Wal)
            .unwrap();
    db.execute(INIT).unwrap();
    db.execute("UPDATE t SET v=6").unwrap();
    let len = wal.len().unwrap();
    assert!(len > 32);
    journal.set_fail_on_sync(Some(1));
    assert!(db.close_for_handoff().is_err());
    assert_eq!(wal.len().unwrap(), len); // handoff did not checkpoint after journal barrier failed
    main.simulate_power_loss();
    journal.simulate_power_loss();
    wal.simulate_power_loss();
    let recovered =
        Database::open_with_storages(main, journal, wal.clone(), JournalMode::Wal).unwrap();
    assert_eq!(
        recovered
            .execute("SELECT v FROM t")
            .unwrap()
            .to_sqlite_list(),
        "6"
    );
    drop(recovered);
    assert_eq!(
        wal.len().unwrap(),
        len,
        "custom-storage Drop must not implicitly checkpoint"
    );
}

#[test]
fn handoff_refuses_unconfirmed_nonempty_rollback_journal_even_without_writes() {
    let main = Arc::new(MemoryStorage::new());
    let journal = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let db = Database::open_with_storages(main, journal.clone(), wal, JournalMode::RollbackJournal)
        .unwrap();
    db.execute(INIT).unwrap();
    journal.write_at(0, b"unexpected journal").unwrap();
    assert!(db.prepare_for_sqlite3().is_err());
    assert_eq!(journal.len().unwrap(), 18);
}

#[test]
fn file_backed_unclean_exit_leaves_wal_recoverable() {
    // Spawn this exact test in a fresh process. process::exit intentionally
    // bypasses Rust's Drop, so normal final-owner cleanup cannot mask recovery.
    const CHILD_DB: &str = "MINI_SQLITE_TEST_V4_CRASH_DB";
    if let Some(path) = std::env::var_os(CHILD_DB) {
        let db = Database::open(path).unwrap();
        db.execute(INIT).unwrap();
        db.set_journal_mode(JournalMode::Wal).unwrap();
        db.execute("UPDATE t SET v=17").unwrap();
        assert!(db.wal_storage().len().unwrap() > 32);
        std::process::exit(0);
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("unclean.db");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "file_backed_unclean_exit_leaves_wal_recoverable",
            "--nocapture",
        ])
        .env(CHILD_DB, &path)
        .status()
        .unwrap();
    assert!(status.success());
    let wal = tmp.path().join("unclean.db-mini-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 32);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "17"
    );
    db.execute("UPDATE t SET v=18").unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(
        sqlite(&path, "PRAGMA integrity_check; SELECT v FROM t;"),
        "ok\n18"
    );
}
