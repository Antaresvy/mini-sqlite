use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::planner::physical::PhysicalPlan;
use crate::sql::affinity::comparison_key;
use crate::sql::ast::{BinaryOp, UnaryOp};
use crate::sql::binder::{AggFuncKind, BoundExpr};
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::storage::btree::cursor::TableBtreeCursor;
use crate::storage::btree::index::IndexBtreeCursor;
use crate::storage::btree::table::seek_table_rowid;
use crate::storage::pager::PageReader;
use crate::types::{PageId, RowId, Value};
use crate::vdbe::aggregate::Accumulator;
use crate::vdbe::compiler::{CompiledProgram, compile_plan_to_bytecode};
use crate::vdbe::expr_eval::{ScopeRows, eval_binary_values, eval_expr, to_truth};
use crate::vdbe::opcode::Opcode;
use crate::vdbe::registers::RegisterFile;
use crate::vdbe::sorter::EphemeralSorter;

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

#[derive(Default)]
struct AggBuffer {
    captured: Vec<ScopeRows>,
    results: Vec<Vec<Value>>,
    cursor: usize,
}

/// Real register-based VDBE Virtual Machine executing compiled `Vec<Opcode>` programs.
pub struct Vm<'r, R: PageReader> {
    program: CompiledProgram,
    reader: &'r R,
    pc: usize,
    registers: RegisterFile,
    cursors: Vec<VmCursor>,
    sorters: Vec<Option<EphemeralSorter>>,
    distinct_sets: Vec<Vec<Vec<Value>>>,
    agg_buffers: Vec<AggBuffer>,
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
            sorters: Vec::new(),
            distinct_sets: Vec::new(),
            agg_buffers: Vec::new(),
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
                Opcode::SorterOpen { sorter, orders } => {
                    if sorter >= self.sorters.len() {
                        self.sorters.resize_with(sorter + 1, || None);
                    }
                    self.sorters[sorter] = Some(EphemeralSorter::new(orders));
                }
                Opcode::SorterInsert {
                    sorter,
                    key_start,
                    key_count,
                    val_start,
                    val_count,
                } => {
                    let keys = self.registers.slice(key_start, key_count);
                    let vals = self.registers.slice(val_start, val_count);
                    if let Some(s) = &mut self.sorters[sorter] {
                        s.insert(keys, vals);
                    }
                }
                Opcode::SorterSort {
                    sorter,
                    jump_if_empty,
                } => {
                    let Some(s) = &mut self.sorters[sorter] else {
                        self.pc = jump_if_empty;
                        continue;
                    };
                    s.sort();
                    if s.next_row().is_none() {
                        self.pc = jump_if_empty;
                    } else {
                        // Reset cursor back to 0 by re-sorting? Better: keep peekable via index.
                        s.sort();
                    }
                }
                Opcode::SorterData {
                    sorter,
                    val_start,
                    val_count,
                } => {
                    if let Some(s) = &mut self.sorters[sorter]
                        && let Some((_, vals)) = s.next_row()
                    {
                        for i in 0..val_count {
                            self.registers
                                .set(val_start + i, vals.get(i).cloned().unwrap_or(Value::Null));
                        }
                    }
                }
                Opcode::SorterNext { sorter, jump_to } => {
                    // Check if more rows remain by peeking via `has_next`!
                    if let Some(s) = &self.sorters[sorter]
                        && s.has_more()
                    {
                        self.pc = jump_to;
                    }
                }
                Opcode::DistinctOpen { set_id } => {
                    if set_id >= self.distinct_sets.len() {
                        self.distinct_sets.resize_with(set_id + 1, Vec::new);
                    }
                    self.distinct_sets[set_id].clear();
                }
                Opcode::DistinctSkipIfSeen {
                    set_id,
                    start_reg,
                    count,
                    jump_if_dup,
                } => {
                    let row = self.registers.slice(start_reg, count);
                    let seen = &mut self.distinct_sets[set_id];
                    if seen
                        .iter()
                        .any(|r| cmp_row_slices(r, &row) == Ordering::Equal)
                    {
                        self.pc = jump_if_dup;
                    } else {
                        seen.push(row);
                    }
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
                Opcode::AggBufOpen { buf_id } => {
                    if buf_id >= self.agg_buffers.len() {
                        self.agg_buffers.resize_with(buf_id + 1, AggBuffer::default);
                    }
                    self.agg_buffers[buf_id] = AggBuffer::default();
                }
                Opcode::AggBufPush {
                    buf_id,
                    scope_cursors,
                } => {
                    let sr = self.snapshot_scope_rows(&scope_cursors);
                    self.agg_buffers[buf_id].captured.push(sr);
                }
                Opcode::AggBufEval {
                    buf_id,
                    group_by,
                    having,
                    projection,
                    order_by,
                    orders,
                } => {
                    let buf = &mut self.agg_buffers[buf_id];
                    let grouped = eval_sort_group_aggregate_with_order(
                        &buf.captured,
                        &group_by,
                        having.as_ref(),
                        &projection,
                        &order_by,
                    )?;
                    if !order_by.is_empty() {
                        let mut sorter = EphemeralSorter::new(orders);
                        for (keys, row) in grouped {
                            sorter.insert(keys, row);
                        }
                        sorter.sort();
                        let mut sorted_rows = Vec::new();
                        while let Some((_, r)) = sorter.next_row() {
                            sorted_rows.push(r.to_vec());
                        }
                        buf.results = sorted_rows;
                    } else {
                        buf.results = grouped.into_iter().map(|(_, r)| r).collect();
                    }
                    buf.cursor = 0;
                }
                Opcode::AggBufNext {
                    buf_id,
                    out_start,
                    count,
                    jump_if_done,
                } => {
                    let buf = &mut self.agg_buffers[buf_id];
                    if buf.cursor >= buf.results.len() {
                        self.pc = jump_if_done;
                    } else {
                        let row = &buf.results[buf.cursor];
                        buf.cursor += 1;
                        for i in 0..count {
                            self.registers
                                .set(out_start + i, row.get(i).cloned().unwrap_or(Value::Null));
                        }
                    }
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

fn eval_sort_group_aggregate_with_order(
    scope_rows: &[ScopeRows],
    group_by: &[BoundExpr],
    having: Option<&BoundExpr>,
    projection: &[BoundExpr],
    order_exprs: &[BoundExpr],
) -> Result<Vec<(Vec<Value>, Vec<Value>)>> {
    let mut extremum = None;
    // Aliases and result positions can clone the same aggregate into other
    // clauses. Multiple distinct extrema leave the bare row unspecified.
    if !projection
        .iter()
        .chain(having)
        .chain(order_exprs)
        .all(|e| record_single_extremum(e, &mut extremum))
    {
        extremum = None;
    }
    let mut calls = Vec::new();
    for expr in projection.iter().chain(having).chain(order_exprs) {
        collect_aggregate_calls(expr, &mut calls);
    }
    let mut key_filters = Vec::new();
    if !group_by.is_empty()
        && let Some(h) = having
    {
        collect_group_key_filters(h, group_by, &mut key_filters);
    }
    let mut out = Vec::new();
    let mut emit_group = |rows: &[ScopeRows]| -> Result<()> {
        // Simple predicates on the actual GROUP BY keys can reject a group
        // before its aggregates are evaluated, as a WHERE pushdown would.
        // Never skip a global aggregate or other row-dependent HAVING terms.
        if let Some(row) = rows.first() {
            for filter in &key_filters {
                if !to_truth(&eval_expr(filter, row)?).is_true() {
                    return Ok(());
                }
            }
        }
        // Finalize all bound aggregate calls even if HAVING rejects the group.
        // An overflow in a projection or ORDER BY aggregate is not hidden by
        // lazy evaluation. Do not evaluate outer scalar projection here.
        let group = Group::new(rows, extremum, &calls)?;
        if let Some(h) = having
            && !to_truth(&group.eval(h)?).is_true()
        {
            return Ok(());
        }
        let proj = group.eval_all(projection)?;
        out.push((group.eval_all(order_exprs)?, proj));
        Ok(())
    };
    if group_by.is_empty() {
        emit_group(scope_rows)?;
        return Ok(out);
    }
    if scope_rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut keyed: Vec<(Vec<Value>, usize)> = Vec::with_capacity(scope_rows.len());
    for (idx, sr) in scope_rows.iter().enumerate() {
        let mut gkey = Vec::with_capacity(group_by.len());
        for ge in group_by {
            gkey.push(eval_expr(ge, sr)?);
        }
        keyed.push((gkey, idx));
    }
    keyed.sort_by(|(ka, _), (kb, _)| cmp_row_slices(ka, kb));

    let mut start = 0usize;
    while start < keyed.len() {
        let mut end = start + 1;
        while end < keyed.len() && cmp_row_slices(&keyed[start].0, &keyed[end].0) == Ordering::Equal
        {
            end += 1;
        }
        let group_slice: Vec<ScopeRows> = keyed[start..end]
            .iter()
            .map(|(_, idx)| scope_rows[*idx].clone())
            .collect();

        emit_group(&group_slice)?;
        start = end;
    }

    Ok(out)
}

fn record_single_extremum<'a>(expr: &'a BoundExpr, found: &mut Option<&'a BoundExpr>) -> bool {
    match expr {
        BoundExpr::AggCall {
            func: AggFuncKind::Min | AggFuncKind::Max,
            ..
        } => *found.get_or_insert(expr) == expr,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            record_single_extremum(expr, found)
        }
        BoundExpr::Binary { left, right, .. } => {
            record_single_extremum(left, found) && record_single_extremum(right, found)
        }
        _ => true,
    }
}

