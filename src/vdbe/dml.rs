//! Write-side bytecode. The compiler resolves names before pages are touched;
//! the VM evaluates expressions, stages rows, and executes individual B-tree mutations.
use std::collections::VecDeque;
use std::fmt::Write;

use crate::catalog::{Catalog, IndexMeta, TableMeta, TypeAffinity};
use crate::error::{Error, Result};
use crate::format::record::encode_record;
use crate::sql::affinity::apply_affinity;
use crate::sql::ast::{Expr, Statement};
use crate::sql::binder::{BoundExpr, BoundTable, bind_expr, expr_contains_agg};
use crate::storage::btree::balance::{table_btree_delete, table_btree_insert};
use crate::storage::btree::index::{index_btree_delete, index_btree_insert};
use crate::storage::btree::table::{allocate_table_rowid, scan_table_all};
use crate::transaction::statement::{StatementGuard, WriteTransaction};
use crate::types::{RowId, Value};
use crate::vdbe::expr_eval::{ScopeRows, eval_expr, eval_predicate};

/// Write-specific instructions: registers hold a current old/new row and encoded
/// record rather than general-purpose scalar registers. Index slots are resolved
/// against the DML program's immutable catalog metadata.
#[derive(Debug, Clone)]
pub enum DmlOpcode {
    InitInsertRow,
    EvalInsertValue {
        column: usize,
        expr: BoundExpr,
    },
    EvalInsertDiscard {
        expr: BoundExpr,
    },
    ApplyInsertAffinity {
        column: usize,
    },
    ResolveInsertRowid,
    MaterializeSource,
    NextSource {
        jump_if_done: usize,
    },
    Filter {
        expr: BoundExpr,
        jump_if_false: usize,
    },
    EvalAssignment {
        column: usize,
        expr: BoundExpr,
    },
    StageMutation,
    NextStaged {
        jump_if_done: usize,
    },
    MakeRecord,
    TableInsert,
    TableDelete,
    IndexInsert {
        index: usize,
    },
    IndexDelete {
        index: usize,
    },
    Goto {
        target: usize,
    },
    Halt,
}

#[derive(Debug, Clone)]
pub struct DmlProgram {
    table: TableMeta,
    indexes: Vec<IndexMeta>,
    ops: Vec<DmlOpcode>,
}

impl DmlProgram {
    pub fn ops(&self) -> &[DmlOpcode] {
        &self.ops
    }

    /// EXPLAIN is formatted directly from the same instruction stream that step executes.
    pub fn explain(&self) -> String {
        let mut out = format!(
            "Target table={} root={}\n",
            self.table.name,
            self.table.root_page.get()
        );
        for (slot, ix) in self.indexes.iter().enumerate() {
            let _ = writeln!(
                out,
                "Index slot={slot} name={} root={}",
                ix.name,
                ix.root_page.get()
            );
        }
        let _ = writeln!(out, "addr  opcode");
        for (addr, op) in self.ops.iter().enumerate() {
            let _ = writeln!(out, "{addr:04}  {op:?}");
        }
        out
    }
}

