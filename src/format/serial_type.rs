use crate::error::{Error, Result};
use crate::types::Value;

/// SQLite Record Serial Type (Schema Format 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialType {
    /// Code 0: SQL NULL (0 bytes)
    Null,
    /// Code 1: 8-bit big-endian two's-complement integer (1 byte)
    Int8,
    /// Code 2: 16-bit big-endian two's-complement integer (2 bytes)
    Int16,
    /// Code 3: 24-bit big-endian two's-complement integer (3 bytes)
    Int24,
    /// Code 4: 32-bit big-endian two's-complement integer (4 bytes)
    Int32,
    /// Code 5: 48-bit big-endian two's-complement integer (6 bytes)
    Int48,
    /// Code 6: 64-bit big-endian two's-complement integer (8 bytes)
    Int64,
    /// Code 7: IEEE-754 64-bit big-endian floating point (8 bytes)
    Float64,
    /// Code 8: Integer constant 0 (0 bytes, Schema Format 4)
    ConstZero,
    /// Code 9: Integer constant 1 (0 bytes, Schema Format 4)
    ConstOne,
    /// Code N >= 12 (even): BLOB of `(N - 12) / 2` bytes
    Blob(usize),
    /// Code N >= 13 (odd): UTF-8 TEXT of `(N - 13) / 2` bytes
    Text(usize),
}

impl SerialType {
    pub fn from_code(code: u64) -> Result<Self> {
        match code {
            0 => Ok(Self::Null),
            1 => Ok(Self::Int8),
            2 => Ok(Self::Int16),
            3 => Ok(Self::Int24),
            4 => Ok(Self::Int32),
            5 => Ok(Self::Int48),
            6 => Ok(Self::Int64),
            7 => Ok(Self::Float64),
            8 => Ok(Self::ConstZero),
            9 => Ok(Self::ConstOne),
            10 | 11 => Err(Error::Corrupt(format!(
                "reserved SQLite record serial type {code}"
            ))),
            n => {
                let len_u64 = if n % 2 == 0 {
                    (n - 12) / 2
                } else {
                    (n - 13) / 2
                };
                let len = usize::try_from(len_u64).map_err(|_| {
                    Error::Corrupt(format!("record field length overflow in serial type {n}"))
                })?;
                if n % 2 == 0 {
                    Ok(Self::Blob(len))
                } else {
                    Ok(Self::Text(len))
                }
            }
        }
    }

    pub fn to_code(self) -> Result<u64> {
        match self {
            Self::Null => Ok(0),
            Self::Int8 => Ok(1),
            Self::Int16 => Ok(2),
            Self::Int24 => Ok(3),
            Self::Int32 => Ok(4),
            Self::Int48 => Ok(5),
            Self::Int64 => Ok(6),
            Self::Float64 => Ok(7),
            Self::ConstZero => Ok(8),
            Self::ConstOne => Ok(9),
            Self::Blob(len) => (len as u64)
                .checked_mul(2)
                .and_then(|x| x.checked_add(12))
                .ok_or_else(|| Error::Execution("blob length overflow".into())),
            Self::Text(len) => (len as u64)
                .checked_mul(2)
                .and_then(|x| x.checked_add(13))
                .ok_or_else(|| Error::Execution("text length overflow".into())),
        }
    }

    #[inline]
    pub const fn content_len(self) -> usize {
        match self {
            Self::Null | Self::ConstZero | Self::ConstOne => 0,
            Self::Int8 => 1,
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 => 4,
            Self::Int48 => 6,
            Self::Int64 | Self::Float64 => 8,
            Self::Blob(n) | Self::Text(n) => n,
        }
    }

    /// Choose the most compact SQLite Schema-Format-4 serial type for `value`.
    pub fn for_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(0) => Self::ConstZero,
            Value::Integer(1) => Self::ConstOne,
            Value::Integer(v) => {
                let i = *v;
                if (-128..=127).contains(&i) {
                    Self::Int8
                } else if (-32_768..=32_767).contains(&i) {
                    Self::Int16
                } else if (-8_388_608..=8_388_607).contains(&i) {
                    Self::Int24
                } else if (i32::MIN as i64..=i32::MAX as i64).contains(&i) {
                    Self::Int32
                } else if (-(1i64 << 47)..=(1i64 << 47) - 1).contains(&i) {
                    Self::Int48
                } else {
                    Self::Int64
                }
            }
            Value::Real(f) => {
                if f.is_nan() {
                    Self::Null
                } else {
                    Self::Float64
                }
            }
            Value::Text(s) => Self::Text(s.len()),
            Value::Blob(b) => Self::Blob(b.len()),
        }
    }
}
