use std::cmp::Ordering;

use crate::catalog::{SortOrder, TypeAffinity};
use crate::sql::affinity::comparison_key;
use crate::sql::collation::Collation;
use crate::sql::truth::TruthValue;
use crate::types::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Lossless comparison between signed 64-bit integer `i` and IEEE-754 `f64` `f`.
///
/// Crucially avoids `i as f64`, which loses precision for `|i| > 2^53`
/// (e.g. `9007199254740993_i64` vs `9007199254740992.0_f64` MUST return `Ordering::Greater`!).
pub fn cmp_int_real(i: i64, f: f64) -> Ordering {
    if f.is_nan() {
        // Note: NaN is normalized to Value::Null on Value construction; if ever passed raw, treat < Integer.
        return Ordering::Greater;
    }
    if f < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    if f >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }

    // Now `-2^63 <= f < 2^63`. `f.trunc()` is an exact mathematical integer representable in `i128`!
    let trunc_i = f.trunc() as i128;
    let lhs_i = i as i128;
    match lhs_i.cmp(&trunc_i) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            let fract = f - f.trunc();
            if fract > 0.0 {
                Ordering::Less
            } else if fract < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}

/// Total storage-class ordering required by SQLite B-Tree index keys, `ORDER BY`, and `GROUP BY`:
/// `NULL < Numeric (exact Integer/Real mixed order) < Text (Collation) < Blob`.
pub fn compare_storage_values(lhs: &Value, rhs: &Value, collation: Collation) -> Ordering {
    // A public Value::Real may contain raw NaN even though normal constructors
    // normalize it. Treat it as NULL, keeping the comparator transitive.
    let lhs = if matches!(lhs, Value::Real(f) if f.is_nan()) {
        &Value::Null
    } else {
        lhs
    };
    let rhs = if matches!(rhs, Value::Real(f) if f.is_nan()) {
        &Value::Null
    } else {
        rhs
    };
    match (lhs, rhs) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,

        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Real(a), Value::Real(b)) => a.partial_cmp(b).expect("NaN normalized above"),
        (Value::Integer(i), Value::Real(f)) => cmp_int_real(*i, *f),
        (Value::Real(f), Value::Integer(i)) => cmp_int_real(*i, *f).reverse(),

        (Value::Integer(_) | Value::Real(_), Value::Text(_) | Value::Blob(_)) => Ordering::Less,
        (Value::Text(_) | Value::Blob(_), Value::Integer(_) | Value::Real(_)) => Ordering::Greater,

        (Value::Text(a), Value::Text(b)) => collation.compare_str(a, b),
        (Value::Text(_), Value::Blob(_)) => Ordering::Less,
        (Value::Blob(_), Value::Text(_)) => Ordering::Greater,

        (Value::Blob(a), Value::Blob(b)) => a.as_ref().cmp(b.as_ref()),
    }
}

/// Evaluate a SQL comparison expression (`=`, `!=`, `<`, `<=`, `>`, `>=`) under SQLite's
/// three-valued NULL semantics and operand affinity coercion rules.
pub fn eval_sql_comparison(
    op: CmpOp,
    lhs: &Value,
    lhs_affinity: Option<TypeAffinity>,
    rhs: &Value,
    rhs_affinity: Option<TypeAffinity>,
    collation: Collation,
) -> TruthValue {
    if lhs.is_null()
        || rhs.is_null()
        || matches!(lhs, Value::Real(f) if f.is_nan())
        || matches!(rhs, Value::Real(f) if f.is_nan())
    {
        return TruthValue::Unknown;
    }

    let (coerced_l, coerced_r) = apply_comparison_affinities(lhs, lhs_affinity, rhs, rhs_affinity);
    let ord = compare_storage_values(&coerced_l, &coerced_r, collation);

    let matched = match op {
        CmpOp::Eq => ord == Ordering::Equal,
        CmpOp::Ne => ord != Ordering::Equal,
        CmpOp::Lt => ord == Ordering::Less,
        CmpOp::Le => ord != Ordering::Greater,
        CmpOp::Gt => ord == Ordering::Greater,
        CmpOp::Ge => ord != Ordering::Less,
    };
    TruthValue::from_bool(matched)
}