/// Compile once per statement, whether for execution or EXPLAIN. UPDATE/DELETE
/// explicitly collect matching rows before the write loop to avoid revisiting
/// rows whose keys have changed (the Halloween problem).
pub fn compile_dml(catalog: &Catalog, stmt: &Statement) -> Result<DmlProgram> {
    let name = match stmt {
        Statement::Insert(ins) => &ins.table_name,
        Statement::Update(upd) => &upd.table_name,
        Statement::Delete(del) => &del.table_name,
        _ => return Err(Error::Execution("not a DML statement".into())),
    };
    let table = catalog
        .find_table(name)
        .ok_or_else(|| Error::Schema(format!("no such table: {name}")))?
        .clone();
    let indexes: Vec<_> = catalog.indexes_for_table(&table.name).cloned().collect();
    let mut ops = Vec::new();
    let scope = vec![BoundTable {
        scope_idx: 0,
        meta: table.clone(),
        alias: table.name.clone(),
    }];
    // Reuse read-side name resolution so declared columns shadow just the
    // matching spelling. Reserve a bookkeeping slot for a hidden key only;
    // it must never extend the record or positional VALUES list.
    let rowid_slot = table.rowid_alias_col.unwrap_or(table.columns.len());
    let target_count = table.columns.len() + usize::from(table.rowid_alias_col.is_none());
    let col_index = |name: &str| -> Result<usize> {
        let target = Expr::Column {
            table: Some(table.name.clone()),
            name: name.to_owned(),
        };
        let BoundExpr::Column(col) = bind_expr(&scope, &target)? else {
            unreachable!("a bound target must be a column")
        };
        Ok(if col.is_rowid_alias {
            rowid_slot
        } else {
            col.col_idx
        })
    };
    match stmt {
        Statement::Insert(ins) => {
            let target_cols = if let Some(ref names) = ins.columns {
                names
                    .iter()
                    .map(|n| col_index(n))
                    .collect::<Result<Vec<_>>>()?
            } else {
                (0..table.columns.len()).collect()
            };
            // SQLite uses the first occurrence of an ordinary target column,
            // but the last supplied value for a rowid alias. Compare resolved
            // column numbers, not spelling (column names are case insensitive).
            let mut selected = vec![None; target_count];
            for (pos, &column) in target_cols.iter().enumerate() {
                if selected[column].is_none() || column == rowid_slot {
                    selected[column] = Some(pos);
                }
            }
            for values in &ins.values {
                if values.len() != target_cols.len() {
                    return Err(Error::Execution(
                        "column count does not match VALUES count".into(),
                    ));
                }
                ops.push(DmlOpcode::InitInsertRow);
                for (pos, (&column, expr)) in target_cols.iter().zip(values).enumerate() {
                    let expr = bind_scalar(&[], expr)?;
                    if selected[column] == Some(pos) {
                        ops.push(DmlOpcode::EvalInsertValue { column, expr });
                    } else {
                        ops.push(DmlOpcode::EvalInsertDiscard { expr });
                    }
                }
                for column in 0..table.columns.len() {
                    ops.push(DmlOpcode::ApplyInsertAffinity { column });
                }
                ops.push(DmlOpcode::ResolveInsertRowid);
                append_insert(&mut ops, indexes.len());
            }
        }
        Statement::Update(_) | Statement::Delete(_) => {
            let (filter, assignments) = match stmt {
                Statement::Update(upd) => (upd.filter.as_ref(), Some(&upd.assignments)),
                Statement::Delete(del) => (del.filter.as_ref(), None),
                _ => unreachable!(),
            };
            ops.push(DmlOpcode::MaterializeSource);
            let source_loop = ops.len();
            ops.push(DmlOpcode::NextSource { jump_if_done: 0 });
            if let Some(f) = filter {
                ops.push(DmlOpcode::Filter {
                    expr: bind_scalar(&scope, f)?,
                    jump_if_false: source_loop,
                });
            }
            if let Some(assigns) = assignments {
                // SQLite resolves every target and RHS even if it is later
                // overwritten, but applies only the last assignment to each
                // column. In particular an earlier NULL must not trigger a
                // NOT NULL check if a later value replaces it.
                let mut last = vec![None; target_count];
                let assignments = assigns
                    .iter()
                    .enumerate()
                    .map(|(pos, (name, expr))| {
                        let column = col_index(name)?;
                        let expr = bind_scalar(&scope, expr)?;
                        last[column] = Some(pos);
                        Ok((column, expr))
                    })
                    .collect::<Result<Vec<_>>>()?;
                for (pos, (column, expr)) in assignments.into_iter().enumerate() {
                    if last[column] == Some(pos) {
                        ops.push(DmlOpcode::EvalAssignment { column, expr });
                    }
                }
            }
            ops.push(DmlOpcode::StageMutation);
            ops.push(DmlOpcode::Goto {
                target: source_loop,
            });
            let write_loop = ops.len();
            ops[source_loop] = DmlOpcode::NextSource {
                jump_if_done: write_loop,
            };
            ops.push(DmlOpcode::NextStaged { jump_if_done: 0 });
            for index in 0..indexes.len() {
                ops.push(DmlOpcode::IndexDelete { index });
            }
            ops.push(DmlOpcode::TableDelete);
            if assignments.is_some() {
                append_insert(&mut ops, indexes.len());
            }
            ops.push(DmlOpcode::Goto { target: write_loop });
            let end = ops.len();
            ops[write_loop] = DmlOpcode::NextStaged { jump_if_done: end };
        }
        _ => unreachable!(),
    }
    ops.push(DmlOpcode::Halt);
    Ok(DmlProgram {
        table,
        indexes,
        ops,
    })
}

