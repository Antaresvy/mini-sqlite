use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;

use bytes::Bytes;
use mini_sqlite::format::{decode_record, encode_record};
use mini_sqlite::storage::btree::{
    init_empty_table_root, max_table_rowid, scan_table_all, seek_table_rowid, table_btree_delete,
    table_btree_insert, table_tree_height,
};
use mini_sqlite::storage::{
    FileStorage, InMemoryWriteTx, PageReader, PageWriter, Pager, collect_freelist_pages,
};
use mini_sqlite::types::{PageId, RowId, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tempfile::NamedTempFile;

fn verify_sqlite3_integrity_ok(path: &std::path::Path) {
    let out = Command::new("sqlite3")
        .arg(path)
        .arg("PRAGMA integrity_check;")
        .output()
        .expect("failed to invoke official sqlite3 CLI");
    assert!(
        out.status.success(),
        "sqlite3 exited with error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        "ok",
        "official sqlite3 PRAGMA integrity_check failed: {stdout}"
    );
}

#[test]
fn three_way_variable_length_split_1800_3000_1800_passes_sqlite3_integrity_check() {
    let tmp = NamedTempFile::new().unwrap();
    let table_root = {
        let storage = Arc::new(FileStorage::open_main_db(tmp.path()).unwrap());
        let mut pager = Pager::open(storage).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        let root = init_empty_table_root(&mut tx).unwrap();
        // Register table `c` inside Page 1 (`sqlite_schema`) so official sqlite3 inspects every page of `c`!
        let schema_rec = encode_record(&[
            Value::Text("table".into()),
            Value::Text("c".into()),
            Value::Text("c".into()),
            Value::Integer(root.get() as i64),
            Value::Text("CREATE TABLE c(id INTEGER PRIMARY KEY, v BLOB)".into()),
        ])
        .unwrap();
        tx.header_mut().schema_cookie = 1;
        table_btree_insert(&mut tx, PageId::ROOT, RowId(1), &schema_rec, false).unwrap();

        let rec_1800 =
            encode_record(&[Value::Null, Value::Blob(Bytes::from(vec![0u8; 1800]))]).unwrap();
        let rec_3000 =
            encode_record(&[Value::Null, Value::Blob(Bytes::from(vec![0x55u8; 3000]))]).unwrap();

        table_btree_insert(&mut tx, root, RowId(1), &rec_1800, false).unwrap();
        table_btree_insert(&mut tx, root, RowId(3), &rec_1800, false).unwrap();
        assert_eq!(table_tree_height(&tx, root).unwrap(), 1);

        // Inserting Key 2 (3000B) between two 1800B records MUST split into 3 leaves!
        table_btree_insert(&mut tx, root, RowId(2), &rec_3000, false).unwrap();
        assert_eq!(table_tree_height(&tx, root).unwrap(), 2);
        tx.commit_in_place().unwrap();
        root
    };

    // 1. Official sqlite3 PRAGMA integrity_check MUST say "ok"!
    verify_sqlite3_integrity_ok(tmp.path());

    // 2. Official sqlite3 dbstat MUST confirm 1 internal page + 3 leaf pages!
    let dbstat_out = Command::new("sqlite3")
        .arg(tmp.path())
        .arg("SELECT pagetype, count(*) FROM dbstat WHERE name='c' GROUP BY pagetype ORDER BY pagetype;")
        .output()
        .unwrap();
    let stat_text = String::from_utf8_lossy(&dbstat_out.stdout);
    assert_eq!(stat_text.trim(), "internal|1\nleaf|3");

    // 3. Reopen in mini-sqlite and verify all 3 rows read cleanly!
    let pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
    let rows = scan_table_all(&pager, table_root).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, RowId(1));
    assert_eq!(rows[1].0, RowId(2));
    assert_eq!(rows[2].0, RowId(3));
}