/// SQLite comparison affinity rule (`https://www.sqlite.org/datatype3.html#comparison_expressions`):
/// - If one operand has INTEGER/REAL/NUMERIC affinity and the other has TEXT/BLOB/NONE affinity,
///   numeric affinity is applied to the other operand.
/// - Else if one operand has TEXT affinity and the other has NONE affinity,
///   TEXT affinity is applied to the NONE operand.
/// - Otherwise no affinity conversion occurs.
fn apply_comparison_affinities(
    lhs: &Value,
    lhs_aff: Option<TypeAffinity>,
    rhs: &Value,
    rhs_aff: Option<TypeAffinity>,
) -> (Value, Value) {
    let is_num = |a: Option<TypeAffinity>| {
        matches!(
            a,
            Some(TypeAffinity::Integer | TypeAffinity::Real | TypeAffinity::Numeric)
        )
    };
    let is_non_num =
        |a: Option<TypeAffinity>| matches!(a, None | Some(TypeAffinity::Text | TypeAffinity::Blob));

    if is_num(lhs_aff) && is_non_num(rhs_aff) {
        return (lhs.clone(), comparison_key(rhs, lhs_aff.unwrap()));
    }
    if is_num(rhs_aff) && is_non_num(lhs_aff) {
        return (comparison_key(lhs, rhs_aff.unwrap()), rhs.clone());
    }
    if lhs_aff == Some(TypeAffinity::Text) && rhs_aff.is_none() {
        return (lhs.clone(), comparison_key(rhs, TypeAffinity::Text));
    }
    if rhs_aff == Some(TypeAffinity::Text) && lhs_aff.is_none() {
        return (comparison_key(lhs, TypeAffinity::Text), rhs.clone());
    }
    (lhs.clone(), rhs.clone())
}

/// Compare two composite index key slices (`[col_0, ..., col_{k-1}, rowid]`),
/// honoring per-column `ASC` / `DESC` sort directions (`orders` applies to leading columns;
/// trailing `rowid` tie-breaker defaults to `ASC`).
pub fn compare_index_key_slices(
    lhs: &[Value],
    rhs: &[Value],
    orders: &[SortOrder],
    collation: Collation,
) -> Ordering {
    let common = lhs.len().min(rhs.len());
    for i in 0..common {
        let mut ord = compare_storage_values(&lhs[i], &rhs[i], collation);
        if orders.get(i) == Some(&SortOrder::Desc) {
            ord = ord.reverse();
        }
        if ord != Ordering::Equal {
            return ord;
        }
    }
    lhs.len().cmp(&rhs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_review_cases_sql_comparisons_and_2_pow_53_precision() {
        // 1. NULL = NULL -> Unknown (SQL NULL)
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Null,
                None,
                &Value::Null,
                None,
                Collation::Binary
            ),
            TruthValue::Unknown
        );

        // 2. 1 = 1.0 -> True
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(1),
                None,
                &Value::Real(1.0),
                None,
                Collation::Binary
            ),
            TruthValue::True
        );

        // 3. Literal 1 = '1' (no affinity) -> False
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(1),
                None,
                &Value::Text("1".into()),
                None,
                Collation::Binary
            ),
            TruthValue::False
        );

        // 4. Column `v INTEGER` with value 1: `v = '1'` -> True!
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(1),
                Some(TypeAffinity::Integer),
                &Value::Text("1".into()),
                None,
                Collation::Binary
            ),
            TruthValue::True
        );

        // 5. Precision test: 9007199254740993 = 9007199254740992.0 -> False!
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(9_007_199_254_740_993),
                None,
                &Value::Real(9_007_199_254_740_992.0),
                None,
                Collation::Binary
            ),
            TruthValue::False
        );
        assert_eq!(
            cmp_int_real(i64::MAX, i64::MAX as f64),
            Ordering::Less,
            "i64::MAX as f64 rounds up to 2^63, so i64::MAX < (i64::MAX as f64)"
        );
    }
}
