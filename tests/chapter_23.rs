use mini_sqlite::transaction::wal::SnapshotRegistry;
#[test]
fn oldest_snapshot_watermark() {
    let mut r = SnapshotRegistry::new();
    let first = r.register(2);
    let _second = r.register(9);
    assert_eq!(r.min_read_mark(), Some(2));
    r.unregister(first);
    assert_eq!(r.min_read_mark(), Some(9));
}

#[test]
fn damaged_committed_frame_never_truncates_wal() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::WalEngine,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let engine = open().unwrap();
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    engine.commit_pages(None, &pages, 1).unwrap();
    engine.commit_pages(None, &pages, 1).unwrap();
    drop(engine);
    let len = wal.len().unwrap();
    let off = 32 + 24 + 100;
    let mut b = [0u8; 1];
    wal.read_at(off, &mut b).unwrap();
    b[0] ^= 1;
    wal.write_at(off, &b).unwrap();
    wal.sync().unwrap();
    assert!(
        open().is_err(),
        "damaged committed frame must not look like a torn uncommitted tail"
    );
    assert_eq!(wal.len().unwrap(), len);
}

#[test]
fn checkpoint_revalidates_cold_wal_after_startup() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::{CheckpointMode, WalEngine},
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let e = open().unwrap();
    let mut page = *p.read_page(PageId::ROOT).unwrap();
    page[1000] = 5;
    let pages = BTreeMap::from([(PageId::ROOT, Arc::new(page))]);
    e.commit_pages(None, &pages, 1).unwrap();
    drop(e);
    let e = open().unwrap();
    let n = wal.len().unwrap();
    let mut byte = [0];
    wal.read_at(n - 1, &mut byte).unwrap();
    byte[0] ^= 1;
    wal.write_at(n - 1, &byte).unwrap();
    wal.sync().unwrap();
    let before = main.snapshot_bytes();
    let wbefore = wal.snapshot_bytes();
    assert!(e.checkpoint(CheckpointMode::Truncate).is_err());
    assert_eq!(main.snapshot_bytes(), before);
    assert_eq!(wal.snapshot_bytes(), wbefore);
}

#[test]
fn zero_length_is_not_a_durability_barrier() {
    use mini_sqlite::{
        storage::FaultInjectionStorage,
        transaction::{WalState, wal::recovery::recover_wal_into_state},
    };
    let disk = FaultInjectionStorage::new();
    disk.set_fail_on_sync(Some(1));
    assert!(recover_wal_into_state(&disk, &mut WalState::new(1)).is_err());
    recover_wal_into_state(&disk, &mut WalState::new(1)).unwrap();
}

#[test]
fn reopen_requires_a_durable_wal_prefix() {
    use mini_sqlite::{
        storage::{
            FaultInjectionStorage, MainDbCache, MemoryStorage, PageReader, Pager, WalFrameCache,
        },
        transaction::WalEngine,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(FaultInjectionStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let open = || {
        WalEngine::open(
            main.clone(),
            wal.clone(),
            Arc::new(MainDbCache::new(16)),
            Arc::new(WalFrameCache::new(16)),
            1,
        )
    };
    let engine = open().unwrap();
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    engine.commit_pages(None, &pages, 1).unwrap();
    drop(engine);
    wal.set_fail_on_sync(Some(1));
    assert!(open().is_err());
    open().unwrap();
}

#[test]
fn wal_snapshot_uses_physical_size_when_standalone_header_is_stale() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, Storage, WalFrameCache},
        transaction::WalEngine,
    };
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let mut h = p.header().clone();
    main.set_len(3 * 4096).unwrap();
    h.db_size_pages = 1;
    h.version_valid_for = h.change_counter.wrapping_add(1);
    let mut raw = [0; 100];
    h.encode(&mut raw).unwrap();
    main.write_at(0, &raw).unwrap();
    drop(p);
    let p = Pager::open(main.clone()).unwrap();
    assert_eq!(p.page_count(), 3);
    let engine = WalEngine::open(
        main,
        wal,
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        p.page_count(),
    )
    .unwrap();
    let snap = engine.begin_read().unwrap();
    assert_eq!(snap.header().db_size_pages, 3);
    assert_eq!(snap.page_count(), 3);
}

#[test]
fn snapshot_epoch_is_captured_with_mark_and_survives_truncate() {
    use mini_sqlite::{
        storage::{MainDbCache, MemoryStorage, PageReader, Pager, WalFrameCache},
        transaction::{CheckpointMode, WalEngine},
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(MemoryStorage::new());
    let wal = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let engine = WalEngine::open(
        main,
        wal,
        Arc::new(MainDbCache::new(16)),
        Arc::new(WalFrameCache::new(16)),
        1,
    )
    .unwrap();
    let old = engine.begin_read().unwrap();
    assert_eq!(old.committed_version(), engine.committed_version());
    let pages = BTreeMap::from([(PageId::ROOT, p.read_page(PageId::ROOT).unwrap())]);
    let previous = old.committed_version();
    engine.commit_pages(None, &pages, 1).unwrap();
    let new = engine.begin_read().unwrap();
    assert_eq!(old.committed_version(), previous);
    assert_eq!(new.committed_version(), previous + 1);
    assert_eq!(new.committed_version(), engine.committed_version());
    assert!(new.read_mark() > old.read_mark());
    drop(new);
    drop(old);
    assert!(!engine.checkpoint(CheckpointMode::Truncate).unwrap().busy);
    let after = engine.begin_read().unwrap();
    assert_eq!(after.read_mark(), 0);
    assert_eq!(after.committed_version(), previous + 1);
}
