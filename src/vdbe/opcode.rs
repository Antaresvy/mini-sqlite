use std::fmt;

use crate::catalog::{SortOrder, TypeAffinity};
use crate::sql::binder::BoundExpr;
use crate::types::{PageId, Value};

/// Executable register-based VDBE bytecode instructions.
///
/// Every `SELECT` query compiles into `Vec<Opcode>` and executes instruction-by-instruction
/// inside `Vm::step()` (`pc`, `RegisterFile`, `cursors`, `sorters`, `agg_buffers`).
/// `EXPLAIN SELECT` prints the EXACT same compiled program that `Vm::run()` executes!
#[derive(Debug, Clone)]
pub enum Opcode {
    ChapterUnavailable,
    Init {
        jump_to: usize,
    },
    Halt,
    Transaction {
        write: bool,
    },
    OpenReadTable {
        cursor: usize,
        root_page: PageId,
    },
    OpenReadIndex {
        cursor: usize,
        root_page: PageId,
        orders: Vec<SortOrder>,
    },
    Close {
        cursor: usize,
    },
    Rewind {
        cursor: usize,
        jump_if_empty: usize,
    },
    Next {
        cursor: usize,
        jump_to: usize,
    },
    SeekRowid {
        cursor: usize,
        rowid_reg: usize,
        jump_if_missing: usize,
    },
    IdxRewind {
        cursor: usize,
        jump_if_empty: usize,
    },
    IdxSeek {
        cursor: usize,
        key_reg: usize,
        inclusive: bool,
        jump_if_missing: usize,
    },
    IdxNext {
        cursor: usize,
        jump_to: usize,
    },
    IdxKeyCol {
        cursor: usize,
        col_idx: usize,
        dest_reg: usize,
    },
    IdxRowid {
        cursor: usize,
        dest_reg: usize,
    },
    NullRow {
        cursor: usize,
    },
    LoadConst {
        dest_reg: usize,
        value: Value,
    },
    Copy {
        src_reg: usize,
        dest_reg: usize,
    },
    ApplyAffinity {
        reg: usize,
        affinity: TypeAffinity,
    },
    EvalExpr {
        expr: BoundExpr,
        scope_cursors: Vec<Option<usize>>,
        dest_reg: usize,
    },
    IfZero {
        reg: usize,
        target: usize,
    },
    IfNotZero {
        reg: usize,
        target: usize,
    },
    IfKeyPastUpper {
        reg: usize,
        upper: Value,
        inclusive: bool,
        target: usize,
    },
    IfKeyNotEq {
        reg: usize,
        key_reg: usize,
        target: usize,
    },
    Goto {
        target: usize,
    },
    SorterOpen {
        sorter: usize,
        orders: Vec<SortOrder>,
    },
    SorterInsert {
        sorter: usize,
        key_start: usize,
        key_count: usize,
        val_start: usize,
        val_count: usize,
    },
    SorterSort {
        sorter: usize,
        jump_if_empty: usize,
    },
    SorterNext {
        sorter: usize,
        jump_to: usize,
    },
    SorterData {
        sorter: usize,
        val_start: usize,
        val_count: usize,
    },
    DistinctOpen {
        set_id: usize,
    },
    DistinctSkipIfSeen {
        set_id: usize,
        start_reg: usize,
        count: usize,
        jump_if_dup: usize,
    },
    LimitCheck {
        counter_reg: usize,
        offset: i64,
        limit: Option<i64>,
        jump_skip: usize,
        jump_halt: usize,
    },
    AggBufOpen {
        buf_id: usize,
    },
    AggBufPush {
        buf_id: usize,
        scope_cursors: Vec<Option<usize>>,
    },
    AggBufEval {
        buf_id: usize,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<BoundExpr>,
        order_by: Vec<BoundExpr>,
        orders: Vec<SortOrder>,
    },
    AggBufNext {
        buf_id: usize,
        out_start: usize,
        count: usize,
        jump_if_done: usize,
    },
    ResultRow {
        start_reg: usize,
        count: usize,
    },
}

impl fmt::Display for Opcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EvalExpr { dest_reg, .. } => write!(f, "EvalExpr -> r[{dest_reg}]"),
            Self::AggBufEval {
                buf_id,
                group_by,
                projection,
                order_by,
                ..
            } => write!(
                f,
                "AggBufEval buf={buf_id} groups={} proj={} order_keys={}",
                group_by.len(),
                projection.len(),
                order_by.len()
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

pub fn format_bytecode(program: &[Opcode]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(&mut out, "addr  opcode");
    let _ = writeln!(
        &mut out,
        "----  ------------------------------------------------------------"
    );
    for (addr, op) in program.iter().enumerate() {
        let _ = writeln!(&mut out, "{addr:04}  {op}");
    }
    out
}
