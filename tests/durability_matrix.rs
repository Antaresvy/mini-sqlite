//! Deterministic durability and session-level contention regressions.
use std::sync::{Arc, Barrier};
use std::thread;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::Error;
use mini_sqlite::storage::io::{FaultInjectionStorage, Storage};
use mini_sqlite::transaction::CheckpointMode;

type Fault = Arc<FaultInjectionStorage>;

fn fresh() -> [Fault; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}

fn open(disks: &[Fault; 3], mode: JournalMode) -> Database {
    Database::open_with_storages(disks[0].clone(), disks[1].clone(), disks[2].clone(), mode)
        .expect("recover database")
}

fn crash(disks: &[Fault; 3]) {
    for disk in disks {
        disk.simulate_power_loss();
    }
}

fn initial(disks: &[Fault; 3], mode: JournalMode) -> Database {
    let db = open(disks, mode);
    db.execute("CREATE TABLE a(id INTEGER PRIMARY KEY,v INTEGER); CREATE TABLE b(id INTEGER PRIMARY KEY,v INTEGER); INSERT INTO a VALUES(1,10); INSERT INTO b VALUES(1,20);").unwrap();
    db
}

fn values(db: &Database) -> (String, String) {
    (
        db.execute("SELECT v FROM a").unwrap().to_sqlite_list(),
        db.execute("SELECT v FROM b").unwrap().to_sqlite_list(),
    )
}

fn transaction(db: &Database) -> mini_sqlite::error::Result<()> {
    let c = db.connect();
    c.execute("BEGIN; UPDATE a SET v=11; UPDATE b SET v=21; COMMIT;")?;
    Ok(())
}