/// Collect the distinct aggregate calls shared by projection, HAVING and
/// ORDER BY. Nested aggregates have already been rejected by the binder.
fn collect_aggregate_calls<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match expr {
        BoundExpr::AggCall { .. } => {
            if !out.contains(&expr) {
                out.push(expr);
            }
        }
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            collect_aggregate_calls(expr, out);
        }
        BoundExpr::Binary { left, right, .. } => {
            collect_aggregate_calls(left, out);
            collect_aggregate_calls(right, out);
        }
        _ => {}
    }
}

/// Recognize conservative HAVING terms made from the exact group key(s)
/// and scalar constants. Group-key comparisons and NULL/truth tests are
/// invariant within those groups. Avoid inferring equivalence of arbitrary
/// scalar expressions (e.g. grouping by g+0 does not make bare g a key).
/// Some(false) denotes a constant; it does not by itself authorize pushdown.
fn group_key_term(expr: &BoundExpr, keys: &[BoundExpr]) -> Option<bool> {
    if keys.contains(expr) {
        return Some(true);
    }
    match expr {
        BoundExpr::Literal(_) => Some(false),
        BoundExpr::IsNull { expr, .. } => group_key_term(expr, keys),
        BoundExpr::Unary { op, expr } => {
            let key = group_key_term(expr, keys)?;
            if *op == UnaryOp::Not || !key {
                Some(key)
            } else {
                None
            }
        }
        BoundExpr::Binary { left, op, right } => {
            let key = group_key_term(left, keys)? | group_key_term(right, keys)?;
            if !key
                || matches!(
                    op,
                    BinaryOp::And
                        | BinaryOp::Or
                        | BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                )
            {
                Some(key)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn collect_group_key_filters<'a>(
    expr: &'a BoundExpr,
    keys: &[BoundExpr],
    out: &mut Vec<&'a BoundExpr>,
) {
    if let BoundExpr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        collect_group_key_filters(left, keys, out);
        collect_group_key_filters(right, keys, out);
    } else if group_key_term(expr, keys) == Some(true) {
        out.push(expr);
    }
}

struct Group<'a> {
    representative: Option<&'a ScopeRows>,
    aggregates: Vec<(&'a BoundExpr, Value)>,
}

impl<'a> Group<'a> {
    fn new(
        rows: &'a [ScopeRows],
        extremum: Option<&'a BoundExpr>,
        calls: &[&'a BoundExpr],
    ) -> Result<Self> {
        let mut group = Self {
            representative: rows.first(),
            aggregates: Vec::with_capacity(calls.len()),
        };
        for &call in calls {
            let BoundExpr::AggCall {
                func,
                wildcard,
                arg,
            } = call
            else {
                unreachable!("collected expression is an aggregate call");
            };
            let mut acc = Accumulator::new(*func, *wildcard);
            let selects_representative = extremum == Some(call);
            for row in rows {
                let value = match arg {
                    Some(a) => eval_expr(a, row)?,
                    None => Value::Integer(1),
                };
                if selects_representative {
                    if acc.step_extremum(&value) {
                        group.representative = Some(row);
                    }
                } else {
                    acc.step(&value);
                }
            }
            group.aggregates.push((call, acc.finalize()?));
        }
        Ok(group)
    }

    fn eval_all(&self, exprs: &[BoundExpr]) -> Result<Vec<Value>> {
        exprs.iter().map(|e| self.eval(e)).collect()
    }

    fn eval(&self, expr: &BoundExpr) -> Result<Value> {
        match expr {
            BoundExpr::AggCall { .. } => self
                .aggregates
                .iter()
                .find(|(call, _)| *call == expr)
                .map(|(_, value)| value.clone())
                .ok_or_else(|| Error::Execution("aggregate result was not finalized".into())),
            BoundExpr::Unary { op, expr } => {
                let v = self.eval(expr)?;
                let wrapped = BoundExpr::Unary {
                    op: *op,
                    expr: Box::new(BoundExpr::Literal(v)),
                };
                eval_expr(&wrapped, &Vec::new())
            }
            BoundExpr::Binary { left, op, right } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                eval_binary_values(*op, l, left.affinity(), r, right.affinity())
            }
            BoundExpr::IsNull { expr, negated } => {
                let v = self.eval(expr)?;
                Ok(Value::Integer(
                    if (*negated && !v.is_null()) || (!*negated && v.is_null()) {
                        1
                    } else {
                        0
                    },
                ))
            }
            other => match self.representative {
                Some(sr) => eval_expr(other, sr),
                None => eval_expr(other, &Vec::new()),
            },
        }
    }
}

fn cmp_row_slices(a: &[Value], b: &[Value]) -> Ordering {
    for (va, vb) in a.iter().zip(b.iter()) {
        let ord = compare_storage_values(va, vb, Collation::Binary);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}
