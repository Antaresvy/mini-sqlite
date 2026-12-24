use std::collections::HashSet;

use crate::catalog::index::{IndexColumnMeta, IndexMeta};
use crate::catalog::table::{ColumnMeta, TableMeta, TypeAffinity};
use crate::error::{Error, Result};
use crate::sql::{Statement, parse_one_statement};
use crate::storage::btree::table::scan_table_all;
use crate::storage::pager::PageReader;
use crate::types::{PageId, RowId, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaObjectKind {
    Table,
    Index,
    View,
    Trigger,
}

impl SchemaObjectKind {
    pub fn from_kind_str(s: &str) -> Result<Self> {
        match s {
            "table" => Ok(Self::Table),
            "index" => Ok(Self::Index),
            "view" => Ok(Self::View),
            "trigger" => Ok(Self::Trigger),
            other => Err(Error::Corrupt(format!(
                "unknown sqlite_schema object type '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SchemaRawEntry {
    pub schema_rowid: RowId,
    pub kind: SchemaObjectKind,
    pub name: String,
    pub tbl_name: String,
    pub root_page: Option<PageId>,
    pub sql: Option<String>,
}

/// In-memory database catalog bootstrapped from Page 1 (`sqlite_schema`).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub raw_entries: Vec<SchemaRawEntry>,
    pub tables: Vec<TableMeta>,
    pub indexes: Vec<IndexMeta>,
}

impl Catalog {
    /// Load and validate `sqlite_schema` from `PageId::ROOT`.
    ///
    /// Enforces Level-2 compatibility: rejects `WITHOUT ROWID`, `AUTOINCREMENT`,
    /// `VIRTUAL TABLE`, `TRIGGER`, `VIEW`, `FOREIGN KEY`, autoindexes (`sql IS NULL`),
    /// expression indexes, and partial indexes (`WHERE`) with `Error::UnsupportedFeature`.
    pub fn load(reader: &impl PageReader) -> Result<Self> {
        let rows = scan_table_all(reader, PageId::ROOT)?;
        let mut raw_entries = Vec::with_capacity(rows.len());
        // SQLite tables and indexes have one case-insensitive namespace.
        let mut object_names = HashSet::new();
        let mut object_roots = HashSet::new();

        for (schema_rowid, cols) in rows {
            if cols.len() != 5 {
                return Err(Error::Corrupt(format!(
                    "sqlite_schema row {schema_rowid} has {} columns (expected 5)",
                    cols.len()
                )));
            }
            let kind_str = match &cols[0] {
                Value::Text(s) => s.as_str(),
                _ => return Err(Error::Corrupt("sqlite_schema.type must be TEXT".into())),
            };
            let name = match &cols[1] {
                Value::Text(s) => s.clone(),
                _ => return Err(Error::Corrupt("sqlite_schema.name must be TEXT".into())),
            };
            let tbl_name = match &cols[2] {
                Value::Text(s) => s.clone(),
                _ => return Err(Error::Corrupt("sqlite_schema.tbl_name must be TEXT".into())),
            };
            let root_page = match &cols[3] {
                Value::Integer(n) if *n > 0 => {
                    let n = u32::try_from(*n).map_err(|_| {
                        Error::Corrupt(format!("sqlite_schema.rootpage out of range: {n}"))
                    })?;
                    if n <= PageId::ROOT.get() || n > reader.page_count() {
                        return Err(Error::Corrupt(format!(
                            "sqlite_schema.rootpage {n} outside the user page range"
                        )));
                    }
                    PageId::new(n)
                }
                Value::Integer(0) | Value::Null => None,
                other => {
                    return Err(Error::Corrupt(format!(
                        "invalid sqlite_schema.rootpage {other:?}"
                    )));
                }
            };
            let sql = match &cols[4] {
                Value::Text(s) => Some(s.clone()),
                Value::Null => None,
                _ => {
                    return Err(Error::Corrupt(
                        "sqlite_schema.sql must be TEXT or NULL".into(),
                    ));
                }
            };

            let kind = SchemaObjectKind::from_kind_str(kind_str)?;
            if matches!(kind, SchemaObjectKind::Table | SchemaObjectKind::Index) {
                if !object_names.insert(name.to_ascii_lowercase()) {
                    return Err(Error::Corrupt(format!(
                        "duplicate schema object name '{name}'"
                    )));
                }
                if let Some(root) = root_page
                    && !object_roots.insert(root)
                {
                    return Err(Error::Corrupt(format!("duplicate schema root {root}")));
                }
                if kind == SchemaObjectKind::Table && !name.eq_ignore_ascii_case(&tbl_name) {
                    return Err(Error::Corrupt(format!(
                        "table '{name}' has mismatched sqlite_schema.tbl_name '{tbl_name}'"
                    )));
                }
            }
            raw_entries.push(SchemaRawEntry {
                schema_rowid,
                kind,
                name,
                tbl_name,
                root_page,
                sql,
            });
        }

        let mut tables = Vec::new();
        let mut pending_indexes = Vec::new();

        for entry in &raw_entries {
            match entry.kind {
                SchemaObjectKind::Trigger => {
                    return Err(Error::UnsupportedFeature(format!(
                        "database contains trigger '{}' on table '{}'",
                        entry.name, entry.tbl_name
                    )));
                }
                SchemaObjectKind::View => {
                    return Err(Error::UnsupportedFeature(format!(
                        "database contains view '{}'",
                        entry.name
                    )));
                }
                SchemaObjectKind::Table => {
                    if entry.name.eq_ignore_ascii_case("sqlite_sequence") {
                        return Err(Error::UnsupportedFeature(
                            "AUTOINCREMENT (sqlite_sequence) is not supported".into(),
                        ));
                    }
                    if entry.name.to_ascii_lowercase().starts_with("sqlite_") {
                        return Err(Error::UnsupportedFeature(format!(
                            "internal SQLite table '{}' is not supported",
                            entry.name
                        )));
                    }
                    let root = entry.root_page.ok_or_else(|| {
                        Error::Corrupt(format!("table '{}' has zero rootpage", entry.name))
                    })?;
                    let sql = entry.sql.as_deref().ok_or_else(|| {
                        Error::Corrupt(format!("table '{}' has NULL sql", entry.name))
                    })?;
                    tables.push(parse_create_table_ddl(
                        &entry.name,
                        root,
                        sql,
                        entry.schema_rowid,
                    )?);
                }
                SchemaObjectKind::Index => {
                    let root = entry.root_page.ok_or_else(|| {
                        Error::Corrupt(format!("index '{}' has zero rootpage", entry.name))
                    })?;
                    let Some(sql) = entry.sql.as_deref() else {
                        return Err(Error::UnsupportedFeature(format!(
                            "implicit SQLite autoindex '{}' on '{}' (e.g. UNIQUE / INT PRIMARY KEY constraint index) is not yet supported",
                            entry.name, entry.tbl_name
                        )));
                    };
                    pending_indexes.push((entry, root, sql));
                }
            }
        }

        let mut indexes = Vec::with_capacity(pending_indexes.len());
        for (entry, root, sql) in pending_indexes {
            let tbl = tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&entry.tbl_name))
                .ok_or_else(|| {
                    Error::Corrupt(format!(
                        "index '{}' references missing table '{}'",
                        entry.name, entry.tbl_name
                    ))
                })?;
            indexes.push(parse_create_index_ddl(
                &entry.name,
                tbl,
                root,
                sql,
                entry.schema_rowid,
            )?);
        }

        Ok(Self {
            raw_entries,
            tables,
            indexes,
        })
    }

    pub fn find_table(&self, name: &str) -> Option<&TableMeta> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn indexes_for_table<'a>(
        &'a self,
        table_name: &'a str,
    ) -> impl Iterator<Item = &'a IndexMeta> {
        self.indexes
            .iter()
            .filter(move |ix| ix.table_name.eq_ignore_ascii_case(table_name))
    }
}

/// Parse a stored schema statement through the same token parser used for DDL
/// execution. Unknown schema syntax is unsupported, never silently ignored.
fn parse_schema_statement(sql: &str, name: &str) -> Result<Statement> {
    parse_one_statement(sql).map_err(|err| match err {
        Error::UnsupportedFeature(_) => err,
        Error::Schema(_) => Error::Corrupt(format!("invalid schema '{name}': {err}")),
        _ => Error::UnsupportedFeature(format!("unsupported schema '{name}': {err}")),
    })
}

/// Parse a stored CREATE TABLE, checking identity and the supported constraints.
pub fn parse_create_table_ddl(
    expected_name: &str,
    root_page: PageId,
    sql: &str,
    schema_rowid: RowId,
) -> Result<TableMeta> {
    let Statement::CreateTable(stmt) = parse_schema_statement(sql, expected_name)? else {
        return Err(Error::Corrupt(format!(
            "schema '{expected_name}' is not CREATE TABLE"
        )));
    };
    if !stmt.name.eq_ignore_ascii_case(expected_name) {
        return Err(Error::Corrupt(format!(
            "CREATE TABLE name '{}' does not match schema '{expected_name}'",
            stmt.name
        )));
    }
    let mut columns = Vec::with_capacity(stmt.columns.len());
    for col in stmt.columns {
        let is_rowid_alias =
            col.primary_key && col.declared_type.trim().eq_ignore_ascii_case("INTEGER");
        if col.unique || (col.primary_key && !is_rowid_alias) {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for '{}.{}' is not supported",
                expected_name, col.name
            )));
        }
        let affinity = TypeAffinity::from_declared_type(&col.declared_type);
        columns.push(ColumnMeta {
            name: col.name,
            declared_type: col.declared_type,
            affinity,
            not_null: col.not_null,
            primary_key: col.primary_key,
            is_rowid_alias,
            unique: col.primary_key,
        });
    }
    let rowid_alias_col = columns.iter().position(|c| c.is_rowid_alias);
    Ok(TableMeta {
        name: expected_name.to_string(),
        root_page,
        sql: sql.to_string(),
        columns,
        rowid_alias_col,
        schema_rowid,
    })
}

