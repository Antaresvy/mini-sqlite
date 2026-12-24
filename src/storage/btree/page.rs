use crate::error::{Error, Result};
use crate::storage::io::PageBuf;
use crate::storage::slotted::{BtreePageType, SlottedPageRef};
use crate::types::PageId;

/// Maximum B-Tree depth allowed before declaring a cyclic/corrupt B-Tree pointer chain.
/// Even a multi-terabyte SQLite database has B-Tree height <= 8; capping at 32 safely catches cycles.
pub const MAX_BTREE_DEPTH: usize = 32;

#[inline]
pub fn parse_table_page(page_id: PageId, buf: &PageBuf) -> Result<SlottedPageRef<'_>> {
    let page = SlottedPageRef::parse(page_id, buf)?;
    if !page.page_type().is_table() {
        return Err(Error::Corrupt(format!(
            "expected Table B-Tree page (0x05 or 0x0D) on {page_id}, found {:?}",
            page.page_type()
        )));
    }
    Ok(page)
}

#[inline]
pub fn parse_index_page(page_id: PageId, buf: &PageBuf) -> Result<SlottedPageRef<'_>> {
    let page = SlottedPageRef::parse(page_id, buf)?;
    if !page.page_type().is_index() {
        return Err(Error::Corrupt(format!(
            "expected Index B-Tree page (0x02 or 0x0A) on {page_id}, found {:?}",
            page.page_type()
        )));
    }
    Ok(page)
}

#[inline]
pub fn assert_page_type(
    page: &SlottedPageRef<'_>,
    expected: BtreePageType,
) -> Result<()> {
    if page.page_type() != expected {
        return Err(Error::Corrupt(format!(
            "expected {:?} on {}, found {:?}",
            expected,
            page.page_id(),
            page.page_type()
        )));
    }
    Ok(())
}
