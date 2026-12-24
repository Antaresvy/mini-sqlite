use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{Error, Result};
use crate::format::serial_type::SerialType;
use crate::format::varint::{decode_varint, put_varint, varint_len};
use crate::types::Value;

/// Encode a slice of SQL `Value`s into a SQLite Record payload.
pub fn encode_record(values: &[Value]) -> Result<Bytes> {
    let mut serial_types = Vec::with_capacity(values.len());
    let mut serial_varints = BytesMut::with_capacity(values.len() * 2);
    let mut body_len = 0usize;

    for val in values {
        let st = SerialType::for_value(val);
        let code = st.to_code()?;
        put_varint(code, &mut serial_varints);
        body_len = body_len
            .checked_add(st.content_len())
            .ok_or_else(|| Error::Execution("record body size overflow".into()))?;
        serial_types.push(st);
    }

    // Header size includes its own varint length; solve fixed point (handles 127->129 boundary).
    let st_bytes_len = serial_varints.len();
    let mut header_size = st_bytes_len + 1;
    while varint_len(header_size as u64) + st_bytes_len != header_size {
        header_size = st_bytes_len + varint_len(header_size as u64);
    }

    let mut out = BytesMut::with_capacity(header_size + body_len);
    put_varint(header_size as u64, &mut out);
    out.extend_from_slice(&serial_varints);

    for (val, st) in values.iter().zip(serial_types) {
        encode_field_body(val, st, &mut out);
    }
    Ok(out.freeze())
}

fn encode_field_body(val: &Value, st: SerialType, out: &mut BytesMut) {
    match (val, st) {
        (_, SerialType::Null | SerialType::ConstZero | SerialType::ConstOne) => {}
        (Value::Integer(i), SerialType::Int8) => out.put_i8(*i as i8),
        (Value::Integer(i), SerialType::Int16) => out.put_i16(*i as i16),
        (Value::Integer(i), SerialType::Int24) => {
            let b = (*i).to_be_bytes();
            out.put_slice(&b[5..8]);
        }
        (Value::Integer(i), SerialType::Int32) => out.put_i32(*i as i32),
        (Value::Integer(i), SerialType::Int48) => {
            let b = (*i).to_be_bytes();
            out.put_slice(&b[2..8]);
        }
        (Value::Integer(i), SerialType::Int64) => out.put_i64(*i),
        (Value::Real(f), SerialType::Float64) => out.put_f64(*f),
        (Value::Text(s), SerialType::Text(_)) => out.put_slice(s.as_bytes()),
        (Value::Blob(b), SerialType::Blob(_)) => out.put_slice(b),
        _ => unreachable!("SerialType::for_value matched every Value variant"),
    }
}

/// Decode a complete SQLite Record payload into `Vec<Value>`.
pub fn decode_record(payload: &[u8]) -> Result<Vec<Value>> {
    if payload.is_empty() {
        return Err(Error::Corrupt("empty record payload".into()));
    }
    let (hdr_size_u64, mut pos) = decode_varint(payload)?;
    let hdr_size = usize::try_from(hdr_size_u64)
        .map_err(|_| Error::Corrupt("record header size overflow".into()))?;
    if hdr_size < pos || hdr_size > payload.len() {
        return Err(Error::Corrupt(format!(
            "invalid record header size {hdr_size} (payload len {})",
            payload.len()
        )));
    }

    let mut serial_types = Vec::new();
    while pos < hdr_size {
        let (code, used) = decode_varint(&payload[pos..hdr_size])?;
        pos += used;
        serial_types.push(SerialType::from_code(code)?);
    }
    if pos != hdr_size {
        return Err(Error::Corrupt("record header varints misaligned".into()));
    }

    let mut body_pos = hdr_size;
    let mut values = Vec::with_capacity(serial_types.len());
    for st in serial_types {
        let len = st.content_len();
        let end = body_pos
            .checked_add(len)
            .ok_or_else(|| Error::Corrupt("record body offset overflow".into()))?;
        if end > payload.len() {
            return Err(Error::Corrupt(format!(
                "truncated record body: need {end} bytes, have {}",
                payload.len()
            )));
        }
        let slice = &payload[body_pos..end];
        body_pos = end;
        values.push(decode_field_body(st, slice)?);
    }

    Ok(values)
}

