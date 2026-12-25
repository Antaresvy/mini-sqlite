use mini_sqlite::{
    Database, Error, JournalMode, Result,
    storage::io::{FaultInjectionStorage, MemoryStorage, Storage},
    transaction::CheckpointMode,
};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

// A real MemoryStorage with one scheduled blocking sync. No bytes or error
// semantics are changed: it lets BEGIN contend with a known in-flight commit.
type SyncGate = (mpsc::Sender<()>, mpsc::Receiver<()>);
#[derive(Default)]
struct GatedStorage {
    inner: MemoryStorage,
    next_sync: Mutex<Option<SyncGate>>,
}

impl GatedStorage {
    fn pause_next_sync(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, wait_enter) = mpsc::channel();
        let (resume, wait_resume) = mpsc::channel();
        *self.next_sync.lock().unwrap() = Some((entered, wait_resume));
        (wait_enter, resume)
    }
}

impl Storage for GatedStorage {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)
    }
    fn sync(&self) -> Result<()> {
        let gate = self.next_sync.lock().unwrap().take();
        if let Some((entered, resume)) = gate {
            entered.send(()).unwrap();
            resume.recv().unwrap();
        }
        self.inner.sync()
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
}

fn current_snapshot_can_upgrade_after_overlapping_commit(mode: JournalMode) {
    let main = Arc::new(GatedStorage::default());
    let wal = Arc::new(GatedStorage::default());
    let db = Database::open_with_storages(
        main.clone(),
        Arc::new(MemoryStorage::new()),
        wal.clone(),
        mode,
    )
    .unwrap();
    db.execute("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0)")
        .unwrap();
    let writer = db.connect();
    let reader = db.connect();
    writer.execute("BEGIN; UPDATE t SET v=1").unwrap();
    let (sync_entered, resume_sync) = match mode {
        JournalMode::Wal => wal.pause_next_sync(),
        JournalMode::RollbackJournal => main.pause_next_sync(),
    };
    // Once sync is entered, commit is guaranteed to own the WAL publication
    // lock. BEGIN registers behind it and must see the newly committed value.
    // The short timeout checks that BEGIN did not complete while the commit is
    // paused, rather than hoping two unsynchronized threads happen to race.
    thread::scope(|scope| {
        let writer = scope.spawn(|| writer.execute("COMMIT"));
        sync_entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let (started, wait_started) = mpsc::channel();
        let (done, wait_done) = mpsc::channel();
        let reader_ref = &reader;
        let reader = scope.spawn(move || {
            started.send(()).unwrap();
            let result = reader_ref.execute("BEGIN");
            done.send(()).unwrap();
            result
        });
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let while_paused = wait_done.recv_timeout(Duration::from_millis(50));
        resume_sync.send(()).unwrap();
        writer.join().unwrap().unwrap();
        reader.join().unwrap().unwrap();
        assert!(matches!(while_paused, Err(mpsc::RecvTimeoutError::Timeout)));
    });
    assert_eq!(
        reader.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "1"
    );
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "1");
    // Writer already joined: a current reader snapshot must not be mistaken
    // for the older version sampled before it got the publication lock.
    let write = reader.execute("UPDATE t SET v=2");
    assert!(
        write.is_ok(),
        "current {mode:?} snapshot could not upgrade: {write:?}"
    );
    reader.execute("COMMIT").unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "2");
}

#[test]
fn fresh_wal_snapshot_after_overlapping_commit_can_upgrade() {
    current_snapshot_can_upgrade_after_overlapping_commit(JournalMode::Wal);
}

#[test]
fn fresh_rollback_snapshot_after_overlapping_commit_can_upgrade() {
    current_snapshot_can_upgrade_after_overlapping_commit(JournalMode::RollbackJournal);
}

#[test]
fn truly_stale_wal_snapshot_remains_busy_after_later_commit() {
    let db = Database::open_in_memory().unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE t(v); INSERT INTO t VALUES(0)")
        .unwrap();
    let reader = db.connect();
    let writer = db.connect();
    reader.execute("BEGIN").unwrap();
    writer.execute("UPDATE t SET v=1").unwrap();
    assert_eq!(
        reader.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "0"
    );
    assert!(matches!(
        reader.execute("UPDATE t SET v=2"),
        Err(Error::BusySnapshot)
    ));
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).unwrap().busy);
    reader.execute("ROLLBACK").unwrap();
    assert!(!db.wal_checkpoint(CheckpointMode::Truncate).unwrap().busy);
    reader.execute("BEGIN; UPDATE t SET v=2; COMMIT").unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "2");
}

#[test]
fn rollback_busy_commit_does_not_invalidate_current_reader() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(v); INSERT INTO t VALUES(0)")
        .unwrap();
    let reader = db.connect();
    let writer = db.connect();
    reader.execute("BEGIN").unwrap();
    writer.execute("BEGIN; UPDATE t SET v=1").unwrap();
    assert!(matches!(
        writer.execute("COMMIT"),
        Err(Error::DatabaseLocked)
    ));
    assert_eq!(
        reader.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "0"
    );
    reader.execute("UPDATE t SET v=2; COMMIT").unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "2");
}

#[test]
fn rollback_recovery_required_still_refuses_new_sessions() {
    let main = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(FaultInjectionStorage::new());
    let db = Database::open_with_storages(main, journal.clone(), wal, JournalMode::RollbackJournal)
        .unwrap();
    db.execute("CREATE TABLE t(v); INSERT INTO t VALUES(0)")
        .unwrap();
    db.execute("BEGIN; UPDATE t SET v=1").unwrap();
    journal.set_fail_on_sync(Some(3)); // ambiguous final journal invalidation
    assert!(db.execute("COMMIT").is_err());
    assert!(matches!(
        db.connect().execute("BEGIN"),
        Err(Error::Transaction(_))
    ));
    assert!(matches!(
        db.begin_read_snapshot(),
        Err(Error::Transaction(_))
    ));
    assert_eq!(db.active_reader_count(), 0);
}

#[test]
fn epoch_tracks_commits_not_mode_switches_checkpoints_or_rollbacks() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(v); INSERT INTO t VALUES(0)")
        .unwrap();
    let epoch = || db.begin_read_snapshot().unwrap().committed_version();
    let before = epoch();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    assert_eq!(epoch(), before);
    let old = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=1").unwrap();
    assert_eq!(old.committed_version(), before);
    assert_eq!(epoch(), before + 1);
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).unwrap().busy);
    drop(old);
    assert!(!db.wal_checkpoint(CheckpointMode::Truncate).unwrap().busy);
    let latest = db.begin_read_snapshot().unwrap();
    assert_eq!(latest.read_mark(), 0);
    assert_eq!(latest.committed_version(), before + 1);
    drop(latest);
    db.set_journal_mode(JournalMode::RollbackJournal).unwrap();
    assert_eq!(epoch(), before + 1);
    db.execute("BEGIN; UPDATE t SET v=7; ROLLBACK").unwrap();
    assert_eq!(epoch(), before + 1);
    db.execute("UPDATE t SET v=2").unwrap();
    assert_eq!(epoch(), before + 2);
}
