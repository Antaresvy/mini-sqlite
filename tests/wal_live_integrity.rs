//! WAL bytes can change after successful open (simulated durable media damage).
//! A warm page cache and an already checkpointed log are not evidence that
//! a new storage read/truncation is safe.
use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::Error;
use mini_sqlite::storage::io::{FaultInjectionStorage, Storage};
use mini_sqlite::transaction::CheckpointMode;
use mini_sqlite::transaction::wal::{
    WAL_FRAME_HEADER_SIZE, WAL_FRAME_SIZE, WAL_HEADER_SIZE, WalFrameHeader, WalHeader,
};
use std::sync::Arc;

type Disk = Arc<FaultInjectionStorage>;

fn fresh() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}

fn open(d: &[Disk; 3], mode: JournalMode) -> mini_sqlite::error::Result<Database> {
    Database::open_with_storages(d[0].clone(), d[1].clone(), d[2].clone(), mode)
}

fn crash(d: &[Disk; 3]) {
    for disk in d {
        disk.simulate_power_loss();
    }
}

fn query(db: &Database) -> String {
    db.execute("SELECT v FROM t").unwrap().to_sqlite_list()
}

fn fixture() -> ([Disk; 3], Database) {
    let d = fresh();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=1").unwrap();
    db.execute("UPDATE t SET v=2").unwrap();
    assert_eq!(
        (d[2].durable_bytes().len() - WAL_HEADER_SIZE) / WAL_FRAME_SIZE,
        4,
        "fixture should contain Page 1 and table root in both commits"
    );
    (d, db)
}

fn damage(w: &Disk, offset: usize) -> Vec<u8> {
    let mut bytes = w.durable_bytes();
    bytes[offset] ^= 1;
    w.write_at(offset as u64, &bytes[offset..offset + 1])
        .unwrap();
    w.sync().unwrap();
    bytes
}

#[test]
fn live_queries_and_checkpoint_reject_damaged_wal_metadata_or_data_cold_and_warm() {
    for cache_warm in [false, true] {
        // 'cold' variant reopens after successful recovery (no data query).
        // 'warm' variant reads t to populate the WAL version cache.
        for relative in [0usize, 8, 16, 20, 28, WAL_HEADER_SIZE] {
            // Header fields and frame header/data below all exercise the
            // exact previously validated generation/frame metadata.
            let (d, db) = fixture();
            let db = if cache_warm {
                assert_eq!(query(&db), "2");
                db
            } else {
                // Simulate a restarted process without relying on automatic
                // file-backed Drop handoffs (these are simulated storage devices).
                drop(db);
                crash(&d);
                open(&d, JournalMode::Wal).unwrap()
            };
            let main_before = d[0].durable_bytes();
            let main_volatile_before = d[0].volatile_bytes();
            let n = d[2].durable_bytes().len();
            let offset = if relative == WAL_HEADER_SIZE {
                n - 1
            } else {
                relative
            };
            let damaged = damage(&d[2], offset);
            assert!(
                matches!(db.execute("SELECT v FROM t"), Err(Error::Corrupt(_))),
                "cache_warm={cache_warm}, offset={offset}"
            );
            assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
            assert_eq!(d[2].durable_bytes(), damaged, "must preserve evidence");
            assert_eq!(d[2].volatile_bytes(), damaged);
            assert_eq!(d[0].durable_bytes(), main_before);
            assert_eq!(d[0].volatile_bytes(), main_volatile_before);
            drop(db);
            crash(&d);
            assert!(matches!(open(&d, JournalMode::Wal), Err(Error::Corrupt(_))));
            assert_eq!(d[2].durable_bytes(), damaged);
        }
        for relative in [0usize, 4, 8, 12, 16, 20, WAL_FRAME_HEADER_SIZE] {
            let (d, db) = fixture();
            let db = if cache_warm {
                assert_eq!(query(&db), "2");
                db
            } else {
                drop(db);
                crash(&d);
                open(&d, JournalMode::Wal).unwrap()
            };
            let main_before = d[0].durable_bytes();
            let main_volatile_before = d[0].volatile_bytes();
            let last = d[2].durable_bytes().len() - WAL_FRAME_SIZE;
            let changed = damage(&d[2], last + relative);
            assert!(
                db.execute("SELECT v FROM t").is_err(),
                "cache_warm={cache_warm}, frame offset={relative}"
            );
            assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
            assert_eq!(d[2].durable_bytes(), changed);
            assert_eq!(d[2].volatile_bytes(), changed);
            assert_eq!(d[0].volatile_bytes(), main_volatile_before);
            assert_eq!(d[0].durable_bytes(), main_before);
        }
    }
}

