//! Crash/recovery regression matrix beyond the external v3 review fixtures.
//! Each scenario creates a fresh storage triplet; no real database is altered.
use std::sync::Arc;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::{Error, Result};
use mini_sqlite::storage::io::{FaultInjectionStorage, PAGE_SIZE, Storage};
use mini_sqlite::transaction::CheckpointMode;
use mini_sqlite::transaction::wal::{WAL_FRAME_HEADER_SIZE, WAL_FRAME_SIZE, WAL_HEADER_SIZE};

type Disk = Arc<FaultInjectionStorage>;

fn fresh() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}

fn cloned(images: &[Vec<u8>; 3]) -> [Disk; 3] {
    std::array::from_fn(|i| Arc::new(FaultInjectionStorage::from_durable_bytes(images[i].clone())))
}

fn open(disks: &[Disk; 3], mode: JournalMode) -> Result<Database> {
    Database::open_with_storages(disks[0].clone(), disks[1].clone(), disks[2].clone(), mode)
}

fn committed_images(disks: &[Disk; 3]) -> [Vec<u8>; 3] {
    std::array::from_fn(|i| disks[i].durable_bytes())
}

fn crash(disks: &[Disk; 3]) {
    for disk in disks {
        disk.simulate_power_loss();
    }
}

fn assert_integrity(db: &Database) {
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
}

fn growth_fixture() -> (Vec<u8>, [Vec<u8>; 3], String) {
    let disks = fresh();
    let db = open(&disks, JournalMode::Wal).unwrap();
    let before = disks[0].durable_bytes();
    let p = "a".repeat(PAGE_SIZE * 2 + 211);
    let q = "b".repeat(PAGE_SIZE + 177);
    db.execute(&format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'{p}'),(2,'{q}');"
    ))
    .unwrap();
    let expected = db
        .execute("SELECT id,v FROM t ORDER BY id")
        .unwrap()
        .to_sqlite_list();
    assert!(disks[2].len().unwrap() > (WAL_HEADER_SIZE + 4 * WAL_FRAME_SIZE) as u64);
    let images = committed_images(&disks);
    (before, images, expected)
}

