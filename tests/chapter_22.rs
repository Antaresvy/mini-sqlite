use mini_sqlite::transaction::wal::WalHeader;
#[test]
fn decode_checksummed_header() {
    let h = WalHeader {
        generation: 1,
        page_size: 4096,
        salt1: 9,
        salt2: 5,
    };
    let mut a = h.encode();
    assert_eq!(WalHeader::decode(&a), Some(h));
    a[14] ^= 1;
    assert!(WalHeader::decode(&a).is_none());
}

#[test]
fn frame_crc_includes_commit_count_and_page_bytes() {
    use mini_sqlite::{transaction::wal::WalFrameHeader, types::PageId};
    let payload = [0; 4096];
    let page = PageId::ROOT;
    let crc = WalFrameHeader::compute_cumulative_crc(0, page, 1, 3, 4, &payload);
    assert_ne!(
        crc,
        WalFrameHeader::compute_cumulative_crc(0, page, 0, 3, 4, &payload)
    );
    let mut changed = payload;
    changed[100] = 1;
    assert_ne!(
        crc,
        WalFrameHeader::compute_cumulative_crc(0, page, 1, 3, 4, &changed)
    );
}