fn decode_field_body(st: SerialType, slice: &[u8]) -> Result<Value> {
    match st {
        SerialType::Null => Ok(Value::Null),
        SerialType::ConstZero => Ok(Value::Integer(0)),
        SerialType::ConstOne => Ok(Value::Integer(1)),
        SerialType::Int8 => Ok(Value::Integer((slice[0] as i8) as i64)),
        SerialType::Int16 => Ok(Value::Integer(
            i16::from_be_bytes([slice[0], slice[1]]) as i64,
        )),
        SerialType::Int24 => {
            let raw =
                ((slice[0] as u32) << 16) | ((slice[1] as u32) << 8) | (slice[2] as u32);
            // Arithmetic right shift sign-extends bit 23 cleanly across bits 24..31.
            let signed = ((raw << 8) as i32) >> 8;
            Ok(Value::Integer(signed as i64))
        }
        SerialType::Int32 => Ok(Value::Integer(
            i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]) as i64,
        )),
        SerialType::Int48 => {
            let raw = ((slice[0] as u64) << 40)
                | ((slice[1] as u64) << 32)
                | ((slice[2] as u64) << 24)
                | ((slice[3] as u64) << 16)
                | ((slice[4] as u64) << 8)
                | (slice[5] as u64);
            // Arithmetic right shift sign-extends bit 47 cleanly across bits 48..63.
            let signed = ((raw << 16) as i64) >> 16;
            Ok(Value::Integer(signed))
        }
        SerialType::Int64 => Ok(Value::Integer(i64::from_be_bytes(
            slice.try_into().unwrap(),
        ))),
        SerialType::Float64 => {
            let f = f64::from_be_bytes(slice.try_into().unwrap());
            Ok(Value::from_f64(f))
        }
        SerialType::Text(_) => {
            let s = std::str::from_utf8(slice)
                .map_err(|e| Error::Corrupt(format!("invalid UTF-8 in TEXT record field: {e}")))?;
            Ok(Value::Text(s.to_owned()))
        }
        SerialType::Blob(_) => Ok(Value::Blob(Bytes::copy_from_slice(slice))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_serial_types_including_24bit_48bit_and_large_headers() {
        let row = vec![
            Value::Null,
            Value::Integer(0),                     // SerialType 8 (0B)
            Value::Integer(1),                     // SerialType 9 (0B)
            Value::Integer(-1),                    // SerialType 1 (1B)
            Value::Integer(-128),                  // SerialType 1 min
            Value::Integer(127),                   // SerialType 1 max
            Value::Integer(-32_768),               // SerialType 2 min
            Value::Integer(8_388_607),             // SerialType 3 (24-bit max)
            Value::Integer(-8_388_608),            // SerialType 3 (24-bit min)
            Value::Integer(-500_000),              // SerialType 3 negative
            Value::Integer(1_000_000_000),         // SerialType 4 (32-bit)
            Value::Integer((1i64 << 47) - 1),      // SerialType 5 (48-bit max)
            Value::Integer(-(1i64 << 47)),         // SerialType 5 (48-bit min)
            Value::Integer(-9_000_000_000_000),    // SerialType 5 negative
            Value::Integer(i64::MAX),              // SerialType 6 (64-bit max)
            Value::Integer(i64::MIN),              // SerialType 6 (64-bit min)
            Value::from_f64(std::f64::consts::PI), // SerialType 7
            Value::Text("你好，Rust SQLite!".into()),
            Value::Blob(Bytes::from_static(&[0x00, 0xDE, 0xAD, 0xBE, 0xEF])),
        ];

        let encoded = encode_record(&row).unwrap();
        let decoded = decode_record(&encoded).unwrap();
        assert_eq!(decoded.len(), row.len());
        for (a, b) in row.iter().zip(decoded.iter()) {
            assert!(a.bit_identical(b), "mismatch: {a:?} vs {b:?}");
        }

        // Test 130-column record crossing the 127-byte header_size varint boundary!
        let wide: Vec<Value> = (0..130).map(Value::Integer).collect();
        let wide_enc = encode_record(&wide).unwrap();
        let wide_dec = decode_record(&wide_enc).unwrap();
        assert_eq!(wide_dec.len(), 130);
        for (a, b) in wide.iter().zip(wide_dec.iter()) {
            assert!(a.bit_identical(b));
        }

        // Reserved serial type 10 must fail with Corrupt
        assert!(matches!(
            decode_record(&[2, 10]),
            Err(Error::Corrupt(_))
        ));
    }
}
