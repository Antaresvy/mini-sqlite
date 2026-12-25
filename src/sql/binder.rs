use crate::catalog::{Catalog, SortOrder, TableMeta, TypeAffinity};
use crate::error::{Error, Result};
use crate::sql::ast::{BinaryOp, Expr, JoinKind, SelectItem, SelectStmt, UnaryOp};
use crate::types::Value;

/// A bound table instance inside a query scope (`FROM` + `JOIN`s).
#[derive(Debug, Clone)]
pub struct BoundTable {
    pub scope_idx: usize,
    pub meta: TableMeta,
    /// The only visible qualifier. Defaults to the table name when unaliased.
    pub alias: String,
}

/// Column reference resolved to a concrete `(scope_idx, col_idx)` tuple, carrying its `TypeAffinity`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundColumnRef {
    pub scope_idx: usize,
    pub col_idx: usize,
    pub is_rowid_alias: bool,
    pub affinity: TypeAffinity,
    pub display_name: String,
}

/// Bound expression tree ready for logical/physical planning and VDBE bytecode compilation.
#[derive(Debug, Clone, PartialEq)]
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
        }
    }

    let mut has_aggregate = !stmt.group_by.is_empty();
    let mut projection = Vec::new();
    let mut aliases = Vec::new();

    for item in &stmt.projection {
        match item {
            SelectItem::Wildcard | SelectItem::TableWildcard(_) => {
                if tables.is_empty() && matches!(item, SelectItem::Wildcard) {
                    return Err(Error::Schema("no tables specified".into()));
                }
                // A qualifier may be shared by several sources. Expand all
                // visible matches in FROM order, never hidden base names.
                let start = projection.len();
                let mut expanded = std::collections::HashSet::new();
                for bt in &tables {
                    if let SelectItem::TableWildcard(name) = item
                        && !bt.alias.eq_ignore_ascii_case(name)
                    {
                        continue;
                    }
                    for (i, col) in bt.meta.columns.iter().enumerate() {
                        // Each star expands to qualified references. Reusing a
                        // qualifier is valid only while each name stays unique.
                        if !expanded
                            .insert((bt.alias.to_ascii_lowercase(), col.name.to_ascii_lowercase()))
                        {
                            return Err(Error::Schema(format!(
                                "ambiguous column name: {}.{}",
                                bt.alias, col.name
                            )));
                        }
                        // SQLite gives star-expanded columns result aliases in
                        // projection order, unlike plain unaliased expressions.
                        let bound = bind_column_at(bt, i);
                        aliases.push((col.name.clone(), bound.clone()));
                        projection.push((col.name.clone(), bound));
                    }
                }
                if projection.len() == start
                    && let SelectItem::TableWildcard(name) = item
                {
                    return Err(Error::Schema(format!("no such table/alias: {name}")));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let bound = bind_expr(&tables, expr)?;
                if expr_contains_agg(&bound) {
                    has_aggregate = true;
                }
                let col_name = alias.clone().unwrap_or_else(|| format_expr_name(expr));
                if let Some(alias) = alias {
                    aliases.push((alias.clone(), bound.clone()));
                }
                projection.push((col_name, bound));
            }
        }
    }

    // Result aliases are visible in SQLite JOIN ON (after input
    // columns), and contextual TRUE/FALSE must not fall back to a literal
    // just because the result aliases have not yet been collected.
    //
    // Resolve against the complete FROM scope for ambiguity/precedence, then
    // check that the bound expression only uses rows available at this join.
    // This executor evaluates joins left-to-right rather than reordering them;
    // even INNER JOIN forward references must be rejected rather than read as
    // NULL or be mistaken for a TRUE/FALSE constant.
    for (idx, jc) in stmt.joins.iter().enumerate() {
        let right_scope = idx + 1;
        let on = bind_expr_with_aliases(&tables, &jc.on, &aliases)?;
        reject_aggregate(&on, "JOIN ON")?;
        if references_later_scope(&on, right_scope) {
            return Err(Error::UnsupportedFeature(
                "JOIN ON references a table to its right".into(),
            ));
        }
        joins.push(BoundJoin {
            kind: jc.kind,
            right_scope,
            on,
        });
    }

    let filter = stmt
        .filter
        .as_ref()
        .map(|e| bind_expr_with_aliases(&tables, e, &aliases))
        .transpose()?;
    if let Some(filter) = &filter {
        reject_aggregate(filter, "WHERE")?;
    }
    let group_by: Vec<BoundExpr> = stmt
        .group_by
        .iter()
        .map(|e| {
            let bound = bind_result_term(&tables, e, &projection, &aliases, "GROUP BY")?;
            reject_aggregate(&bound, "GROUP BY")?;
            Ok(bound)
        })
        .collect::<Result<_>>()?;
    // HAVING alone does not make SELECT an aggregate query.
    if stmt.having.is_some() && !has_aggregate {
        return Err(Error::Execution(
            "HAVING clause on a non-aggregate query".into(),
        ));
    }
    let having = stmt
        .having
        .as_ref()
        .map(|e| bind_expr_with_aliases(&tables, e, &aliases))
        .transpose()?;
    let order_by: Vec<(BoundExpr, SortOrder)> = stmt
        .order_by
        .iter()
        .map(|o| {
            let bound_expr = bind_result_term(&tables, &o.expr, &projection, &aliases, "ORDER BY")?;
            if !has_aggregate {
                reject_aggregate(&bound_expr, "ORDER BY on a non-aggregate query")?;
            }
            Ok((bound_expr, o.order))
        })
        .collect::<Result<_>>()?;

    // Accept signed integer literals in this SQL subset. SQLite treats a
    // negative LIMIT as unlimited and a negative OFFSET as zero.
    let limit = bind_signed_integer_term(stmt.limit.as_ref(), "LIMIT")?.filter(|n| *n >= 0);
    let offset = bind_signed_integer_term(stmt.offset.as_ref(), "OFFSET")?.map(|n| n.max(0));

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
    bind_expr_with_aliases(tables, expr, &[])
}

