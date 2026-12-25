use mini_sqlite::{
    storage::{BtreePageType, MemoryStorage, PageReader, Pager, SlottedPageRef},
    types::PageId,
};
use std::sync::Arc;
#[test]
fn empty_root() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let b = p.read_page(PageId::ROOT).unwrap();
    let view = SlottedPageRef::parse(PageId::ROOT, &b).unwrap();
    assert_eq!(view.page_type(), BtreePageType::TableLeaf);
    assert_eq!(view.cell_count(), 0);
}

#[test]
fn page_one_capacity_excludes_database_header() {
    use mini_sqlite::storage::slotted::cells_fit_in_page;
    let cells = [vec![1; 4000]];
    assert!(!cells_fit_in_page(
        PageId::ROOT,
        BtreePageType::TableLeaf,
        &cells
    ));
    assert!(cells_fit_in_page(
        PageId::new(2).unwrap(),
        BtreePageType::TableLeaf,
        &cells
    ));
}
