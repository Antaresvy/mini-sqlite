use crate::catalog::TypeAffinity;
use crate::types::Value;

/// Apply SQLite column/comparison type affinity to `val` without silent lossy corruption.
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
    if !f.is_finite() || f.fract() != 0.0 {
        return None;
    }
    // Check exact `i64` bounds `[-2^63, 2^63)` (`2^63_f64 == 9223372036854775808.0` overflows i64!)
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f) {
        Some(Value::Integer(f as i64))
    } else {
        None
    }
}

/// Parse a well-formed SQLite numeric string (trimmed ASCII integer or float) into `Integer` or `Real`.
pub fn parse_numeric_text(s: &str) -> Option<Value> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Some(Value::Integer(i));
    }
    // Reject strings like "inf", "nan", or trailing garbage that Rust's f64 parser accepts.
    if trimmed
        .bytes()
        .any(|b| matches!(b.to_ascii_lowercase(), b'i' | b'n'))
    {
        return None;
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && f.is_finite()
    {
        return real_to_exact_int_if_whole(f).or_else(|| Some(Value::from_f64(f)));
    }
    None
}

/// Coerce `Value` to SQLite numeric arithmetic operand (`0` if non-numeric text/blob, `Null` stays `Null`).
pub fn coerce_for_arithmetic(val: &Value) -> Value {
    match val {
        Value::Null => Value::Null,
        Value::Integer(_) | Value::Real(_) => val.clone(),
        Value::Text(s) => parse_numeric_text_prefix(s),
        Value::Blob(b) => match std::str::from_utf8(b) {
            Ok(s) => parse_numeric_text_prefix(s),
            Err(_) => Value::Integer(0),
        },
    }
}

fn parse_numeric_text_prefix(s: &str) -> Value {
    if let Some(v) = parse_numeric_text(s) {
        return v;
    }
    let trimmed = s.trim_start();
    let mut end = 0usize;
    let bytes = trimmed.as_bytes();
    if end < bytes.len() && matches!(bytes[end], b'+' | b'-') {
        end += 1;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while end < bytes.len() {
        if bytes[end].is_ascii_digit() {
            saw_digit = true;
            end += 1;
        } else if bytes[end] == b'.' && !saw_dot {
            saw_dot = true;
            end += 1;
        } else {
            break;
        }
    }
    if saw_digit {
        let prefix = &trimmed[..end];
        if !saw_dot
            && let Ok(i) = prefix.parse::<i64>()
        {
            return Value::Integer(i);
        }
        if let Ok(f) = prefix.parse::<f64>() {
            return Value::from_f64(f);
        }
    }
    Value::Integer(0)
}
