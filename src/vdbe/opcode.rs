use std::fmt;

use crate::types::{PageId, Value};

/// Register-based bytecode instructions inspired by SQLite's VDBE.
///
/// The instruction set is intentionally sized by clarity and single responsibility
/// rather than forcing an arbitrary cap (cf. Superpowers audit note #9).
#[derive(Debug, Clone)]
pub enum Opcode {
    Init { jump_to: usize },
    Halt,
    Transaction { write: bool },
    OpenRead { cursor: usize, root_page: PageId },
    OpenWrite { cursor: usize, root_page: PageId },
    OpenEphemeral { cursor: usize },
    Close { cursor: usize },
    Rewind { cursor: usize, jump_if_empty: usize },
    Next { cursor: usize, jump_to: usize },
    SeekRowid { cursor: usize, rowid_reg: usize, jump_if_missing: usize },
    SeekGE { cursor: usize, rowid_reg: usize, jump_if_eof: usize },
    IdxSeek { cursor: usize, key_reg: usize, jump_if_missing: usize },
    IdxRowid { cursor: usize, dest_reg: usize },
    NullRow { cursor: usize },
    Rowid { cursor: usize, dest_reg: usize },
    Column { cursor: usize, col_idx: usize, dest_reg: usize },
    LoadConst { dest_reg: usize, value: Value },
    Copy { src_reg: usize, dest_reg: usize },
    MakeRecord { start_reg: usize, count: usize, dest_reg: usize },
    Insert { cursor: usize, rowid_reg: usize, record_reg: usize },
    Delete { cursor: usize, rowid_reg: usize },
    ResultRow { start_reg: usize, count: usize },
    Goto { target: usize },
    IfZero { reg: usize, target: usize },
    IfNull { reg: usize, target: usize },
    SorterOpen { sorter: usize, key_count: usize },
    SorterInsert { sorter: usize, start_reg: usize, count: usize },
    SorterSort { sorter: usize, jump_if_empty: usize },
    SorterNext { sorter: usize, jump_to: usize },
    AggStep { agg: usize, arg_reg: usize },
    AggFinal { agg: usize, dest_reg: usize },
}

impl fmt::Display for Opcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Format a compiled VDBE bytecode program as a tabular listing (`EXPLAIN` output).
pub fn format_bytecode(program: &[Opcode]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(&mut out, "addr  opcode");
    let _ = writeln!(&mut out, "----  --------------------------------------------------");
    for (addr, op) in program.iter().enumerate() {
        let _ = writeln!(&mut out, "{addr:04}  {op}");
    }
    out
}
