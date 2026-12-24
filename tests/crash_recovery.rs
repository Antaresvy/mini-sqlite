use std::sync::Arc;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::storage::io::{FaultInjectionStorage, MemoryStorage, Storage};
use mini_sqlite::transaction::wal::WAL_FRAME_SIZE;

#[test]
fn statement_guard_rolls_back_only_failing_statement_inside_explicit_tx() {
    let db = Database::open_in_memory().unwrap();
    db.execute("BEGIN;").unwrap();
    db.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);")
        .unwrap();
    db.execute("INSERT INTO users VALUES(1, 'Alice');").unwrap();

    // Multi-row INSERT inserts Bob(2) and Charlie(3), then fails on duplicate Alice(1).
    let err = db.execute("INSERT INTO users VALUES(2, 'Bob'), (3, 'Charlie'), (1, 'Dup');");
    assert!(err.is_err());

    // Alice(1) MUST still be present; Bob(2) and Charlie(3) MUST be rolled back!
    db.execute("COMMIT;").unwrap();
    let res = db
        .execute("SELECT id, name FROM users ORDER BY id ASC;")
        .unwrap();
    assert_eq!(res.to_sqlite_list(), "1|Alice");
}

#[test]
fn rollback_journal_recovers_from_hot_journal_and_double_crash() {
    let main_db = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap();
        db.execute("CREATE TABLE acct(id INTEGER PRIMARY KEY, bal INTEGER);")
            .unwrap();
        db.execute("INSERT INTO acct VALUES(1, 100), (2, 200);")
            .unwrap();

        // Inject failure on main_db write #1 AND on journal sync so inline rollback cannot clear
        // the Hot Journal before simulated abrupt power loss!
        main_db.set_fail_on_write(Some(1));
        journal.set_fail_on_sync(Some(3)); // fails step 7 journal invalidation if reached
        let err = db.execute("UPDATE acct SET bal = 999 WHERE id = 1;");
        assert!(err.is_err(), "injected write failure should abort commit");
        // Simulate abrupt power loss discarding unsynced writes while leaving Hot Journal intact!
        main_db.simulate_power_loss();
        journal.simulate_power_loss();
        assert!(
            journal.len().unwrap() > 0,
            "Hot Journal must still be on disk for crash recovery"
        );
    }

    // Reopen #1: inject failure DURING Hot-Journal recovery itself (genuine Double Crash!).
    main_db.set_fail_on_write(Some(1));
    assert!(
        Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .is_err()
    );
    main_db.simulate_power_loss();
    journal.simulate_power_loss();
    assert!(
        journal.len().unwrap() > 0,
        "Hot Journal must survive crashed recovery for idempotent retry"
    );

    // Reopen #2: idempotent Hot-Journal recovery completes cleanly -> MUST restore (100, 200)!
    let recovered = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::RollbackJournal,
    )
    .unwrap();
    let rows = recovered
        .execute("SELECT id, bal FROM acct ORDER BY id ASC;")
        .unwrap();
    assert_eq!(rows.to_sqlite_list(), "1|100\n2|200");
    assert_eq!(
        recovered
            .execute("PRAGMA integrity_check;")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
}

#[test]
fn rollback_journal_ignores_unsynced_torn_journal_header() {
    let main_db = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap();
        db.execute(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES(1, 42);",
        )
        .unwrap();
    }

    // Simulate a torn journal write (only 10 bytes hit disk before power loss).
    journal.write_at(0, b"MSJRN001\x00\x01").unwrap();
    journal.sync().unwrap();

    let db2 = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::RollbackJournal,
    )
    .unwrap();
    assert_eq!(
        db2.execute("SELECT v FROM t;").unwrap().to_sqlite_list(),
        "42"
    );
    assert_eq!(journal.len().unwrap(), 0);
}

#[test]
fn wal_recovery_truncates_uncommitted_and_torn_trailing_frames() {
    let main_db = Arc::new(MemoryStorage::new());
    let journal = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::Wal,
        )
        .unwrap();
        db.execute("CREATE TABLE kv(id INTEGER PRIMARY KEY, v TEXT);")
            .unwrap();
        db.execute("INSERT INTO kv VALUES(1, 'committed');")
            .unwrap();
        let valid_len = wal.len().unwrap();
        assert!(valid_len > 32);

        // Append half a torn frame to the tail of `-mini-wal`.
        let garbage = vec![0xDEu8; WAL_FRAME_SIZE / 2];
        wal.write_at(valid_len, &garbage).unwrap();
    }

    // Reopen must recover committed row and cleanly truncate torn tail!
    let db2 = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::Wal,
    )
    .unwrap();
    assert_eq!(
        db2.execute("SELECT id, v FROM kv;")
            .unwrap()
            .to_sqlite_list(),
        "1|committed"
    );
    assert_eq!(
        db2.execute("PRAGMA integrity_check;")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
}
