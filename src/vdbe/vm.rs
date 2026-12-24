use std::cmp::Ordering;

use crate::catalog::SortOrder;
use crate::error::Result;
use crate::planner::physical::{IndexRangeBound, PhysicalPlan};
use crate::sql::ast::JoinKind;
use crate::sql::binder::BoundExpr;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::storage::btree::index::IndexBtreeCursor;
use crate::storage::btree::table::{scan_table_all, seek_table_rowid};
use crate::storage::pager::PageReader;
use crate::types::{RowId, Value};
use crate::vdbe::aggregate::Accumulator;
use crate::vdbe::expr_eval::{ScopeRows, eval_expr, eval_predicate};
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

    /// Format rows in `sqlite3 -list -nullvalue NULL` style (`col1|col2|...`).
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

/// Execute a `PhysicalPlan` against any `PageReader` (read-only `Pager`, MVCC snapshot, or active write tx).
pub fn execute_physical_plan(
    reader: &impl PageReader,
    plan: &PhysicalPlan,
    scope_count: usize,
) -> Result<QueryResult> {
    let mut columns = Vec::new();
    let rows = eval_plan_node(reader, plan, scope_count, &mut columns)?;
    Ok(QueryResult { columns, rows })
}

fn eval_plan_node(
    reader: &impl PageReader,
    plan: &PhysicalPlan,
    scope_count: usize,
    out_cols: &mut Vec<String>,
) -> Result<Vec<Vec<Value>>> {
    match plan {
        PhysicalPlan::Project { input, projection } => {
            *out_cols = projection.iter().map(|(n, _)| n.clone()).collect();
            let scope_rows = eval_scopes(reader, input, scope_count)?;
            let mut result = Vec::with_capacity(scope_rows.len());
            for sr in &scope_rows {
                let mut row = Vec::with_capacity(projection.len());
                for (_, expr) in projection {
                    row.push(eval_expr(expr, sr)?);
                }
                result.push(row);
            }
            Ok(result)
        }
        PhysicalPlan::SortGroupAggregate {
            input,
            group_by,
            having,
            projection,
        } => {
            *out_cols = projection.iter().map(|(n, _)| n.clone()).collect();
            let scope_rows = eval_scopes(reader, input, scope_count)?;
            eval_sort_group_aggregate(&scope_rows, group_by, having.as_ref(), projection)
        }
        PhysicalPlan::Distinct { input } => {
            let mut rows = eval_plan_node(reader, input, scope_count, out_cols)?;
            rows.sort_by(|a, b| cmp_row_slices(a, b));
            rows.dedup_by(|a, b| cmp_row_slices(a, b) == Ordering::Equal);
            Ok(rows)
        }
        PhysicalPlan::Sort { input, order_by } => {
            // Compute sort keys alongside projected rows using the underlying scope stream.
            let orders: Vec<SortOrder> = order_by.iter().map(|(_, o)| *o).collect();
            let mut sorter = EphemeralSorter::new(orders);

            // Handle sorting directly over Project (keeps access to non-projected ORDER BY columns!).
            if let PhysicalPlan::Project {
                input: src,
                projection,
            } = input.as_ref()
            {
                *out_cols = projection.iter().map(|(n, _)| n.clone()).collect();
                let scope_rows = eval_scopes(reader, src, scope_count)?;
                for sr in &scope_rows {
                    let mut proj = Vec::with_capacity(projection.len());
                    for (_, expr) in projection {
                        proj.push(eval_expr(expr, sr)?);
                    }
                    let mut keys = Vec::with_capacity(order_by.len());
                    for (expr, _) in order_by {
                        keys.push(eval_expr(expr, sr)?);
                    }
                    sorter.insert(keys, proj);
                }
                sorter.sort();
                let mut out = Vec::new();
                while let Some((_, row)) = sorter.next() {
                    out.push(row.to_vec());
                }
                return Ok(out);
            }

            // Fallback (e.g., Sort over SortGroupAggregate or Distinct): match by column name or index.
            let rows = eval_plan_node(reader, input, scope_count, out_cols)?;
            for row in rows {
                let mut keys = Vec::with_capacity(order_by.len());
                for (expr, _) in order_by {
                    let val = match expr {
                        BoundExpr::Column(c) => {
                            if let Some(pos) = out_cols
                                .iter()
                                .position(|n| n.eq_ignore_ascii_case(&c.display_name))
                            {
                                row.get(pos).cloned().unwrap_or(Value::Null)
                            } else {
                                row.get(c.col_idx).cloned().unwrap_or(Value::Null)
                            }
                        }
                        BoundExpr::Literal(v) => v.clone(),
                        _ => Value::Null,
                    };
                    keys.push(val);
                }
                sorter.insert(keys, row);
            }
            sorter.sort();
            let mut out = Vec::new();
            while let Some((_, row)) = sorter.next() {
                out.push(row.to_vec());
            }
            Ok(out)
        }
        PhysicalPlan::Limit {
            input,
            limit,
            offset,
        } => {
            let mut rows = eval_plan_node(reader, input, scope_count, out_cols)?;
            let skip = offset.unwrap_or(0).max(0) as usize;
            if skip >= rows.len() {
                rows.clear();
            } else if skip > 0 {
                rows.drain(0..skip);
            }
            if let Some(lim) = limit {
                if *lim <= 0 {
                    rows.clear();
                } else {
                    rows.truncate(*lim as usize);
                }
            }
            Ok(rows)
        }
        _ => {
            let scope_rows = eval_scopes(reader, plan, scope_count)?;
            Ok(scope_rows
                .into_iter()
                .map(|sr| {
                    sr.into_iter()
                        .flatten()
                        .flat_map(|(_, vals)| vals)
                        .collect()
                })
                .collect())
        }
    }
}

