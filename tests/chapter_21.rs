use mini_sqlite::{storage::MemoryStorage, transaction::recover_hot_journal};
#[test]
fn no_hot_journal() {
    assert!(!recover_hot_journal(&MemoryStorage::new(), &MemoryStorage::new()).unwrap());
}

#[test]
fn incomplete_hot_journal_is_not_a_cold_journal() {
    use mini_sqlite::{
        storage::{FaultInjectionStorage, PAGE_SIZE, PageReader, Pager, Storage},
        transaction::commit_with_rollback_journal,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(FaultInjectionStorage::new());
    let journal = FaultInjectionStorage::new();
    let p = Pager::open(main.clone()).unwrap();
    let original = p.read_page(PageId::ROOT).unwrap();
    let mut page = *original;
    page[1000] = 12;
    let mut enlarged = p.header().clone();
    enlarged.db_size_pages = 2;
    enlarged.encode(&mut page[..100]).unwrap();
    let mut page2 = [0u8; PAGE_SIZE];
    page2[0] = 13;
    page2[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    let originals = BTreeMap::from([(PageId::ROOT, original)]);
    let dirty = BTreeMap::from([
        (PageId::ROOT, Arc::new(page)),
        (PageId::new(2).unwrap(), Arc::new(page2)),
    ]);
    main.set_fail_on_write(Some(2));
    assert!(
        commit_with_rollback_journal(main.as_ref(), &journal, 1, &originals, &dirty, 2).is_err()
    );
    let len = journal.len().unwrap();
    assert!(len > 24);
    assert_eq!(&journal.durable_bytes()[..8], b"MSJRN001");
    journal.set_len(len - 1).unwrap();
    journal.sync().unwrap();
    let before = main.volatile_bytes();
    let jbefore = journal.volatile_bytes();
    assert!(recover_hot_journal(main.as_ref(), &journal).is_err());
    assert_eq!(main.volatile_bytes(), before);
    assert_eq!(journal.volatile_bytes(), jbefore);
}

#[test]
fn empty_journal_recovery_preserves_initialized_main() {
    use mini_sqlite::storage::{PageReader, Pager, Storage};
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let before = main.snapshot_bytes();
    assert_eq!(p.page_count(), 1);
    let journal = MemoryStorage::new();
    assert!(!recover_hot_journal(main.as_ref(), &journal).unwrap());
    assert_eq!(main.snapshot_bytes(), before);
    assert_eq!(journal.len().unwrap(), 0);
}
