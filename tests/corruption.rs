use std::fs;
use std::sync::Arc;

use mini_sqlite::database::Database;
use mini_sqlite::error::Error;
use mini_sqlite::format::{DatabaseHeader, decode_record, decode_varint};
use mini_sqlite::storage::btree::table::scan_table_all;
use mini_sqlite::storage::io::{MemoryStorage, PAGE_SIZE};
use mini_sqlite::storage::{Pager, SlottedPageRef};
use mini_sqlite::types::PageId;
use tempfile::TempDir;

#[test]
fn malformed_inputs_return_corrupt_errors_without_panic_or_loop() {
    // 1. Corrupt magic header
    let mut bad = vec![0u8; PAGE_SIZE];
    bad[0..16].copy_from_slice(b"NOT SQLITE FILE!");
    assert!(matches!(
        DatabaseHeader::parse(&bad),
        Err(Error::Corrupt(_))
    ));

    // 2. Truncated header
    assert!(matches!(
        DatabaseHeader::parse(&bad[..50]),
        Err(Error::Corrupt(_))
    ));

    // 3. Truncated varint & reserved serial type
    assert!(matches!(decode_varint(&[0xFF; 8]), Err(Error::Corrupt(_))));
    assert!(matches!(decode_record(&[2, 10]), Err(Error::Corrupt(_))));
    assert!(matches!(decode_record(&[2, 11]), Err(Error::Corrupt(_))));

    // 4. Corrupt cell pointer offset out of bounds
    let mut p = [0u8; PAGE_SIZE];
    p[0] = 0x0D;
    p[3..5].copy_from_slice(&1u16.to_be_bytes());
    p[5..7].copy_from_slice(&4000u16.to_be_bytes());
    p[8..10].copy_from_slice(&100u16.to_be_bytes()); // overlaps header/below content area!
    assert!(matches!(
        SlottedPageRef::parse(PageId::new(2).unwrap(), &p),
        Err(Error::Corrupt(_))
    ));

    // 5. Self-referencing B-Tree interior cycle (must hit MAX_BTREE_DEPTH / cycle guard!)
    let mut db_bytes = vec![0u8; PAGE_SIZE * 2];
    DatabaseHeader::new_default(2)
        .encode(&mut db_bytes[..100])
        .unwrap();
    db_bytes[100] = 0x0D;
    db_bytes[105..107].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    let p2 = &mut db_bytes[PAGE_SIZE..PAGE_SIZE * 2];
    p2[0] = 0x05; // TableInterior
    p2[3..5].copy_from_slice(&0u16.to_be_bytes());
    p2[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    p2[8..12].copy_from_slice(&2u32.to_be_bytes()); // right_most_child points to self (Page 2)!
    let pager = Pager::open(Arc::new(MemoryStorage::from_bytes(db_bytes))).unwrap();
    assert!(matches!(
        scan_table_all(&pager, PageId::new(2).unwrap()),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn opening_database_with_external_sqlite3_wal_sidecar_fails_safely() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("external.db");
    let wal_path = dir.path().join("external.db-wal");
    fs::write(&wal_path, b"active sqlite3 wal").unwrap();

    assert!(matches!(
        Database::open(&db_path),
        Err(Error::ExternalJournalPresent(_))
    ));
}
