use crate::catalog::TypeAffinity;
use crate::error::{Error, Result};
use crate::sql::affinity::{coerce_for_arithmetic, integer_for_remainder};
use crate::sql::ast::{BinaryOp, UnaryOp};
use crate::sql::binder::BoundExpr;
use crate::sql::collation::Collation;
use crate::sql::comparison::{CmpOp, eval_sql_comparison};
use crate::sql::truth::TruthValue;
use crate::types::{RowId, Value};

/// Row context across all active FROM / JOIN scopes (`None` represents a NULL-padded LEFT JOIN row).
pub type ScopeRows = Vec<Option<(RowId, Vec<Value>)>>;

pub fn eval_expr(expr: &BoundExpr, scopes: &ScopeRows) -> Result<Value> {
    match expr {
        BoundExpr::Literal(v) => Ok(v.clone()),
        BoundExpr::Column(col) => {
            let Some(Some((rowid, values))) = scopes.get(col.scope_idx) else {
                return Ok(Value::Null);
            };
            if col.is_rowid_alias {
                return Ok(Value::Integer(rowid.get()));
            }
            Ok(values.get(col.col_idx).cloned().unwrap_or(Value::Null))
        }
        BoundExpr::Unary { op, expr } => {
            let v = eval_expr(expr, scopes)?;
            match op {
                UnaryOp::Plus => Ok(v),
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    Value::Integer(i) => Ok(i
                        .checked_neg()
                        .map_or_else(|| Value::from_f64(-(i as f64)), Value::Integer)),
                    Value::Real(f) => Ok(Value::from_f64(-f)),
                    other => match coerce_for_arithmetic(&other) {
                        Value::Integer(i) => Ok(i
                            .checked_neg()
                            .map_or_else(|| Value::from_f64(-(i as f64)), Value::Integer)),
                        Value::Real(f) => Ok(Value::from_f64(-f)),
                        _ => Ok(Value::Integer(0)),
                    },
                },
                UnaryOp::Not => Ok(to_truth(&v).not().to_value()),
            }
        }
        BoundExpr::IsNull { expr, negated } => {
            let v = eval_expr(expr, scopes)?;
            let matched = if *negated { !v.is_null() } else { v.is_null() };
            Ok(Value::Integer(if matched { 1 } else { 0 }))
        }
        BoundExpr::Binary { left, op, right } => {
            let l_aff = left.affinity();
            let r_aff = right.affinity();
            let lv = eval_expr(left, scopes)?;
            let rv = eval_expr(right, scopes)?;

            eval_binary_values(*op, lv, l_aff, rv, r_aff)
        }
        BoundExpr::AggCall { .. } => Err(Error::Execution(
            "aggregate call evaluated outside aggregate operator".into(),
        )),
    }
}

