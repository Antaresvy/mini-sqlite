pub mod cell;
pub mod cursor;
pub mod page;
pub mod table;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtreeKind {
    Table,
    Index,
}
pub use cell::{IndexInteriorCellRef, IndexLeafCellRef, TableInteriorCellRef, TableLeafCellRef};
pub use cursor::TableBtreeCursor;
pub use table::{max_table_rowid, scan_table_all, seek_table_rowid, table_tree_height};
