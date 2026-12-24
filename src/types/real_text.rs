//! Rust implementation of the SQLite 3.55 REAL-to-TEXT conversion.
//! Compare sqlite3FpDecode in src/util.c and the generic format in src/printf.c.
//! The same bytes reach both the CLI and TEXT indexes, so shortest-round-trip
//! formatting alone is insufficient (for example, try 1.0 / 3).

// Each entry represents 10^p as a normalized 64-bit mantissa times 2^(q-63).
// Generate the table at compile time. Keeping 60 guard bits when multiplying
// and dividing by ten avoids a second rounding through binary64.
const LIMIT: usize = 341; // 17 - floor(log10(2^-1074))
const fn powers() -> [(u64, i32); 2 * LIMIT + 1] {
    let mut table = [(0, 0); 2 * LIMIT + 1];
    let unit = 1u128 << 123;
    let (mut up, mut down) = (unit, unit);
    let (mut hi, mut lo) = (0, 0);
    let mut i = 0;
    while i <= LIMIT {
        table[LIMIT + i] = ((up >> 60) as u64, hi);
        table[LIMIT - i] = ((down >> 60) as u64, lo);
        up *= 10;
        while up >= unit * 2 {
            up >>= 1;
            hi += 1;
        }
        down = (down << 4) / 10;
        lo -= 4;
        if down >= unit * 2 {
            down >>= 1;
            lo += 1;
        }
        i += 1;
    }
    table
}
static POWERS: [(u64, i32); 2 * LIMIT + 1] = powers();

/// Scale into 18 or 19 decimal digits, including SQLite's guard digit.
fn decimal_parts(x: f64) -> (u64, i32) {
    let bits = x.to_bits();
    let biased = (bits >> 52) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mantissa, exponent) = if biased == 0 {
        let top = fraction.ilog2();
        (fraction << (63 - top), top as i32 - 1074)
    } else {
        ((fraction << 11) | (1 << 63), biased - 1023)
    };
    let scale = 17 - (f64::from(exponent) * std::f64::consts::LOG10_2).floor() as i32;
    let (factor, q) = POWERS[(scale + LIMIT as i32) as usize];
    let product = u128::from(mantissa) * u128::from(factor);
    let shift = 126 - exponent - q;
    (((product + (1 << (shift - 1))) >> shift) as u64, -scale)
}

/// SQLite shortens particular runs of nines or zeros only if the shorter
/// decimal recovers the original value. Other inputs keep 17 significant digits.
fn rounded_digits(x: f64) -> (String, i32) {
    let (n, e) = decimal_parts(x);
    let len = n.ilog10() + 1;
    let mut exp = e + len as i32 - 1;
    let prefix = |count| n / 10u64.pow(len - count);
    let candidate = if prefix(16) % 100 == 99 {
        Some((prefix(14) + 1, 14))
    } else if e >= 0 || prefix(16) % 1000 == 0 {
        Some((prefix(13), 13))
    } else {
        None
    };
    let (rounded, places) = candidate
        .filter(|(d, k)| format!("{d}e{}", exp + 1 - k).parse::<f64>() == Ok(x))
        .unwrap_or_else(|| ((prefix(18) + 5) / 10, 17));
    let digits = rounded.to_string();
    exp += digits.len() as i32 - places;
    (digits.trim_end_matches('0').to_owned(), exp)
}

pub(super) fn format_real(value: f64) -> String {
    if value == 0.0 {
        return "0.0".into();
    }
    if value.is_nan() {
        return "NULL".into();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value.is_infinite() {
        return format!("{sign}Inf");
    }
    let (digits, exp) = rounded_digits(value.abs());
    if !(-4..17).contains(&exp) {
        let (head, tail) = digits.split_at(1);
        let tail = if tail.is_empty() { "0" } else { tail };
        format!("{sign}{head}.{tail}e{exp:+03}")
    } else if exp < 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-1 - exp) as usize))
    } else {
        let point = (exp + 1) as usize;
        if point >= digits.len() {
            format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()))
        } else {
            format!("{sign}{}.{}", &digits[..point], &digits[point..])
        }
    }
}
