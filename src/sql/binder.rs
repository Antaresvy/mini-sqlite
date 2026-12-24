use crate::catalog::{Catalog, SortOrder, TableMeta, TypeAffinity};
use crate::error::{Error, Result};
use crate::sql::ast::{BinaryOp, Expr, JoinKind, SelectItem, SelectStmt, UnaryOp};
use crate::types::Value;

/// A bound table instance inside a query scope (`FROM` + `JOIN`s).
#[derive(Debug, Clone)]
pub struct BoundTable {
    pub scope_idx: usize,
    pub meta: TableMeta,
    pub alias: String,
}

/// Column reference resolved to a concrete `(scope_idx, col_idx)` tuple, carrying its `TypeAffinity`.
#[derive(Debug, Clone)]
pub struct BoundColumnRef {
    pub scope_idx: usize,
    pub col_idx: usize,
    pub is_rowid_alias: bool,
    pub affinity: TypeAffinity,
    pub display_name: String,
}

/// Bound expression tree ready for logical/physical planning and VDBE bytecode compilation.
#[derive(Debug, Clone)]
pub enum BoundExpr {
    Literal(Value),
    Column(BoundColumnRef),
    Unary {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    Binary {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    AggCall {
        func: AggFuncKind,
        wildcard: bool,
        arg: Option<Box<BoundExpr>>,
    },
}

impl BoundExpr {
    pub fn affinity(&self) -> Option<TypeAffinity> {
        match self {
            Self::Column(c) => Some(c.affinity),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFuncKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFuncKind {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "COUNT" => Some(Self::Count),
            "SUM" => Some(Self::Sum),
            "AVG" => Some(Self::Avg),
            "MIN" => Some(Self::Min),
            "MAX" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BoundJoin {
    pub kind: JoinKind,
    pub right_scope: usize,
    pub on: BoundExpr,
}

#[derive(Debug, Clone)]
pub struct BoundSelect {
    pub distinct: bool,
    pub tables: Vec<BoundTable>,
    pub joins: Vec<BoundJoin>,
    pub projection: Vec<(String, BoundExpr)>,
    pub filter: Option<BoundExpr>,
    pub group_by: Vec<BoundExpr>,
    pub having: Option<BoundExpr>,
    pub order_by: Vec<(BoundExpr, SortOrder)>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub has_aggregate: bool,
}

pub fn bind_select(catalog: &Catalog, stmt: &SelectStmt) -> Result<BoundSelect> {
    let mut tables = Vec::new();
    let mut joins = Vec::new();

    if let Some(from) = &stmt.from {
        let meta = catalog
            .find_table(&from.name)
            .ok_or_else(|| Error::Schema(format!("no such table: {}", from.name)))?
            .clone();
        let alias = from.alias.clone().unwrap_or_else(|| meta.name.clone());
        tables.push(BoundTable {
            scope_idx: 0,
            meta,
            alias,
        });

        for jc in &stmt.joins {
            let meta = catalog
                .find_table(&jc.right.name)
                .ok_or_else(|| Error::Schema(format!("no such table: {}", jc.right.name)))?
                .clone();
            let scope_idx = tables.len();
            let alias = jc.right.alias.clone().unwrap_or_else(|| meta.name.clone());
            tables.push(BoundTable {
                scope_idx,
                meta,
                alias,
            });
            let on = bind_expr(&tables, &jc.on)?;
            joins.push(BoundJoin {
                kind: jc.kind,
                right_scope: scope_idx,
                on,
            });
        }
    }

    let mut has_aggregate = !stmt.group_by.is_empty() || stmt.having.is_some();
    let mut projection = Vec::new();

    for item in &stmt.projection {
        match item {
            SelectItem::Wildcard => {
                for bt in &tables {
                    for (ci, col) in bt.meta.columns.iter().enumerate() {
                        projection.push((
                            col.name.clone(),
                            BoundExpr::Column(BoundColumnRef {
                                scope_idx: bt.scope_idx,
                                col_idx: ci,
                                is_rowid_alias: col.is_rowid_alias,
                                affinity: col.affinity,
                                display_name: col.name.clone(),
                            }),
                        ));
                    }
                }
            }
            SelectItem::TableWildcard(tname) => {
                let bt = tables
                    .iter()
                    .find(|t| {
                        t.alias.eq_ignore_ascii_case(tname)
                            || t.meta.name.eq_ignore_ascii_case(tname)
                    })
                    .ok_or_else(|| Error::Schema(format!("no such table/alias: {tname}")))?;
                for (ci, col) in bt.meta.columns.iter().enumerate() {
                    projection.push((
                        col.name.clone(),
                        BoundExpr::Column(BoundColumnRef {
                            scope_idx: bt.scope_idx,
                            col_idx: ci,
                            is_rowid_alias: col.is_rowid_alias,
                            affinity: col.affinity,
                            display_name: col.name.clone(),
                        }),
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let bound = bind_expr(&tables, expr)?;
                if expr_contains_agg(&bound) {
                    has_aggregate = true;
                }
                let col_name = alias.clone().unwrap_or_else(|| format_expr_name(expr));
                projection.push((col_name, bound));
            }
        }
    }

    let filter = stmt
        .filter
        .as_ref()
        .map(|e| bind_expr(&tables, e))
        .transpose()?;
    let group_by: Vec<BoundExpr> = stmt
        .group_by
        .iter()
        .map(|e| bind_expr(&tables, e))
        .collect::<Result<_>>()?;
    let having = stmt
        .having
        .as_ref()
        .map(|e| bind_expr(&tables, e))
        .transpose()?;
    let order_by: Vec<(BoundExpr, SortOrder)> = stmt
        .order_by
        .iter()
        .map(|o| {
            let bound_expr = if let Expr::Literal(Value::Integer(pos)) = &o.expr {
                let idx = usize::try_from(*pos).ok().and_then(|p| p.checked_sub(1));
                match idx.and_then(|i| projection.get(i)) {
                    Some((_, proj_expr)) => proj_expr.clone(),
                    None => {
                        return Err(Error::Schema(format!(
                            "ORDER BY term out of range (1..={}): {pos}",
                            projection.len()
                        )));
                    }
                }
            } else {
                bind_expr(&tables, &o.expr)?
            };
            Ok((bound_expr, o.order))
        })
        .collect::<Result<_>>()?;

    let limit = match &stmt.limit {
        Some(Expr::Literal(Value::Integer(n))) => Some(*n),
        Some(other) => {
            return Err(Error::Execution(format!(
                "LIMIT must be an integer literal, got {other:?}"
            )));
        }
        None => None,
    };
    let offset = match &stmt.offset {
        Some(Expr::Literal(Value::Integer(n))) => Some((*n).max(0)),
        Some(other) => {
            return Err(Error::Execution(format!(
                "OFFSET must be an integer literal, got {other:?}"
            )));
        }
        None => None,
    };

    Ok(BoundSelect {
        distinct: stmt.distinct,
        tables,
        joins,
        projection,
        filter,
        group_by,
        having,
        order_by,
        limit,
        offset,
        has_aggregate,
    })
}

pub fn bind_expr(tables: &[BoundTable], expr: &Expr) -> Result<BoundExpr> {
    match expr {
        Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
        Expr::Column { table, name } => {
            if let Some(tname) = table {
                let bt = tables
                    .iter()
                    .find(|t| {
                        t.alias.eq_ignore_ascii_case(tname)
                            || t.meta.name.eq_ignore_ascii_case(tname)
                    })
                    .ok_or_else(|| Error::Schema(format!("no such table/alias: {tname}")))?;
                resolve_column_in_table(bt, name)
            } else {
                let mut matches = Vec::new();
                for bt in tables {
                    if let Ok(bound) = resolve_column_in_table(bt, name) {
                        matches.push(bound);
                    }
                }
                match matches.len() {
                    0 => Err(Error::Schema(format!("no such column: {name}"))),
                    1 => Ok(matches.into_iter().next().unwrap()),
                    _ => Err(Error::Schema(format!("ambiguous column name: {name}"))),
                }
            }
        }
        Expr::Unary { op, expr } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr(tables, expr)?),
        }),
        Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr(tables, left)?),
            op: *op,
            right: Box::new(bind_expr(tables, right)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr(tables, expr)?),
            negated: *negated,
        }),
        Expr::FuncCall {
            name,
            wildcard,
            args,
            ..
        } => {
            let func = AggFuncKind::from_name(name)
                .ok_or_else(|| Error::Execution(format!("unknown SQL function: {name}")))?;
            if *wildcard {
                if func != AggFuncKind::Count {
                    return Err(Error::Execution(format!(
                        "wildcard '*' only allowed with COUNT(*), not {name}(*)"
                    )));
                }
                return Ok(BoundExpr::AggCall {
                    func,
                    wildcard: true,
                    arg: None,
                });
            }
            if args.len() != 1 {
                return Err(Error::Execution(format!(
                    "{name}() expects 1 argument, got {}",
                    args.len()
                )));
            }
            Ok(BoundExpr::AggCall {
                func,
                wildcard: false,
                arg: Some(Box::new(bind_expr(tables, &args[0])?)),
            })
        }
    }
}

fn resolve_column_in_table(bt: &BoundTable, col_name: &str) -> Result<BoundExpr> {
    if let Some((ci, col)) = bt.meta.find_column(col_name) {
        return Ok(BoundExpr::Column(BoundColumnRef {
            scope_idx: bt.scope_idx,
            col_idx: ci,
            is_rowid_alias: col.is_rowid_alias,
            affinity: col.affinity,
            display_name: col.name.clone(),
        }));
    }
    if col_name.eq_ignore_ascii_case("rowid") {
        return Ok(BoundExpr::Column(BoundColumnRef {
            scope_idx: bt.scope_idx,
            col_idx: usize::MAX,
            is_rowid_alias: true,
            affinity: TypeAffinity::Integer,
            display_name: "rowid".into(),
        }));
    }
    Err(Error::Schema(format!(
        "no such column: {}.{}",
        bt.alias, col_name
    )))
}

pub fn expr_contains_agg(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::AggCall { .. } => true,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => expr_contains_agg(expr),
        BoundExpr::Binary { left, right, .. } => {
            expr_contains_agg(left) || expr_contains_agg(right)
        }
        BoundExpr::Literal(_) | BoundExpr::Column(_) => false,
    }
}

fn format_expr_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        Expr::FuncCall {
            name,
            wildcard: true,
            ..
        } => format!("{name}(*)"),
        Expr::FuncCall { name, args, .. } => {
            let inner: Vec<String> = args.iter().map(format_expr_name).collect();
            format!("{name}({})", inner.join(", "))
        }
        Expr::Literal(v) => v.format_sqlite_text(),
        _ => "expr".into(),
    }
}