#[test]
fn valid_reencoded_but_different_wal_frame_or_header_cannot_replace_live_index_metadata() {
    let (d, db) = fixture();
    assert_eq!(query(&db), "2");
    let mut bytes = d[2].durable_bytes();
    let last = bytes.len() - WAL_FRAME_SIZE;
    let prev = WalFrameHeader::decode(
        bytes[last - WAL_FRAME_SIZE..last - WAL_FRAME_SIZE + WAL_FRAME_HEADER_SIZE]
            .try_into()
            .unwrap(),
    )
    .unwrap();
    let mut header = WalFrameHeader::decode(
        bytes[last..last + WAL_FRAME_HEADER_SIZE]
            .try_into()
            .unwrap(),
    )
    .unwrap();
    *bytes.last_mut().unwrap() = 3;
    // Compute a coherent CRC for altered bytes: checking only that current
    // checksum is self-consistent is NOT enough to enforce live frame identity.
    header.cumulative_crc = WalFrameHeader::compute_cumulative_crc(
        prev.cumulative_crc,
        header.page_id,
        header.db_pages_on_commit,
        header.salt1,
        header.salt2,
        &bytes[last + WAL_FRAME_HEADER_SIZE..],
    );
    bytes[last..last + WAL_FRAME_HEADER_SIZE].copy_from_slice(&header.encode());
    d[2].write_at(0, &bytes).unwrap();
    d[2].sync().unwrap();
    assert!(db.execute("SELECT v FROM t").is_err());
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    assert_eq!(d[2].durable_bytes(), bytes);

    let (d, db) = fixture();
    let mut bytes = d[2].durable_bytes();
    let mut h = WalHeader::decode(bytes[..WAL_HEADER_SIZE].try_into().unwrap()).unwrap();
    h.generation += 1;
    bytes[..WAL_HEADER_SIZE].copy_from_slice(&h.encode());
    d[2].write_at(0, &bytes).unwrap();
    d[2].sync().unwrap();
    assert!(matches!(
        db.execute("SELECT v FROM t"),
        Err(Error::Corrupt(_))
    ));
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    assert_eq!(d[2].durable_bytes(), bytes);
}

#[test]
fn checkpoint_validates_superseded_frames_even_if_previously_checkpointed() {
    for previously_checkpointed in [false, true] {
        let (d, db) = fixture();
        if previously_checkpointed {
            let cp = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
            assert_eq!(cp.checkpointed_frames, cp.log_frames);
            assert!(cp.log_frames > 0);
        }
        assert_eq!(query(&db), "2");
        let main_before = d[0].durable_bytes();
        let main_volatile_before = d[0].volatile_bytes();
        // Corrupt an overwritten first commit's table page, not the latest.
        let older = WAL_HEADER_SIZE + WAL_FRAME_SIZE + WAL_FRAME_SIZE - 1;
        let damaged = damage(&d[2], older);
        // The latest snapshot itself still has a valid frame/page.
        assert_eq!(query(&db), "2");
        assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
        assert!(
            db.execute("UPDATE t SET v=3").is_err(),
            "must not acknowledge a new commit on damaged committed history"
        );
        assert!(db.set_journal_mode(JournalMode::RollbackJournal).is_err());
        assert_eq!(d[2].durable_bytes(), damaged);
        assert_eq!(d[2].volatile_bytes(), damaged);
        assert_eq!(d[0].volatile_bytes(), main_volatile_before);
        assert_eq!(d[0].durable_bytes(), main_before);
        drop(db);
        crash(&d);
        assert!(matches!(open(&d, JournalMode::Wal), Err(Error::Corrupt(_))));
        assert_eq!(d[2].durable_bytes(), damaged);
    }
}

#[test]
fn checkpoint_preflight_read_error_has_no_partial_main_writes_and_can_retry() {
    for nth in 1..=5 {
        let (d, db) = fixture();
        let main_before = d[0].durable_bytes();
        let main_volatile_before = d[0].volatile_bytes();
        let wal_before = d[2].durable_bytes();
        // Header read plus four frame reads. Even an error validating the
        // final frame must occur before the first main-db write.
        d[2].set_fail_on_read(Some(nth));
        assert!(matches!(
            db.wal_checkpoint(CheckpointMode::Truncate),
            Err(Error::Io(_))
        ));
        assert_eq!(d[0].durable_bytes(), main_before);
        assert_eq!(d[0].volatile_bytes(), main_volatile_before);
        assert_eq!(d[2].durable_bytes(), wal_before);
        assert_eq!(d[2].volatile_bytes(), wal_before);
        d[2].set_fail_on_read(None);
        assert_eq!(
            db.wal_checkpoint(CheckpointMode::Truncate)
                .unwrap()
                .log_frames,
            0
        );
        assert_eq!(query(&db), "2");
    }
}

#[test]
fn wal_truncate_sync_failure_cannot_replay_over_acknowledged_rollback_commit() {
    let (d, db) = fixture();
    let old_wal = d[2].durable_bytes();
    d[2].set_fail_on_sync(Some(1));
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    assert_eq!(d[2].volatile_bytes().len(), 0);
    assert_eq!(d[2].durable_bytes(), old_wal);
    assert_eq!(query(&db), "2");
    // A second failure during switch still must not allow in-place writer.
    d[2].set_fail_on_sync(Some(1));
    assert!(db.set_journal_mode(JournalMode::RollbackJournal).is_err());
    assert_eq!(db.journal_mode(), JournalMode::Wal);
    assert_eq!(d[2].durable_bytes(), old_wal);
    // Retry requires a real successful sync of the zero-length WAL.
    d[2].set_fail_on_sync(None);
    db.set_journal_mode(JournalMode::RollbackJournal).unwrap();
    assert!(d[2].durable_bytes().is_empty());
    db.execute("UPDATE t SET v=3").unwrap();
    drop(db);
    crash(&d);
    let restarted = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(query(&restarted), "3");
}

#[test]
fn old_snapshot_cache_cannot_bypass_validation_after_durable_damage() {
    let d = fresh();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=1").unwrap();
    let old = db.connect();
    old.execute("BEGIN").unwrap();
    assert_eq!(
        old.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "1"
    );
    db.execute("UPDATE t SET v=2").unwrap();
    let damaged = damage(&d[2], WAL_HEADER_SIZE + 2 * WAL_FRAME_SIZE - 1);
    // That old snapshot definitely used the page before corruption.
    assert!(old.execute("SELECT v FROM t").is_err());
    assert_eq!(query(&db), "2");
    assert!(db.wal_checkpoint(CheckpointMode::Passive).is_err());
    assert_eq!(d[2].durable_bytes(), damaged);
}
