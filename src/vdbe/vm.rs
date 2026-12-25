use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::planner::physical::PhysicalPlan;
use crate::sql::affinity::comparison_key;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::storage::btree::cursor::TableBtreeCursor;
use crate::storage::btree::index::IndexBtreeCursor;
use crate::storage::btree::table::seek_table_rowid;
use crate::storage::pager::PageReader;
use crate::types::{PageId, RowId, Value};
use crate::vdbe::compiler::{CompiledProgram, compile_plan_to_bytecode};
use crate::vdbe::expr_eval::{ScopeRows, eval_expr, to_truth};
use crate::vdbe::opcode::Opcode;
use crate::vdbe::registers::RegisterFile;

/// Result table returned by executing a SQL `SELECT` (or `EXPLAIN` / `PRAGMA`).
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl QueryResult {
    pub fn empty() -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    pub fn to_sqlite_list(&self) -> String {
        self.rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(Value::format_sqlite_text)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Incremental execution step returned by `Vm::step()`.
#[derive(Debug, Clone)]
pub enum StepResult {
    Row(Vec<Value>),
    Done,
}

enum VmCursor {
    Closed,
    Table {
        root_page: PageId,
        cursor: TableBtreeCursor,
        current: Option<(RowId, Vec<Value>)>,
        null_row: bool,
    },
    Index {
        cursor: IndexBtreeCursor,
        current: Option<(Vec<Value>, RowId)>,
    },
}

/// Real register-based VDBE Virtual Machine executing compiled `Vec<Opcode>` programs.
pub struct Vm<'r, R: PageReader> {
    program: CompiledProgram,
    reader: &'r R,
    pc: usize,
    registers: RegisterFile,
    cursors: Vec<VmCursor>,
    /// LimitCheck can identify the final result before it is emitted.
    halt_after_result: Option<usize>,
    /// Execution trace of visited PCs (for bytecode trajectory verification & debugging).
    pub trace_pcs: Vec<usize>,
}

impl<'r, R: PageReader> Vm<'r, R> {
    pub fn new(program: CompiledProgram, reader: &'r R) -> Self {
        let num_regs = program.num_registers;
        Self {
            program,
            reader,
            pc: 0,
            registers: RegisterFile::new(num_regs),
            cursors: Vec::new(),
            halt_after_result: None,
            trace_pcs: Vec::new(),
        }
    }

    pub fn columns(&self) -> &[String] {
        &self.program.columns
    }

    /// Execute bytecode instructions until the next `ResultRow` is produced or `Halt` is reached.
    pub fn step(&mut self) -> Result<StepResult> {
        loop {
            if self.pc >= self.program.ops.len() {
                return Ok(StepResult::Done);
            }
            self.trace_pcs.push(self.pc);
            let op = self.program.ops[self.pc].clone();
            self.pc += 1;

            match op {
                Opcode::ChapterUnavailable => {
                    return Err(Error::UnsupportedFeature(
                        "implemented in a later chapter".into(),
                    ));
                }
                Opcode::Init { jump_to } => {
                    self.pc = jump_to;
                }
                Opcode::Halt => {
                    return Ok(StepResult::Done);
                }
                Opcode::Transaction { .. } => {}
                Opcode::OpenReadTable { cursor, root_page } => {
                    self.ensure_cursor_slot(cursor);
                    self.cursors[cursor] = VmCursor::Table {
                        root_page,
                        cursor: TableBtreeCursor::new(root_page),
                        current: None,
                        null_row: false,
                    };
                }
                Opcode::OpenReadIndex {
                    cursor,
                    root_page,
                    orders,
                } => {
                    self.ensure_cursor_slot(cursor);
                    self.cursors[cursor] = VmCursor::Index {
                        cursor: IndexBtreeCursor::new(root_page, orders),
                        current: None,
                    };
                }
                Opcode::Close { cursor } => {
                    if cursor < self.cursors.len() {
                        self.cursors[cursor] = VmCursor::Closed;
                    }
                }
                Opcode::Rewind {
                    cursor,
                    jump_if_empty,
                } => {
                    let VmCursor::Table {
                        cursor: cur,
                        root_page,
                        current,
                        null_row,
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("Rewind on non-table cursor".into()));
                    };
                    *null_row = false;
                    if cur.rewind(self.reader)? {
                        let (rid, vals) = cur.current_row(self.reader)?;
                        *current = Some((
                            rid,
                            materialize_cursor_row(&self.program, *root_page, vals)?,
                        ));
                    } else {
                        *current = None;
                        self.pc = jump_if_empty;
                    }
                }
                Opcode::Next { cursor, jump_to } => {
                    let VmCursor::Table {
                        cursor: cur,
                        root_page,
                        current,
                        null_row,
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("Next on non-table cursor".into()));
                    };
                    *null_row = false;
                    if cur.advance(self.reader)? {
                        let (rid, vals) = cur.current_row(self.reader)?;
                        *current = Some((
                            rid,
                            materialize_cursor_row(&self.program, *root_page, vals)?,
                        ));
                        self.pc = jump_to;
                    } else {
                        *current = None;
                    }
                }
                Opcode::SeekRowid {
                    cursor,
                    rowid_reg,
                    jump_if_missing,
                } => {
                    let key_val = self.registers.get(rowid_reg).clone();
                    let VmCursor::Table {
                        root_page,
                        current,
                        null_row,
                        ..
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("SeekRowid on non-table cursor".into()));
                    };
                    *null_row = false;
                    if let Value::Integer(raw_id) = key_val {
                        let rid = RowId(raw_id);
                        if let Some(vals) = seek_table_rowid(self.reader, *root_page, rid)? {
                            *current = Some((
                                rid,
                                materialize_cursor_row(&self.program, *root_page, vals)?,
                            ));
                        } else {
                            *current = None;
                            self.pc = jump_if_missing;
                        }
                    } else {
                        *current = None;
                        self.pc = jump_if_missing;
                    }
                }
                Opcode::IdxRewind {
                    cursor,
                    jump_if_empty,
                } => {
                    let VmCursor::Index {
                        cursor: cur,
                        current,
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("IdxRewind on non-index cursor".into()));
                    };
                    if cur.rewind(self.reader)? {
                        *current = Some(cur.current_entry(self.reader)?);
                    } else {
                        *current = None;
                        self.pc = jump_if_empty;
                    }
                }
                Opcode::IdxSeek {
                    cursor,
                    key_reg,
                    inclusive,
                    jump_if_missing,
                } => {
                    let key = self.registers.get(key_reg).clone();
                    if key.is_null() {
                        self.pc = jump_if_missing;
                        continue;
                    }
                    let VmCursor::Index {
                        cursor: cur,
                        current,
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("IdxSeek on non-index cursor".into()));
                    };
                    if cur.seek_prefix(self.reader, std::slice::from_ref(&key), inclusive)? {
                        *current = Some(cur.current_entry(self.reader)?);
                    } else {
                        *current = None;
                        self.pc = jump_if_missing;
                    }
                }
                Opcode::IdxNext { cursor, jump_to } => {
                    let VmCursor::Index {
                        cursor: cur,
                        current,
                    } = &mut self.cursors[cursor]
                    else {
                        return Err(Error::Execution("IdxNext on non-index cursor".into()));
                    };
                    if cur.advance(self.reader)? {
                        *current = Some(cur.current_entry(self.reader)?);
                        self.pc = jump_to;
                    } else {
                        *current = None;
                    }
                }
                Opcode::IdxKeyCol {
                    cursor,
                    col_idx,
                    dest_reg,
                } => {
                    let VmCursor::Index {
                        current: Some((cols, _)),
                        ..
                    } = &self.cursors[cursor]
                    else {
                        self.registers.set(dest_reg, Value::Null);
                        continue;
                    };
                    let v = cols.get(col_idx).cloned().unwrap_or(Value::Null);
                    self.registers.set(dest_reg, v);
                }
                Opcode::IdxRowid { cursor, dest_reg } => {
                    let VmCursor::Index {
                        current: Some((_, rid)),
                        ..
                    } = &self.cursors[cursor]
                    else {
                        self.registers.set(dest_reg, Value::Null);
                        continue;
                    };
                    self.registers.set(dest_reg, Value::Integer(rid.get()));
                }
                Opcode::NullRow { cursor } => {
                    if let VmCursor::Table {
                        current, null_row, ..
                    } = &mut self.cursors[cursor]
                    {
                        *current = None;
                        *null_row = true;
                    }
                }
                Opcode::LoadConst { dest_reg, value } => {
                    self.registers.set(dest_reg, value);
                }
                Opcode::Copy { src_reg, dest_reg } => {
                    let v = self.registers.get(src_reg).clone();
                    self.registers.set(dest_reg, v);
                }
                Opcode::ApplyAffinity { reg, affinity } => {
                    let v = self.registers.get(reg).clone();
                    self.registers.set(reg, comparison_key(&v, affinity));
                }
                Opcode::EvalExpr {
                    expr,
                    scope_cursors,
                    dest_reg,
                } => {
                    let sr = self.snapshot_scope_rows(&scope_cursors);
                    let v = eval_expr(&expr, &sr)?;
                    self.registers.set(dest_reg, v);
                }
                Opcode::IfZero { reg, target } => {
                    if !to_truth(self.registers.get(reg)).is_true() {
                        self.pc = target;
                    }
                }
                Opcode::IfNotZero { reg, target } => {
                    if to_truth(self.registers.get(reg)).is_true() {
                        self.pc = target;
                    }
                }
                Opcode::IfKeyPastUpper {
                    reg,
                    upper,
                    inclusive,
                    target,
                } => {
                    let ord =
                        compare_storage_values(self.registers.get(reg), &upper, Collation::Binary);
                    let past = if inclusive {
                        ord == Ordering::Greater
                    } else {
                        ord != Ordering::Less
                    };
                    if past {
                        self.pc = target;
                    }
                }
                Opcode::IfKeyNotEq {
                    reg,
                    key_reg,
                    target,
                } => {
                    let ord = compare_storage_values(
                        self.registers.get(reg),
                        self.registers.get(key_reg),
                        Collation::Binary,
                    );
                    if ord != Ordering::Equal {
                        self.pc = target;
                    }
                }
                Opcode::Goto { target } => {
                    self.pc = target;
                }
                Opcode::SorterOpen { .. }
                | Opcode::SorterInsert { .. }
                | Opcode::SorterSort { .. }
                | Opcode::SorterData { .. }
                | Opcode::SorterNext { .. }
                | Opcode::DistinctOpen { .. }
                | Opcode::DistinctSkipIfSeen { .. } => {
                    return Err(Error::UnsupportedFeature(
                        "sort/distinct are implemented in Chapter 19".into(),
                    ));
                }
                Opcode::LimitCheck {
                    counter_reg,
                    offset,
                    limit,
                    jump_skip,
                    jump_halt,
                } => {
                    let cur = match self.registers.get(counter_reg) {
                        Value::Integer(n) => *n,
                        _ => 0,
                    };
                    self.registers
                        .set(counter_reg, Value::Integer(cur.saturating_add(1)));
                    if cur < offset {
                        self.pc = jump_skip;
                    } else if let Some(lim) = limit {
                        let emitted = cur - offset;
                        if emitted >= lim {
                            self.pc = jump_halt;
                        } else if emitted == lim - 1 {
                            // The following ResultRow completes the limit.
                            // Terminate without reading/evaluating another candidate.
                            self.halt_after_result = Some(jump_halt);
                        }
                    }
                }
                Opcode::AggBufOpen { .. }
                | Opcode::AggBufPush { .. }
                | Opcode::AggBufEval { .. }
                | Opcode::AggBufNext { .. } => {
                    return Err(Error::UnsupportedFeature(
                        "aggregation is implemented in Chapter 19".into(),
                    ));
                }
                Opcode::ResultRow { start_reg, count } => {
                    if let Some(target) = self.halt_after_result.take() {
                        self.pc = target;
                    }
                    return Ok(StepResult::Row(self.registers.slice(start_reg, count)));
                }
            }
        }
    }

    /// Run the VDBE program to completion, collecting all yielded rows.
    pub fn run(&mut self) -> Result<QueryResult> {
        let mut rows = Vec::new();
        while let StepResult::Row(row) = self.step()? {
            rows.push(row);
        }
        Ok(QueryResult {
            columns: self.program.columns.clone(),
            rows,
        })
    }

    fn ensure_cursor_slot(&mut self, cursor: usize) {
        if cursor >= self.cursors.len() {
            self.cursors.resize_with(cursor + 1, || VmCursor::Closed);
        }
    }

    fn snapshot_scope_rows(&self, scope_cursors: &[Option<usize>]) -> ScopeRows {
        scope_cursors
            .iter()
            .map(|opt_cur| {
                let cidx = (*opt_cur)?;
                match self.cursors.get(cidx)? {
                    VmCursor::Table {
                        current: Some(pair),
                        null_row: false,
                        ..
                    } => Some(pair.clone()),
                    _ => None,
                }
            })
            .collect()
    }
}

fn materialize_cursor_row(
    program: &CompiledProgram,
    root_page: PageId,
    values: Vec<Value>,
) -> Result<Vec<Value>> {
    program
        .table_schemas
        .get(&root_page)
        .ok_or_else(|| Error::Execution(format!("missing schema for table root {root_page}")))?
        .materialize_row(values)
}

/// Compile `PhysicalPlan` into VDBE bytecode AND execute it through `Vm::run()`.
pub fn execute_physical_plan(
    reader: &impl PageReader,
    plan: &PhysicalPlan,
    scope_count: usize,
) -> Result<QueryResult> {
    let program = compile_plan_to_bytecode(plan, scope_count);
    let mut vm = Vm::new(program, reader);
    vm.run()
}
