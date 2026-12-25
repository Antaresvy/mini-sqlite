use mini_sqlite::{format::DatabaseHeader, types::PageId};
#[test]
fn header_and_page_id() {
    let h = DatabaseHeader::new_default(3);
    let mut a = [0u8; 100];
    h.encode(&mut a).unwrap();
    let d = DatabaseHeader::parse(&a).unwrap();
    assert_eq!(d.db_size_pages, 3);
    assert_eq!(PageId::new(3).unwrap().file_offset(4096), 8192);
    a[0] = 0;
    assert!(DatabaseHeader::parse(&a).is_err());
}

#[test]
fn real_text_affinity_boundaries() {
    use mini_sqlite::types::Value;
    for (value, expected) in [
        (1e-5, "1.0e-05"),
        (1e16, "10000000000000000.0"),
        (1e17, "1.0e+17"),
    ] {
        assert_eq!(Value::from_f64(value).format_sqlite_text(), expected);
    }
}

#[test]
fn header_count_validity_and_signed_zero_representation() {
    use mini_sqlite::types::Value;
    let mut h = DatabaseHeader::new_default(3);
    assert!(h.has_valid_db_size());
    h.version_valid_for = h.change_counter.wrapping_add(1);
    assert!(!h.has_valid_db_size());
    h.version_valid_for = h.change_counter;
    h.db_size_pages = 0;
    assert!(!h.has_valid_db_size());
    assert!(Value::from_f64(-0.0).bit_identical(&Value::Real(-0.0)));
    assert!(!Value::from_f64(-0.0).bit_identical(&Value::Real(0.0)));
}
