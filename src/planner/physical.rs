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

/// Concrete physical execution operator tree compiled directly into executable VDBE bytecode.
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
    /// Parameterized Index Nested Loop Join: for each outer row from `left`, evaluates
    /// `left_key_expr`, applies right index column affinity, and seeks `right_index` in O(log M)!
    IndexNestedLoopJoin {
        kind: JoinKind,
        left: Box<PhysicalPlan>,
        right_scope: usize,
        right_table: TableMeta,
        right_index: IndexMeta,
        left_key_expr: BoundExpr,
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