fn eval_scopes(
    reader: &impl PageReader,
    plan: &PhysicalPlan,
    scope_count: usize,
) -> Result<Vec<ScopeRows>> {
    match plan {
        PhysicalPlan::EmptyRow => Ok(vec![vec![None; scope_count]]),

        PhysicalPlan::TableScan {
            scope_idx, table, ..
        } => {
            let rows = scan_table_all(reader, table.root_page)?;
            let mut out = Vec::with_capacity(rows.len());
            for (rid, vals) in rows {
                let mut sr = vec![None; scope_count];
                sr[*scope_idx] = Some((rid, vals));
                out.push(sr);
            }
            Ok(out)
        }

        PhysicalPlan::RowidSeek {
            scope_idx,
            table,
            target_rowid,
            ..
        } => {
            let Value::Integer(rid_raw) = target_rowid else {
                return Ok(Vec::new());
            };
            let rid = RowId(*rid_raw);
            if let Some(vals) = seek_table_rowid(reader, table.root_page, rid)? {
                let mut sr = vec![None; scope_count];
                sr[*scope_idx] = Some((rid, vals));
                Ok(vec![sr])
            } else {
                Ok(Vec::new())
            }
        }

        PhysicalPlan::IndexScan {
            scope_idx,
            table,
            index,
            bound,
            ..
        } => {
            let orders: Vec<SortOrder> = index.columns.iter().map(|c| c.order).collect();
            let mut cursor = IndexBtreeCursor::new(index.root_page, orders);

            let (start_key, inclusive) = match bound {
                IndexRangeBound::Eq(v) => (Some(v.clone()), true),
                IndexRangeBound::Range {
                    low: Some((v, inc)),
                    ..
                } => (Some(v.clone()), *inc),
                IndexRangeBound::Range { low: None, .. } => (None, true),
            };

            let has_first = match start_key {
                Some(ref v) => cursor.seek_prefix(reader, std::slice::from_ref(v), inclusive)?,
                None => cursor.rewind(reader)?,
            };

            let mut out = Vec::new();
            if has_first {
                loop {
                    let (idx_cols, rid) = cursor.current_entry(reader)?;
                    let lead_val = &idx_cols[0];
                    // Stop early once we pass the upper bound of the index range!
                    match bound {
                        IndexRangeBound::Eq(target) => {
                            if compare_storage_values(lead_val, target, Collation::Binary)
                                == Ordering::Greater
                            {
                                break;
                            }
                        }
                        IndexRangeBound::Range {
                            high: Some((hi, inc)),
                            ..
                        } => {
                            let ord = compare_storage_values(lead_val, hi, Collation::Binary);
                            let past = if *inc {
                                ord == Ordering::Greater
                            } else {
                                ord != Ordering::Less
                            };
                            if past {
                                break;
                            }
                        }
                        IndexRangeBound::Range { high: None, .. } => {}
                    }

                    // Table lookup ("回表") by `rowid` from Index B-Tree!
                    if let Some(vals) = seek_table_rowid(reader, table.root_page, rid)? {
                        let mut sr = vec![None; scope_count];
                        sr[*scope_idx] = Some((rid, vals));
                        out.push(sr);
                    }
                    if !cursor.advance(reader)? {
                        break;
                    }
                }
            }
            Ok(out)
        }

        PhysicalPlan::Filter { input, predicate } => {
            let rows = eval_scopes(reader, input, scope_count)?;
            let mut kept = Vec::new();
            for sr in rows {
                if eval_predicate(predicate, &sr)? {
                    kept.push(sr);
                }
            }
            Ok(kept)
        }

        PhysicalPlan::NestedLoopJoin {
            kind,
            left,
            right,
            on,
        } => {
            let left_rows = eval_scopes(reader, left, scope_count)?;
            let right_rows = eval_scopes(reader, right, scope_count)?;
            let mut out = Vec::new();

            for lr in &left_rows {
                let mut matched = false;
                for rr in &right_rows {
                    let mut combined = lr.clone();
                    for (i, slot) in rr.iter().enumerate() {
                        if slot.is_some() {
                            combined[i] = slot.clone();
                        }
                    }
                    if eval_predicate(on, &combined)? {
                        matched = true;
                        out.push(combined);
                    }
                }
                if !matched && *kind == JoinKind::Left {
                    // Emit NULL-padded right-hand row; outer `WHERE` filters strictly ABOVE this node!
                    out.push(lr.clone());
                }
            }
            Ok(out)
        }

        _ => Ok(Vec::new()),
    }
}

