use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::sql::affinity::coerce_for_aggregate;
use crate::sql::binder::AggFuncKind;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::types::Value;

/// A shared SUM/AVG numeric state. Keep exact integers until a REAL operand
/// or integer overflow forces an approximate representation. Only SUM
/// reports a pending integer overflow; AVG always uses the approximation.
#[derive(Debug, Clone, Default)]
pub struct NumericSum {
    count: i64,
    int_sum: i64,
    running: f64,
    correction: f64,
    approximate: bool,
    integer_overflow: bool,
}

impl NumericSum {
    // Neumaier compensation preserves small values when opposite large
    // operands cancel. Nonfinite values are handled by IEEE addition.
    fn add_real(&mut self, value: f64) {
        let sum = self.running;
        let total = sum + value;
        if sum.is_finite() && value.is_finite() && total.is_finite() {
            self.correction += if sum.abs() >= value.abs() {
                (sum - total) + value
            } else {
                (value - total) + sum
            };
        }
        self.running = total;
    }

    // Retain all 64 integer bits on promotion: a single cast could lose
    // unit increments before the compensated summation sees them.
    fn add_integer_approx(&mut self, value: i64) {
        let low = value % 16_384;
        self.add_real((value - low) as f64);
        self.add_real(low as f64);
    }

    fn promote(&mut self) {
        if !self.approximate {
            self.approximate = true;
            self.add_integer_approx(self.int_sum);
        }
    }

    fn step(&mut self, value: &Value) {
        if value.is_null() {
            return;
        }
        let value = coerce_for_aggregate(value);
        self.count += 1;
        match value {
            Value::Integer(i) if !self.approximate => {
                if let Some(s) = self.int_sum.checked_add(i) {
                    self.int_sum = s;
                } else {
                    self.integer_overflow = true;
                    self.promote();
                    self.add_integer_approx(i);
                }
            }
            Value::Integer(i) => self.add_integer_approx(i),
            Value::Real(f) => {
                self.promote();
                // SQLite 3.55 keeps the approximation and clears an earlier
                // integer overflow when a later REAL/noninteger input appears.
                self.integer_overflow = false;
                self.add_real(f);
            }
            _ => {}
        }
    }

    fn as_real(&self) -> f64 {
        if !self.approximate {
            self.int_sum as f64
        } else if self.running.is_finite() && !self.correction.is_nan() {
            self.running + self.correction
        } else {
            self.running
        }
    }

    fn sum(&self) -> Result<Value> {
        if self.count == 0 {
            Ok(Value::Null)
        } else if self.integer_overflow {
            Err(Error::Execution("integer overflow".into()))
        } else if self.approximate {
            Ok(Value::from_f64(self.as_real()))
        } else {
            Ok(Value::Integer(self.int_sum))
        }
    }

    fn avg(&self) -> Value {
        if self.count == 0 {
            Value::Null
        } else {
            Value::from_f64(self.as_real() / self.count as f64)
        }
    }
}

/// Stateful streaming accumulator for SQL aggregate functions (COUNT, SUM,
/// AVG, MIN, MAX). Errors such as integer SUM overflow propagate via Result.
#[derive(Debug, Clone)]
pub enum Accumulator {
    Count { count: i64, wildcard: bool },
    Sum(NumericSum),
    Avg(NumericSum),
    Min { current: Option<Value> },
    Max { current: Option<Value> },
}

impl Accumulator {
    pub fn new(func: AggFuncKind, wildcard: bool) -> Self {
        match func {
            AggFuncKind::Count => Self::Count { count: 0, wildcard },
            AggFuncKind::Sum => Self::Sum(NumericSum::default()),
            AggFuncKind::Avg => Self::Avg(NumericSum::default()),
            AggFuncKind::Min => Self::Min { current: None },
            AggFuncKind::Max => Self::Max { current: None },
        }
    }

    pub fn step(&mut self, value: &Value) {
        match self {
            Self::Count { count, wildcard } => {
                if *wildcard || !value.is_null() {
                    *count += 1;
                }
            }
            Self::Sum(state) | Self::Avg(state) => state.step(value),
            Self::Min { current } => {
                if value.is_null() {
                    return;
                }
                match current {
                    None => *current = Some(value.clone()),
                    Some(cur) => {
                        if compare_storage_values(value, cur, Collation::Binary) == Ordering::Less {
                            *current = Some(value.clone());
                        }
                    }
                }
            }
            Self::Max { current } => {
                if value.is_null() {
                    return;
                }
                match current {
                    None => *current = Some(value.clone()),
                    Some(cur) => {
                        if compare_storage_values(value, cur, Collation::Binary)
                            == Ordering::Greater
                        {
                            *current = Some(value.clone());
                        }
                    }
                }
            }
        }
    }

    pub fn finalize(&self) -> Result<Value> {
        match self {
            Self::Count { count, .. } => Ok(Value::Integer(*count)),
            Self::Sum(state) => state.sum(),
            Self::Avg(state) => Ok(state.avg()),
            Self::Min { current } | Self::Max { current } => {
                Ok(current.clone().unwrap_or(Value::Null))
            }
        }
    }
}
