use bytes::{BufMut, BytesMut};

use crate::error::{Error, Result};

/// Maximum length in bytes of a SQLite varint.
pub const MAX_VARINT_LEN: usize = 9;

/// Compute the encoded byte length (1..=9) of `v` in SQLite big-endian varint format.
#[inline]
pub const fn varint_len(v: u64) -> usize {
    if v <= 0x7f {
        1
    } else if v <= 0x3fff {
        2
    } else if v <= 0x001f_ffff {
        3
    } else if v <= 0x0fff_ffff {
        4
    } else if v <= 0x07_ffff_ffff {
        5
    } else if v <= 0x03ff_ffff_ffff {
        6
    } else if v <= 0x0001_ffff_ffff_ffff {
        7
    } else if v <= 0x00ff_ffff_ffff_ffff {
        8
    } else {
        9
    }
}

/// Encode `v` using SQLite's 1–9 byte big-endian variable-length integer format.
///
/// Unlike little-endian LEB128, SQLite emits the most-significant bits first, uses bit 7
/// as the continuation flag in bytes 1..=8, and uses **all 8 bits** of byte 9 for data.
pub fn encode_varint(v: u64, out: &mut [u8; MAX_VARINT_LEN]) -> usize {
    if v <= 0x7f {
        out[0] = v as u8;
        return 1;
    }
    if v > 0x00ff_ffff_ffff_ffff {
        out[0] = (((v >> 57) & 0x7f) as u8) | 0x80;
        out[1] = (((v >> 50) & 0x7f) as u8) | 0x80;
        out[2] = (((v >> 43) & 0x7f) as u8) | 0x80;
        out[3] = (((v >> 36) & 0x7f) as u8) | 0x80;
        out[4] = (((v >> 29) & 0x7f) as u8) | 0x80;
        out[5] = (((v >> 22) & 0x7f) as u8) | 0x80;
        out[6] = (((v >> 15) & 0x7f) as u8) | 0x80;
        out[7] = (((v >> 8) & 0x7f) as u8) | 0x80;
        out[8] = (v & 0xff) as u8;
        return 9;
    }

    let mut tmp = [0u8; 8];
    let mut x = v;
    let mut n = 0usize;
    tmp[0] = (x & 0x7f) as u8;
    n += 1;
    x >>= 7;
    while x > 0 {
        tmp[n] = ((x & 0x7f) as u8) | 0x80;
        n += 1;
        x >>= 7;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

#[inline]
pub fn put_varint(v: u64, dst: &mut BytesMut) {
    let mut buf = [0u8; MAX_VARINT_LEN];
    let n = encode_varint(v, &mut buf);
    dst.put_slice(&buf[..n]);
}

#[inline]
pub fn put_varint_i64(v: i64, dst: &mut BytesMut) {
    put_varint(v as u64, dst);
}

/// Decode a SQLite 1–9 byte big-endian varint from `buf`, returning `(value, bytes_consumed)`.
pub fn decode_varint(buf: &[u8]) -> Result<(u64, usize)> {
    if buf.is_empty() {
        return Err(Error::Corrupt("unexpected EOF while decoding varint".into()));
    }
    if buf[0] < 0x80 {
        return Ok((buf[0] as u64, 1));
    }

    let mut acc = 0u64;
    let max_first_eight = buf.len().min(8);
    for (i, &byte) in buf[..max_first_eight].iter().enumerate() {
        acc = (acc << 7) | ((byte & 0x7f) as u64);
        if byte < 0x80 {
            return Ok((acc, i + 1));
        }
    }

    if buf.len() < 9 {
        return Err(Error::Corrupt(
            "truncated varint: continuation bit set without remaining bytes".into(),
        ));
    }
    acc = (acc << 8) | (buf[8] as u64);
    Ok((acc, 9))
}

#[inline]
pub fn decode_varint_i64(buf: &[u8]) -> Result<(i64, usize)> {
    let (u, n) = decode_varint(buf)?;
    Ok((u as i64, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundary_varints_and_negative_rowids() {
        let cases: &[u64] = &[
            0,
            1,
            127,
            128,
            255,
            16_383,
            16_384,
            (1 << 21) - 1,
            1 << 21,
            (1 << 28) - 1,
            1 << 28,
            (1 << 35) - 1,
            1 << 35,
            (1 << 42) - 1,
            1 << 42,
            (1 << 49) - 1,
            1 << 49,
            (1 << 56) - 1,
            1 << 56,
            i64::MAX as u64,
            i64::MIN as u64,
            (-1i64) as u64,
            (-42i64) as u64,
            u64::MAX,
        ];
        for &v in cases {
            let mut buf = [0u8; 9];
            let n = encode_varint(v, &mut buf);
            assert_eq!(n, varint_len(v), "varint_len mismatch for {v:#x}");
            let (decoded, consumed) = decode_varint(&buf[..n]).unwrap();
            assert_eq!(consumed, n);
            assert_eq!(decoded, v, "roundtrip mismatch for {v:#x}");
        }

        // Truncated varint must return Error::Corrupt, never panic
        assert!(matches!(decode_varint(&[]), Err(Error::Corrupt(_))));
        assert!(matches!(decode_varint(&[0x81]), Err(Error::Corrupt(_))));
        assert!(matches!(
            decode_varint(&[0x81; 8]),
            Err(Error::Corrupt(_))
        ));
    }
}
