use std::collections::HashSet;

use bytes::{Bytes, BytesMut};

use crate::error::{Error, Result};
use crate::storage::freelist::{allocate_page, free_page};
use crate::storage::io::PAGE_SIZE;
use crate::storage::pager::{PageReader, PageWriter};
use crate::storage::slotted::BtreePageType;
use crate::types::PageId;

/// Bytes per overflow page available for payload (`4096 - 4 = 4092`).
pub const OVERFLOW_CHUNK_CAPACITY: usize = PAGE_SIZE - 4;

/// Minimum local payload threshold `M = ((U - 12) * 32 / 255) - 23 = 489` for `U = 4096`.
pub const MIN_LOCAL_PAYLOAD: usize = ((PAGE_SIZE - 12) * 32 / 255) - 23;

/// Maximum local payload threshold `X` before an overflow page chain is triggered:
/// - Table B-Tree Leaf (`0x0D`): `U - 35 = 4061` bytes.
/// - Index B-Tree Leaf (`0x0A`) & Interior (`0x02`): `((U - 12) * 64 / 255) - 23 = 1002` bytes.
#[inline]
pub const fn max_local_payload(page_type: BtreePageType) -> usize {
    match page_type {
        BtreePageType::TableLeaf => PAGE_SIZE - 35,
        BtreePageType::IndexLeaf | BtreePageType::IndexInterior => {
            ((PAGE_SIZE - 12) * 64 / 255) - 23
        }
        BtreePageType::TableInterior => 0,
    }
}

/// Compute `(local_payload_bytes, requires_overflow)` per SQLite's exact cell overflow specification.
#[inline]
pub const fn compute_local_payload_len(
    total_payload_len: usize,
    page_type: BtreePageType,
) -> (usize, bool) {
    let max_local = max_local_payload(page_type);
    if total_payload_len <= max_local {
        return (total_payload_len, false);
    }
    let surplus = MIN_LOCAL_PAYLOAD + ((total_payload_len - MIN_LOCAL_PAYLOAD) % OVERFLOW_CHUNK_CAPACITY);
    let local = if surplus <= max_local {
        surplus
    } else {
        MIN_LOCAL_PAYLOAD
    };
    (local, true)
}

/// Reassemble a full cell payload across `local_bytes` and its optional `first_overflow` page chain.
///
/// Guards against:
/// 1. Corrupt `total_len` exceeding physical database capacity (preventing OOM pre-allocation).
/// 2. Cyclic overflow pointers (`visited` set + `page_count` step limit).
/// 3. Prematurely terminated or trailing extra overflow pages.
pub fn read_payload(
    reader: &impl PageReader,
    total_len: usize,
    local_bytes: &[u8],
    first_overflow: Option<PageId>,
) -> Result<Bytes> {
    if first_overflow.is_none() {
        if local_bytes.len() != total_len {
            return Err(Error::Corrupt(format!(
                "non-overflow cell local len {} != declared payload len {total_len}",
                local_bytes.len()
            )));
        }
        return Ok(Bytes::copy_from_slice(local_bytes));
    }

    if total_len <= local_bytes.len() {
        return Err(Error::Corrupt(
            "overflow pointer present on cell whose local bytes already satisfy total_len".into(),
        ));
    }

    let max_db_pages = reader.page_count() as usize;
    let max_possible = local_bytes
        .len()
        .saturating_add(max_db_pages.saturating_mul(OVERFLOW_CHUNK_CAPACITY));
    if total_len > max_possible {
        return Err(Error::Corrupt(format!(
            "declared payload length {total_len} exceeds database physical capacity {max_possible}"
        )));
    }

    let mut out = BytesMut::with_capacity(total_len);
    out.extend_from_slice(local_bytes);

    let mut visited = HashSet::new();
    let mut cur = first_overflow;

    while out.len() < total_len {
        let pid = cur.ok_or_else(|| {
            Error::Corrupt(format!(
                "overflow chain ended early: got {} of {total_len} bytes",
                out.len()
            ))
        })?;
        if pid.is_root_page() {
            return Err(Error::Corrupt(
                "overflow chain illegally points to Page 1".into(),
            ));
        }
        if !visited.insert(pid) || visited.len() > max_db_pages {
            return Err(Error::Corrupt(format!(
                "cycle detected in overflow page chain at {pid}"
            )));
        }

        let page = reader.read_page(pid)?;
        let next = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
        let need = (total_len - out.len()).min(OVERFLOW_CHUNK_CAPACITY);
        out.extend_from_slice(&page[4..4 + need]);
        cur = next;
    }

    if cur.is_some() {
        return Err(Error::Corrupt(
            "overflow chain has extra pages after full payload length was reached".into(),
        ));
    }

    Ok(out.freeze())
}