/// Sort-Based Grouping + Streaming Aggregation (`GROUP BY`, `HAVING`, `COUNT/SUM/AVG/MIN/MAX`).
///
/// Always sorts by group keys first so unsorted inputs like `[A, B, A, C, B, A]`
/// coalesce cleanly into exactly 3 groups (`A`, `B`, `C`) rather than fragmenting!
fn eval_sort_group_aggregate(
    scope_rows: &[ScopeRows],
    group_by: &[BoundExpr],
    having: Option<&BoundExpr>,
    projection: &[(String, BoundExpr)],
) -> Result<Vec<Vec<Value>>> {
    if group_by.is_empty() {
        // Scalar aggregate: even on an empty table, emits 1 row (e.g., COUNT(*) = 0, SUM = NULL).
        return Ok(vec![eval_one_group(scope_rows, projection)?]);
    }
    if scope_rows.is_empty() {
        // Grouped aggregate on empty input emits 0 rows.
        return Ok(Vec::new());
    }

    // Sort indices by `(group_key_0, ..., group_key_{k-1})` using SQLite total storage ordering.
    let mut keyed: Vec<(Vec<Value>, usize)> = Vec::with_capacity(scope_rows.len());
    for (idx, sr) in scope_rows.iter().enumerate() {
        let mut gkey = Vec::with_capacity(group_by.len());
        for ge in group_by {
            gkey.push(eval_expr(ge, sr)?);
        }
        keyed.push((gkey, idx));
    }
    keyed.sort_by(|(ka, _), (kb, _)| cmp_row_slices(ka, kb));

    let mut out = Vec::new();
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

        if let Some(h_expr) = having {
            let h_val = eval_expr_in_group(h_expr, &group_slice)?;
            if !crate::vdbe::expr_eval::to_truth(&h_val).is_true() {
                start = end;
                continue;
            }
        }
        out.push(eval_one_group(&group_slice, projection)?);
        start = end;
    }

    Ok(out)
}

fn eval_one_group(
    group_rows: &[ScopeRows],
    projection: &[(String, BoundExpr)],
) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(projection.len());
    for (_, expr) in projection {
        out.push(eval_expr_in_group(expr, group_rows)?);
    }
    Ok(out)
}

fn eval_expr_in_group(expr: &BoundExpr, group_rows: &[ScopeRows]) -> Result<Value> {
    match expr {
        BoundExpr::AggCall {
            func,
            wildcard,
            arg,
        } => {
            let mut acc = Accumulator::new(*func, *wildcard);
            for sr in group_rows {
                let v = match arg {
                    Some(a) => eval_expr(a, sr)?,
                    None => Value::Integer(1),
                };
                acc.step(&v);
            }
            Ok(acc.finalize())
        }
        BoundExpr::Unary { op, expr } => {
            let v = eval_expr_in_group(expr, group_rows)?;
            let wrapped = BoundExpr::Unary {
                op: *op,
                expr: Box::new(BoundExpr::Literal(v)),
            };
            eval_expr(&wrapped, &Vec::new())
        }
        BoundExpr::Binary { left, op, right } => {
            let l = eval_expr_in_group(left, group_rows)?;
            let r = eval_expr_in_group(right, group_rows)?;
            let wrapped = BoundExpr::Binary {
                left: Box::new(BoundExpr::Literal(l)),
                op: *op,
                right: Box::new(BoundExpr::Literal(r)),
            };
            eval_expr(&wrapped, &Vec::new())
        }
        BoundExpr::IsNull { expr, negated } => {
            let v = eval_expr_in_group(expr, group_rows)?;
            Ok(Value::Integer(
                if (*negated && !v.is_null()) || (!*negated && v.is_null()) {
                    1
                } else {
                    0
                },
            ))
        }
        other => match group_rows.first() {
            Some(sr) => eval_expr(other, sr),
            None => eval_expr(other, &Vec::new()),
        },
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