fn append_insert(ops: &mut Vec<DmlOpcode>, indexes: usize) {
    ops.push(DmlOpcode::MakeRecord);
    ops.push(DmlOpcode::TableInsert);
    for index in 0..indexes {
        ops.push(DmlOpcode::IndexInsert { index });
    }
}

#[derive(Default)]
struct CurrentRow {
    old: Option<(RowId, Vec<Value>)>,
    new_rowid: Option<RowId>,
    new_values: Vec<Value>,
    record: bytes::Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmlStep {
    Continue,
    Done,
}

/// A write-side VM executes exactly one opcode per step. Its savepoint is
/// committed only on Halt; errors or dropping an unfinished VM abort the
/// statement while preserving prior statements in the same transaction.
pub struct DmlVm<'tx> {
    program: DmlProgram,
    guard: Option<StatementGuard<'tx>>,
    pc: usize,
    current: CurrentRow,
    source: VecDeque<(RowId, Vec<Value>)>,
    staged: VecDeque<CurrentRow>,
    trace_pcs: Vec<usize>,
    halted: bool,
}

impl<'tx> DmlVm<'tx> {
    pub fn new(program: DmlProgram, tx: &'tx mut WriteTransaction) -> Result<Self> {
        let actual_table = tx.catalog.find_table(&program.table.name);
        let actual_indexes: Vec<_> = tx
            .catalog
            .indexes_for_table(&program.table.name)
            .cloned()
            .collect();
        if actual_table != Some(&program.table) || actual_indexes != program.indexes {
            return Err(Error::Schema("stale DML program metadata".into()));
        }
        Ok(Self {
            program,
            guard: Some(StatementGuard::begin(tx)),
            pc: 0,
            current: CurrentRow::default(),
            source: VecDeque::new(),
            staged: VecDeque::new(),
            trace_pcs: Vec::new(),
            halted: false,
        })
    }

    pub fn trace_pcs(&self) -> &[usize] {
        &self.trace_pcs
    }

    pub fn step(&mut self) -> Result<DmlStep> {
        if self.halted {
            return Ok(DmlStep::Done);
        }
        if self.guard.is_none() {
            return Err(Error::Execution("DML VM previously failed".into()));
        }
        let result = self.step_inner();
        if result.is_err() {
            self.guard.take(); // rollback now, not only at eventual VM destruction
        }
        result
    }

    pub fn run(&mut self) -> Result<()> {
        while self.step()? != DmlStep::Done {}
        Ok(())
    }

