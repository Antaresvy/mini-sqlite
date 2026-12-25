//! Rollback journal fault-state tests spanning multiple transactions and modes.
//! All storage fixtures are private in-memory durable/volatile image models.
use std::sync::Arc;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::{Error, Result};
use mini_sqlite::storage::io::{FaultInjectionStorage, PAGE_SIZE, Storage};
use mini_sqlite::transaction::CheckpointMode;
use mini_sqlite::transaction::journal::{JOURNAL_HEADER_SIZE, JOURNAL_MAGIC, JOURNAL_RECORD_SIZE};

type Disk = Arc<FaultInjectionStorage>;

fn fresh() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}

fn from_images(images: &[Vec<u8>; 3]) -> [Disk; 3] {
    std::array::from_fn(|i| Arc::new(FaultInjectionStorage::from_durable_bytes(images[i].clone())))
}

fn images(disks: &[Disk; 3]) -> [Vec<u8>; 3] {
    std::array::from_fn(|i| disks[i].durable_bytes())
}

fn open(disks: &[Disk; 3], mode: JournalMode) -> Result<Database> {
    Database::open_with_storages(disks[0].clone(), disks[1].clone(), disks[2].clone(), mode)
}

fn power_loss(disks: &[Disk; 3]) {
    for disk in disks {
        disk.simulate_power_loss();
    }
}

fn fixture(disks: &[Disk; 3]) -> Database {
    let db = open(disks, JournalMode::RollbackJournal).unwrap();
    db.execute("CREATE TABLE a(v INTEGER); CREATE TABLE b(v INTEGER); INSERT INTO a VALUES(10); INSERT INTO b VALUES(20);")
        .unwrap();
    db
}

fn update(db: &Database, a: i32, b: i32) -> Result<()> {
    db.connect().execute(&format!(
        "BEGIN; UPDATE a SET v={a}; UPDATE b SET v={b}; COMMIT;"
    ))?;
    Ok(())
}

fn query(db: &Database) -> (String, String) {
    (
        db.execute("SELECT v FROM a").unwrap().to_sqlite_list(),
        db.execute("SELECT v FROM b").unwrap().to_sqlite_list(),
    )
}

