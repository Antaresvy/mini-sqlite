use crate::error::{Error, Result};
use crate::types::PageId;

pub const HEADER_SIZE: usize = 100;
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
pub const SUPPORTED_PAGE_SIZE: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8 = 1,
    Utf16Le = 2,
    Utf16Be = 3,
}

impl TextEncoding {
    pub fn from_raw(raw: u32) -> Result<Self> {
        match raw {
            // A brand-new uninitialized header may temporarily have 0 before first write; treat 1 as UTF-8.
            0 | 1 => Ok(Self::Utf8),
            2 => Ok(Self::Utf16Le),
            3 => Ok(Self::Utf16Be),
            other => Err(Error::Corrupt(format!(
                "invalid text encoding code {other}"
            ))),
        }
    }
}

/// Parsed representation of the 100-byte SQLite 3 database file header on Page 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseHeader {
    pub page_size: u32,
    pub write_version: u8,
    pub read_version: u8,
    pub reserved_space: u8,
    pub change_counter: u32,
    pub db_size_pages: u32,
    pub first_freelist_trunk: Option<PageId>,
    pub total_freelist_pages: u32,
    pub schema_cookie: u32,
    pub schema_format: u32,
    pub default_cache_size: u32,
    pub largest_root_btree_page: u32,
    pub text_encoding: TextEncoding,
    pub user_version: u32,
    pub incremental_vacuum_mode: u32,
    pub application_id: u32,
    pub version_valid_for: u32,
    pub sqlite_version_number: u32,
}

impl DatabaseHeader {
    /// SQLite trusts the stored page count only when it is nonzero and its
    /// version-valid-for field equals the file change counter.
    pub fn has_valid_db_size(&self) -> bool {
        self.db_size_pages != 0 && self.version_valid_for == self.change_counter
    }

    pub fn new_default(db_size_pages: u32) -> Self {
        Self {
            page_size: SUPPORTED_PAGE_SIZE,
            write_version: 1,
            read_version: 1,
            reserved_space: 0,
            change_counter: 1,
            db_size_pages,
            first_freelist_trunk: None,
            total_freelist_pages: 0,
            schema_cookie: 0,
            schema_format: 4,
            default_cache_size: 0,
            largest_root_btree_page: 0,
            text_encoding: TextEncoding::Utf8,
            user_version: 0,
            incremental_vacuum_mode: 0,
            application_id: 0,
            version_valid_for: 1,
            sqlite_version_number: 3_055_000,
        }
    }

    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < HEADER_SIZE {
            return Err(Error::Corrupt(format!(
                "database header truncated: expected at least {HEADER_SIZE} bytes, got {}",
                buf.len()
            )));
        }
        if &buf[0..16] != SQLITE_MAGIC {
            return Err(Error::Corrupt(
                "invalid SQLite magic header (expected 'SQLite format 3\\0')".into(),
            ));
        }

        let raw_page_size = u16::from_be_bytes([buf[16], buf[17]]);
        let page_size = if raw_page_size == 1 {
            65536
        } else {
            raw_page_size as u32
        };

        if !page_size.is_power_of_two() || !(512..=65536).contains(&page_size) {
            return Err(Error::Corrupt(format!(
                "invalid SQLite page size: {page_size}"
            )));
        }

        let write_version = buf[18];
        let read_version = buf[19];
        let reserved_space = buf[20];
        let max_frac = buf[21];
        let min_frac = buf[22];
        let leaf_frac = buf[23];
        if (max_frac, min_frac, leaf_frac) != (64, 32, 32) {
            return Err(Error::Corrupt(format!(
                "invalid payload fraction bytes ({max_frac}, {min_frac}, {leaf_frac}); SQLite requires (64, 32, 32)"
            )));
        }

