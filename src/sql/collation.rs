use std::cmp::Ordering;

/// Text collation sequence (Level-2 supports SQLite default `BINARY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Collation {
    #[default]
    Binary,
}

impl Collation {
    #[inline]
    pub fn compare_str(self, a: &str, b: &str) -> Ordering {
        match self {
            Self::Binary => a.as_bytes().cmp(b.as_bytes()),
        }
    }
}