    fn step_inner(&mut self) -> Result<DmlStep> {
        let op = self
            .program
            .ops
            .get(self.pc)
            .ok_or_else(|| Error::Execution("DML VM ran beyond Halt".into()))?
            .clone();
        self.trace_pcs.push(self.pc);
        self.pc += 1;
        let guard = self.guard.as_mut().expect("active statement");
        let tx = guard.tx_mut();
        let table = &self.program.table;
        let indices = &self.program.indexes;
        let current = &mut self.current;
        match op {
            DmlOpcode::InitInsertRow => {
                *current = CurrentRow {
                    new_values: vec![Value::Null; table.columns.len()],
                    ..CurrentRow::default()
                }
            }
            DmlOpcode::EvalInsertValue { column, expr } if column == table.columns.len() => {
                let value = eval_expr(&expr, &Vec::new())?;
                if !value.is_null() {
                    current.new_rowid = Some(integer_rowid(&value, TypeAffinity::Integer)?);
                }
            }
            DmlOpcode::EvalInsertValue { column, expr } => {
                *field_mut(&mut current.new_values, column)? = eval_expr(&expr, &Vec::new())?;
            }
            DmlOpcode::EvalInsertDiscard { expr } => {
                eval_expr(&expr, &Vec::new())?;
            }
            DmlOpcode::ApplyInsertAffinity { column } => {
                let col = table
                    .columns
                    .get(column)
                    .ok_or_else(|| Error::Execution("DML column outside schema".into()))?;
                let value = field_mut(&mut current.new_values, column)?;
                if col.is_rowid_alias {
                    if !value.is_null() {
                        current.new_rowid = Some(integer_rowid(value, col.affinity)?);
                    }
                    *value = Value::Null; // rowid alias is stored outside the SQLite record
                } else {
                    *value = apply_affinity(value, col.affinity);
                    check_not_null(table, column, value)?;
                }
            }
            DmlOpcode::ResolveInsertRowid => {
                if current.new_rowid.is_none() {
                    current.new_rowid = Some(allocate_table_rowid(tx, table.root_page)?);
                }
            }
            DmlOpcode::MaterializeSource => {
                self.source = scan_table_all(tx, table.root_page)?
                    .into_iter()
                    .map(|(rid, physical)| Ok((rid, table.materialize_row(physical)?)))
                    .collect::<Result<_>>()?;
            }
            DmlOpcode::NextSource { jump_if_done } => {
                if let Some((rid, values)) = self.source.pop_front() {
                    *current = CurrentRow {
                        old: Some((rid, values.clone())),
                        new_rowid: Some(rid),
                        new_values: values,
                        record: bytes::Bytes::new(),
                    };
                } else {
                    self.pc = jump_if_done;
                }
            }
            DmlOpcode::Filter {
                expr,
                jump_if_false,
            } => {
                if !eval_predicate(&expr, &old_scope(current))? {
                    self.pc = jump_if_false;
                }
            }
            DmlOpcode::EvalAssignment { column, expr } if column == table.columns.len() => {
                let value = eval_expr(&expr, &old_scope(current))?;
                current.new_rowid = Some(integer_rowid(&value, TypeAffinity::Integer)?);
            }
            DmlOpcode::EvalAssignment { column, expr } => {
                // Every RHS observes the original row, not earlier SET assignments.
                let val = eval_expr(&expr, &old_scope(current))?;
                let col = table
                    .columns
                    .get(column)
                    .ok_or_else(|| Error::Execution("DML column outside schema".into()))?;
                let field = field_mut(&mut current.new_values, column)?;
                if col.is_rowid_alias {
                    current.new_rowid = Some(integer_rowid(&val, col.affinity)?);
                    *field = Value::Null;
                } else {
                    let value = apply_affinity(&val, col.affinity);
                    check_not_null(table, column, &value)?;
                    *field = value;
                }
            }
            DmlOpcode::StageMutation => self.staged.push_back(std::mem::take(current)),
            DmlOpcode::NextStaged { jump_if_done } => {
                if let Some(row) = self.staged.pop_front() {
                    *current = row;
                } else {
                    self.pc = jump_if_done;
                }
            }
            DmlOpcode::MakeRecord => current.record = encode_record(&current.new_values)?,
            DmlOpcode::TableInsert => {
                table_btree_insert(
                    tx,
                    table.root_page,
                    current.new_rowid.expect("resolved rowid"),
                    &current.record,
                    false,
                )?;
            }
            DmlOpcode::TableDelete => {
                let rowid = current.old.as_ref().expect("old row").0;
                if !table_btree_delete(tx, table.root_page, rowid)? {
                    return Err(Error::Corrupt(format!(
                        "missing table row {} in '{}'",
                        rowid.get(),
                        table.name
                    )));
                }
            }
            DmlOpcode::IndexInsert { index } => {
                let ix = &indices[index];
                let rid = current.new_rowid.expect("resolved rowid");
                let key = index_key(table, ix, rid, &current.new_values)?;
                let orders = ix.columns.iter().map(|col| col.order).collect::<Vec<_>>();
                index_btree_insert(tx, ix.root_page, &key, rid, &orders, ix.unique)?;
            }
            DmlOpcode::IndexDelete { index } => {
                let ix = &indices[index];
                let (rid, values) = current.old.as_ref().expect("old row");
                let key = index_key(table, ix, *rid, values)?;
                let orders = ix.columns.iter().map(|col| col.order).collect::<Vec<_>>();
                if !index_btree_delete(tx, ix.root_page, &key, *rid, &orders)? {
                    return Err(Error::Corrupt(format!(
                        "missing index entry for row {} in '{}'",
                        rid.get(),
                        ix.name
                    )));
                }
            }
            DmlOpcode::Goto { target } => self.pc = target,
            DmlOpcode::Halt => {
                self.guard.take().expect("active statement").commit();
                self.halted = true;
                return Ok(DmlStep::Done);
            }
        }
        Ok(DmlStep::Continue)
    }
}

