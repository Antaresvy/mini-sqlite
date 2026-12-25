use crate::catalog::index::{IndexColumnMeta, IndexMeta, SortOrder};
use crate::catalog::table::{ColumnMeta, TableMeta, TypeAffinity};
use crate::error::{Error, Result};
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
                Value::Integer(n) if *n > 0 => PageId::new(*n as u32),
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
                    if entry.name.starts_with("sqlite_") {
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

/// Parse `CREATE TABLE ...` stored in `sqlite_schema`, validating unsupported SQLite DDL clauses.
pub fn parse_create_table_ddl(
    expected_name: &str,
    root_page: PageId,
    sql: &str,
    schema_rowid: RowId,
) -> Result<TableMeta> {
    let upper = sql.to_ascii_uppercase();
    if upper.contains("VIRTUAL") && upper.find("VIRTUAL") < upper.find('(') {
        return Err(Error::UnsupportedFeature(format!(
            "virtual table '{expected_name}' is not supported"
        )));
    }

    let open_paren = sql.find('(').ok_or_else(|| {
        Error::Corrupt(format!(
            "malformed CREATE TABLE SQL for '{expected_name}': {sql}"
        ))
    })?;
    let close_paren = sql.rfind(')').ok_or_else(|| {
        Error::Corrupt(format!(
            "malformed CREATE TABLE SQL for '{expected_name}': {sql}"
        ))
    })?;
    if close_paren <= open_paren {
        return Err(Error::Corrupt(format!(
            "mismatched parentheses in CREATE TABLE '{expected_name}'"
        )));
    }

    let trailer = sql[close_paren + 1..].to_ascii_uppercase();
    if trailer.contains("WITHOUT") && trailer.contains("ROWID") {
        return Err(Error::UnsupportedFeature(format!(
            "WITHOUT ROWID table '{expected_name}' is not supported"
        )));
    }
    if trailer.contains("STRICT") {
        return Err(Error::UnsupportedFeature(format!(
            "STRICT table '{expected_name}' is not supported"
        )));
    }

    let body = &sql[open_paren + 1..close_paren];
    let items = split_top_level_commas(body);
    let mut columns = Vec::new();
    let mut table_pk_cols: Vec<String> = Vec::new();

    for raw_item in items {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        let tokens = tokenize_ddl_item(item);
        if tokens.is_empty() {
            continue;
        }
        let first_up = tokens[0].to_ascii_uppercase();
        if matches!(
            first_up.as_str(),
            "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN"
        ) {
            let joined_up = tokens
                .iter()
                .map(|t| t.to_ascii_uppercase())
                .collect::<Vec<_>>();
            if joined_up
                .iter()
                .any(|t| t == "FOREIGN" || t == "REFERENCES")
            {
                return Err(Error::UnsupportedFeature(format!(
                    "FOREIGN KEY constraint on table '{expected_name}' is not supported"
                )));
            }
            if joined_up.iter().any(|t| t == "CHECK") {
                return Err(Error::UnsupportedFeature(format!(
                    "CHECK constraint on table '{expected_name}' is not supported"
                )));
            }
            if let Some(pk_pos) = joined_up.iter().position(|t| t == "PRIMARY") {
                // Extract parenthesized PK column list from item
                if let (Some(lp), Some(rp)) = (item.find('('), item.rfind(')'))
                    && rp > lp
                {
                    for c in split_top_level_commas(&item[lp + 1..rp]) {
                        table_pk_cols.push(unquote_ident(c.trim()));
                    }
                } else {
                    let _ = pk_pos;
                }
            }
            continue;
        }

        let col_name = unquote_ident(&tokens[0]);
        let upper_tokens: Vec<String> =
            tokens[1..].iter().map(|t| t.to_ascii_uppercase()).collect();

        if upper_tokens.iter().any(|t| t == "AUTOINCREMENT") {
            return Err(Error::UnsupportedFeature(format!(
                "AUTOINCREMENT on '{expected_name}.{col_name}' is not supported"
            )));
        }
        if upper_tokens.iter().any(|t| t == "REFERENCES") {
            return Err(Error::UnsupportedFeature(format!(
                "FOREIGN KEY REFERENCES on '{expected_name}.{col_name}' is not supported"
            )));
        }
        if upper_tokens.iter().any(|t| t == "CHECK") {
            return Err(Error::UnsupportedFeature(format!(
                "column CHECK constraint on '{expected_name}.{col_name}' is not supported"
            )));
        }
        if upper_tokens.iter().any(|t| t == "DEFAULT") {
            return Err(Error::UnsupportedFeature(format!(
                "column DEFAULT value on '{expected_name}.{col_name}' is not supported"
            )));
        }
        if upper_tokens.iter().any(|t| t == "GENERATED" || t == "AS") {
            return Err(Error::UnsupportedFeature(format!(
                "generated column '{expected_name}.{col_name}' is not supported"
            )));
        }
        if upper_tokens.iter().any(|t| t == "COLLATE") {
            let pos = upper_tokens.iter().position(|t| t == "COLLATE").unwrap();
            if upper_tokens.get(pos + 1).map(String::as_str) != Some("BINARY") {
                return Err(Error::UnsupportedFeature(format!(
                    "non-BINARY COLLATE on '{expected_name}.{col_name}' is not supported"
                )));
            }
        }

        // Declared type consists of tokens before any column constraint keyword.
        let mut type_end = 0usize;
        while type_end < upper_tokens.len() {
            if matches!(
                upper_tokens[type_end].as_str(),
                "PRIMARY"
                    | "NOT"
                    | "NULL"
                    | "UNIQUE"
                    | "CHECK"
                    | "DEFAULT"
                    | "COLLATE"
                    | "REFERENCES"
                    | "CONSTRAINT"
                    | "GENERATED"
                    | "AS"
            ) {
                break;
            }
            type_end += 1;
        }
        let declared_type = tokens[1..1 + type_end].join(" ");
        let affinity = TypeAffinity::from_declared_type(&declared_type);

        let is_pk = upper_tokens
            .windows(2)
            .any(|w| w[0] == "PRIMARY" && w[1] == "KEY");
        let is_pk_desc = upper_tokens
            .windows(3)
            .any(|w| w[0] == "PRIMARY" && w[1] == "KEY" && w[2] == "DESC");
        let not_null = upper_tokens
            .windows(2)
            .any(|w| w[0] == "NOT" && w[1] == "NULL");
        let unique = upper_tokens.iter().any(|t| t == "UNIQUE") || is_pk;

        // Per SQLite spec: ONLY exact `INTEGER PRIMARY KEY` (not `INT PRIMARY KEY` or `PRIMARY KEY DESC`) aliases `rowid`.
        let is_exact_integer = declared_type.eq_ignore_ascii_case("INTEGER");
        let is_rowid_alias = is_pk && is_exact_integer && !is_pk_desc;

        columns.push(ColumnMeta {
            name: col_name,
            declared_type,
            affinity,
            not_null,
            primary_key: is_pk,
            is_rowid_alias,
            unique,
        });
    }

    // Apply table-level single-column `PRIMARY KEY (id)`: if declared type is exact `INTEGER`, it also aliases `rowid`!
    if table_pk_cols.len() == 1 {
        let pk_name = &table_pk_cols[0];
        if let Some(col) = columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(pk_name))
        {
            col.primary_key = true;
            col.unique = true;
            if col.declared_type.eq_ignore_ascii_case("INTEGER") {
                col.is_rowid_alias = true;
            }
        }
    } else if table_pk_cols.len() > 1 {
        return Err(Error::UnsupportedFeature(format!(
            "composite PRIMARY KEY on table '{expected_name}' is not supported"
        )));
    }

    let pk_count = columns.iter().filter(|c| c.primary_key).count();
    if pk_count > 1 {
        for c in &mut columns {
            c.is_rowid_alias = false;
        }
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

pub fn parse_create_index_ddl(
    expected_name: &str,
    table: &TableMeta,
    root_page: PageId,
    sql: &str,
    schema_rowid: RowId,
) -> Result<IndexMeta> {
    let open_paren = sql.find('(').ok_or_else(|| {
        Error::Corrupt(format!("malformed CREATE INDEX SQL for '{expected_name}'"))
    })?;
    let close_paren = sql.rfind(')').ok_or_else(|| {
        Error::Corrupt(format!("malformed CREATE INDEX SQL for '{expected_name}'"))
    })?;
    let prefix_up = sql[..open_paren].to_ascii_uppercase();
    let unique = prefix_up.split_whitespace().nth(1) == Some("UNIQUE");

    let trailer_up = sql[close_paren + 1..].to_ascii_uppercase();
    if trailer_up.contains("WHERE") {
        return Err(Error::UnsupportedFeature(format!(
            "partial index '{expected_name}' (WITH WHERE clause) is not supported"
        )));
    }

    let inside = &sql[open_paren + 1..close_paren];
    let parts = split_top_level_commas(inside);
    let mut columns = Vec::with_capacity(parts.len());

    for raw in parts {
        let trimmed = raw.trim();
        if trimmed.contains('(') || trimmed.contains('+') || trimmed.contains('-') {
            return Err(Error::UnsupportedFeature(format!(
                "expression index '{expected_name}' is not supported"
            )));
        }
        let toks = tokenize_ddl_item(trimmed);
        if toks.is_empty() {
            return Err(Error::Corrupt(format!(
                "empty column in CREATE INDEX '{expected_name}'"
            )));
        }
        if toks.iter().any(|t| t.eq_ignore_ascii_case("COLLATE")) {
            let pos = toks
                .iter()
                .position(|t| t.eq_ignore_ascii_case("COLLATE"))
                .unwrap();
            if toks.get(pos + 1).map(|s| s.to_ascii_uppercase()).as_deref() != Some("BINARY") {
                return Err(Error::UnsupportedFeature(format!(
                    "non-BINARY collation on index '{expected_name}' is not supported"
                )));
            }
        }
        let col_name = unquote_ident(&toks[0]);
        let mut order = SortOrder::Asc;
        for t in &toks[1..] {
            if t.eq_ignore_ascii_case("DESC") {
                order = SortOrder::Desc;
            } else if t.eq_ignore_ascii_case("ASC") {
                order = SortOrder::Asc;
            }
        }
        let (table_col_idx, _) = table.find_column(&col_name).ok_or_else(|| {
            Error::Corrupt(format!(
                "index '{expected_name}' references unknown column '{col_name}' on '{}'",
                table.name
            ))
        })?;
        columns.push(IndexColumnMeta {
            col_name,
            table_col_idx,
            order,
        });
    }

    Ok(IndexMeta {
        name: expected_name.to_string(),
        table_name: table.name.clone(),
        root_page,
        unique,
        columns,
        sql: sql.to_string(),
        schema_rowid,
    })
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut start = 0usize;

    for (idx, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' | '`' => in_quote = Some(ch),
            '[' => in_quote = Some(']'),
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                result.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    result.push(&s[start..]);
    result
}

fn tokenize_ddl_item(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if matches!(ch, '"' | '\'' | '`' | '[') {
            let end_q = if ch == '[' { ']' } else { ch };
            let mut tok = String::new();
            tok.push(chars.next().unwrap());
            for c in chars.by_ref() {
                tok.push(c);
                if c == end_q {
                    break;
                }
            }
            out.push(tok);
        } else if matches!(ch, '(' | ')') {
            out.push(chars.next().unwrap().to_string());
        } else {
            let mut tok = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || matches!(c, '(' | ')') {
                    break;
                }
                tok.push(chars.next().unwrap());
            }
            out.push(tok);
        }
    }
    out
}

pub fn unquote_ident(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('`') && s.ends_with('`'))
            || (s.starts_with('[') && s.ends_with(']'))
            || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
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
