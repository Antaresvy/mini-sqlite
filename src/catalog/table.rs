/// SQLite 3 column type affinity (`https://www.sqlite.org/datatype3.html#type_affinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeAffinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

impl TypeAffinity {
    /// Determine column affinity from declared SQL type string per SQLite's exact 5-step rule.
    pub fn from_declared_type(declared: &str) -> Self {
        let trimmed = declared.trim();
        if trimmed.is_empty() {
            return Self::Blob;
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.contains("INT") {
            Self::Integer
        } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
            Self::Text
        } else if upper.contains("BLOB") {
            Self::Blob
        } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
            Self::Real
        } else {
            Self::Numeric
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub declared_type: String,
    pub affinity: TypeAffinity,
    pub not_null: bool,
    pub primary_key: bool,
    /// True ONLY for exact `INTEGER PRIMARY KEY` (not `INT PRIMARY KEY` or composite PK).
    pub is_rowid_alias: bool,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMeta {
    pub name: String,
    pub root_page: crate::types::PageId,
    pub sql: String,
    pub columns: Vec<ColumnMeta>,
    /// Index of the column that aliases B-Tree `rowid` (`INTEGER PRIMARY KEY`), if any.
    pub rowid_alias_col: Option<usize>,
    /// Physical `rowid` inside `sqlite_schema` for DDL `DROP TABLE` updates.
    pub schema_rowid: crate::types::RowId,
}

impl TableMeta {
    pub fn find_column(&self, col_name: &str) -> Option<(usize, &ColumnMeta)> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name.eq_ignore_ascii_case(col_name))
    }
}
