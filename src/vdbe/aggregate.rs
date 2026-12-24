use std::cmp::Ordering;

use crate::sql::binder::AggFuncKind;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::types::Value;

/// Stateful streaming accumulator for SQL aggregate functions (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`).
#[derive(Debug, Clone)]
pub enum Accumulator {
    Count {
        count: i64,
        wildcard: bool,
    },
    Sum {
        has_value: bool,
        int_sum: i64,
        real_sum: f64,
        use_real: bool,
    },
    Avg {
        count: i64,
        sum: f64,
    },
    Min {
        current: Option<Value>,
    },
    Max {
        current: Option<Value>,
    },
}

impl Accumulator {
    pub fn new(func: AggFuncKind, wildcard: bool) -> Self {
        match func {
            AggFuncKind::Count => Self::Count { count: 0, wildcard },
            AggFuncKind::Sum => Self::Sum {
                has_value: false,
                int_sum: 0,
                real_sum: 0.0,
                use_real: false,
            },
            AggFuncKind::Avg => Self::Avg { count: 0, sum: 0.0 },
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
            Self::Sum {
                has_value,
                int_sum,
                real_sum,
                use_real,
            } => {
                if value.is_null() {
                    return;
                }
                *has_value = true;
                match value {
                    Value::Integer(i) => {
                        if *use_real {
                            *real_sum += *i as f64;
                        } else if let Some(s) = int_sum.checked_add(*i) {
                            *int_sum = s;
                        } else {
                            *use_real = true;
                            *real_sum = (*int_sum as f64) + (*i as f64);
                        }
                    }
                    Value::Real(f) => {
                        if !*use_real {
                            *use_real = true;
                            *real_sum = *int_sum as f64;
                        }
                        *real_sum += *f;
                    }
                    Value::Text(s) => {
                        let num = crate::sql::affinity::coerce_for_arithmetic(&Value::Text(
                            s.clone(),
                        ));
                        self.step(&num);
                    }
                    _ => {}
                }
            }
            Self::Avg { count, sum } => {
                if value.is_null() {
                    return;
                }
                let f = match value {
                    Value::Integer(i) => *i as f64,
                    Value::Real(f) => *f,
                    other => match crate::sql::affinity::coerce_for_arithmetic(other) {
                        Value::Integer(i) => i as f64,
                        Value::Real(f) => f,
                        _ => 0.0,
                    },
                };
                *count += 1;
                *sum += f;
            }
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

    pub fn finalize(&self) -> Value {
        match self {
            Self::Count { count, .. } => Value::Integer(*count),
            Self::Sum {
                has_value,
                int_sum,
                real_sum,
                use_real,
            } => {
                if !*has_value {
                    Value::Null
                } else if *use_real {
                    Value::from_f64(*real_sum)
                } else {
                    Value::Integer(*int_sum)
                }
            }
            Self::Avg { count, sum } => {
                if *count == 0 {
                    Value::Null
                } else {
                    Value::from_f64(*sum / (*count as f64))
                }
            }
            Self::Min { current } | Self::Max { current } => {
                current.clone().unwrap_or(Value::Null)
            }
        }
    }
}
