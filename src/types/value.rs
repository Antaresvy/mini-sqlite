use std::fmt;

use bytes::Bytes;

/// SQLite fundamental storage classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

/// Dynamic runtime value matching SQLite's five storage classes.
///
/// Note: SQL comparison semantics (three-valued NULL logic, column type affinity,
/// and exact `i64` vs `f64` cross-type ordering) are intentionally NOT implemented via
/// Rust's `PartialEq` or `Ord` traits; see `crate::sql::comparison`.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Bytes),
}

impl Value {
    /// Construct a `Value::Real`, normalizing `NaN` to `Value::Null` per SQLite rules.
    #[inline]
    pub fn from_f64(v: f64) -> Self {
        if v.is_nan() {
            Self::Null
        } else if v == 0.0 {
            // Normalize -0.0 to +0.0 for deterministic binary encoding & hashing.
            Self::Real(0.0)
        } else {
            Self::Real(v)
        }
    }

    #[inline]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Integer(_) => DataType::Integer,
            Self::Real(_) => DataType::Real,
            Self::Text(_) => DataType::Text,
            Self::Blob(_) => DataType::Blob,
        }
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Exact structural representation check used only by unit tests / physical codecs
    /// (for instance, verifying `Null` vs `Null` round-trips in `Record` decoding).
    pub fn bit_identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Real(a), Self::Real(b)) => a.to_bits() == b.to_bits(),
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Blob(a), Self::Blob(b)) => a == b,
            _ => false,
        }
    }

    /// Format value in `sqlite3 -list -nullvalue NULL` compatible text representation.
    pub fn format_sqlite_text(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
            Self::Text(s) => s.clone(),
            Self::Blob(b) => {
                let mut out = String::with_capacity(b.len() * 2 + 3);
                out.push_str("X'");
                for byte in b.iter() {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "{byte:02X}");
                }
                out.push('\'');
                out
            }
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_sqlite_text())
    }
}
