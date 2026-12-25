use mini_sqlite::{
    storage::btree::{decode_index_key, encode_index_key},
    types::{RowId, Value},
};
#[test]
fn key_preserves_rowid() {
    let k = encode_index_key(&[Value::Text("x".repeat(1200))], RowId(42)).unwrap();
    let (cols, id) = decode_index_key(&k).unwrap();
    assert_eq!(id, RowId(42));
    assert_eq!(cols, vec![Value::Text("x".repeat(1200))]);
}

#[test]
fn unique_promoted_key_and_interior_delete() {
    use mini_sqlite::{
        catalog::{Catalog, SortOrder},
        storage::{
            FileStorage, InMemoryWriteTx, Pager,
            btree::{
                count_index_cells_by_level, index_btree_delete, index_btree_insert, scan_index_all,
            },
        },
    };
    use std::{process::Command, sync::Arc};
    let file = tempfile::NamedTempFile::new().unwrap();
    let sqlite = |sql: &str| {
        let out = Command::new("sqlite3")
            .arg(file.path())
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    sqlite(
        "PRAGMA page_size=4096; CREATE TABLE t(id INTEGER PRIMARY KEY,k INTEGER); CREATE UNIQUE INDEX ix ON t(k); WITH RECURSIVE nums(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM nums WHERE x<1000) INSERT INTO t SELECT x,x FROM nums;",
    );
    let pivot: i64 = sqlite(
        "SELECT ncell+1 FROM dbstat WHERE name='ix' AND pagetype='leaf' ORDER BY path LIMIT 1",
    )
    .parse()
    .unwrap();
    let mut p = Pager::open(Arc::new(FileStorage::open_main_db(file.path()).unwrap())).unwrap();
    let root = Catalog::load(&p).unwrap().indexes[0].root_page;
    let (_, interior) = count_index_cells_by_level(&p, root).unwrap();
    assert!(interior > 0);
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let order = [SortOrder::Asc];
    assert!(
        index_btree_insert(
            &mut tx,
            root,
            &[Value::Integer(pivot)],
            RowId(1001),
            &order,
            true
        )
        .is_err()
    );
    // A fresh transaction avoids relying on partially staged mutations after failed uniqueness validation.
    drop(tx);
    let mut tx = InMemoryWriteTx::begin(&mut p);
    assert!(
        index_btree_delete(
            &mut tx,
            root,
            &[Value::Integer(pivot)],
            RowId(pivot),
            &order
        )
        .unwrap()
    );
    let keys = scan_index_all(&tx, root, &order).unwrap();
    assert_eq!(keys.len(), 999);
    assert!(keys.iter().all(|(_, rid)| rid.get() != pivot));
}

#[test]
fn index_record_keeps_signed_real_zero() {
    let k = encode_index_key(&[Value::from_f64(-0.0)], RowId(7)).unwrap();
    let (cols, id) = decode_index_key(&k).unwrap();
    assert_eq!(id, RowId(7));
    assert!(cols[0].bit_identical(&Value::Real(-0.0)));
}
