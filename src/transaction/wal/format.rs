use crc32fast::Hasher;

use crate::error::{Error, Result};
use crate::storage::io::PAGE_SIZE;
use crate::types::PageId;

pub const WAL_MAGIC: &[u8; 8] = b"MSWAL001";
pub const WAL_HEADER_SIZE: usize = 32;
pub const WAL_FRAME_HEADER_SIZE: usize = 24;
pub const WAL_FRAME_SIZE: usize = WAL_FRAME_HEADER_SIZE + PAGE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalHeader {
    pub generation: u64,
    pub page_size: u32,
    pub salt1: u32,
    pub salt2: u32,
}

impl WalHeader {
    pub fn encode(&self) -> [u8; WAL_HEADER_SIZE] {
        let mut h = [0u8; WAL_HEADER_SIZE];
        h[0..8].copy_from_slice(WAL_MAGIC);
        h[8..16].copy_from_slice(&self.generation.to_be_bytes());
        h[16..20].copy_from_slice(&self.page_size.to_be_bytes());
        h[20..24].copy_from_slice(&self.salt1.to_be_bytes());
        h[24..28].copy_from_slice(&self.salt2.to_be_bytes());
        let mut hasher = Hasher::new();
        hasher.update(&h[0..28]);
        h[28..32].copy_from_slice(&hasher.finalize().to_be_bytes());
        h
    }

    pub fn decode(h: &[u8; WAL_HEADER_SIZE]) -> Option<Self> {
        if &h[0..8] != WAL_MAGIC {
            return None;
        }
        let stored_crc = u32::from_be_bytes([h[28], h[29], h[30], h[31]]);
        let mut hasher = Hasher::new();
        hasher.update(&h[0..28]);
        if hasher.finalize() != stored_crc {
            return None;
        }
        let generation = u64::from_be_bytes(h[8..16].try_into().unwrap());
        let page_size = u32::from_be_bytes(h[16..20].try_into().unwrap());
        let salt1 = u32::from_be_bytes(h[20..24].try_into().unwrap());
        let salt2 = u32::from_be_bytes(h[24..28].try_into().unwrap());
        if page_size != PAGE_SIZE as u32 {
            return None;
        }
        Some(Self {
            generation,
            page_size,
            salt1,
            salt2,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalFrameHeader {
    pub page_id: PageId,
    /// `0` for intermediate non-commit frames; new database page count (`> 0`) on the commit frame!
    pub db_pages_on_commit: u32,
    pub salt1: u32,
    pub salt2: u32,
    pub cumulative_crc: u32,
}

impl WalFrameHeader {
    pub fn compute_cumulative_crc(
        prev_crc: u32,
        page_id: PageId,
        db_pages_on_commit: u32,
        salt1: u32,
        salt2: u32,
        page_bytes: &[u8],
    ) -> u32 {
        let mut hasher = Hasher::new();
        hasher.update(&prev_crc.to_be_bytes());
        hasher.update(&page_id.get().to_be_bytes());
        hasher.update(&db_pages_on_commit.to_be_bytes());
        hasher.update(&salt1.to_be_bytes());
        hasher.update(&salt2.to_be_bytes());
        hasher.update(page_bytes);
        hasher.finalize()
    }

    pub fn encode(&self) -> [u8; WAL_FRAME_HEADER_SIZE] {
        let mut b = [0u8; WAL_FRAME_HEADER_SIZE];
        b[0..4].copy_from_slice(&self.page_id.get().to_be_bytes());
        b[4..8].copy_from_slice(&self.db_pages_on_commit.to_be_bytes());
        b[8..12].copy_from_slice(&self.salt1.to_be_bytes());
        b[12..16].copy_from_slice(&self.salt2.to_be_bytes());
        b[16..20].copy_from_slice(&self.cumulative_crc.to_be_bytes());
        b[20..24].fill(0);
        b
    }

    pub fn decode(b: &[u8; WAL_FRAME_HEADER_SIZE]) -> Result<Self> {
        let raw_pid = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let page_id = PageId::try_from_u32(raw_pid, "WAL frame header")?;
        let db_pages_on_commit = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        let salt1 = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
        let salt2 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
        let cumulative_crc = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        Ok(Self {
            page_id,
            db_pages_on_commit,
            salt1,
            salt2,
            cumulative_crc,
        })
    }
}

#[inline]
pub fn frame_offset(frame_no: u64) -> u64 {
    debug_assert!(frame_no >= 1);
    (WAL_HEADER_SIZE as u64) + (frame_no - 1) * (WAL_FRAME_SIZE as u64)
}

#[allow(dead_code)]
fn _unused_err_check() -> Result<()> {
    Err(Error::Corrupt(String::new()))
}
