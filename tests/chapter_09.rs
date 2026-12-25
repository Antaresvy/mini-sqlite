use mini_sqlite::{
    format::encode_record,
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all, table_btree_insert, table_tree_height},
    },
    types::{RowId, Value},
};
use std::sync::Arc;
#[test]
fn n_way_split() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    for (id, n) in [(1, 1800), (3, 1800), (2, 3000)] {
        let rec = encode_record(&[Value::Blob(vec![0; n].into())]).unwrap();
        table_btree_insert(&mut tx, root, RowId(id), &rec, false).unwrap();
    }
    assert!(table_tree_height(&tx, root).unwrap() > 1);
    assert_eq!(
        scan_table_all(&tx, root)
            .unwrap()
            .iter()
            .map(|r| r.0.0)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn root_page_one_keeps_an_ordinary_child_for_a_large_record() {
    use mini_sqlite::{
        storage::{BtreePageType, PageReader, SlottedPageRef},
        types::PageId,
    };
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let rec = encode_record(&[Value::Text("x".repeat(4000))]).unwrap();
    table_btree_insert(&mut tx, PageId::ROOT, RowId(1), &rec, false).unwrap();
    let page = tx.read_page(PageId::ROOT).unwrap();
    let view = SlottedPageRef::parse(PageId::ROOT, &page).unwrap();
    assert_eq!(view.page_type(), BtreePageType::TableInterior);
    assert!(
        scan_table_all(&tx, PageId::ROOT).unwrap()[0].1[0]
            .bit_identical(&Value::Text("x".repeat(4000)))
    );
}
