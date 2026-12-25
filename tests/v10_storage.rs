use mini_sqlite::storage::pager::PageReader;
use mini_sqlite::transaction::wal::{WAL_FRAME_SIZE, WAL_HEADER_SIZE};
use mini_sqlite::types::PageId;
use mini_sqlite::{Database, Error, JournalMode};

#[test]
fn integrity_uses_transaction_snapshot() {
    let db = Database::open_in_memory().unwrap();
    db.execute("create table t (v); insert into t values (1)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let reader = db.connect();
    reader.execute("BEGIN").unwrap();
    db.execute("UPDATE t SET v=2").unwrap();
    let w = db.wal_storage();
    assert_eq!(
        w.len().unwrap() as usize,
        WAL_HEADER_SIZE + 2 * WAL_FRAME_SIZE
    );
    let off = w.len().unwrap() - 1;
    let mut b = [0];
    w.read_at(off, &mut b).unwrap();
    b[0] ^= 1;
    w.write_at(off, &b).unwrap();
    assert_eq!(
        reader.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
        "1"
    );
    assert_eq!(
        reader
            .execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    assert!(matches!(
        db.execute("PRAGMA integrity_check"),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn old_snapshot_stays_pinned() {
    let db = Database::open_in_memory().unwrap();
    db.execute("create table t (v); insert into t values (1)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let snap = db.begin_read_snapshot().unwrap();
    let orig_epoch = snap.committed_version();
    let id = PageId::try_from_u32(2, "table").unwrap();
    let old = snap.read_page(id).unwrap();
    db.execute("UPDATE t SET v=2").unwrap();
    assert!(matches!(
        db.check_snapshot_upgrade(&snap),
        Err(Error::BusySnapshot)
    ));
    assert_eq!(snap.committed_version(), orig_epoch);
    let latest = db.begin_read_snapshot().unwrap().read_page(id).unwrap();
    assert_ne!(old, latest);
    assert_eq!(old, snap.read_page(id).unwrap());
}

#[test]
fn failed_commit_preserves_logical_page_count() {
    use mini_sqlite::storage::io::{FaultInjectionStorage, MemoryStorage, Storage};
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let open = || {
        Database::open_with_storages(
            main.clone(),
            journal.clone(),
            Arc::new(MemoryStorage::new()),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    let db = open();
    db.execute("create table t (v); insert into t values (1)")
        .unwrap();
    drop(db);
    main.set_len(4096 * 3).unwrap();
    let db = open();
    assert_eq!(db.begin_read_snapshot().unwrap().page_count(), 2);
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    journal.set_fail_on_write(Some(1));
    assert!(db.execute("UPDATE t SET v=2").is_err());
    let snap = db.begin_read_snapshot().unwrap();
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    assert_eq!(snap.page_count(), 2);
    assert_eq!(snap.header().db_size_pages, 2);
}

#[test]
fn snapshot_upgrade_rejects_foreign_database() {
    let a = Database::open_in_memory().unwrap();
    let b = Database::open_in_memory().unwrap();
    let s = a.begin_read_snapshot().unwrap();
    a.check_snapshot_upgrade(&s).unwrap();
    assert!(matches!(
        b.check_snapshot_upgrade(&s),
        Err(Error::BusySnapshot)
    ));
}

fn check_layout(offset: u64, bytes: &[u8]) -> mini_sqlite::Result<String> {
    use mini_sqlite::storage::io::{MemoryStorage, Storage};
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let open = || {
        Database::open_with_storages(
            main.clone(),
            Arc::new(MemoryStorage::new()),
            Arc::new(MemoryStorage::new()),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    open()
        .execute("create table t(v blob); insert into t values(x'00000004')")
        .unwrap();
    main.write_at(4096 + offset, bytes).unwrap();
    Ok(open().execute("pragma integrity_check")?.to_sqlite_list())
}

#[test]
fn integrity_rejects_freeblock_inside_cell() {
    assert!(matches!(
        check_layout(1, &4092u16.to_be_bytes()),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn integrity_checks_fragment_accounting() {
    // The 8-byte cell starts at 4088. Moving only the content boundary
    // back two bytes creates a legitimate pair of fragments.
    assert_eq!(check_layout(5, &[0x0f, 0xf6, 2]).unwrap(), "ok");
    assert!(matches!(check_layout(7, &[1]), Err(Error::Corrupt(_))));
}