/// Shared by LIMIT/OFFSET and positional GROUP BY/ORDER BY terms.
fn signed_integer_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Value::Integer(pos)) => Some(*pos),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => signed_integer_literal(expr),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => signed_integer_literal(expr)?.checked_neg(),
        _ => None,
    }
}

fn bind_signed_integer_term(expr: Option<&Expr>, context: &str) -> Result<Option<i64>> {
    expr.map(|expr| {
        signed_integer_literal(expr).ok_or_else(|| {
            Error::Execution(format!(
                "{context} must be an integer literal, got {expr:?}"
            ))
        })
    })
    .transpose()
}

fn references_later_scope(expr: &BoundExpr, available: usize) -> bool {
    match expr {
        BoundExpr::Column(c) => c.scope_idx > available,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            references_later_scope(expr, available)
        }
        BoundExpr::Binary { left, right, .. } => {
            references_later_scope(left, available) || references_later_scope(right, available)
        }
        BoundExpr::AggCall { arg: Some(arg), .. } => references_later_scope(arg, available),
        _ => false,
    }
}

fn reject_aggregate(expr: &BoundExpr, context: &str) -> Result<()> {
    if expr_contains_agg(expr) {
        Err(Error::Execution(format!(
            "aggregate functions not allowed in {context}"
        )))
    } else {
        Ok(())
    }
}

fn bind_result_term(
    tables: &[BoundTable],
    expr: &Expr,
    projection: &[(String, BoundExpr)],
    aliases: &[(String, BoundExpr)],
    clause: &str,
) -> Result<BoundExpr> {
    // SQLite recognizes positions only when the unsigned magnitude
    // fits in a positive i32. Larger literals remain constant sort keys.
    // A high-bit hexadecimal token already carries a negative value
    // before any unary sign, so its original magnitude was too large.
    let mut base = expr;
    while let Expr::Unary { expr: inner, .. } = base {
        base = inner;
    }
    if matches!(base, Expr::Literal(Value::Integer(n)) if (0..=i64::from(i32::MAX)).contains(n))
        && let Some(pos) = signed_integer_literal(expr)
    {
        let idx = usize::try_from(pos).ok().and_then(|p| p.checked_sub(1));
        return idx
            .and_then(|i| projection.get(i))
            .map(|(_, expr)| expr.clone())
            .ok_or_else(|| {
                Error::Schema(format!(
                    "{clause} term out of range (1..={}): {pos}",
                    projection.len()
                ))
            });
    }
    // SQLite ORDER BY prefers a plain output alias over an equally named
    // input column. GROUP BY/HAVING resolve input columns first.
    let unqualified_name = match expr {
        Expr::Column { table: None, name } => Some(name.as_str()),
        Expr::Boolean(v) => Some(if *v { "true" } else { "false" }),
        _ => None,
    };
    if clause == "ORDER BY"
        && let Some(name) = unqualified_name
        && let Some((_, aliased)) = aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
    {
        return Ok(aliased.clone());
    }
    bind_expr_with_aliases(tables, expr, aliases)
}