        if buf[72..92].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt(
                "reserved header bytes 72..92 must all be zero".into(),
            ));
        }

        let read_u32 = |offset: usize| -> u32 {
            u32::from_be_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ])
        };

        let header = Self {
            page_size,
            write_version,
            read_version,
            reserved_space,
            change_counter: read_u32(24),
            db_size_pages: read_u32(28),
            first_freelist_trunk: PageId::new(read_u32(32)),
            total_freelist_pages: read_u32(36),
            schema_cookie: read_u32(40),
            schema_format: read_u32(44),
            default_cache_size: read_u32(48),
            largest_root_btree_page: read_u32(52),
            text_encoding: TextEncoding::from_raw(read_u32(56))?,
            user_version: read_u32(60),
            incremental_vacuum_mode: read_u32(64),
            application_id: read_u32(68),
            version_valid_for: read_u32(92),
            sqlite_version_number: read_u32(96),
        };

        header.validate_supported()?;
        Ok(header)
    }

    /// Enforce Level-2 compatibility boundaries, distinguishing `UnsupportedFeature` from `Corrupt`.
    pub fn validate_supported(&self) -> Result<()> {
        if self.page_size != SUPPORTED_PAGE_SIZE {
            return Err(Error::UnsupportedFeature(format!(
                "page size {} is not supported (mini-sqlite requires 4096-byte pages)",
                self.page_size
            )));
        }
        if self.reserved_space != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "non-zero page reserved space ({}) is not supported",
                self.reserved_space
            )));
        }
        if !matches!(self.read_version, 1 | 2) || !matches!(self.write_version, 1 | 2) {
            return Err(Error::UnsupportedFeature(format!(
                "unsupported file format read/write versions ({}/{})",
                self.read_version, self.write_version
            )));
        }
        if self.text_encoding != TextEncoding::Utf8 {
            return Err(Error::UnsupportedFeature(format!(
                "text encoding {:?} is not supported (UTF-8 only)",
                self.text_encoding
            )));
        }
        if !matches!(self.schema_format, 0 | 4) {
            return Err(Error::UnsupportedFeature(format!(
                "schema format {} is not supported (expected format 4)",
                self.schema_format
            )));
        }
        if self.largest_root_btree_page != 0 || self.incremental_vacuum_mode != 0 {
            return Err(Error::UnsupportedFeature(
                "auto_vacuum / pointer-map databases are not supported".into(),
            ));
        }
        Ok(())
    }

    pub fn usable_size(&self) -> usize {
        (self.page_size as usize) - (self.reserved_space as usize)
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < HEADER_SIZE {
            return Err(Error::Corrupt(
                "buffer too small to encode DatabaseHeader".into(),
            ));
        }
        self.validate_supported()?;

        out[0..16].copy_from_slice(SQLITE_MAGIC);
        let raw_ps: u16 = if self.page_size == 65536 {
            1
        } else {
            self.page_size as u16
        };
        out[16..18].copy_from_slice(&raw_ps.to_be_bytes());
        out[18] = self.write_version;
        out[19] = self.read_version;
        out[20] = self.reserved_space;
        out[21] = 64;
        out[22] = 32;
        out[23] = 32;

        fn write_u32(out: &mut [u8], offset: usize, val: u32) {
            out[offset..offset + 4].copy_from_slice(&val.to_be_bytes());
        }
        out[72..92].fill(0);
        write_u32(out, 24, self.change_counter);
        write_u32(out, 28, self.db_size_pages);
        write_u32(out, 32, self.first_freelist_trunk.map_or(0, PageId::get));
        write_u32(out, 36, self.total_freelist_pages);
        write_u32(out, 40, self.schema_cookie);
        write_u32(out, 44, self.schema_format);
        write_u32(out, 48, self.default_cache_size);
        write_u32(out, 52, self.largest_root_btree_page);
        write_u32(out, 56, self.text_encoding as u32);
        write_u32(out, 60, self.user_version);
        write_u32(out, 64, self.incremental_vacuum_mode);
        write_u32(out, 68, self.application_id);
        write_u32(out, 92, self.version_valid_for);
        write_u32(out, 96, self.sqlite_version_number);
        Ok(())
    }
}

/// Format a byte slice into a classic 16-byte-per-row hex + ASCII view (Chapter 1 `.hex` tool).
pub fn format_hex_dump(bytes: &[u8], base_offset: usize) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (idx, chunk) in bytes.chunks(16).enumerate() {
        let addr = base_offset + idx * 16;
        let _ = write!(&mut out, "{addr:08x}  ");
        for i in 0..16 {
            if i < chunk.len() {
                let _ = write!(&mut out, "{:02x} ", chunk[i]);
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_default_header_and_reject_unsupported() {
        let hdr = DatabaseHeader::new_default(4);
        let mut buf = [0u8; 100];
        hdr.encode(&mut buf).unwrap();
        let parsed = DatabaseHeader::parse(&buf).unwrap();
        assert_eq!(parsed, hdr);

        // Corrupt magic
        let mut bad_magic = buf;
        bad_magic[0] = b'X';
        assert!(matches!(
            DatabaseHeader::parse(&bad_magic),
            Err(Error::Corrupt(_))
        ));

        // Valid SQLite UTF-16LE header must return UnsupportedFeature, NOT Corrupt!
        let mut utf16 = buf;
        utf16[56..60].copy_from_slice(&2u32.to_be_bytes());
        assert!(matches!(
            DatabaseHeader::parse(&utf16),
            Err(Error::UnsupportedFeature(_))
        ));

        // Valid SQLite 8192 page size must return UnsupportedFeature, NOT Corrupt!
        let mut ps8k = buf;
        ps8k[16..18].copy_from_slice(&8192u16.to_be_bytes());
        assert!(matches!(
            DatabaseHeader::parse(&ps8k),
            Err(Error::UnsupportedFeature(_))
        ));
    }
}
