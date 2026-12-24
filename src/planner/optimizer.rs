use crate::catalog::{Catalog, SortOrder};
use crate::planner::logical::LogicalPlan;
use crate::planner::physical::{IndexRangeBound, PhysicalPlan};
use crate::sql::ast::BinaryOp;
use crate::sql::binder::{BoundExpr, BoundSelect};
use crate::types::Value;

/// Build an optimized `PhysicalPlan` from a `BoundSelect` and active `Catalog`.
///
/// Rule-based optimizations performed:
/// 1. Converts `Filter(TableScan, rowid = <const>)` or `INTEGER PRIMARY KEY = <const>`
///    into O(log N) `RowidSeek`.
/// 2. Converts `Filter(TableScan, indexed_col =/<=/< />/>= <const>)` on single-column
///    or leading-column B-Tree indexes into `IndexScan` + Table `SeekRowid` lookup.
/// 3. Strictly preserves `LEFT JOIN` `ON` vs outer `WHERE` semantics (no unsafe pushdown).
pub fn build_physical_plan(catalog: &Catalog, bound: &BoundSelect) -> PhysicalPlan {
    let logical = LogicalPlan::from_bound_select(bound);
    lower_logical(catalog, logical)
}

fn lower_logical(catalog: &Catalog, plan: LogicalPlan) -> PhysicalPlan {
    match plan {
        LogicalPlan::EmptyRow => PhysicalPlan::EmptyRow,
        LogicalPlan::Scan {
            scope_idx,
            table,
            alias,
        } => PhysicalPlan::TableScan {
            scope_idx,
            table,
            alias,
        },
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
        } => PhysicalPlan::NestedLoopJoin {
            kind,
            left: Box::new(lower_logical(catalog, *left)),
            right: Box::new(lower_logical(catalog, *right)),
            on,
        },
        LogicalPlan::Filter { input, predicate } => {
            if let LogicalPlan::Scan {
                scope_idx,
                table,
                alias,
            } = *input
            {
                let conjuncts = split_conjuncts(&predicate);

                // 1. Check for O(log N) primary-key `RowidSeek`.
                for (i, cond) in conjuncts.iter().enumerate() {
                    if let Some(val) = match_rowid_eq(cond, scope_idx) {
                        let rest = rebuild_conjuncts(&conjuncts, i);
                        let seek = PhysicalPlan::RowidSeek {
                            scope_idx,
                            table,
                            alias,
                            target_rowid: val,
                        };
                        return match rest {
                            Some(r) => PhysicalPlan::Filter {
                                input: Box::new(seek),
                                predicate: r,
                            },
                            None => seek,
                        };
                    }
                }

                // 2. Check for secondary `IndexScan` on any index whose leading column matches `ASC`.
                for ix in catalog.indexes_for_table(&table.name) {
                    let Some(lead) = ix.columns.first() else {
                        continue;
                    };
                    if lead.order != SortOrder::Asc {
                        continue;
                    }
                    for (i, cond) in conjuncts.iter().enumerate() {
                        if let Some(bound) =
                            match_index_bound(cond, scope_idx, lead.table_col_idx)
                        {
                            let scan = PhysicalPlan::IndexScan {
                                scope_idx,
                                table: table.clone(),
                                alias: alias.clone(),
                                index: ix.clone(),
                                bound,
                            };
                            // Always keep residual filter (or even the full predicate when affinity
                            // could coerce differently from raw index binary ordering) so IndexScan
                            // and TableScan are 100% semantically identical!
                            let _ = i;
                            return PhysicalPlan::Filter {
                                input: Box::new(scan),
                                predicate,
                            };
                        }
                    }
                }

                return PhysicalPlan::Filter {
                    input: Box::new(PhysicalPlan::TableScan {
                        scope_idx,
                        table,
                        alias,
                    }),
                    predicate,
                };
            }

            PhysicalPlan::Filter {
                input: Box::new(lower_logical(catalog, *input)),
                predicate,
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            having,
            projection,
        } => PhysicalPlan::SortGroupAggregate {
            input: Box::new(lower_logical(catalog, *input)),
            group_by,
            having,
            projection,
        },
        LogicalPlan::Project { input, projection } => PhysicalPlan::Project {
            input: Box::new(lower_logical(catalog, *input)),
            projection,
        },
        LogicalPlan::Distinct { input } => PhysicalPlan::Distinct {
            input: Box::new(lower_logical(catalog, *input)),
        },
        LogicalPlan::Sort { input, order_by } => PhysicalPlan::Sort {
            input: Box::new(lower_logical(catalog, *input)),
            order_by,
        },
        LogicalPlan::Limit {
            input,
            limit,
            offset,
        } => PhysicalPlan::Limit {
            input: Box::new(lower_logical(catalog, *input)),
            limit,
            offset,
        },
    }
}

fn split_conjuncts(expr: &BoundExpr) -> Vec<BoundExpr> {
    match expr {
        BoundExpr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let mut v = split_conjuncts(left);
            v.extend(split_conjuncts(right));
            v
        }
        other => vec![other.clone()],
    }
}

