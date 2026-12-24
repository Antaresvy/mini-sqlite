use crate::catalog::{IndexMeta, SortOrder, TableMeta};
use crate::sql::ast::JoinKind;
use crate::sql::binder::BoundExpr;
use crate::types::Value;

#[derive(Debug, Clone)]
pub enum IndexRangeBound {
    Eq(Value),
    Range {
        low: Option<(Value, bool /* inclusive */)>,
        high: Option<(Value, bool /* inclusive */)>,
    },
}

/// Concrete physical execution operator tree compiled into VDBE bytecode.
#[derive(Debug, Clone)]
pub enum PhysicalPlan {
    EmptyRow,
    TableScan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
    },
    RowidSeek {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
        target_rowid: Value,
    },
    IndexScan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
        index: IndexMeta,
        bound: IndexRangeBound,
    },
    Filter {
        input: Box<PhysicalPlan>,
        predicate: BoundExpr,
    },
    NestedLoopJoin {
        kind: JoinKind,
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        on: BoundExpr,
    },
    SortGroupAggregate {
        input: Box<PhysicalPlan>,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<(String, BoundExpr)>,
    },
    Project {
        input: Box<PhysicalPlan>,
        projection: Vec<(String, BoundExpr)>,
    },
    Distinct {
        input: Box<PhysicalPlan>,
    },
    Sort {
        input: Box<PhysicalPlan>,
        order_by: Vec<(BoundExpr, SortOrder)>,
    },
    Limit {
        input: Box<PhysicalPlan>,
        limit: Option<i64>,
        offset: Option<i64>,
    },
}
