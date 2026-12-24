use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{Error, Result};
use crate::format::varint::{decode_varint, decode_varint_i64, put_varint, put_varint_i64};
use crate::storage::overflow::compute_local_payload_len;
use crate::storage::pager::{PageReader, PageWriter};
use crate::storage::slotted::BtreePageType;
use crate::types::{PageId, RowId};

/// Parsed zero-copy view of a Table B-Tree Leaf (`0x0D`) cell.
#[derive(Debug, Clone, Copy)]
pub struct TableLeafCellRef<'a> {
    pub rowid: RowId,
    pub payload_len: usize,
    pub local_payload: &'a [u8],
    pub first_overflow: Option<PageId>,
    pub raw_cell: &'a [u8],
}

impl<'a> TableLeafCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        let (p_u64, n1) = decode_varint(slice)?;
        let payload_len = usize::try_from(p_u64)
            .map_err(|_| Error::Corrupt("table leaf payload length overflow".into()))?;
        let (raw_rowid, n2) = decode_varint_i64(&slice[n1..])?;
        let hdr_len = n1 + n2;

        let (local_len, has_overflow) =
            compute_local_payload_len(payload_len, BtreePageType::TableLeaf);
        let tail_len = if has_overflow { 4 } else { 0 };
        let total_cell_len = hdr_len
            .checked_add(local_len)
            .and_then(|x| x.checked_add(tail_len))
            .ok_or_else(|| Error::Corrupt("table leaf cell size overflow".into()))?;
        if total_cell_len > slice.len() {
            return Err(Error::Corrupt(format!(
                "truncated table leaf cell: need {total_cell_len} bytes, remaining {}",
                slice.len()
            )));
        }

        let local_payload = &slice[hdr_len..hdr_len + local_len];
        let first_overflow = if has_overflow {
            let off = hdr_len + local_len;
            let raw = u32::from_be_bytes([
                slice[off],
                slice[off + 1],
                slice[off + 2],
                slice[off + 3],
            ]);
            Some(PageId::try_from_u32(raw, "table leaf overflow pointer")?)
        } else {
            None
        };

        Ok(Self {
            rowid: RowId(raw_rowid),
            payload_len,
            local_payload,
            first_overflow,
            raw_cell: &slice[..total_cell_len],
        })
    }

    pub fn read_full_payload(&self, reader: &impl PageReader) -> Result<Bytes> {
        crate::storage::overflow::read_payload(
            reader,
            self.payload_len,
            self.local_payload,
            self.first_overflow,
        )
    }
}

/// Parsed zero-copy view of a Table B-Tree Interior (`0x05`) cell.
#[derive(Debug, Clone, Copy)]
pub struct TableInteriorCellRef<'a> {
    pub left_child: PageId,
    pub key: RowId,
    pub raw_cell: &'a [u8],
}

impl<'a> TableInteriorCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        if slice.len() < 5 {
            return Err(Error::Corrupt("truncated table interior cell".into()));
        }
        let raw_child = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]);
        let left_child = PageId::try_from_u32(raw_child, "table interior left_child")?;
        let (key_i64, n) = decode_varint_i64(&slice[4..])?;
        Ok(Self {
            left_child,
            key: RowId(key_i64),
            raw_cell: &slice[..4 + n],
        })
    }
}

/// Parsed zero-copy view of an Index B-Tree Leaf (`0x0A`) cell.
#[derive(Debug, Clone, Copy)]
pub struct IndexLeafCellRef<'a> {
    pub payload_len: usize,
    pub local_payload: &'a [u8],
    pub first_overflow: Option<PageId>,
    pub raw_cell: &'a [u8],
}

impl<'a> IndexLeafCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        let (p_u64, n1) = decode_varint(slice)?;
        let payload_len = usize::try_from(p_u64)
            .map_err(|_| Error::Corrupt("index leaf payload length overflow".into()))?;
        let (local_len, has_overflow) =
            compute_local_payload_len(payload_len, BtreePageType::IndexLeaf);
        let tail_len = if has_overflow { 4 } else { 0 };
        let total_cell_len = n1
            .checked_add(local_len)
            .and_then(|x| x.checked_add(tail_len))
            .ok_or_else(|| Error::Corrupt("index leaf cell size overflow".into()))?;
        if total_cell_len > slice.len() {
            return Err(Error::Corrupt("truncated index leaf cell".into()));
        }

        let local_payload = &slice[n1..n1 + local_len];
        let first_overflow = if has_overflow {
            let off = n1 + local_len;
            let raw = u32::from_be_bytes([
                slice[off],
                slice[off + 1],
                slice[off + 2],
                slice[off + 3],
            ]);
            Some(PageId::try_from_u32(raw, "index leaf overflow pointer")?)
        } else {
            None
        };

        Ok(Self {
            payload_len,
            local_payload,
            first_overflow,
            raw_cell: &slice[..total_cell_len],
        })
    }

    pub fn read_full_payload(&self, reader: &impl PageReader) -> Result<Bytes> {
        crate::storage::overflow::read_payload(
            reader,
            self.payload_len,
            self.local_payload,
            self.first_overflow,
        )
    }
}