/// Parse a stored CREATE [UNIQUE] INDEX. In particular, only the UNIQUE
/// keyword immediately after CREATE determines uniqueness, not substrings
/// in table/index names or comments.
pub fn parse_create_index_ddl(
    expected_name: &str,
    table: &TableMeta,
    root_page: PageId,
    sql: &str,
    schema_rowid: RowId,
) -> Result<IndexMeta> {
    let Statement::CreateIndex(stmt) = parse_schema_statement(sql, expected_name)? else {
        return Err(Error::Corrupt(format!(
            "schema '{expected_name}' is not CREATE INDEX"
        )));
    };
    if !stmt.name.eq_ignore_ascii_case(expected_name)
        || !stmt.table_name.eq_ignore_ascii_case(&table.name)
    {
        return Err(Error::Corrupt(format!(
            "CREATE INDEX identity mismatch for '{expected_name}' on '{}'",
            table.name
        )));
    }
    let columns = stmt
        .columns
        .into_iter()
        .map(|(col_name, order)| {
            let (table_col_idx, _) = table.find_column(&col_name).ok_or_else(|| {
                Error::Corrupt(format!(
                    "index '{expected_name}' references unknown column '{col_name}' on '{}'",
                    table.name
                ))
            })?;
            Ok(IndexColumnMeta {
                col_name,
                table_col_idx,
                order,
            })
        })
        .collect::<Result<_>>()?;
    Ok(IndexMeta {
        name: expected_name.to_string(),
        table_name: table.name.clone(),
        root_page,
        unique: stmt.unique,
        columns,
        sql: sql.to_string(),
        schema_rowid,
    })
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use tempfile::NamedTempFile;

    use super::*;
    use crate::storage::io::FileStorage;
    use crate::storage::pager::Pager;

    #[test]
    fn bootstrap_official_sqlite3_catalog_and_reject_unsupported_features() {
        let tmp = NamedTempFile::new().unwrap();
        let sql = "
            CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT NOT NULL, score REAL);
            CREATE TABLE logs(ts INTEGER, payload BLOB);
            CREATE INDEX idx_users_email ON users(email);
        ";
        assert!(
            Command::new("sqlite3")
                .arg(tmp.path())
                .arg(sql)
                .status()
                .unwrap()
                .success()
        );

        let pager = Pager::open(Arc::new(FileStorage::open_main_db(tmp.path()).unwrap())).unwrap();
        let catalog = Catalog::load(&pager).unwrap();
        assert_eq!(catalog.tables.len(), 2);
        assert_eq!(catalog.indexes.len(), 1);

        let users = catalog.find_table("users").unwrap();
        assert_eq!(users.rowid_alias_col, Some(0));
        assert!(users.columns[0].is_rowid_alias);
        assert_eq!(users.columns[1].affinity, TypeAffinity::Text);
        assert_eq!(users.columns[2].affinity, TypeAffinity::Real);

        // Verify WITHOUT ROWID returns UnsupportedFeature (not Corrupt!)
        let tmp_wr = NamedTempFile::new().unwrap();
        assert!(
            Command::new("sqlite3")
                .arg(tmp_wr.path())
                .arg("CREATE TABLE kv(k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;")
                .status()
                .unwrap()
                .success()
        );
        let pager_wr =
            Pager::open(Arc::new(FileStorage::open_main_db(tmp_wr.path()).unwrap())).unwrap();
        assert!(matches!(
            Catalog::load(&pager_wr),
            Err(Error::UnsupportedFeature(_))
        ));

        // Verify TRIGGER returns UnsupportedFeature!
        let tmp_tr = NamedTempFile::new().unwrap();
        assert!(
            Command::new("sqlite3")
                .arg(tmp_tr.path())
                .arg("CREATE TABLE a(x INT); CREATE TRIGGER tr AFTER INSERT ON a BEGIN SELECT 1; END;")
                .status()
                .unwrap()
                .success()
        );
        let pager_tr =
            Pager::open(Arc::new(FileStorage::open_main_db(tmp_tr.path()).unwrap())).unwrap();
        assert!(matches!(
            Catalog::load(&pager_tr),
            Err(Error::UnsupportedFeature(_))
        ));
    }
}
