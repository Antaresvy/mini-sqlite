use mini_sqlite::{
    database::{Database, JournalMode},
    error::Error,
    storage::io::{FaultInjectionStorage, FileStorage, MemoryStorage, Storage},
    transaction::wal::CheckpointMode,
};
use std::{fs, os::unix::fs::symlink, sync::Arc};

#[test]
fn failed_recovery_barrier_never_publishes_or_checkpoints_volatile_commits() {
    for with_prefix in [false, true] {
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
        db.execute(
            "CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES(0);
            INSERT INTO b VALUES(0); PRAGMA journal_mode=WAL",
        )
        .unwrap();
        if with_prefix {
            db.execute("UPDATE a SET v=2").unwrap();
        }
        let old_main = main.durable_bytes();
        let old_wal = wal.durable_bytes();
        wal.set_fail_on_sync(Some(1));
        assert!(
            db.execute("BEGIN; UPDATE a SET v=1; UPDATE b SET v=1; COMMIT")
                .is_err()
        );
        drop(db);
        let pending = wal.volatile_bytes();
        assert!(pending.len() > old_wal.len());
        for _ in 0..2 {
            wal.set_fail_on_sync(Some(1));
            assert!(matches!(open(), Err(Error::Io(_))));
            assert_eq!(main.volatile_bytes(), old_main);
            assert_eq!(wal.durable_bytes(), old_wal);
            assert_eq!(wal.volatile_bytes(), pending);
        }
        let recovered = open().unwrap();
        assert_eq!(wal.durable_bytes(), pending);
        main.set_fail_on_write(Some(3));
        assert!(recovered.wal_checkpoint(CheckpointMode::Passive).is_err());
        drop(recovered);
        main.simulate_torn_write_and_power_loss(0, 8192);
        wal.simulate_power_loss();
        journal.simulate_power_loss();
        let recovered = open().unwrap();
        for t in ["a", "b"] {
            assert_eq!(
                recovered
                    .execute(&format!("SELECT v FROM {t}"))
                    .unwrap()
                    .to_sqlite_list(),
                "1"
            );
        }
        recovered.close_for_handoff().unwrap();
        assert!(wal.durable_bytes().is_empty());
    }
}

#[test]
fn sidecars_cannot_target_unrelated_files_or_each_other() {
    for log in ["db-mini-journal", "db-mini-wal"] {
        for kind in ["symlink", "dangling", "hardlink", "other-log"] {
            let tmp = tempfile::tempdir().unwrap();
            let p = tmp.path().join("db");
            let q = tmp.path().join(log);
            let other = tmp.path().join(if log == "db-mini-wal" {
                "db-mini-journal"
            } else {
                "db-mini-wal"
            });
            let target = if kind == "other-log" {
                other.clone()
            } else {
                tmp.path().join("unrelated")
            };
            if kind != "dangling" {
                fs::write(&target, b"").unwrap();
            }
            if kind == "hardlink" {
                fs::hard_link(&target, &q).unwrap();
            } else {
                symlink(&target, &q).unwrap();
            }
            assert!(Database::open(&p).is_err(), "{log} {kind}");
            assert!(!p.exists() && (kind == "other-log" || !other.exists()));
            if kind == "dangling" {
                assert!(!target.exists());
            } else {
                assert_eq!(fs::read(&target).unwrap(), b"");
            }
        }
    }
}

#[test]
fn both_sidecar_roles_hold_exclusive_locks_until_handoff() {
    for log in ["db-mini-journal", "db-mini-wal"] {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("db");
        let q = tmp.path().join(log);
        let owner = FileStorage::open_main_db(&q).unwrap();
        assert!(matches!(Database::open(&p), Err(Error::DatabaseLocked)));
        assert!(!p.exists());
        drop(owner);
        let db = Database::open(&p).unwrap();
        assert!(matches!(Database::open(&q), Err(Error::DatabaseLocked)));
        assert!(matches!(
            FileStorage::open_sidecar(&q),
            Err(Error::DatabaseLocked)
        ));
        let alias = tmp.path().join("alias");
        symlink(&q, &alias).unwrap();
        assert!(matches!(Database::open(&alias), Err(Error::DatabaseLocked)));
        db.close_for_handoff().unwrap();
        FileStorage::open_sidecar(&q).unwrap();
    }
}

#[test]
fn neither_main_nor_sidecar_accepts_special_files() {
    assert!(FileStorage::open_main_db("/dev/null").is_err());
    assert!(FileStorage::open_sidecar("/dev/null").is_err());
}

#[test]
fn handoff_refuses_replacement_before_truncating_the_original_wal() {
    for name in ["db", "db-mini-wal", "db-mini-journal"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(name);
        let db = Database::open(tmp.path().join("db")).unwrap();
        db.execute("PRAGMA journal_mode=WAL; CREATE TABLE t(v)")
            .unwrap();
        let wal = tmp.path().join("db-mini-wal");
        let bytes = fs::read(&wal).unwrap();
        assert!(!bytes.is_empty());
        let moved = tmp.path().join("old");
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"unrelated").unwrap();
        assert!(db.close_for_handoff().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unrelated");
        assert_eq!(
            fs::read(if path == wal { moved } else { wal }).unwrap(),
            bytes
        );
    }
}

