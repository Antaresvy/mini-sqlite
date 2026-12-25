use std::fmt;
use std::num::NonZeroU32;

use crate::error::{Error, Result};

/// SQLite 1-based physical page number.
///
/// Wrapping `NonZeroU32` guarantees at compile time that `PageId(0)` cannot exist.
/// Zero values in the on-disk format (representing null page pointers) are converted
/// into `Option<PageId>::None` at the binary parsing boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(NonZeroU32);

impl PageId {
    /// Page 1 always holds the 100-byte database header followed by the root of `sqlite_schema`.
    pub const ROOT: Self = Self(NonZeroU32::MIN);

    #[inline]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    #[inline]
    pub fn try_from_u32(raw: u32, context: &str) -> Result<Self> {
        Self::new(raw).ok_or_else(|| {
            Error::Corrupt(format!("unexpected zero PageId while reading {context}"))
        })
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    #[inline]
    pub const fn is_root_page(self) -> bool {
        self.0.get() == 1
    }

    /// Byte offset where this page starts inside the main `.db` file.
    #[inline]
    pub const fn file_offset(self, page_size: usize) -> u64 {
        (self.0.get() as u64 - 1) * (page_size as u64)
    }

    /// Byte offset of the B-Tree page header within this 4096-byte page buffer.
    /// Page 1 reserves bytes `0..100` for the SQLite file header.
    #[inline]
    pub const fn btree_header_offset(self) -> usize {
        if self.is_root_page() { 100 } else { 0 }
    }

    #[inline]
    pub fn from_be_bytes_opt(bytes: [u8; 4]) -> Option<Self> {
        Self::new(u32::from_be_bytes(bytes))
    }

    #[inline]
    pub fn opt_to_be_bytes(page: Option<Self>) -> [u8; 4] {
        page.map_or(0u32, Self::get).to_be_bytes()
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Page({})", self.0.get())
    }
}
