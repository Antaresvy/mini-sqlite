use mini_sqlite::hex::{dump, read_page_prefix};
#[test]
fn read_second_page_and_reject_zero() {
    let mut b = std::io::Cursor::new(vec![0; 8192]);
    b.get_mut()[4096] = 0xab;
    let p = read_page_prefix(&mut b, 2, 3).unwrap();
    assert_eq!(p, vec![0xab, 0, 0]);
    assert!(dump(&p).contains("ab 00 00"));
    assert!(read_page_prefix(&mut b, 0, 1).is_err());
}

#[test]
fn partial_page_prefix_stops_at_eof_and_rejects_oversize() {
    let mut b = std::io::Cursor::new(vec![1; 4099]);
    assert_eq!(read_page_prefix(&mut b, 2, 8).unwrap(), vec![1; 3]);
    assert!(read_page_prefix(&mut b, 2, 4097).is_err());
}