fn old_scope(row: &CurrentRow) -> ScopeRows {
    vec![row.old.clone()]
}

fn bind_scalar(tables: &[BoundTable], expr: &Expr) -> Result<BoundExpr> {
    let bound = bind_expr(tables, expr)?;
    if expr_contains_agg(&bound) {
        return Err(Error::Execution(
            "aggregate functions are not allowed in DML expressions".into(),
        ));
    }
    Ok(bound)
}

fn integer_rowid(value: &Value, affinity: crate::catalog::TypeAffinity) -> Result<RowId> {
    match apply_affinity(value, affinity) {
        Value::Integer(r) => Ok(RowId(r)),
        // SQLite requires TEXT rowid inputs to convert to INTEGER through
        // affinity. A TEXT negative zero or decimal at the -2^63 boundary
        // instead converts to REAL and must fail the rowid constraint.
        // An originally REAL operand may still be assigned if it is integral
        // and in range (including -0.0 and -2^63).
        Value::Real(f)
            if matches!(value, Value::Real(_))
                && f.fract() == 0.0
                && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f) =>
        {
            Ok(RowId(f as i64))
        }
        _ => Err(Error::Constraint(
            "INTEGER PRIMARY KEY requires integer value".into(),
        )),
    }
}

fn check_not_null(table: &TableMeta, column: usize, value: &Value) -> Result<()> {
    let col = &table.columns[column];
    if col.not_null && value.is_null() {
        Err(Error::Constraint(format!(
            "NOT NULL constraint failed: {}.{}",
            table.name, col.name
        )))
    } else {
        Ok(())
    }
}

fn field_mut(values: &mut [Value], column: usize) -> Result<&mut Value> {
    values
        .get_mut(column)
        .ok_or_else(|| Error::Execution("DML row is not materialized".into()))
}

fn index_key(
    table: &TableMeta,
    ix: &IndexMeta,
    rowid: RowId,
    values: &[Value],
) -> Result<Vec<Value>> {
    ix.columns
        .iter()
        .map(|col| {
            if table.rowid_alias_col == Some(col.table_col_idx) {
                Ok(Value::Integer(rowid.get()))
            } else {
                values.get(col.table_col_idx).cloned().ok_or_else(|| {
                    Error::Corrupt(format!(
                        "index '{}' refers to column outside materialized row",
                        ix.name
                    ))
                })
            }
        })
        .collect()
}