/// Write any overflow portion of `payload` into a newly allocated chain of overflow pages,
/// returning `(local_len, first_overflow_page)`.
pub fn store_overflow_payload(
    tx: &mut impl PageWriter,
    payload: &[u8],
    page_type: BtreePageType,
) -> Result<(usize, Option<PageId>)> {
    let (local_len, has_overflow) = compute_local_payload_len(payload.len(), page_type);
    if !has_overflow {
        return Ok((local_len, None));
    }

    let overflow_tail = &payload[local_len..];
    let chunks: Vec<&[u8]> = overflow_tail.chunks(OVERFLOW_CHUNK_CAPACITY).collect();
    let mut page_ids = Vec::with_capacity(chunks.len());
    for _ in 0..chunks.len() {
        page_ids.push(allocate_page(tx)?);
    }

    for (idx, &chunk) in chunks.iter().enumerate() {
        let pid = page_ids[idx];
        let next_pid = page_ids.get(idx + 1).copied();
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..4].copy_from_slice(&PageId::opt_to_be_bytes(next_pid));
        buf[4..4 + chunk.len()].copy_from_slice(chunk);
        tx.write_page(pid, buf)?;
    }

    Ok((local_len, page_ids.first().copied()))
}

/// Free an entire overflow page chain back to the Freelist, guarding against cycles.
pub fn free_overflow_chain(tx: &mut impl PageWriter, first_overflow: Option<PageId>) -> Result<()> {
    let mut visited = HashSet::new();
    let max_pages = tx.page_count() as usize;
    let mut cur = first_overflow;

    while let Some(pid) = cur {
        if pid.is_root_page() {
            return Err(Error::Corrupt("overflow chain points to Page 1".into()));
        }
        if !visited.insert(pid) || visited.len() > max_pages {
            return Err(Error::Corrupt(format!(
                "cycle detected while freeing overflow chain at {pid}"
            )));
        }
        let page = tx.read_page(pid)?;
        let next = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
        free_page(tx, pid)?;
        cur = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::storage::freelist::collect_freelist_pages;
    use crate::storage::io::MemoryStorage;
    use crate::storage::pager::{InMemoryWriteTx, Pager};

    #[test]
    fn verify_sqlite_exact_overflow_thresholds_and_chain_roundtrip() {
        assert_eq!(MIN_LOCAL_PAYLOAD, 489);
        assert_eq!(max_local_payload(BtreePageType::TableLeaf), 4061);
        assert_eq!(max_local_payload(BtreePageType::IndexLeaf), 1002);
        assert_eq!(max_local_payload(BtreePageType::IndexInterior), 1002);

        // Exact audit case from vi.md: 1204-byte index record -> 489B local + 715B overflow!
        assert_eq!(
            compute_local_payload_len(1204, BtreePageType::IndexLeaf),
            (489, true)
        );
        // 1203-byte table record -> 1203B local, no overflow!
        assert_eq!(
            compute_local_payload_len(1203, BtreePageType::TableLeaf),
            (1203, false)
        );

        let mut pager = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
        let big: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();

        let (local_len, first_ovf) = {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            let (l, ovf) =
                store_overflow_payload(&mut tx, &big, BtreePageType::TableLeaf).unwrap();
            assert!(ovf.is_some());
            tx.commit_in_place().unwrap();
            (l, ovf)
        };

        let read_back = read_payload(&pager, big.len(), &big[..local_len], first_ovf).unwrap();
        assert_eq!(&read_back[..], &big[..]);

        // Free chain and verify freelist recovers all overflow pages
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            free_overflow_chain(&mut tx, first_ovf).unwrap();
            tx.commit_in_place().unwrap();
        }
        let free_pages = collect_freelist_pages(&pager).unwrap();
        assert_eq!(free_pages.len(), 2);

        // Cycle defense test: make first_ovf point back to itself
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            let p = first_ovf.unwrap();
            let mut loop_buf = [0u8; PAGE_SIZE];
            loop_buf[0..4].copy_from_slice(&p.get().to_be_bytes());
            tx.write_page(p, loop_buf).unwrap();
            // Reset freelist metadata so p is just a raw page
            tx.header_mut().first_freelist_trunk = None;
            tx.header_mut().total_freelist_pages = 0;
            tx.commit_in_place().unwrap();
        }
        assert!(matches!(
            read_payload(&pager, big.len(), &big[..local_len], first_ovf),
            Err(Error::Corrupt(_))
        ));
    }
}
