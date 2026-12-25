use mini_sqlite::{
    catalog::Catalog,
    storage::{MemoryStorage, PageReader, PageWriter, Pager},
    transaction::{StatementGuard, WriteTransaction},
};
use std::sync::Arc;
#[test]
fn discarded_statement() {
    let p = Arc::new(Pager::open(Arc::new(MemoryStorage::new())).unwrap());
    let mut tx = WriteTransaction::new(p, Catalog::default());
    {
        let mut g = StatementGuard::begin(&mut tx);
        g.tx_mut().extend_new_page().unwrap();
        assert_eq!(g.tx().page_count(), 2);
    }
    assert_eq!(tx.page_count(), 1);
}

#[test]
fn saved_write_survives_next_statement_rollback() {
    let p = Arc::new(Pager::open(Arc::new(MemoryStorage::new())).unwrap());
    let mut tx = WriteTransaction::new(p, Catalog::default());
    {
        let mut first = StatementGuard::begin(&mut tx);
        first.tx_mut().extend_new_page().unwrap();
        first.commit();
    }
    {
        let mut second = StatementGuard::begin(&mut tx);
        second.tx_mut().extend_new_page().unwrap();
    }
    assert_eq!(tx.page_count(), 2);
    assert!(
        tx.read_page(mini_sqlite::types::PageId::new(3).unwrap())
            .is_err()
    );
}
