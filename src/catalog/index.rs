use crate::types::{PageId, RowId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumnMeta {
    pub col_name: String,
    pub table_col_idx: usize,
    pub order: SortOrder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMeta {
    pub name: String,
    pub table_name: String,
    pub root_page: PageId,
    pub unique: bool,
    pub columns: Vec<IndexColumnMeta>,
    pub sql: String,
    pub schema_rowid: RowId,
}
