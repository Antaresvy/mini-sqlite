use crate::catalog::TypeAffinity;
use crate::types::Value;

/// Preparing a comparison or index probe is distinct from storing a value.
/// Keep numeric operands in their original class, including integers beyond
/// 2^53. Converting those to REAL here would defeat the exact comparator.
pub fn comparison_key(val: &Value, affinity: TypeAffinity) -> Value {
    match affinity {
        TypeAffinity::Real | TypeAffinity::Integer | TypeAffinity::Numeric => match val {
            Value::Text(s) => parse_numeric_text(s).unwrap_or_else(|| val.clone()),
            _ => val.clone(),
        },
        _ => apply_affinity(val, affinity),
    }
}

/// Apply the destination column's storage affinity to a newly written value.
///
/// Reference: `https://www.sqlite.org/datatype3.html#type_affinity`
pub fn apply_affinity(val: &Value, affinity: TypeAffinity) -> Value {
    match affinity {
        TypeAffinity::Blob => val.clone(),

        TypeAffinity::Text => match val {
            Value::Null | Value::Text(_) | Value::Blob(_) => val.clone(),
            Value::Integer(i) => Value::Text(i.to_string()),
            Value::Real(_) => Value::Text(val.format_sqlite_text()),
        },

        TypeAffinity::Numeric | TypeAffinity::Integer => match val {
            Value::Integer(_) | Value::Null | Value::Blob(_) => val.clone(),
            // An already numeric REAL can be stored as the minimum i64.
            // Text-to-numeric affinity below uses a different SQLite path:
            // a decimal/exponent string at this boundary remains REAL.
            Value::Real(f) if *f == i64::MIN as f64 => Value::Integer(i64::MIN),
            Value::Real(f) => real_to_exact_int_if_whole(*f).unwrap_or_else(|| Value::from_f64(*f)),
            Value::Text(s) => parse_numeric_text(s).unwrap_or_else(|| val.clone()),
        },

        TypeAffinity::Real => match val {
            Value::Null | Value::Blob(_) | Value::Real(_) => val.clone(),
            Value::Integer(i) => Value::from_f64(*i as f64),
            Value::Text(s) => match parse_numeric_text(s) {
                Some(Value::Integer(i)) => Value::from_f64(i as f64),
                Some(Value::Real(f)) => Value::from_f64(f),
                _ => val.clone(),
            },
        },
    }
}

fn real_to_exact_int_if_whole(f: f64) -> Option<Value> {
    // SQLite preserves negative-zero REALs, including text underflow, as
    // REAL rather than replacing them with INTEGER 0.
    if !f.is_finite() || f.fract() != 0.0 || (f == 0.0 && f.is_sign_negative()) {
        return None;
    }
    // SQLite's text-to-numeric conversion excludes both endpoints. The
    // storage-affinity caller handles the exact -2^63 REAL separately.
    if f > -9_223_372_036_854_775_808.0 && f < 9_223_372_036_854_775_808.0 {
        Some(Value::Integer(f as i64))
    } else {
        None
    }
}

/// SQLite numeric affinity uses the entire numeric string; arithmetic and
/// aggregates instead have different coercion rules (see below).
pub fn parse_numeric_text(s: &str) -> Option<Value> {
    let bytes = trim_sql_space(s.as_bytes());
    let (number, real_syntax) = scan_numeric_prefix(bytes)?;
    if number.len() != bytes.len() {
        return None;
    }
    match parse_number(number, real_syntax) {
        Value::Real(f) => real_to_exact_int_if_whole(f).or(Some(Value::Real(f))),
        val => Some(val),
    }
}

/// Arithmetic preserves REAL syntax even for whole-looking values such as
/// "5.0" and "5e0", accepts an ASCII numeric prefix, and maps nonnumeric
/// strings to INTEGER 0. It does not apply column affinity.
pub fn coerce_for_arithmetic(val: &Value) -> Value {
    match val {
        Value::Null => Value::Null,
        Value::Integer(_) | Value::Real(_) => val.clone(),
        Value::Text(s) => arithmetic_bytes(s.as_bytes()),
        Value::Blob(b) => arithmetic_bytes(b.as_ref()),
    }
}

