use mini_sqlite::{
    database::{Database, JournalMode},
    error::Error,
    storage::io::{FaultInjectionStorage, FileStorage, MemoryStorage, Storage},
    transaction::wal::CheckpointMode,
};
use std::{fs, os::unix::fs::symlink, sync::Arc};

#[test]
fn trim_failure_then_sync_failure_then_recovery_and_nonprefix_checkpoint_tear() {
    let [main, journal, wal]: [Arc<FaultInjectionStorage>; 3] =
        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
    let open = || {
        Database::open_with_storages(
            main.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
    };
    let db = open().unwrap();
    db.execute("CREATE TABLE a(v);CREATE TABLE b(v);INSERT INTO a VALUES(0);INSERT INTO b VALUES(0);PRAGMA journal_mode=WAL;UPDATE a SET v=1").unwrap();
    let main_before = main.durable_bytes();
    let confirmed = wal.durable_bytes();
    wal.set_fail_on_sync(Some(1));
    assert!(
        db.execute("BEGIN;UPDATE a SET v=2;UPDATE b SET v=2;COMMIT")
            .is_err()
    );
    drop(db);
    let pending = wal.volatile_bytes();
    assert!(pending.len() > confirmed.len());
    // Recovery must trim an incomplete suffix, then confirm the complete
    // unacknowledged commit by syncing WAL before publishing its view.
    wal.write_at(pending.len() as u64, &[0xA7; 117]).unwrap();
    let tailed = wal.volatile_bytes();
    wal.set_fail_on_set_len(Some(1));
    assert!(matches!(open(), Err(Error::Io(_))));
    assert_eq!(wal.volatile_bytes(), tailed);
    assert_eq!(wal.durable_bytes(), confirmed);
    assert_eq!(main.volatile_bytes(), main_before);

    wal.set_fail_on_set_len(None);
    wal.set_fail_on_sync(Some(1));
    assert!(matches!(open(), Err(Error::Io(_))));
    assert_eq!(wal.volatile_bytes(), pending);
    assert_eq!(wal.durable_bytes(), confirmed);
    assert_eq!(main.volatile_bytes(), main_before);

    wal.set_fail_on_sync(None);
    let recovered = open().unwrap();
    assert_eq!(wal.durable_bytes(), pending);
    assert_eq!(
        recovered
            .execute("SELECT a.v,b.v FROM a JOIN b ON 1")
            .unwrap()
            .to_sqlite_list(),
        "2|2"
    );

    main.set_fail_on_write(Some(3));
    assert!(recovered.wal_checkpoint(CheckpointMode::Truncate).is_err());
    drop(recovered);
    // Unlike contiguous prefixes of the file, preserve only a middle
    // portion of Page 2, without the newer Page 1.
    main.simulate_torn_write_and_power_loss(4096 + 23, 3000);
    journal.simulate_power_loss();
    wal.simulate_power_loss();
    let recovered = open().unwrap();
    assert_eq!(
        recovered
            .execute("SELECT a.v,b.v FROM a JOIN b ON 1")
            .unwrap()
            .to_sqlite_list(),
        "2|2"
    );
    assert_eq!(
        recovered
            .execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    recovered.close_for_handoff().unwrap();
    assert!(wal.durable_bytes().is_empty());
}

#[test]
fn detached_snapshot_retains_all_three_named_and_custom_locks() {
    // File-backed snapshots outlive DbInner, and must retain locks on BOTH
    // sidecars (including the rollback log not consulted by a WAL read).
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    let j = tmp.path().join("db-mini-journal");
    let w = tmp.path().join("db-mini-wal");
    let db = Database::open(&p).unwrap();
    db.execute(
        "CREATE TABLE t(v);INSERT INTO t VALUES(0);PRAGMA journal_mode=WAL;UPDATE t SET v=7",
    )
    .unwrap();
    let snapshot = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=9").unwrap();
    drop(db);
    for path in [&p, &j, &w] {
        assert!(matches!(
            FileStorage::open_main_db(path),
            Err(Error::DatabaseLocked)
        ));
        assert!(matches!(
            FileStorage::open_sidecar(path),
            Err(Error::DatabaseLocked)
        ));
    }
    assert!(matches!(Database::open(&p), Err(Error::DatabaseLocked)));
    drop(snapshot);
    let reopened = Database::open(&p).unwrap();
    assert_eq!(
        reopened
            .execute("SELECT v FROM t")
            .unwrap()
            .to_sqlite_list(),
        "9"
    );
    reopened.close_for_handoff().unwrap();

    // The logical in-process storage lease has the same lifetime even when
    // a new Arc wraps the same FaultInjectionStorage backing object.
    let [main, journal, wal]: [Arc<FaultInjectionStorage>; 3] =
        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
    let db =
        Database::open_with_storages(main.clone(), journal.clone(), wal.clone(), JournalMode::Wal)
            .unwrap();
    let snapshot = db.begin_read_snapshot().unwrap();
    drop(db);
    for disk in [&main, &journal, &wal] {
        assert!(matches!(
            Database::open_with_storages(
                Arc::new((**disk).clone()),
                Arc::new(MemoryStorage::new()),
                Arc::new(MemoryStorage::new()),
                JournalMode::Wal,
            ),
            Err(Error::DatabaseLocked)
        ));
    }
    drop(snapshot);
    Database::open_with_storages(main, journal, wal, JournalMode::Wal)
        .unwrap()
        .close_for_handoff()
        .unwrap();
}

#[test]
fn replacement_by_symlink_between_begin_and_commit_never_mutates_unrelated_file() {
    for mode in [JournalMode::RollbackJournal, JournalMode::Wal] {
        for name in ["db", "db-mini-journal", "db-mini-wal"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let p = root.join("db");
            let target = root.join(name);
            let unrelated = root.join("unrelated");
            let moved = root.join("old");
            fs::write(&unrelated, b"unrelated data").unwrap();
            let db = Database::open(&p).unwrap();
            db.execute("CREATE TABLE t(v);INSERT INTO t VALUES(0)")
                .unwrap();
            db.set_journal_mode(mode).unwrap();
            // Retain an explicit write transaction whose pages are staged in
            // memory. Mutate the directory only before the COMMIT operation.
            db.execute("BEGIN;UPDATE t SET v=5").unwrap();
            let snapshots = ["db", "db-mini-journal", "db-mini-wal"]
                .map(|name| fs::read(root.join(name)).unwrap());
            fs::rename(&target, &moved).unwrap();
            symlink(&unrelated, &target).unwrap();
            assert!(db.execute("COMMIT").is_err(), "{mode:?} {name}");
            assert!(db.close_for_handoff().is_err(), "{mode:?} {name}");
            assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated data");
            fs::remove_file(&target).unwrap();
            fs::rename(&moved, &target).unwrap();
            assert_eq!(
                ["db", "db-mini-journal", "db-mini-wal"].map(|n| fs::read(root.join(n)).unwrap()),
                snapshots,
                "{mode:?} {name}"
            );
            let reopened = Database::open(&p).unwrap();
            assert_eq!(
                reopened
                    .execute("SELECT v FROM t")
                    .unwrap()
                    .to_sqlite_list(),
                "0"
            );
            reopened.close_for_handoff().unwrap();
        }
    }
}
