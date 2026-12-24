use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::storage::io::{PAGE_SIZE, PageBuf};
use crate::storage::pager::{PageReader, PageWriter};
use crate::types::PageId;

/// Maximum leaf page pointers stored per 4096-byte freelist trunk page.
/// `(4096 - 8) / 4 = 1022` physically fits; SQLite conventionally caps slightly below max.
pub const MAX_FREELIST_LEAVES_PER_TRUNK: usize = 1016;

/// Allocate a clean zeroed page, reusing a page from the SQLite Freelist if available,
/// or extending the end of the database file otherwise.
pub fn allocate_page(tx: &mut impl PageWriter) -> Result<PageId> {
    let Some(trunk_id) = tx.header().first_freelist_trunk else {
        return tx.extend_new_page();
    };

    if tx.header().total_freelist_pages == 0 {
        return Err(Error::Corrupt(
            "header has non-zero first_freelist_trunk but total_freelist_pages == 0".into(),
        ));
    }

    let trunk_arc = tx.read_page(trunk_id)?;
    let next_trunk = PageId::from_be_bytes_opt([
        trunk_arc[0],
        trunk_arc[1],
        trunk_arc[2],
        trunk_arc[3],
    ]);
    let leaf_count = u32::from_be_bytes([
        trunk_arc[4],
        trunk_arc[5],
        trunk_arc[6],
        trunk_arc[7],
    ]);

    let max_leaves = (PAGE_SIZE - 8) / 4;
    if (leaf_count as usize) > max_leaves {
        return Err(Error::Corrupt(format!(
            "freelist trunk {trunk_id} declares {leaf_count} leaves (max {max_leaves})"
        )));
    }

    if leaf_count > 0 {
        let slot_offset = 8 + ((leaf_count - 1) as usize) * 4;
        let raw_leaf = u32::from_be_bytes([
            trunk_arc[slot_offset],
            trunk_arc[slot_offset + 1],
            trunk_arc[slot_offset + 2],
            trunk_arc[slot_offset + 3],
        ]);
        let leaf_id = PageId::try_from_u32(raw_leaf, "freelist leaf pointer")?;
        if leaf_id.is_root_page() || leaf_id.get() > tx.page_count() {
            return Err(Error::Corrupt(format!(
                "invalid freelist leaf page pointer {leaf_id}"
            )));
        }

        let mut updated_trunk: PageBuf = *trunk_arc;
        updated_trunk[4..8].copy_from_slice(&(leaf_count - 1).to_be_bytes());
        updated_trunk[slot_offset..slot_offset + 4].fill(0);
        tx.write_page(trunk_id, updated_trunk)?;
        tx.header_mut().total_freelist_pages -= 1;

        tx.write_page(leaf_id, [0u8; PAGE_SIZE])?;
        Ok(leaf_id)
    } else {
        tx.header_mut().first_freelist_trunk = next_trunk;
        tx.header_mut().total_freelist_pages -= 1;
        tx.write_page(trunk_id, [0u8; PAGE_SIZE])?;
        Ok(trunk_id)
    }
}

/// Return an unused page (`page_id >= 2`) back to the SQLite Freelist.
pub fn free_page(tx: &mut impl PageWriter, page_id: PageId) -> Result<()> {
    if page_id.is_root_page() {
        return Err(Error::Corrupt("cannot put Page 1 onto the freelist".into()));
    }

    if let Some(trunk_id) = tx.header().first_freelist_trunk {
        let trunk_arc = tx.read_page(trunk_id)?;
        let leaf_count = u32::from_be_bytes([
            trunk_arc[4],
            trunk_arc[5],
            trunk_arc[6],
            trunk_arc[7],
        ]);
        if (leaf_count as usize) < MAX_FREELIST_LEAVES_PER_TRUNK {
            let mut updated_trunk: PageBuf = *trunk_arc;
            let slot_offset = 8 + (leaf_count as usize) * 4;
            updated_trunk[4..8].copy_from_slice(&(leaf_count + 1).to_be_bytes());
            updated_trunk[slot_offset..slot_offset + 4]
                .copy_from_slice(&page_id.get().to_be_bytes());
            tx.write_page(trunk_id, updated_trunk)?;
            tx.header_mut().total_freelist_pages += 1;
            return Ok(());
        }
    }

    // Either no trunk exists or the current trunk is full: promote `page_id` into the new trunk head.
    let prev_trunk = tx.header().first_freelist_trunk;
    let mut new_trunk = [0u8; PAGE_SIZE];
    new_trunk[0..4].copy_from_slice(&PageId::opt_to_be_bytes(prev_trunk));
    new_trunk[4..8].copy_from_slice(&0u32.to_be_bytes());
    tx.write_page(page_id, new_trunk)?;
    tx.header_mut().first_freelist_trunk = Some(page_id);
    tx.header_mut().total_freelist_pages += 1;
    Ok(())
}

/// Traverse and validate the entire Freelist, detecting cycles, duplicates, or count mismatches.
pub fn collect_freelist_pages(reader: &impl PageReader) -> Result<Vec<PageId>> {
    let mut pages = Vec::new();
    let mut seen = HashSet::new();
    let mut cur_trunk = reader.header().first_freelist_trunk;
    let max_pages = reader.page_count() as usize;

    while let Some(trunk_id) = cur_trunk {
        if !seen.insert(trunk_id) || seen.len() > max_pages {
            return Err(Error::Corrupt(format!(
                "cycle or duplicate page {trunk_id} in freelist trunk chain"
            )));
        }
        pages.push(trunk_id);

        let buf = reader.read_page(trunk_id)?;
        let next_trunk = PageId::from_be_bytes_opt([buf[0], buf[1], buf[2], buf[3]]);
        let leaf_count = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        if leaf_count > (PAGE_SIZE - 8) / 4 {
            return Err(Error::Corrupt(format!(
                "freelist trunk {trunk_id} leaf_count {leaf_count} exceeds page capacity"
            )));
        }
        for i in 0..leaf_count {
            let off = 8 + i * 4;
            let raw = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let leaf_id = PageId::try_from_u32(raw, "freelist leaf")?;
            if leaf_id.is_root_page() || leaf_id.get() > reader.page_count() {
                return Err(Error::Corrupt(format!(
                    "out-of-range freelist leaf {leaf_id}"
                )));
            }
            if !seen.insert(leaf_id) {
                return Err(Error::Corrupt(format!(
                    "duplicate page {leaf_id} in freelist"
                )));
            }
            pages.push(leaf_id);
        }
        cur_trunk = next_trunk;
    }

    if pages.len() != reader.header().total_freelist_pages as usize {
        return Err(Error::Corrupt(format!(
            "freelist count mismatch: header says {}, chain contains {}",
            reader.header().total_freelist_pages,
            pages.len()
        )));
    }
    Ok(pages)
}
