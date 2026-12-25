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
pub mod balance;
pub use balance::{TableSplitResult, init_empty_table_root, table_btree_insert};
pub use balance::{free_table_btree, table_btree_delete};
pub use cell::{
    encode_index_interior_cell, encode_index_leaf_cell, encode_table_interior_cell,
    encode_table_leaf_cell,
};