#[test]
fn property_test_table_btree_against_btreemap_height_ge_3_and_root_shrink() {
    let tmp = NamedTempFile::new().unwrap();
    let mut model: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    let mut rng = StdRng::seed_from_u64(0x517E_2026_CAFE_BEEF);

    let table_root = {
        let storage = Arc::new(FileStorage::open_main_db(tmp.path()).unwrap());
        let mut pager = Pager::open(storage).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        let root = init_empty_table_root(&mut tx).unwrap();
        let schema_rec = encode_record(&[
            Value::Text("table".into()),
            Value::Text("prop".into()),
            Value::Text("prop".into()),
            Value::Integer(root.get() as i64),
            Value::Text("CREATE TABLE prop(id INTEGER PRIMARY KEY, tag INTEGER, body TEXT)".into()),
        ])
        .unwrap();
        tx.header_mut().schema_cookie = 1;
        table_btree_insert(&mut tx, PageId::ROOT, RowId(1), &schema_rec, false).unwrap();
        tx.commit_in_place().unwrap();
        root
    };

    let mut observed_max_height = 1usize;

    // Phase 1: Insert 1,150 large variable-length & overflow records (including negative/extreme rowids)
    // so >550 leaf pages are allocated, genuinely overflowing the TableInterior root into `tree_height >= 3`!
    {
        let storage = Arc::new(FileStorage::open_main_db(tmp.path()).unwrap());
        let mut pager = Pager::open(storage).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        let mut keys: Vec<i64> = vec![i64::MIN, -1_000_000_000_000, -1, 0, 1, i64::MAX];
        while keys.len() < 1_150 {
            let k = rng.gen_range(-500_000i64..500_000i64);
            if !keys.contains(&k) {
                keys.push(k);
            }
        }

        for (step, k) in keys.into_iter().enumerate() {
            let text_len = match step % 20 {
                0 => 4800,                      // Triggers Overflow Page (> 4061B)!
                _ => rng.gen_range(2100..2600), // 1..2 rows per leaf -> >550 leaves -> height >= 3!
            };
            let body = format!("k={k}:{}", "R".repeat(text_len));
            let row = vec![Value::Null, Value::Integer(step as i64), Value::Text(body)];
            let encoded = encode_record(&row).unwrap();
            table_btree_insert(&mut tx, table_root, RowId(k), &encoded, false).unwrap();
            model.insert(k, row);

            if step % 100 == 0 {
                observed_max_height =
                    observed_max_height.max(table_tree_height(&tx, table_root).unwrap());
            }
        }
        observed_max_height = observed_max_height.max(table_tree_height(&tx, table_root).unwrap());
        tx.commit_in_place().unwrap();
    }

    assert!(
        observed_max_height >= 3,
        "property test MUST exercise recursive interior node splits (tree_height >= 3), got {observed_max_height}"
    );
    verify_sqlite3_integrity_ok(tmp.path());

    // Phase 2: Random mixed INSERT / UPDATE / DELETE / SEEK across reopen boundaries
    for _round in 0..3 {
        let storage = Arc::new(FileStorage::open_main_db(tmp.path()).unwrap());
        let mut pager = Pager::open(storage).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        for _ in 0..200 {
            let op = rng.gen_range(0..100);
            if op < 45 && !model.is_empty() {
                // Delete existing or non-existent key
                let target = if rng.gen_bool(0.85) {
                    let idx = rng.gen_range(0..model.len());
                    *model.keys().nth(idx).unwrap()
                } else {
                    rng.gen_range(-60_000..60_000)
                };
                let expected = model.remove(&target).is_some();
                let actual = table_btree_delete(&mut tx, table_root, RowId(target)).unwrap();
                assert_eq!(actual, expected, "delete mismatch for rowid {target}");
            } else if op < 75 {
                // Insert or replace
                let k: i64 = rng.gen_range(-50_000..50_000);
                let len = if rng.gen_bool(0.08) {
                    4500
                } else {
                    rng.gen_range(10..600)
                };
                let row = vec![
                    Value::Null,
                    Value::Integer(k.wrapping_mul(3)),
                    Value::Text("X".repeat(len)),
                ];
                let enc = encode_record(&row).unwrap();
                table_btree_insert(&mut tx, table_root, RowId(k), &enc, true).unwrap();
                model.insert(k, row);
            } else {
                // Point lookup check
                let k = rng.gen_range(-55_000..55_000);
                let got = seek_table_rowid(&tx, table_root, RowId(k)).unwrap();
                match (got, model.get(&k)) {
                    (None, None) => {}
                    (Some(a), Some(b)) => {
                        for (va, vb) in a.iter().zip(b.iter()) {
                            assert!(va.bit_identical(vb));
                        }
                    }
                    (a, b) => panic!("seek mismatch for {k}: got {a:?}, expected {b:?}"),
                }
            }
        }
        let _ = collect_freelist_pages(&tx).unwrap();
        tx.commit_in_place().unwrap();
        verify_sqlite3_integrity_ok(tmp.path());
    }

    // Verify full scan matches BTreeMap reference model 100%
    {
        let pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let scanned = scan_table_all(&pager, table_root).unwrap();
        assert_eq!(scanned.len(), model.len());
        for ((rid, vals), (&mk, mvals)) in scanned.iter().zip(model.iter()) {
            assert_eq!(rid.get(), mk);
            for (a, b) in vals.iter().zip(mvals.iter()) {
                assert!(a.bit_identical(b));
            }
        }
        assert_eq!(
            max_table_rowid(&pager, table_root).unwrap().map(RowId::get),
            model.keys().next_back().copied()
        );
        let _ = decode_record(&encode_record(&[Value::Integer(1)]).unwrap()).unwrap();
    }

    // Phase 3: Delete ALL remaining keys and assert tree shrinks cleanly back to height == 1
    // while keeping Freelist consistent and passing official sqlite3 PRAGMA integrity_check!
    {
        let storage = Arc::new(FileStorage::open_main_db(tmp.path()).unwrap());
        let mut pager = Pager::open(storage).unwrap();
        let mut tx = InMemoryWriteTx::begin(&mut pager);

        let all_keys: Vec<i64> = model.keys().copied().collect();
        for k in all_keys {
            assert!(table_btree_delete(&mut tx, table_root, RowId(k)).unwrap());
            model.remove(&k);
        }
        assert_eq!(table_tree_height(&tx, table_root).unwrap(), 1);
        assert!(scan_table_all(&tx, table_root).unwrap().is_empty());
        let free = collect_freelist_pages(&tx).unwrap();
        assert!(
            free.len() as u32 == tx.page_count() - 2,
            "all pages except Page 1 and table_root should be on freelist: free={}, total={}",
            free.len(),
            tx.page_count()
        );
        tx.commit_in_place().unwrap();
    }
    verify_sqlite3_integrity_ok(tmp.path());
}
