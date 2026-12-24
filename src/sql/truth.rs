/// Kleene three-valued logic (`TRUE`, `FALSE`, `UNKNOWN`) for SQL `NULL` predicate evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruthValue {
    True,
    False,
    Unknown,
}

impl TruthValue {
    #[inline]
    pub const fn from_bool(b: bool) -> Self {
        if b { Self::True } else { Self::False }
    }

    /// `WHERE`, `JOIN ON`, and `HAVING` retain a row if and only if the predicate evaluates to `True`.
    #[inline]
    pub const fn is_true(self) -> bool {
        matches!(self, Self::True)
    }

    #[inline]
    pub const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    #[inline]
    pub const fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    #[inline]
    pub const fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }

    /// Convert SQL predicate result into SQLite scalar expression value (`1`, `0`, or `NULL`).
    #[inline]
    pub const fn to_value(self) -> crate::types::Value {
        match self {
            Self::True => crate::types::Value::Integer(1),
            Self::False => crate::types::Value::Integer(0),
            Self::Unknown => crate::types::Value::Null,
        }
    }
}
