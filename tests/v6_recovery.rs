use mini_sqlite::{
    database::{Database, JournalMode},
    storage::io::FaultInjectionStorage,
    transaction::wal::CheckpointMode,
};
use std::sync::Arc;
#[test]
fn wal_reopen_checkpoint_torn() {
    let d: [Arc<FaultInjectionStorage>; 3] =
        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
    let open = || {
        Database::open_with_storages(
            d[0].clone(),
            d[1].clone(),
            d[2].clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    let db = open();
    db.execute("CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES(0); INSERT INTO b VALUES(0);PRAGMA journal_mode=WAL;").unwrap();
    d[2].set_fail_on_sync(Some(1));
    assert!(
        db.execute("BEGIN; UPDATE a SET v=1; UPDATE b SET v=1; COMMIT")
            .is_err()
    );
    drop(db);
    let db = open();
    let pair = |db: &Database| {
        ["a", "b"].map(|t| {
            db.execute(&format!("SELECT v FROM {t}"))
                .unwrap()
                .to_sqlite_list()
        })
    };
    eprintln!(
        "after reopen: {:?}, durable WAL len: {}",
        pair(&db),
        d[2].durable_bytes().len()
    );
    d[0].set_fail_on_write(Some(3));
    assert!(db.wal_checkpoint(CheckpointMode::Passive).is_err());
    drop(db);
    d[0].simulate_torn_write_and_power_loss(0, 8192);
    d[1].simulate_power_loss();
    d[2].simulate_power_loss();
    let db = open();
    let p = pair(&db);
    eprintln!("after crash: {p:?}");
    assert_eq!(p[0], p[1]);
}
#[test]
fn symlink_truncates_main() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    std::os::unix::fs::symlink(&p, tmp.path().join("db-mini-wal")).unwrap();
    let Ok(db) = Database::open(&p) else { return };
    db.execute("CREATE TABLE x(v); INSERT INTO x VALUES(7)")
        .unwrap();
    assert_eq!(db.execute("SELECT v FROM x").unwrap().to_sqlite_list(), "7");
    db.close_for_handoff().unwrap();
    assert_ne!(p.metadata().unwrap().len(), 0);
}
#[test]
fn active_sidecar_open_as_db() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    let q = tmp.path().join("db-mini-wal");
    let a = Database::open(&p).unwrap();
    let Ok(b) = Database::open(&q) else { return };
    b.execute("CREATE TABLE x(v); INSERT INTO x VALUES(7)")
        .unwrap();
    b.close_for_handoff().unwrap();
    assert_ne!(q.metadata().unwrap().len(), 0);
    a.close_for_handoff().unwrap();
    assert_ne!(q.metadata().unwrap().len(), 0);
}
#[test]
fn wal_reopen_checkpoint_ok() {
    let d: [Arc<FaultInjectionStorage>; 3] =
        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
    let open = || {
        Database::open_with_storages(
            d[0].clone(),
            d[1].clone(),
            d[2].clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    let db = open();
    db.execute("CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES(0); INSERT INTO b VALUES(0);PRAGMA journal_mode=WAL;").unwrap();
    db.execute("UPDATE a SET v=2").unwrap();
    d[2].set_fail_on_sync(Some(1));
    assert!(
        db.execute("BEGIN; UPDATE a SET v=1; UPDATE b SET v=1; COMMIT")
            .is_err()
    );
    drop(db);
    let db = open();
    let pair = |db: &Database| {
        ["a", "b"].map(|t| {
            db.execute(&format!("SELECT v FROM {t}"))
                .unwrap()
                .to_sqlite_list()
        })
    };
    eprintln!(
        "after reopen: {:?}, durable WAL len: {}",
        pair(&db),
        d[2].durable_bytes().len()
    );
    db.wal_checkpoint(CheckpointMode::Passive).unwrap();
    drop(db);
    d[0].simulate_power_loss();
    d[1].simulate_power_loss();
    d[2].simulate_power_loss();
    let db = open();
    let p = pair(&db);
    eprintln!("after crash: {p:?}");
    assert!(p == ["2", "0"] || p == ["1", "1"]);
}
#[test]
fn alias_truncates_main() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    std::os::unix::fs::symlink(&p, tmp.path().join("db-mini-wal")).unwrap();
    let alias = tmp.path().join("alias");
    std::fs::File::create(&p).unwrap();
    std::os::unix::fs::symlink(&p, &alias).unwrap();
    let Ok(db) = Database::open(&alias) else {
        return;
    };
    db.execute("CREATE TABLE x(v); INSERT INTO x VALUES(7)")
        .unwrap();
    assert_eq!(db.execute("SELECT v FROM x").unwrap().to_sqlite_list(), "7");
    db.close_for_handoff().unwrap();
    assert_ne!(p.metadata().unwrap().len(), 0);
}
#[test]
fn alias_active_sidecar_open_as_db() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    let q = tmp.path().join("db-mini-wal");
    let alias = tmp.path().join("alias");
    std::fs::File::create(&p).unwrap();
    std::os::unix::fs::symlink(&p, &alias).unwrap();
    let a = Database::open(&alias).unwrap();
    let Ok(b) = Database::open(&q) else { return };
    b.execute("CREATE TABLE x(v); INSERT INTO x VALUES(7)")
        .unwrap();
    b.close_for_handoff().unwrap();
    assert_ne!(q.metadata().unwrap().len(), 0);
    a.close_for_handoff().unwrap();
    assert_ne!(q.metadata().unwrap().len(), 0);
}