/// Parsed zero-copy view of an Index B-Tree Interior (`0x02`) cell.
///
/// Unlike `TableInteriorCellRef` (which stores only a `rowid` routing separator),
/// `IndexInteriorCellRef` carries a **real index record payload** (`left_child` + `IndexLeafCellRef` body).
#[derive(Debug, Clone, Copy)]
pub struct IndexInteriorCellRef<'a> {
    pub left_child: PageId,
    pub payload_len: usize,
    pub local_payload: &'a [u8],
    pub first_overflow: Option<PageId>,
    /// Slice excluding the 4-byte `left_child` prefix (identical layout to an `IndexLeaf` cell!).
    pub leaf_body: &'a [u8],
    pub raw_cell: &'a [u8],
}

impl<'a> IndexInteriorCellRef<'a> {
    pub fn parse(slice: &'a [u8]) -> Result<Self> {
        if slice.len() < 5 {
            return Err(Error::Corrupt("truncated index interior cell".into()));
        }
        let raw_child = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]);
        let left_child = PageId::try_from_u32(raw_child, "index interior left_child")?;
        let leaf_part = IndexLeafCellRef::parse(&slice[4..])?;
        let total_len = 4 + leaf_part.raw_cell.len();

        Ok(Self {
            left_child,
            payload_len: leaf_part.payload_len,
            local_payload: leaf_part.local_payload,
            first_overflow: leaf_part.first_overflow,
            leaf_body: leaf_part.raw_cell,
            raw_cell: &slice[..total_len],
        })
    }

    pub fn read_full_payload(&self, reader: &impl PageReader) -> Result<Bytes> {
        crate::storage::overflow::read_payload(
            reader,
            self.payload_len,
            self.local_payload,
            self.first_overflow,
        )
    }
}

/// Encode a `TableLeaf` (`0x0D`) cell, allocating overflow pages via `tx` if `payload.len() > 4061`.
pub fn encode_table_leaf_cell(
    tx: &mut impl PageWriter,
    rowid: RowId,
    payload: &[u8],
) -> Result<Bytes> {
    let (local_len, first_ovf) =
        crate::storage::overflow::store_overflow_payload(tx, payload, BtreePageType::TableLeaf)?;
    let mut out = BytesMut::with_capacity(18 + local_len + 4);
    put_varint(payload.len() as u64, &mut out);
    put_varint_i64(rowid.get(), &mut out);
    out.put_slice(&payload[..local_len]);
    if let Some(ovf) = first_ovf {
        out.put_u32(ovf.get());
    }
    Ok(out.freeze())
}

/// Encode a `TableInterior` (`0x05`) routing cell (`[left_child: u32 BE][key: varint_i64]`).
pub fn encode_table_interior_cell(left_child: PageId, key: RowId) -> Bytes {
    let mut out = BytesMut::with_capacity(13);
    out.put_u32(left_child.get());
    put_varint_i64(key.get(), &mut out);
    out.freeze()
}

/// Encode an `IndexLeaf` (`0x0A`) cell, allocating overflow pages via `tx` if `payload.len() > 1002`.
pub fn encode_index_leaf_cell(tx: &mut impl PageWriter, payload: &[u8]) -> Result<Bytes> {
    let (local_len, first_ovf) =
        crate::storage::overflow::store_overflow_payload(tx, payload, BtreePageType::IndexLeaf)?;
    let mut out = BytesMut::with_capacity(9 + local_len + 4);
    put_varint(payload.len() as u64, &mut out);
    out.put_slice(&payload[..local_len]);
    if let Some(ovf) = first_ovf {
        out.put_u32(ovf.get());
    }
    Ok(out.freeze())
}

/// Prepend `left_child` onto an already-encoded `IndexLeaf` cell body to form an `IndexInterior` (`0x02`) cell
/// without touching or reallocating its overflow page chain.
pub fn encode_index_interior_cell(left_child: PageId, leaf_cell_body: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(4 + leaf_cell_body.len());
    out.put_u32(left_child.get());
    out.put_slice(leaf_cell_body);
    out.freeze()
}