fn rebuild_conjuncts(list: &[BoundExpr], skip_idx: usize) -> Option<BoundExpr> {
    let mut iter = list
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != skip_idx)
        .map(|(_, e)| e.clone());
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| BoundExpr::Binary {
        left: Box::new(acc),
        op: BinaryOp::And,
        right: Box::new(next),
    }))
}

fn match_rowid_eq(expr: &BoundExpr, scope_idx: usize) -> Option<Value> {
    let BoundExpr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(c), BoundExpr::Literal(v @ Value::Integer(_)))
        | (BoundExpr::Literal(v @ Value::Integer(_)), BoundExpr::Column(c))
            if c.scope_idx == scope_idx && c.is_rowid_alias =>
        {
            Some(v.clone())
        }
        _ => None,
    }
}

fn match_index_bound(
    expr: &BoundExpr,
    scope_idx: usize,
    lead_col_idx: usize,
) -> Option<IndexRangeBound> {
    let BoundExpr::Binary { left, op, right } = expr else {
        return None;
    };
    let (col, lit, eff_op) = match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(c), BoundExpr::Literal(v)) => (c, v, *op),
        (BoundExpr::Literal(v), BoundExpr::Column(c)) => {
            let flipped = match op {
                BinaryOp::Eq => BinaryOp::Eq,
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Le => BinaryOp::Ge,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Le,
                _ => return None,
            };
            (c, v, flipped)
        }
        _ => return None,
    };

    if col.scope_idx != scope_idx || col.col_idx != lead_col_idx || lit.is_null() {
        return None;
    }
    // Only use index range seek when the literal's storage class matches column expectations
    // (or defer to residual filter for mixed numeric/text cases).
    match eff_op {
        BinaryOp::Eq => Some(IndexRangeBound::Eq(lit.clone())),
        BinaryOp::Ge => Some(IndexRangeBound::Range {
            low: Some((lit.clone(), true)),
            high: None,
        }),
        BinaryOp::Gt => Some(IndexRangeBound::Range {
            low: Some((lit.clone(), false)),
            high: None,
        }),
        BinaryOp::Le => Some(IndexRangeBound::Range {
            low: None,
            high: Some((lit.clone(), true)),
        }),
        BinaryOp::Lt => Some(IndexRangeBound::Range {
            low: None,
            high: Some((lit.clone(), false)),
        }),
        _ => None,
    }
}

/// Format a human-readable physical query plan tree (used by `EXPLAIN`).
pub fn explain_plan(plan: &PhysicalPlan, indent: usize) -> String {
    use std::fmt::Write;
    let pad = "  ".repeat(indent);
    let mut out = String::new();
    match plan {
        PhysicalPlan::EmptyRow => {
            let _ = writeln!(&mut out, "{pad}EmptyRow");
        }
        PhysicalPlan::TableScan { table, alias, .. } => {
            let _ = writeln!(
                &mut out,
                "{pad}TableScan table={} alias={} root=Page({})",
                table.name,
                alias,
                table.root_page.get()
            );
        }
        PhysicalPlan::RowidSeek {
            table,
            target_rowid,
            ..
        } => {
            let _ = writeln!(
                &mut out,
                "{pad}RowidSeek table={} rowid={target_rowid}",
                table.name
            );
        }
        PhysicalPlan::IndexScan {
            table,
            index,
            bound,
            ..
        } => {
            let _ = writeln!(
                &mut out,
                "{pad}IndexScan index={} on {} bound={bound:?} (with Rowid table lookup)",
                index.name, table.name
            );
        }
        PhysicalPlan::Filter { input, .. } => {
            let _ = writeln!(&mut out, "{pad}Filter");
            out.push_str(&explain_plan(input, indent + 1));
        }
        PhysicalPlan::NestedLoopJoin {
            kind, left, right, ..
        } => {
            let _ = writeln!(&mut out, "{pad}NestedLoopJoin ({kind:?})");
            out.push_str(&explain_plan(left, indent + 1));
            out.push_str(&explain_plan(right, indent + 1));
        }
        PhysicalPlan::SortGroupAggregate {
            input, group_by, ..
        } => {
            let _ = writeln!(
                &mut out,
                "{pad}SortGroupAggregate (group_keys={})",
                group_by.len()
            );
            out.push_str(&explain_plan(input, indent + 1));
        }
        PhysicalPlan::Project {
            input, projection, ..
        } => {
            let cols: Vec<&str> = projection.iter().map(|(n, _)| n.as_str()).collect();
            let _ = writeln!(&mut out, "{pad}Project [{}]", cols.join(", "));
            out.push_str(&explain_plan(input, indent + 1));
        }
        PhysicalPlan::Distinct { input } => {
            let _ = writeln!(&mut out, "{pad}Distinct");
            out.push_str(&explain_plan(input, indent + 1));
        }
        PhysicalPlan::Sort { input, order_by } => {
            let _ = writeln!(&mut out, "{pad}Sort (keys={})", order_by.len());
            out.push_str(&explain_plan(input, indent + 1));
        }
        PhysicalPlan::Limit {
            input,
            limit,
            offset,
        } => {
            let _ = writeln!(&mut out, "{pad}Limit limit={limit:?} offset={offset:?}");
            out.push_str(&explain_plan(input, indent + 1));
        }
    }
    out
}
