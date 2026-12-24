use std::sync::{Arc, Barrier};
use std::thread;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::Error;
use mini_sqlite::transaction::CheckpointMode;
use tempfile::TempDir;

#[test]
fn deterministic_mvcc_readers_writer_and_checkpoint_protection() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("mvcc.db")).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE state(id INTEGER PRIMARY KEY, val INTEGER); INSERT INTO state VALUES(1, 100);")
        .unwrap();
    let _ = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();

    // Deterministic barrier schedule (NO thread::sleep!).
    let b_snap_taken = Arc::new(Barrier::new(3));
    let b_writer_done = Arc::new(Barrier::new(3));
    let b_readers_verified = Arc::new(Barrier::new(3));

    let db_r1 = db.clone();
    let (bs1, bw1, br1) = (
        b_snap_taken.clone(),
        b_writer_done.clone(),
        b_readers_verified.clone(),
    );
    let r1 = thread::spawn(move || {
        let snap = db_r1.begin_read_snapshot().unwrap();
        assert_eq!(snap.read_mark(), 0);
        bs1.wait();
        bw1.wait();
        // Old snapshot MUST still read 100 even after writer committed 200 AND ran PASSIVE checkpoint!
        let cat = mini_sqlite::catalog::Catalog::load(&snap).unwrap();
        let stmt = match mini_sqlite::sql::parse_one_statement("SELECT val FROM state WHERE id = 1")
            .unwrap()
        {
            mini_sqlite::sql::Statement::Select(s) => s,
            _ => unreachable!(),
        };
        let bound = mini_sqlite::sql::binder::bind_select(&cat, &stmt).unwrap();
        let plan = mini_sqlite::planner::build_physical_plan(&cat, &bound);
        let got =
            mini_sqlite::vdbe::execute_physical_plan(&snap, &plan, bound.tables.len()).unwrap();
        assert_eq!(got.to_sqlite_list(), "100");
        br1.wait();
        drop(snap);
    });

    let db_r2 = db.clone();
    let (bs2, bw2, br2) = (
        b_snap_taken.clone(),
        b_writer_done.clone(),
        b_readers_verified.clone(),
    );
    let r2 = thread::spawn(move || {
        let snap = db_r2.begin_read_snapshot().unwrap();
        assert_eq!(snap.read_mark(), 0);
        bs2.wait();
        bw2.wait();
        // Verify stale-snapshot write upgrade raises Error::BusySnapshot!
        assert!(matches!(
            db_r2.check_snapshot_upgrade(&snap),
            Err(Error::BusySnapshot)
        ));
        br2.wait();
        drop(snap);
    });

    b_snap_taken.wait();
    db.execute("UPDATE state SET val = 200 WHERE id = 1;")
        .unwrap();
    let cp_mid = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
    assert!(
        cp_mid.busy,
        "checkpoint must stop before overwriting active readers' base pages"
    );
    b_writer_done.wait();

    // New reader outside old snapshots sees 200 immediately!
    assert_eq!(
        db.execute("SELECT val FROM state WHERE id = 1;")
            .unwrap()
            .to_sqlite_list(),
        "200"
    );
    b_readers_verified.wait();

    r1.join().unwrap();
    r2.join().unwrap();

    // Once all readers drop (via RAII Drop), TRUNCATE checkpoint resets WAL to 0!
    assert_eq!(db.active_reader_count(), 0);
    let cp_final = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    assert!(!cp_final.busy);
    assert_eq!(cp_final.log_frames, 0);
    assert_eq!(
        db.execute("SELECT val FROM state WHERE id = 1;")
            .unwrap()
            .to_sqlite_list(),
        "200"
    );
}