/// SUM's numeric_type test accepts a full integer string as INTEGER,
/// but nonnumeric/partial strings and blobs enter its floating path.
/// AVG uses the same numeric interpretation, independently of integer overflow.
pub fn coerce_for_aggregate(val: &Value) -> Value {
    match val {
        Value::Text(s) => {
            let bytes = trim_sql_space(s.as_bytes());
            if let Some((number, false)) = scan_numeric_prefix(bytes)
                && number.len() == bytes.len()
                && let Value::Integer(i) = parse_number(number, false)
            {
                return Value::Integer(i);
            }
            Value::Real(numeric_f64(&arithmetic_bytes(bytes)))
        }
        Value::Blob(b) => Value::Real(numeric_f64(&arithmetic_bytes(b.as_ref()))),
        other => other.clone(),
    }
}

/// SQLite's '%' takes an integer value from the original operand, not
/// the rounded REAL produced by arithmetic coercion. TEXT/BLOB integer
/// conversion stops at the first non-digit (including a decimal/exponent).
pub fn integer_for_remainder(val: &Value) -> i64 {
    match val {
        Value::Null => 0, // caller propagates NULL before conversion
        Value::Integer(i) => *i,
        Value::Real(f) => *f as i64, // truncates toward zero and saturates at i64 bounds
        Value::Text(s) => integer_prefix(s.as_bytes()),
        Value::Blob(b) => integer_prefix(b.as_ref()),
    }
}

fn numeric_f64(val: &Value) -> f64 {
    match val {
        Value::Integer(i) => *i as f64,
        Value::Real(f) => *f,
        _ => 0.0,
    }
}

fn is_sql_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

fn trim_sql_space(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|&b| !is_sql_space(b)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&b| !is_sql_space(b))
        .map_or(start, |i| i + 1);
    &s[start..end]
}

/// Scan decimal integer, REAL with dot, or scientific notation. Invalid
/// exponent suffixes are not consumed, preserving the preceding numeric prefix.
fn scan_numeric_prefix(bytes: &[u8]) -> Option<(&[u8], bool)> {
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let begin = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut saw_digit = i > begin;
    let mut real_syntax = false;
    if bytes.get(i) == Some(&b'.') {
        real_syntax = true;
        i += 1;
        let start_frac = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        saw_digit |= i > start_frac;
    }
    if !saw_digit {
        return None;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut end = i + 1;
        if matches!(bytes.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        let exp_start = end;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end > exp_start {
            real_syntax = true;
            i = end;
        }
    }
    Some((&bytes[..i], real_syntax))
}

fn parse_number(bytes: &[u8], real_syntax: bool) -> Value {
    // Scanner accepts ASCII only, so even BLOBs with invalid UTF-8 suffixes
    // can have a valid numeric prefix.
    let s = std::str::from_utf8(bytes).expect("decimal scanner emits ASCII");
    if !real_syntax && let Ok(i) = s.parse::<i64>() {
        return Value::Integer(i);
    }
    match s.parse::<f64>() {
        Ok(f) => Value::from_f64(f),
        Err(_) => Value::Integer(0),
    }
}

fn arithmetic_bytes(bytes: &[u8]) -> Value {
    let bytes = trim_sql_space(bytes);
    scan_numeric_prefix(bytes).map_or(Value::Integer(0), |(prefix, real)| {
        parse_number(prefix, real)
    })
}

fn integer_prefix(bytes: &[u8]) -> i64 {
    let bytes = trim_sql_space(bytes);
    let negative = bytes.first() == Some(&b'-');
    let start = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let limit = i64::MAX as u64 + u64::from(negative);
    let mut n = 0u64;
    for &b in &bytes[start..] {
        if !b.is_ascii_digit() {
            break;
        }
        n = n
            .saturating_mul(10)
            .saturating_add(u64::from(b - b'0'))
            .min(limit);
    }
    if negative {
        if n == i64::MAX as u64 + 1 {
            i64::MIN
        } else {
            -(n as i64)
        }
    } else {
        n as i64
    }
}