#[test]
fn partial_checkpoint_growth_recovers_all_durable_prefixes() {
    let (before_main, images, expected) = growth_fixture();
    let wal_len = images[2].len();
    let frame_count = (wal_len - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;

    // Each checkpoint fails before writing frame n+1. Persist arbitrary
    // prefixes of whatever main pages reached the volatile file, including
    // less than 100 bytes of the header, mid-page growth, and the full new root.
    let mut attempts = 0;
    for n in 1..=frame_count + 1 {
        let disks = cloned(&images);
        let db = open(&disks, JournalMode::Wal).unwrap();
        disks[0].set_fail_on_write(Some(n));
        let result = db.wal_checkpoint(CheckpointMode::Truncate);
        if result.is_ok() {
            // Beyond-end control has completed a normal checkpoint.
            assert_eq!(disks[2].len().unwrap(), 0);
            continue;
        }
        drop(db);
        let staged = disks[0].volatile_bytes();
        let mut prefixes = vec![0, 1, 100, 4095, 4096, 4097, staged.len()];
        for page_boundary in (PAGE_SIZE..staged.len()).step_by(PAGE_SIZE) {
            prefixes.extend([page_boundary, page_boundary + 113]);
        }
        prefixes.sort_unstable();
        prefixes.dedup();
        for end in prefixes.into_iter().filter(|n| *n <= staged.len()) {
            let mut partial = before_main.clone();
            partial.resize(partial.len().max(end), 0);
            partial[..end].copy_from_slice(&staged[..end]);
            let variant = [partial, images[1].clone(), images[2].clone()];
            let restarted = cloned(&variant);
            let recovered = open(&restarted, JournalMode::RollbackJournal).unwrap_or_else(|e| {
                panic!("checkpoint write failure {n}, persisted prefix {end}: {e}")
            });
            assert_eq!(recovered.journal_mode(), JournalMode::Wal);
            assert_eq!(
                recovered
                    .execute("SELECT id,v FROM t ORDER BY id")
                    .unwrap()
                    .to_sqlite_list(),
                expected
            );
            assert_integrity(&recovered);
            recovered.prepare_for_sqlite3().unwrap();
            assert_eq!(restarted[2].len().unwrap(), 0);
            drop(recovered);
            crash(&restarted);
            let standalone = open(&restarted, JournalMode::RollbackJournal).unwrap();
            assert_eq!(
                standalone
                    .execute("SELECT id,v FROM t ORDER BY id")
                    .unwrap()
                    .to_sqlite_list(),
                expected
            );
            attempts += 1;
        }
    }
    assert!(
        attempts >= 30,
        "too few partial-persistence cases: {attempts}"
    );
    eprintln!("checkpoint growth durable-prefix attempts: {attempts}");
}

#[test]
fn checkpoint_partial_growth_after_length_and_sync_errors_recovers() {
    let (before_main, images, expected) = growth_fixture();
    for fail_length in [false, true] {
        let disks = cloned(&images);
        let db = open(&disks, JournalMode::Wal).unwrap();
        if fail_length {
            disks[0].set_fail_on_set_len(Some(1));
        } else {
            disks[0].set_fail_on_sync(Some(1));
        }
        assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
        drop(db);
        let staged = disks[0].volatile_bytes();
        let mut tested = 0;
        // A physically extended file may contain only selected page bytes
        // persisted before power loss. WAL supplies all newly changed pages.
        for offset in (0..staged.len()).step_by(PAGE_SIZE) {
            for amount in [1, 99, PAGE_SIZE - 1, PAGE_SIZE] {
                let end = (offset + amount).min(staged.len());
                let mut partial = before_main.clone();
                partial.resize(partial.len().max(end), 0);
                partial[offset..end].copy_from_slice(&staged[offset..end]);
                let variant = [partial, images[1].clone(), images[2].clone()];
                let restarted = cloned(&variant);
                let db = open(&restarted, JournalMode::Wal).unwrap_or_else(|e| {
                    panic!("fail_length={fail_length}, offset={offset}, amount={amount}: {e}")
                });
                assert_eq!(
                    db.execute("SELECT id,v FROM t ORDER BY id")
                        .unwrap()
                        .to_sqlite_list(),
                    expected
                );
                assert_integrity(&db);
                tested += 1;
            }
        }
        eprintln!("checkpoint failure (set_len={fail_length}), partial-page variants: {tested}");
        assert!(tested >= 20);
    }
}

#[test]
fn damaged_complete_wal_header_or_any_frame_is_never_discarded() {
    let (_, images, _) = growth_fixture();
    let frames = (images[2].len() - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;
    // Short nonempty header is likewise ambiguous: a torn first append
    // and external truncation of history are indistinguishable on disk.
    for len in [1, 7, 8, 16, WAL_HEADER_SIZE - 1] {
        let mut short = images.clone();
        short[2].truncate(len);
        let disks = cloned(&short);
        assert!(matches!(
            open(&disks, JournalMode::Wal),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(disks[2].volatile_bytes(), short[2]);
        assert_eq!(disks[2].durable_bytes(), short[2]);
    }
    let mut offsets = vec![0, 8, 16, 20, 28, 31];
    // Include CRC, salt, commit marker, reserved bytes and page payload in
    // every complete frame, not only the first or the last.
    for n in 0..frames {
        let off = WAL_HEADER_SIZE + n * WAL_FRAME_SIZE;
        offsets.extend([
            off,
            off + 4,
            off + 8,
            off + 16,
            off + 20,
            off + WAL_FRAME_HEADER_SIZE,
            off + WAL_FRAME_SIZE - 1,
        ]);
    }
    for offset in offsets {
        let mut damaged = images.clone();
        damaged[2][offset] ^= 1;
        let disks = cloned(&damaged);
        match open(&disks, JournalMode::Wal) {
            Err(Error::Corrupt(_)) => {}
            Err(e) => panic!("offset {offset}: expected corruption diagnosis, got {e}"),
            Ok(_) => panic!("offset {offset}: corrupted WAL was accepted"),
        }
        assert_eq!(disks[2].volatile_bytes(), damaged[2], "offset {offset}");
        assert_eq!(disks[2].durable_bytes(), damaged[2], "offset {offset}");
        assert_eq!(disks[0].durable_bytes(), images[0], "offset {offset}");
    }
}

#[test]
fn confirmed_uncommitted_append_prefixes_are_discarded_only_at_commit_boundary() {
    let disks = fresh();
    let db = open(&disks, JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE a(v INTEGER); CREATE TABLE b(v INTEGER); INSERT INTO a VALUES(10); INSERT INTO b VALUES(20);").unwrap();
    let images = committed_images(&disks);
    let prefix_len = images[2].len();
    disks[2].set_fail_on_sync(Some(1));
    assert!(
        db.execute("BEGIN; UPDATE a SET v=11; UPDATE b SET v=21; COMMIT;")
            .is_err()
    );
    let staged = disks[2].volatile_bytes();
    let appended = staged.len() - prefix_len;
    assert!(appended >= 3 * WAL_FRAME_SIZE);
    drop(db);

    // Simulate durable bytes extending by an arbitrary contiguous prefix of
    // the unacknowledged append. A complete valid commit frame may survive
    // a sync error; otherwise recovery must roll back the entire new batch.
    let mut prefixes = vec![0, 1, WAL_FRAME_HEADER_SIZE, appended];
    for end in (WAL_FRAME_SIZE..=appended).step_by(WAL_FRAME_SIZE) {
        prefixes.extend([end - 1, end, end + 1]);
    }
    prefixes.sort_unstable();
    prefixes.dedup();
    for extra in prefixes.into_iter().filter(|n| *n <= appended) {
        let variant = [
            images[0].clone(),
            images[1].clone(),
            staged[..prefix_len + extra].to_vec(),
        ];
        let restarted = cloned(&variant);
        let recovered = open(&restarted, JournalMode::Wal).unwrap();
        let expected = if extra == appended {
            ("11", "21")
        } else {
            ("10", "20")
        };
        assert_eq!(
            recovered
                .execute("SELECT v FROM a")
                .unwrap()
                .to_sqlite_list(),
            expected.0,
            "append bytes {extra}"
        );
        assert_eq!(
            recovered
                .execute("SELECT v FROM b")
                .unwrap()
                .to_sqlite_list(),
            expected.1,
            "append bytes {extra}"
        );
        assert_eq!(
            restarted[2].len().unwrap() as usize,
            if extra == appended {
                staged.len()
            } else {
                prefix_len
            }
        );
        assert_integrity(&recovered);
    }
}

#[test]
fn recovery_reports_transient_size_and_read_failures_without_mutating_log() {
    let (_, images, expected) = growth_fixture();
    let frame_count = (images[2].len() - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;
    for nth in 1..=frame_count + 1 {
        let disks = cloned(&images);
        disks[2].set_fail_on_read(Some(nth));
        assert!(matches!(open(&disks, JournalMode::Wal), Err(Error::Io(_))));
        assert_eq!(disks[2].volatile_bytes(), images[2], "read failure #{nth}");
        assert_eq!(disks[2].durable_bytes(), images[2], "read failure #{nth}");
        disks[2].set_fail_on_read(None);
        let db = open(&disks, JournalMode::Wal).unwrap();
        assert_eq!(
            db.execute("SELECT id,v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            expected
        );
    }
    for device in [0, 1, 2] {
        let disks = cloned(&images);
        disks[device].set_fail_on_len(Some(1));
        assert!(matches!(open(&disks, JournalMode::Wal), Err(Error::Io(_))));
        assert_eq!(disks[2].volatile_bytes(), images[2], "device {device}");
        assert_eq!(disks[2].durable_bytes(), images[2], "device {device}");
    }
}

#[test]
fn missing_main_page_without_committed_wal_version_is_rejected() {
    let disks = fresh();
    let db = open(&disks, JournalMode::RollbackJournal).unwrap();
    db.execute("CREATE TABLE a(v INTEGER); CREATE TABLE b(v INTEGER); INSERT INTO a VALUES(10); INSERT INTO b VALUES(20);").unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE a SET v=11;").unwrap();
    drop(db);
    let original_wal = disks[2].durable_bytes();
    disks[0].set_len(PAGE_SIZE as u64).unwrap();
    disks[0].sync().unwrap();
    assert!(matches!(
        open(&disks, JournalMode::Wal),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(disks[2].durable_bytes(), original_wal);
    assert_eq!(disks[2].volatile_bytes(), original_wal);
}

#[test]
fn valid_crc_wal_root_page_count_must_agree_with_commit_marker() {
    use mini_sqlite::transaction::wal::WalFrameHeader;
    use mini_sqlite::types::PageId;

    let (_, images, _) = growth_fixture();
    let latest_root_frame = images[2][WAL_HEADER_SIZE..]
        .as_chunks::<WAL_FRAME_SIZE>()
        .0
        .iter()
        .enumerate()
        .rfind(|(_, frame)| {
            WalFrameHeader::decode(frame[..WAL_FRAME_HEADER_SIZE].try_into().unwrap())
                .unwrap()
                .page_id
                == PageId::ROOT
        })
        .unwrap()
        .0;
    for bad_page_count in [0u32, u32::MAX] {
        let mut damaged = images.clone();
        let off = WAL_HEADER_SIZE + latest_root_frame * WAL_FRAME_SIZE + WAL_FRAME_HEADER_SIZE + 28; // 28..32 = physical SQLite Page 1 page count.
        damaged[2][off..off + 4].copy_from_slice(&bad_page_count.to_be_bytes());
        // Recompute every chained CRC so this tests semantic validation, not
        // merely checksum failure. The explicit commit marker stays unchanged.
        let mut prev_crc = 0;
        for frame in damaged[2][WAL_HEADER_SIZE..]
            .as_chunks_mut::<WAL_FRAME_SIZE>()
            .0
        {
            let mut header =
                WalFrameHeader::decode(frame[..WAL_FRAME_HEADER_SIZE].try_into().unwrap()).unwrap();
            header.cumulative_crc = WalFrameHeader::compute_cumulative_crc(
                prev_crc,
                header.page_id,
                header.db_pages_on_commit,
                header.salt1,
                header.salt2,
                &frame[WAL_FRAME_HEADER_SIZE..],
            );
            prev_crc = header.cumulative_crc;
            frame[..WAL_FRAME_HEADER_SIZE].copy_from_slice(&header.encode());
        }
        let disks = cloned(&damaged);
        assert!(
            matches!(open(&disks, JournalMode::Wal), Err(Error::Corrupt(_))),
            "accepted internally inconsistent root page count {bad_page_count}"
        );
        assert_eq!(disks[2].volatile_bytes(), damaged[2]);
        assert_eq!(disks[2].durable_bytes(), damaged[2]);
    }
}
