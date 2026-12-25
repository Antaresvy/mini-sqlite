use mini_sqlite::{
    storage::{
        BtreePageType, InMemoryWriteTx, MemoryStorage, PageWriter, Pager,
        compute_local_payload_len, read_payload,
    },
    types::PageId,
};
use std::sync::Arc;
#[test]
fn read_only_overflow_reader() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let id = tx.extend_new_page().unwrap();
    let mut page = [0u8; 4096];
    page[4..7].copy_from_slice(b"bbb");
    tx.write_page(id, page).unwrap();
    assert_eq!(
        &read_payload(&tx, 5, b"aa", Some(id)).unwrap()[..],
        b"aabbb"
    );
    assert!(read_payload(&tx, 5, b"aa", Some(PageId::ROOT)).is_err());
    assert_eq!(
        compute_local_payload_len(1204, BtreePageType::IndexLeaf),
        (489, true)
    );
}

#[test]
fn inline_payload_rejects_wrong_declared_length() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    assert_eq!(read_payload(&p, 3, b"abc", None).unwrap().as_ref(), b"abc");
    assert!(read_payload(&p, 4, b"abc", None).is_err());
}
