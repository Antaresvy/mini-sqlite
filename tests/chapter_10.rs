use mini_sqlite::{
    format::encode_record,
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all, table_btree_delete, table_btree_insert},
    },
    types::{RowId, Value},
};
use std::sync::Arc;
#[test]
fn insert_and_remove() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    let rec = encode_record(&[Value::Integer(7)]).unwrap();
    table_btree_insert(&mut tx, root, RowId(1), &rec, false).unwrap();
    assert!(table_btree_delete(&mut tx, root, RowId(1)).unwrap());
    assert!(!table_btree_delete(&mut tx, root, RowId(1)).unwrap());
    assert!(scan_table_all(&tx, root).unwrap().is_empty());
}

#[test]
fn deletion_can_leave_one_nonempty_ordinary_child_under_page_one() {
    use mini_sqlite::{
        storage::{BtreePageType, FileStorage, PageReader, SlottedPageRef},
        types::PageId,
    };
    use std::process::Command;
    for big_first in [false, true] {
        let f = tempfile::NamedTempFile::new().unwrap();
        let big = format!("CREATE TABLE big(v TEXT{});", " ".repeat(4000));
        let sql = if big_first {
            format!("{big}CREATE TABLE small(a);")
        } else {
            format!("CREATE TABLE small(a);{big}")
        };
        assert!(
            Command::new("sqlite3")
                .arg(f.path())
                .arg(sql)
                .status()
                .unwrap()
                .success()
        );
        let mut p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut p);
        let rows = scan_table_all(&tx, PageId::ROOT).unwrap();
        let small = rows
            .iter()
            .find(|r| r.1[1].bit_identical(&Value::Text("small".into())))
            .unwrap()
            .0;
        assert!(table_btree_delete(&mut tx, PageId::ROOT, small).unwrap());
        let root = tx.read_page(PageId::ROOT).unwrap();
        let virtual_root = SlottedPageRef::parse(PageId::ROOT, &root).unwrap();
        assert_eq!(virtual_root.page_type(), BtreePageType::TableInterior);
        assert_eq!(virtual_root.cell_count(), 0);
        let child_id = virtual_root.right_most_child().unwrap();
        let child = tx.read_page(child_id).unwrap();
        assert_eq!(
            SlottedPageRef::parse(child_id, &child)
                .unwrap()
                .cell_count(),
            1
        );
        assert_eq!(scan_table_all(&tx, PageId::ROOT).unwrap().len(), 1);
    }
}
