use crate::catalog::{SortOrder, TableMeta};
use crate::sql::ast::JoinKind;
use crate::sql::binder::{BoundExpr, BoundSelect};

/// Relational algebra tree derived directly from `BoundSelect` before physical access-path selection.
#[derive(Debug, Clone)]
pub enum LogicalPlan {
    EmptyRow,
    Scan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
    },
    Join {
        kind: JoinKind,
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        on: BoundExpr,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: BoundExpr,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<(String, BoundExpr)>,
    },
    Project {
        input: Box<LogicalPlan>,
        projection: Vec<(String, BoundExpr)>,
    },
    Sort {
        input: Box<LogicalPlan>,
        order_by: Vec<(BoundExpr, SortOrder)>,
    },
    Distinct {
        input: Box<LogicalPlan>,
    },
    Limit {
        input: Box<LogicalPlan>,
        limit: Option<i64>,
        offset: Option<i64>,
    },
}

impl LogicalPlan {
    pub fn from_bound_select(bound: &BoundSelect) -> Self {
        let mut plan = if bound.tables.is_empty() {
            Self::EmptyRow
        } else {
            let first = &bound.tables[0];
            let mut cur = Self::Scan {
                scope_idx: first.scope_idx,
                table: first.meta.clone(),
                alias: first.alias.clone(),
            };
            for j in &bound.joins {
                let right_tbl = &bound.tables[j.right_scope];
                let right = Self::Scan {
                    scope_idx: right_tbl.scope_idx,
                    table: right_tbl.meta.clone(),
                    alias: right_tbl.alias.clone(),
                };
                cur = Self::Join {
                    kind: j.kind,
                    left: Box::new(cur),
                    right: Box::new(right),
                    on: j.on.clone(),
                };
            }
            cur
        };

        // Keep outer `WHERE` strictly ABOVE all `JOIN`s so `LEFT JOIN` NULL-padded rows are preserved!
        if let Some(pred) = &bound.filter {
            plan = Self::Filter {
                input: Box::new(plan),
                predicate: pred.clone(),
            };
        }

        if bound.has_aggregate {
            plan = Self::Aggregate {
                input: Box::new(plan),
                group_by: bound.group_by.clone(),
                having: bound.having.clone(),
                projection: bound.projection.clone(),
            };
        } else {
            plan = Self::Project {
                input: Box::new(plan),
                projection: bound.projection.clone(),
            };
        }

        if bound.distinct {
            plan = Self::Distinct {
                input: Box::new(plan),
            };
        }

        if !bound.order_by.is_empty() {
            plan = Self::Sort {
                input: Box::new(plan),
                order_by: bound.order_by.clone(),
            };
        }

        if bound.limit.is_some() || bound.offset.is_some() {
            plan = Self::Limit {
                input: Box::new(plan),
                limit: bound.limit,
                offset: bound.offset,
            };
        }

        plan
    }
}
