use mini_sqlite::storage::{MemoryStorage, PageReader, Pager};
use mini_sqlite::types::PageId;
use std::sync::Arc;
#[test]
fn root_and_bounds() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    assert_eq!(p.read_page(PageId::ROOT).unwrap()[100], 13);
    assert!(p.read_page(PageId::new(2).unwrap()).is_err());
}

#[test]
fn opened_log_rejects_a_second_owner() {
    use mini_sqlite::storage::FileStorage;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab-mini-wal");
    let log = FileStorage::open_sidecar(&path).unwrap();
    assert!(FileStorage::open_main_db(&path).is_err());
    drop(log);
    FileStorage::open_main_db(&path).unwrap();
}

#[test]
fn stale_page_count_is_not_authoritative_on_open_or_reload() {
    use mini_sqlite::storage::Storage;
    let backing = Arc::new(MemoryStorage::new());
    let mut p = Pager::open(backing.clone()).unwrap();
    let mut h = p.header().clone();
    backing.set_len(3 * 4096).unwrap();
    h.db_size_pages = 1;
    h.version_valid_for = h.change_counter.wrapping_add(1);
    let mut raw = [0; 100];
    h.encode(&mut raw).unwrap();
    backing.write_at(0, &raw).unwrap();
    p.reload_header_from_main().unwrap();
    assert_eq!(p.page_count(), 3);
    drop(p);
    let p = Pager::open(backing.clone()).unwrap();
    assert_eq!(p.page_count(), 3);
    assert!(p.read_page(PageId::new(3).unwrap()).is_ok());
}