fn verify(db: &Database) {
    assert_eq!(
        db.execute("PRAGMA integrity_check;")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
}

#[derive(Clone, Copy, Debug)]
enum FaultKind {
    Write,
    Sync,
    Truncate,
}

fn inject(disk: &Fault, kind: FaultKind, nth: usize) {
    match kind {
        FaultKind::Write => disk.set_fail_on_write(Some(nth)),
        FaultKind::Sync => disk.set_fail_on_sync(Some(nth)),
        FaultKind::Truncate => disk.set_fail_on_set_len(Some(nth)),
    }
}

#[test]
fn rollback_journal_every_write_sync_and_truncate_boundary_is_atomic() {
    let mut failures = 0;
    // A transaction touches page 1 plus two table roots. The ranges include
    // every actual write/sync boundary and beyond-end controls.
    for (device, kind, max) in [
        (0, FaultKind::Write, 5),
        (0, FaultKind::Sync, 2),
        (0, FaultKind::Truncate, 2),
        (1, FaultKind::Write, 8),
        (1, FaultKind::Sync, 4),
        (1, FaultKind::Truncate, 3),
    ] {
        for n in 1..=max {
            let disks = fresh();
            let db = initial(&disks, JournalMode::RollbackJournal);
            inject(&disks[device], kind, n);
            let result = transaction(&db);
            failures += usize::from(result.is_err());
            drop(db);
            crash(&disks);
            let recovered = open(&disks, JournalMode::RollbackJournal);
            let actual = values(&recovered);
            if result.is_ok() {
                assert_eq!(
                    actual,
                    ("11".into(), "21".into()),
                    "device {device}, {kind:?} #{n}"
                );
            } else {
                // Failed sync at the final commit point can tell the caller an
                // ambiguous outcome, but never permit a hybrid transaction.
                assert!(
                    actual == ("10".into(), "20".into()) || actual == ("11".into(), "21".into()),
                    "device {device}, {kind:?} #{n}: {actual:?}"
                );
            }
            verify(&recovered);
        }
    }
    assert!(
        failures >= 12,
        "injections must hit actual commit boundaries"
    );
}

#[test]
fn wal_every_write_and_sync_boundary_is_atomic_and_allows_retry() {
    for (kind, max) in [(FaultKind::Write, 5), (FaultKind::Sync, 2)] {
        for n in 1..=max {
            let disks = fresh();
            let db = initial(&disks, JournalMode::Wal);
            db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
            inject(&disks[2], kind, n);
            let result = transaction(&db);
            // Failed commit is never published by the in-memory index.
            if result.is_err() {
                assert_eq!(values(&db), ("10".into(), "20".into()));
            }
            drop(db);
            crash(&disks);
            let recovered = open(&disks, JournalMode::Wal);
            let expected = if result.is_ok() {
                ("11".into(), "21".into())
            } else {
                ("10".into(), "20".into())
            };
            assert_eq!(values(&recovered), expected, "{kind:?} #{n}");
            transaction(&recovered).unwrap();
            verify(&recovered);
        }
    }
}

#[test]
fn checkpoint_failure_never_destroys_committed_wal() {
    for (device, kind, max) in [
        (0, FaultKind::Write, 5),
        (0, FaultKind::Sync, 2),
        (0, FaultKind::Truncate, 1),
        (2, FaultKind::Truncate, 1),
        (2, FaultKind::Sync, 1),
    ] {
        for n in 1..=max {
            let disks = fresh();
            let db = initial(&disks, JournalMode::Wal);
            db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
            transaction(&db).unwrap();
            inject(&disks[device], kind, n);
            let cp = db.wal_checkpoint(CheckpointMode::Truncate);
            if let Ok(result) = cp {
                assert_eq!(result.log_frames, 0);
                assert!(!result.busy);
            }
            drop(db);
            crash(&disks);
            let recovered = open(&disks, JournalMode::Wal);
            assert_eq!(
                values(&recovered),
                ("11".into(), "21".into()),
                "device {device}, {kind:?} #{n}"
            );
            verify(&recovered);
            let result = recovered.wal_checkpoint(CheckpointMode::Truncate).unwrap();
            assert!(!result.busy);
            assert_eq!(result.log_frames, 0);
            assert_eq!(disks[2].len().unwrap(), 0);
        }
    }
}

#[test]
fn connection_reader_and_writer_are_isolated_in_rollback_mode() {
    let disks = fresh();
    let db = initial(&disks, JournalMode::RollbackJournal);
    let reader = db.connect();
    let writer = db.connect();
    reader.execute("BEGIN;").unwrap();
    assert_eq!(
        reader.execute("SELECT v FROM a").unwrap().to_sqlite_list(),
        "10"
    );
    // A rollback-mode writer cannot publish in-place pages while a reader
    // still needs the old base snapshot. If the writer is denied, it may retry.
    let write = writer.execute("UPDATE a SET v=11;");
    assert_eq!(
        reader.execute("SELECT v FROM a").unwrap().to_sqlite_list(),
        "10"
    );
    reader.execute("COMMIT;").unwrap();
    if let Err(e) = write {
        assert!(matches!(e, Error::DatabaseLocked | Error::BusySnapshot));
        writer.execute("UPDATE a SET v=11;").unwrap();
    }
    assert_eq!(values(&db).0, "11");
}

#[test]
fn connection_barrier_schedule_rejects_stale_wal_upgrade() {
    let disks = fresh();
    let db = initial(&disks, JournalMode::Wal);
    db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    let read_ready = Arc::new(Barrier::new(2));
    let commit_done = Arc::new(Barrier::new(2));
    let (rdb, rr, rc) = (db.clone(), read_ready.clone(), commit_done.clone());
    let reader = thread::spawn(move || {
        let c = rdb.connect();
        c.execute("BEGIN;").unwrap();
        assert_eq!(c.execute("SELECT v FROM a").unwrap().to_sqlite_list(), "10");
        rr.wait();
        rc.wait();
        assert_eq!(c.execute("SELECT v FROM a").unwrap().to_sqlite_list(), "10");
        assert!(matches!(
            c.execute("UPDATE a SET v=99"),
            Err(Error::BusySnapshot)
        ));
        c.execute("COMMIT;").unwrap();
    });
    read_ready.wait();
    let writer = db.connect();
    writer.execute("BEGIN; UPDATE a SET v=11;").unwrap();
    assert_eq!(values(&db).0, "10", "uncommitted writer leaked");
    writer.execute("COMMIT;").unwrap();
    let cp = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    assert!(cp.busy);
    commit_done.wait();
    reader.join().unwrap();
    assert_eq!(db.active_reader_count(), 0);
    assert_eq!(values(&db).0, "11");
    assert_eq!(
        db.wal_checkpoint(CheckpointMode::Truncate)
            .unwrap()
            .log_frames,
        0
    );
}

#[test]
fn journal_mode_switch_and_handoff_are_blocked_by_active_writer() {
    let disks = fresh();
    let db = initial(&disks, JournalMode::RollbackJournal);
    let c = db.connect();
    c.execute("BEGIN; UPDATE a SET v=11;").unwrap();
    assert!(db.set_journal_mode(JournalMode::Wal).is_err());
    assert!(db.prepare_for_sqlite3().is_err());
    c.execute("ROLLBACK;").unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.prepare_for_sqlite3().unwrap();
    assert_eq!(values(&db).0, "10");
}

#[test]
fn failed_snapshot_header_read_releases_registration() {
    use mini_sqlite::storage::cache::{MainDbCache, WalFrameCache};
    use mini_sqlite::storage::pager::Pager;
    use mini_sqlite::transaction::WalEngine;

    let disks = fresh();
    Pager::open(disks[0].clone()).unwrap();
    let engine = WalEngine::open(
        disks[0].clone(),
        disks[2].clone(),
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        1,
    )
    .unwrap();
    disks[0].set_fail_on_read(Some(1));
    assert!(matches!(engine.begin_read(), Err(Error::Io(_))));
    assert_eq!(
        engine.active_reader_count(),
        0,
        "failed begin leaked an invisible reader"
    );
    let next = engine.begin_read().unwrap();
    assert_eq!(engine.active_reader_count(), 1);
    drop(next);
    assert_eq!(engine.active_reader_count(), 0);
}

#[test]
fn failed_checkpoint_wal_truncate_sync_does_not_leave_dangling_frame_index() {
    use mini_sqlite::format::header::HEADER_SIZE;
    use mini_sqlite::storage::cache::{MainDbCache, WalFrameCache};
    use mini_sqlite::storage::io::PAGE_SIZE;
    use mini_sqlite::storage::pager::{PageReader, Pager};
    use mini_sqlite::transaction::WalEngine;
    use mini_sqlite::types::PageId;
    use std::collections::BTreeMap;

    let disks = fresh();
    let pager = Pager::open(disks[0].clone()).unwrap();
    let mut header = pager.header().clone();
    // Use more frames than fit either cache so a missing WAL frame cannot be
    // masked by a cache hit. This is a page-level regression, not a SQL schema.
    let n = 24;
    let mut page1 = *pager.read_page(PageId::ROOT).unwrap();
    header.db_size_pages = n;
    header.encode(&mut page1[..HEADER_SIZE]).unwrap();
    let mut dirty = BTreeMap::new();
    dirty.insert(PageId::ROOT, Arc::new(page1));
    for pid in 2..=n {
        dirty.insert(PageId::new(pid).unwrap(), Arc::new([pid as u8; PAGE_SIZE]));
    }
    let engine = WalEngine::open(
        disks[0].clone(),
        disks[2].clone(),
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        1,
    )
    .unwrap();
    engine.commit_pages(Some(0), &dirty, n).unwrap();
    disks[2].set_fail_on_sync(Some(1));
    assert!(engine.checkpoint(CheckpointMode::Truncate).is_err());
    let snapshot = engine.begin_read().unwrap();
    assert_eq!(snapshot.page_count(), n);
    assert_eq!(snapshot.read_page(PageId::new(2).unwrap()).unwrap()[0], 2);
    drop(snapshot);
    assert_eq!(
        engine
            .checkpoint(CheckpointMode::Truncate)
            .unwrap()
            .log_frames,
        0
    );
}

#[test]
fn wal_failed_append_then_smaller_successful_append_discards_old_tail() {
    let disks = fresh();
    let db = initial(&disks, JournalMode::Wal);
    db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    disks[2].set_fail_on_sync(Some(1));
    assert!(transaction(&db).is_err());
    db.execute("UPDATE a SET v=12;").unwrap();
    // New append has only page 1 and table a, whereas failed append had page 1,
    // table a, table b. The successful barrier must not flush a stale tail.
    let expected = mini_sqlite::transaction::wal::WAL_HEADER_SIZE
        + 2 * mini_sqlite::transaction::wal::WAL_FRAME_SIZE;
    assert_eq!(disks[2].len().unwrap(), expected as u64);
    drop(db);
    crash(&disks);
    let recovered = open(&disks, JournalMode::Wal);
    assert_eq!(values(&recovered), ("12".into(), "20".into()));
    verify(&recovered);
}

#[test]
fn failed_inline_recovery_blocks_reads_writes_and_handoff_until_reopen() {
    let disks = fresh();
    let db = initial(&disks, JournalMode::RollbackJournal);
    db.execute("BEGIN; UPDATE a SET v=11; UPDATE b SET v=21;")
        .unwrap();
    disks[0].set_fail_on_write(Some(3));
    disks[0].set_fail_on_sync(Some(1));
    assert!(db.execute("COMMIT").is_err());
    assert!(db.execute("SELECT v FROM a").is_err());
    assert!(db.connect().execute("SELECT v FROM b").is_err());
    assert!(db.begin_read_snapshot().is_err());
    assert_eq!(db.active_reader_count(), 0);
    assert!(db.execute("UPDATE a SET v=99").is_err());
    assert!(db.prepare_for_sqlite3().is_err());
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    drop(db);
    crash(&disks);
    let recovered = open(&disks, JournalMode::RollbackJournal);
    assert_eq!(values(&recovered), ("10".into(), "20".into()));
    verify(&recovered);
}