#[test]
fn custom_storage_aliases_are_rejected_before_initialization() {
    for (i, j) in [(0, 1), (0, 2), (1, 2)] {
        for shared_inner in [false, true] {
            let disk = Arc::new(FaultInjectionStorage::new());
            let mut devices: [Arc<dyn Storage>; 3] =
                std::array::from_fn(|_| Arc::new(MemoryStorage::new()) as Arc<dyn Storage>);
            devices[i] = disk.clone();
            devices[j] = if shared_inner {
                Arc::new((*disk).clone())
            } else {
                disk.clone()
            };
            let [main, journal, wal] = devices;
            assert!(Database::open_with_storages(main, journal, wal, JournalMode::Wal).is_err());
            assert!(disk.volatile_bytes().is_empty());
        }
    }
}

#[test]
fn cannot_reuse_an_active_database_storage_in_another_role() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Database::open(tmp.path().join("db")).unwrap();
    for log in [db.journal_storage(), db.wal_storage()] {
        assert!(matches!(
            Database::open_with_storages(
                log.clone(),
                Arc::new(MemoryStorage::new()),
                Arc::new(MemoryStorage::new()),
                JournalMode::Wal
            ),
            Err(Error::DatabaseLocked)
        ));
        assert!(log.is_empty().unwrap());
    }
    db.close_for_handoff().unwrap();
}

#[test]
fn recovery_error_cannot_publish_an_unconfirmed_index() {
    use mini_sqlite::transaction::wal::{recovery::recover_wal_into_state, state::WalState};
    let wal = Arc::new(FaultInjectionStorage::new());
    let db = Database::open_with_storages(
        Arc::new(MemoryStorage::new()),
        Arc::new(MemoryStorage::new()),
        wal.clone(),
        JournalMode::Wal,
    )
    .unwrap();
    db.execute("CREATE TABLE x(v)").unwrap();
    drop(db);
    wal.set_fail_on_sync(Some(1));
    let mut state = WalState::new(1);
    assert!(matches!(
        recover_wal_into_state(wal.as_ref(), &mut state),
        Err(Error::Io(_))
    ));
    assert_eq!(state.committed_frame, 0);
    recover_wal_into_state(wal.as_ref(), &mut state).unwrap();
    assert!(state.committed_frame > 0);
}

#[test]
fn active_writers_stop_when_log_names_no_longer_identify_their_locked_files() {
    for log in ["db-mini-journal", "db-mini-wal"] {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(tmp.path().join("db")).unwrap();
        db.execute("CREATE TABLE t(v); PRAGMA journal_mode=WAL; INSERT INTO t VALUES(2)")
            .unwrap();
        let main = fs::read(tmp.path().join("db")).unwrap();
        fs::hard_link(tmp.path().join(log), tmp.path().join("other")).unwrap();
        assert!(db.execute("UPDATE t SET v=3").is_err());
        assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
        assert_eq!(fs::read(tmp.path().join("db")).unwrap(), main);
        assert!(db.close_for_handoff().is_err());
    }
}

#[test]
fn recovered_commits_survive_checkpoint_failure_at_each_page_boundary() {
    let mut count = 0;
    for prefix in [false, true] {
        for cp in [CheckpointMode::Truncate, CheckpointMode::Passive] {
            for stage in 1..=5 {
                for extent in [1, 4095, 4096, 6000, 8192, 11000, 12288] {
                    let [main, jr, wal]: [Arc<FaultInjectionStorage>; 3] =
                        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
                    let open = || {
                        Database::open_with_storages(
                            main.clone(),
                            jr.clone(),
                            wal.clone(),
                            JournalMode::RollbackJournal,
                        )
                    };
                    let db = open().unwrap();
                    db.execute("CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES(0); INSERT INTO b VALUES(0); PRAGMA journal_mode=WAL").unwrap();
                    if prefix {
                        db.execute("UPDATE b SET v=3").unwrap();
                    }
                    wal.set_fail_on_sync(Some(1));
                    assert!(
                        db.execute("BEGIN; UPDATE a SET v=10; UPDATE b SET v=11; COMMIT")
                            .is_err()
                    );
                    drop(db);
                    let rec = open().unwrap();
                    match stage {
                        1..=3 => main.set_fail_on_write(Some(stage)),
                        4 => main.set_fail_on_set_len(Some(1)),
                        _ => main.set_fail_on_sync(Some(1)),
                    }
                    assert!(rec.wal_checkpoint(cp).is_err());
                    drop(rec);
                    main.simulate_torn_write_and_power_loss(0, extent);
                    wal.simulate_power_loss();
                    jr.simulate_power_loss();
                    let rec = open().unwrap();
                    assert_eq!(
                        rec.execute("SELECT a.v,b.v FROM a JOIN b ON 1")
                            .unwrap()
                            .to_sqlite_list(),
                        "10|11"
                    );
                    rec.close_for_handoff().unwrap();
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 140);
}
