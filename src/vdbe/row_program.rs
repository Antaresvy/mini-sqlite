//! Compile explicit row-value mutations to table tree operations before SQL/transaction wiring.
use crate::{
    Result,
    format::encode_record,
    storage::{
        PageWriter,
        btree::{table_btree_delete, table_btree_insert},
    },
    types::{PageId, RowId, Value},
};
pub enum Mutation {
    Insert { row: RowId, values: Vec<Value> },
    Update { row: RowId, values: Vec<Value> },
    Delete { row: RowId },
}
pub enum RowOpcode {
    Write {
        row: RowId,
        record: Vec<u8>,
        replace: bool,
    },
    Delete {
        row: RowId,
    },
}
pub fn compile(mutations: &[Mutation]) -> Result<Vec<RowOpcode>> {
    mutations
        .iter()
        .map(|m| {
            Ok(match m {
                Mutation::Insert { row, values } => RowOpcode::Write {
                    row: *row,
                    record: encode_record(values)?.to_vec(),
                    replace: false,
                },
                Mutation::Update { row, values } => RowOpcode::Write {
                    row: *row,
                    record: encode_record(values)?.to_vec(),
                    replace: true,
                },
                Mutation::Delete { row } => RowOpcode::Delete { row: *row },
            })
        })
        .collect()
}
/// No statement-level savepoint until chapter 20. A caller must discard a failed private write set.
pub fn execute(tx: &mut impl PageWriter, root: PageId, code: &[RowOpcode]) -> Result<()> {
    for op in code {
        match op {
            RowOpcode::Write {
                row,
                record,
                replace,
            } => table_btree_insert(tx, root, *row, record, *replace)?,
            RowOpcode::Delete { row } => {
                table_btree_delete(tx, root, *row)?;
            }
        }
    }
    Ok(())
}

/// SQL UPDATE's right-hand sides see the original row. Only the final
/// assignment to a repeated target is applied. This stage handles explicit
/// value mutation only; rowid-changing updates, indexes and rollback enter
/// in later chapters and are rejected here rather than silently misapplied.
pub fn project_update(
    table: &crate::catalog::TableMeta,
    row: RowId,
    physical: Vec<Value>,
    assignments: &[(usize, crate::sql::binder::BoundExpr)],
) -> Result<Mutation> {
    let original = table.materialize_row(physical)?;
    let mut values = original.clone();
    let scopes = vec![Some((row, original))];
    let mut last = vec![None; table.columns.len()];
    for (position, (column, _)) in assignments.iter().enumerate() {
        let target = last
            .get_mut(*column)
            .ok_or_else(|| crate::Error::Schema("update target is outside schema".into()))?;
        *target = Some(position);
    }
    for (position, (column, expression)) in assignments.iter().enumerate() {
        if last[*column] != Some(position) {
            continue;
        }
        let metadata = &table.columns[*column];
        if metadata.is_rowid_alias {
            return Err(crate::Error::UnsupportedFeature(
                "rowid-changing UPDATE belongs to the full DML VM".into(),
            ));
        }
        let value = crate::sql::affinity::apply_affinity(
            &crate::vdbe::expr_eval::eval_expr(expression, &scopes)?,
            metadata.affinity,
        );
        if metadata.not_null && value.is_null() {
            return Err(crate::Error::Constraint(format!(
                "NOT NULL: {}.{}",
                table.name, metadata.name
            )));
        }
        values[*column] = value;
    }
    Ok(Mutation::Update { row, values })
}