/// Shared by ordinary and grouped expressions so comparisons retain the
/// original bound operand affinities instead of treating them as literals.
pub(crate) fn eval_binary_values(
    op: BinaryOp,
    lv: Value,
    l_aff: Option<TypeAffinity>,
    rv: Value,
    r_aff: Option<TypeAffinity>,
) -> Result<Value> {
    match op {
        BinaryOp::And => Ok(to_truth(&lv).and(to_truth(&rv)).to_value()),
        BinaryOp::Or => Ok(to_truth(&lv).or(to_truth(&rv)).to_value()),
        BinaryOp::Eq => {
            Ok(
                eval_sql_comparison(CmpOp::Eq, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Ne => {
            Ok(
                eval_sql_comparison(CmpOp::Ne, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Lt => {
            Ok(
                eval_sql_comparison(CmpOp::Lt, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Le => {
            Ok(
                eval_sql_comparison(CmpOp::Le, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Gt => {
            Ok(
                eval_sql_comparison(CmpOp::Gt, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Ge => {
            Ok(
                eval_sql_comparison(CmpOp::Ge, &lv, l_aff, &rv, r_aff, Collation::Binary)
                    .to_value(),
            )
        }
        BinaryOp::Like => {
            if lv.is_null() || rv.is_null() {
                Ok(Value::Null)
            } else {
                let s = sql_text_bytes(&lv);
                let p = sql_text_bytes(&rv);
                Ok(Value::Integer(i64::from(sql_like_match(
                    like_text(&s)?,
                    like_text(&p)?,
                ))))
            }
        }
        BinaryOp::Concat => {
            if lv.is_null() || rv.is_null() {
                Ok(Value::Null)
            } else {
                // A UTF-8 sequence may straddle the operand boundary.
                let mut bytes = sql_text_bytes(&lv).into_owned();
                bytes.extend_from_slice(&sql_text_bytes(&rv));
                String::from_utf8(bytes).map(Value::Text).map_err(|_| {
                    Error::UnsupportedFeature("non-UTF-8 TEXT from concatenation".into())
                })
            }
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            eval_arithmetic(op, &lv, &rv)
        }
    }
}

pub fn eval_predicate(expr: &BoundExpr, scopes: &ScopeRows) -> Result<bool> {
    let v = eval_expr(expr, scopes)?;
    Ok(to_truth(&v).is_true())
}

pub fn to_truth(v: &Value) -> TruthValue {
    match v {
        Value::Null => TruthValue::Unknown,
        Value::Integer(i) => TruthValue::from_bool(*i != 0),
        Value::Real(f) => TruthValue::from_bool(*f != 0.0),
        Value::Text(s) => match coerce_for_arithmetic(&Value::Text(s.clone())) {
            Value::Integer(i) => TruthValue::from_bool(i != 0),
            Value::Real(f) => TruthValue::from_bool(f != 0.0),
            _ => TruthValue::False,
        },
        Value::Blob(_) => match coerce_for_arithmetic(v) {
            Value::Integer(i) => TruthValue::from_bool(i != 0),
            Value::Real(f) => TruthValue::from_bool(f != 0.0),
            _ => TruthValue::False,
        },
    }
}

fn eval_arithmetic(op: BinaryOp, lhs: &Value, rhs: &Value) -> Result<Value> {
    let lv = coerce_for_arithmetic(lhs);
    let rv = coerce_for_arithmetic(rhs);
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    if op == BinaryOp::Mod {
        let a = integer_for_remainder(lhs);
        let b = integer_for_remainder(rhs);
        if b == 0 {
            return Ok(Value::Null);
        }
        // i64::MIN % -1 is mathematically zero; Rust checked_rem returns
        // None for this one overflowing quotient. Do not panic.
        let rem = a.checked_rem(b).unwrap_or(0);
        return if matches!((&lv, &rv), (Value::Integer(_), Value::Integer(_))) {
            Ok(Value::Integer(rem))
        } else {
            Ok(Value::from_f64(rem as f64))
        };
    }
    match (lv, rv) {
        (Value::Integer(a), Value::Integer(b)) => match op {
            BinaryOp::Add => Ok(a
                .checked_add(b)
                .map_or_else(|| Value::from_f64((a as f64) + (b as f64)), Value::Integer)),
            BinaryOp::Sub => Ok(a
                .checked_sub(b)
                .map_or_else(|| Value::from_f64((a as f64) - (b as f64)), Value::Integer)),
            BinaryOp::Mul => Ok(a
                .checked_mul(b)
                .map_or_else(|| Value::from_f64((a as f64) * (b as f64)), Value::Integer)),
            BinaryOp::Div => {
                if b == 0 {
                    Ok(Value::Null)
                } else {
                    Ok(a.checked_div(b)
                        .map_or_else(|| Value::from_f64((a as f64) / (b as f64)), Value::Integer))
                }
            }
            _ => unreachable!(),
        },
        (a, b) => {
            let fa = match a {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                _ => 0.0,
            };
            let fb = match b {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                _ => 0.0,
            };
            match op {
                BinaryOp::Add => Ok(Value::from_f64(fa + fb)),
                BinaryOp::Sub => Ok(Value::from_f64(fa - fb)),
                BinaryOp::Mul => Ok(Value::from_f64(fa * fb)),
                BinaryOp::Div => {
                    if fb == 0.0 {
                        Ok(Value::Null)
                    } else {
                        Ok(Value::from_f64(fa / fb))
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

/// SQL text operators consume raw BLOB bytes. The CLI's X'...' spelling
/// is only for displaying a value, never for evaluating it.
fn sql_text_bytes(value: &Value) -> std::borrow::Cow<'_, [u8]> {
    match value {
        Value::Blob(bytes) => bytes.as_ref().into(),
        Value::Text(s) => s.as_bytes().into(),
        _ => value.format_sqlite_text().into_bytes().into(),
    }
}

fn like_text(bytes: &[u8]) -> Result<&str> {
    // SQLite's LIKE matcher stops at the first NUL on either side.
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
        .map_err(|_| Error::UnsupportedFeature("non-UTF-8 LIKE operand".into()))
}

/// Case-insensitive ASCII `LIKE` pattern matcher supporting `%` and `_`.
fn sql_like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '%' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

pub fn column_affinity_helper(aff: TypeAffinity) -> Option<TypeAffinity> {
    Some(aff)
}