fn assert_values(db: &Database, a: &str, b: &str) {
    assert_eq!(query(db), (a.into(), b.into()));
    assert_eq!(
        db.execute("PRAGMA integrity_check;")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
}

fn assert_blocked(db: &Database) {
    assert!(matches!(
        db.begin_read_snapshot(),
        Err(Error::Transaction(_))
    ));
    assert!(db.execute("SELECT v FROM a").is_err());
    assert!(db.connect().execute("BEGIN").is_err());
    assert!(db.execute("UPDATE a SET v=999").is_err());
    assert!(db.connect().execute("UPDATE b SET v=999").is_err());
    assert!(db.set_journal_mode(JournalMode::RollbackJournal).is_err());
    assert!(db.set_journal_mode(JournalMode::Wal).is_err());
    assert!(db.wal_checkpoint(CheckpointMode::Passive).is_err());
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    assert!(db.prepare_for_sqlite3().is_err());
    assert_eq!(db.active_reader_count(), 0);
}

#[derive(Clone, Copy, Debug)]
enum FinalFailure {
    Write,
    Truncate,
    Sync,
}

fn inject_final_failure(journal: &Disk, fault: FinalFailure) {
    match fault {
        // A two-table update backs up page 1 and the two table root pages.
        // Writes 1–5 = zero header + 3 records + valid HOT header.
        FinalFailure::Write => journal.set_fail_on_write(Some(6)),
        FinalFailure::Truncate => journal.set_fail_on_set_len(Some(2)),
        FinalFailure::Sync => journal.set_fail_on_sync(Some(3)),
    }
}

#[test]
fn failed_invalidation_gate_survives_both_process_reopen_and_power_loss_then_wal_commit() {
    for fault in [
        FinalFailure::Write,
        FinalFailure::Truncate,
        FinalFailure::Sync,
    ] {
        for crash in [false, true] {
            let disks = fresh();
            let db = fixture(&disks);
            update(&db, 30, 40).unwrap();
            let acknowledged = ("30", "40");
            inject_final_failure(&disks[1], fault);
            assert!(update(&db, 31, 41).is_err(), "{fault:?}");
            assert_blocked(&db);
            let old_hot = disks[1].durable_bytes();
            assert_eq!(&old_hot[..8], JOURNAL_MAGIC, "{fault:?}");
            if matches!(fault, FinalFailure::Sync) {
                // The exact subtle failure: apparent clean log, durable HOT.
                assert_eq!(disks[1].len().unwrap(), 0);
            }
            drop(db);

            if crash {
                power_loss(&disks);
            }
            let recovered = open(&disks, JournalMode::RollbackJournal).unwrap();
            let expected = if crash || matches!(fault, FinalFailure::Write) {
                acknowledged
            } else {
                // main was already synced before invalidation; durable cleanup
                // on process reopen can resolve this uncertain commit as new.
                ("31", "41")
            };
            assert_values(&recovered, expected.0, expected.1);
            assert!(disks[1].durable_bytes().is_empty());
            assert_eq!(disks[1].len().unwrap(), 0);

            // A later acknowledged WAL transaction must never be undone by a
            // prior HOT rollback journal reappearing on a later power loss.
            recovered.set_journal_mode(JournalMode::Wal).unwrap();
            update(&recovered, 32, 42).unwrap();
            recovered.prepare_for_sqlite3().unwrap();
            drop(recovered);
            power_loss(&disks);
            let recovered = open(&disks, JournalMode::RollbackJournal).unwrap();
            assert_values(&recovered, "32", "42");
        }
    }
}

#[test]
fn consecutive_sync_failures_cannot_promote_volatile_empty_journal_to_ready() {
    let disks = fresh();
    let db = fixture(&disks);
    disks[1].set_fail_on_sync(Some(3));
    assert!(update(&db, 11, 21).is_err());
    assert_blocked(&db);
    assert_eq!(disks[1].len().unwrap(), 0);
    let hot = disks[1].durable_bytes();
    assert_eq!(&hot[..8], JOURNAL_MAGIC);
    drop(db);

    // Reopening without power loss still sees volatile zero length; the
    // durable old HOT file must not be bypassed by successive sync failures.
    for requested_mode in [
        JournalMode::RollbackJournal,
        JournalMode::Wal,
        JournalMode::RollbackJournal,
    ] {
        disks[1].set_fail_on_sync(Some(1));
        assert!(matches!(open(&disks, requested_mode), Err(Error::Io(_))));
        assert_eq!(disks[1].durable_bytes(), hot);
        assert_eq!(disks[1].len().unwrap(), 0);
    }
    disks[1].set_fail_on_sync(None);
    let db = open(&disks, JournalMode::Wal).unwrap();
    assert_values(&db, "11", "21");
    assert!(disks[1].durable_bytes().is_empty());
    update(&db, 12, 22).unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    power_loss(&disks);
    assert_values(
        &open(&disks, JournalMode::RollbackJournal).unwrap(),
        "12",
        "22",
    );
}

fn partial_main_hot_fixture() -> [Vec<u8>; 3] {
    let disks = fresh();
    let db = fixture(&disks);
    disks[0].set_fail_on_write(Some(3));
    disks[1].set_fail_on_read(Some(1));
    assert!(update(&db, 11, 21).is_err());
    assert_blocked(&db);
    drop(db);
    disks[0].simulate_torn_write_and_power_loss(0, 2 * PAGE_SIZE);
    disks[1].simulate_power_loss();
    disks[2].simulate_power_loss();
    let data = images(&disks);
    assert_eq!(&data[1][..8], JOURNAL_MAGIC);
    assert_eq!(
        (data[1].len() - JOURNAL_HEADER_SIZE) % JOURNAL_RECORD_SIZE,
        0
    );
    assert!(data[1].len() > JOURNAL_HEADER_SIZE);
    data
}

#[test]
fn hot_journal_body_truncation_at_multiple_record_boundaries_preserves_evidence() {
    let original = partial_main_hot_fixture();
    let full_len = original[1].len();
    // The durable journal had a valid HOT header and backup pages. Removing
    // any byte from its promised body is independent corruption, not a cold
    // startup-header crash. Check boundaries throughout every record.
    let mut lengths = vec![JOURNAL_HEADER_SIZE, JOURNAL_HEADER_SIZE + 1, full_len - 1];
    for end in (JOURNAL_HEADER_SIZE + JOURNAL_RECORD_SIZE..full_len).step_by(JOURNAL_RECORD_SIZE) {
        lengths.extend([end - 1, end, end + 1]);
    }
    lengths.sort_unstable();
    lengths.dedup();
    for len in lengths {
        let mut mutilated = original.clone();
        mutilated[1].truncate(len);
        let disks = from_images(&mutilated);
        assert!(
            matches!(
                open(&disks, JournalMode::RollbackJournal),
                Err(Error::Corrupt(_))
            ),
            "length {len}"
        );
        assert_eq!(images(&disks), mutilated, "durable mutation at {len}");
        assert_eq!(disks[1].volatile_bytes(), mutilated[1]);
        assert_eq!(disks[0].volatile_bytes(), mutilated[0]);
    }

    // Uncorrupted control recovers exactly the original, acknowledged image.
    let disks = from_images(&original);
    assert_values(
        &open(&disks, JournalMode::RollbackJournal).unwrap(),
        "10",
        "20",
    );
}

#[test]
fn damaged_hot_header_or_record_is_diagnosed_before_any_main_write() {
    let original = partial_main_hot_fixture();
    let records = (original[1].len() - JOURNAL_HEADER_SIZE) / JOURNAL_RECORD_SIZE;
    // Full nonzero header corruption is ambiguous, unlike the historical
    // short first-header case, and must be preserved.
    let mut offsets = vec![0, 8, 12, 16, 20, 23];
    for rec in 0..records {
        let off = JOURNAL_HEADER_SIZE + rec * JOURNAL_RECORD_SIZE;
        offsets.extend([off, off + 4, off + 8, off + JOURNAL_RECORD_SIZE - 1]);
    }
    for offset in offsets {
        let mut damaged = original.clone();
        damaged[1][offset] ^= 1;
        let disks = from_images(&damaged);
        assert!(
            matches!(open(&disks, JournalMode::Wal), Err(Error::Corrupt(_))),
            "offset {offset}"
        );
        assert_eq!(images(&disks), damaged, "durable mutation at {offset}");
        assert_eq!(disks[1].volatile_bytes(), damaged[1]);
        assert_eq!(disks[0].volatile_bytes(), damaged[0]);
    }
}

#[test]
fn recovery_failed_read_or_size_query_preserves_hot_journal_across_retries() {
    let hot = partial_main_hot_fixture();
    let records = (hot[1].len() - JOURNAL_HEADER_SIZE) / JOURNAL_RECORD_SIZE;
    let disks = from_images(&hot);

    // Recovery first validates all records; transient errors must not begin a
    // replay or erase the original durable HOT journal.
    for n in 1..=records + 1 {
        disks[1].set_fail_on_read(Some(n));
        assert!(matches!(open(&disks, JournalMode::Wal), Err(Error::Io(_))));
        assert_eq!(images(&disks), hot);
        assert_eq!(disks[0].volatile_bytes(), hot[0]);
    }
    disks[1].set_fail_on_read(None);
    for device in [0, 1] {
        disks[device].set_fail_on_len(Some(1));
        assert!(matches!(open(&disks, JournalMode::Wal), Err(Error::Io(_))));
        assert_eq!(images(&disks), hot);
        disks[device].set_fail_on_len(None);
    }
    // Recovery itself fails while writing a later original page; its hot
    // log must survive a second power loss for another attempt.
    for n in 1..=records {
        disks[0].set_fail_on_write(Some(n));
        assert!(open(&disks, JournalMode::RollbackJournal).is_err());
        assert_eq!(disks[1].durable_bytes(), hot[1]);
        power_loss(&disks);
    }
    let db = open(&disks, JournalMode::RollbackJournal).unwrap();
    assert_values(&db, "10", "20");
    db.set_journal_mode(JournalMode::Wal).unwrap();
    update(&db, 100, 200).unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    power_loss(&disks);
    assert_values(
        &open(&disks, JournalMode::RollbackJournal).unwrap(),
        "100",
        "200",
    );
}

#[test]
fn simultaneous_nonempty_rollback_and_wal_preserve_both_in_ambiguous_legacy_state() {
    // Construct a confirmed WAL generation independently of the hot rollback
    // fixture. Must not assume that either log predates the other.
    let wal_disks = fresh();
    let db = fixture(&wal_disks);
    db.set_journal_mode(JournalMode::Wal).unwrap();
    update(&db, 91, 92).unwrap();
    drop(db);
    let wal_image = wal_disks[2].durable_bytes();
    assert!(!wal_image.is_empty());

    let hot = partial_main_hot_fixture();
    // Valid HOT body, cold zero placeholder, and short header are each
    // incompatible with a nonempty WAL under the legal mode-transition rule.
    for rollback_image in [
        hot[1].clone(),
        vec![0; JOURNAL_HEADER_SIZE],
        b"MSJRN001\x00\x01".to_vec(),
    ] {
        for mode in [JournalMode::RollbackJournal, JournalMode::Wal] {
            let mixed = [hot[0].clone(), rollback_image.clone(), wal_image.clone()];
            let disks = from_images(&mixed);
            assert!(matches!(open(&disks, mode), Err(Error::Corrupt(_))));
            assert_eq!(images(&disks), mixed);
            for (disk, expected) in disks.iter().zip(&mixed) {
                assert_eq!(disk.volatile_bytes(), *expected);
            }
        }
    }
}