fn bind_expr_with_aliases(
    tables: &[BoundTable],
    expr: &Expr,
    aliases: &[(String, BoundExpr)],
) -> Result<BoundExpr> {
    match expr {
        Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
        Expr::Boolean(v) => {
            let name = if *v { "true" } else { "false" };
            // Actual columns or result aliases take precedence over these
            // contextual literals. Use normal name resolution to preserve
            // ambiguity errors and the usual input-column/alias precedence.
            if tables.iter().any(|bt| bt.meta.find_column(name).is_some())
                || aliases
                    .iter()
                    .any(|(alias, _)| alias.eq_ignore_ascii_case(name))
            {
                bind_expr_with_aliases(
                    tables,
                    &Expr::Column {
                        table: None,
                        name: name.into(),
                    },
                    aliases,
                )
            } else {
                Ok(BoundExpr::Literal(Value::Integer(i64::from(*v))))
            }
        }
        Expr::Column { table, name } => {
            let matching_tables = || {
                tables.iter().filter(|bt| {
                    table
                        .as_ref()
                        .is_none_or(|t| bt.alias.eq_ignore_ascii_case(t))
                })
            };
            // Resolve declared columns across the entire matching scope first.
            // SQLite only considers an implicit ROWID when no actual column
            // matches; an early hidden rowid in another table must not make a
            // later explicit column named rowid ambiguous. Actual duplicate
            // names (and multiple implicit rowids without any actual match)
            // remain ambiguous.
            let mut found = None;
            for bt in matching_tables() {
                if let Some((index, _)) = bt.meta.find_column(name)
                    && found.replace(bind_column_at(bt, index)).is_some()
                {
                    return Err(Error::Schema(format!("ambiguous column name: {name}")));
                }
            }
            if let Some(column) = found {
                return Ok(column);
            }
            // SQLite exposes three interchangeable implicit rowid names.
            // As input-column names they precede result aliases; an actual
            // declared column already resolved above can shadow any of them.
            if ["rowid", "_rowid_", "oid"]
                .iter()
                .any(|spelling| name.eq_ignore_ascii_case(spelling))
            {
                let mut candidates = matching_tables();
                if let Some(bt) = candidates.next() {
                    if candidates.next().is_some() {
                        return Err(Error::Schema(format!("ambiguous column name: {name}")));
                    }
                    return Ok(bind_implicit_rowid(bt));
                }
            }
            if let Some(tname) = table {
                return Err(Error::Schema(format!("no such column: {tname}.{name}")));
            }
            aliases
                .iter()
                .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
                .map(|(_, expr)| expr.clone())
                .ok_or_else(|| Error::Schema(format!("no such column: {name}")))
        }
        Expr::Unary { op, expr } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr_with_aliases(tables, expr, aliases)?),
        }),
        Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr_with_aliases(tables, left, aliases)?),
            op: *op,
            right: Box::new(bind_expr_with_aliases(tables, right, aliases)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr_with_aliases(tables, expr, aliases)?),
            negated: *negated,
        }),
        Expr::FuncCall {
            name,
            wildcard,
            args,
            distinct,
        } => {
            if *distinct {
                return Err(Error::UnsupportedFeature(
                    "DISTINCT inside aggregate arguments".into(),
                ));
            }
            let func = AggFuncKind::from_name(name)
                .ok_or_else(|| Error::Execution(format!("unknown SQL function: {name}")))?;
            if *wildcard || (func == AggFuncKind::Count && args.is_empty()) {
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
            let arg = bind_expr_with_aliases(tables, &args[0], aliases)?;
            reject_aggregate(&arg, "another aggregate argument")?;
            Ok(BoundExpr::AggCall {
                func,
                wildcard: false,
                arg: Some(Box::new(arg)),
            })
        }
    }
}

fn bind_column_at(bt: &BoundTable, index: usize) -> BoundExpr {
    let col = &bt.meta.columns[index];
    BoundExpr::Column(BoundColumnRef {
        scope_idx: bt.scope_idx,
        col_idx: index,
        is_rowid_alias: col.is_rowid_alias,
        affinity: col.affinity,
        display_name: col.name.clone(),
    })
}

fn bind_implicit_rowid(bt: &BoundTable) -> BoundExpr {
    // Use one identity for MAX(id) and MAX(rowid). The declared-column
    // pass has already established that no real column named rowid matches.
    if let Some(i) = bt.meta.rowid_alias_col {
        return bind_column_at(bt, i);
    }
    BoundExpr::Column(BoundColumnRef {
        scope_idx: bt.scope_idx,
        col_idx: usize::MAX,
        is_rowid_alias: true,
        affinity: TypeAffinity::Integer,
        display_name: "rowid".into(),
    })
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
