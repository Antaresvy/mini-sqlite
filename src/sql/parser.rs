use bytes::Bytes;

use crate::catalog::SortOrder;
use crate::error::{Error, Result};
use crate::sql::ast::*;
use crate::sql::lexer::{SpannedToken, Token, tokenize};
use crate::types::Value;

// Shared by live DDL and stored sqlite_schema statements.
const MAX_COLUMN: usize = 2000;

/// Parse a single SQL statement (ignoring trailing optional semicolons).
pub fn parse_one_statement(input: &str) -> Result<Statement> {
    let stmts = parse_statements(input)?;
    if stmts.len() != 1 {
        return Err(Error::Syntax {
            line: 1,
            column: 1,
            message: format!("expected 1 SQL statement, found {}", stmts.len()),
        });
    }
    Ok(stmts.into_iter().next().unwrap())
}

/// Parse one or more semicolon-delimited SQL statements.
pub fn parse_statements(input: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        src: input,
        tokens,
        pos: 0,
    };
    let mut stmts = Vec::new();
    while !parser.at_eof() {
        while parser.eat(&Token::Semicolon) {}
        if parser.at_eof() {
            break;
        }
        stmts.push(parser.parse_stmt()?);
        if !parser.at_eof() && !parser.eat(&Token::Semicolon) {
            return Err(parser.syntax_err("expected ';' between statements"));
        }
        while parser.eat(&Token::Semicolon) {}
    }
    Ok(stmts)
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<SpannedToken>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &SpannedToken {
        self.tokens
            .get(self.pos)
            .unwrap_or(self.tokens.last().unwrap())
    }

    fn peek_tok(&self) -> &Token {
        &self.peek().token
    }

    fn peek_ahead(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .map(|t| &t.token)
            .unwrap_or(&Token::Eof)
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_tok(), Token::Eof)
    }

    fn bump(&mut self) -> SpannedToken {
        let st = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        st
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek_tok() == expected {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token, desc: &str) -> Result<SpannedToken> {
        if self.peek_tok() == expected {
            Ok(self.bump())
        } else {
            let sp = self.peek().span;
            Err(Error::Syntax {
                line: sp.line,
                column: sp.column,
                message: format!("expected {desc}, found {:?}", self.peek_tok()),
            })
        }
    }

    fn expect_ident(&mut self) -> Result<String> {
        let st = self.bump();
        match st.token {
            Token::Ident(name) | Token::QuotedIdent(name) => Ok(name),
            other => Err(Error::Syntax {
                line: st.span.line,
                column: st.span.column,
                message: format!("expected identifier, found {other:?}"),
            }),
        }
    }

    fn syntax_err(&self, msg: impl Into<String>) -> Error {
        let sp = self.peek().span;
        Error::Syntax {
            line: sp.line,
            column: sp.column,
            message: msg.into(),
        }
    }

    fn parse_stmt(&mut self) -> Result<Statement> {
        match self.peek_tok() {
            Token::Select => Ok(Statement::Select(self.parse_select()?)),
            Token::Insert => self.parse_insert(),
            Token::Update => Ok(Statement::Update(self.parse_update()?)),
            Token::Delete => Ok(Statement::Delete(self.parse_delete()?)),
            Token::Create => self.parse_create(),
            Token::Drop => self.parse_drop(),
            Token::Begin => {
                self.bump();
                self.eat(&Token::Transaction);
                Ok(Statement::Begin)
            }
            Token::Commit => {
                self.bump();
                self.eat(&Token::Transaction);
                Ok(Statement::Commit)
            }
            Token::Rollback => {
                self.bump();
                self.eat(&Token::Transaction);
                Ok(Statement::Rollback)
            }
            Token::Explain => {
                self.bump();
                let inner = self.parse_stmt()?;
                Ok(Statement::Explain(Box::new(inner)))
            }
            Token::Pragma => self.parse_pragma(),
            other => Err(self.syntax_err(format!("unexpected start of statement: {other:?}"))),
        }
    }

    fn parse_pragma(&mut self) -> Result<Statement> {
        self.expect(&Token::Pragma, "PRAGMA")?;
        let name = self.expect_ident()?;
        let parenthesized = self.eat(&Token::LParen);
        let value = if parenthesized || self.eat(&Token::Eq) {
            let st = self.bump();
            Some(match st.token {
                Token::Ident(s) | Token::QuotedIdent(s) | Token::String(s) => s,
                Token::Delete if name.eq_ignore_ascii_case("journal_mode") => "delete".into(),
                Token::Integer(i) => i.to_string(),
                other => return Err(self.syntax_err(format!("invalid PRAGMA value {other:?}"))),
            })
        } else {
            None
        };
        if parenthesized {
            self.expect(&Token::RParen, "')' after PRAGMA argument")?;
        }
        Ok(Statement::Pragma { name, value })
    }

    /// Recognize a grammar-only keyword not given its own Token variant;
    /// a QuotedIdent with the same text remains a name.
    fn at_ddl_word(&self, word: &str) -> bool {
        matches!(self.peek_tok(), Token::ReservedKeyword(s) if s.eq_ignore_ascii_case(word))
    }

    fn eat_ddl_word(&mut self, word: &str) -> bool {
        if self.at_ddl_word(word) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn optional_if_not_exists(&mut self) -> Result<bool> {
        if !self.eat(&Token::If) {
            return Ok(false);
        }
        self.expect(&Token::Not, "NOT")?;
        self.expect(&Token::Exists, "EXISTS")?;
        Ok(true)
    }

    fn at_unsupported_column_clause(&self) -> bool {
        [
            "CHECK",
            "DEFAULT",
            "REFERENCES",
            "GENERATED",
            "AUTOINCREMENT",
            "FOREIGN",
        ]
        .iter()
        .any(|word| self.at_ddl_word(word))
            || matches!(self.peek_tok(), Token::As | Token::On)
    }

    fn parse_binary_collation(&mut self) -> Result<()> {
        let collation = self.expect_ident()?;
        if !collation.eq_ignore_ascii_case("BINARY") {
            return Err(Error::UnsupportedFeature(format!(
                "non-BINARY collation {collation}"
            )));
        }
        Ok(())
    }

    fn parse_declared_type(&mut self) -> Result<String> {
        let start = self.peek().span.start;
        let first_quoted = match self.peek_tok() {
            Token::QuotedIdent(name) => Some(name.clone()),
            _ => None,
        };
        let mut parts = 0usize;
        while self.peek_tok().is_identifier()
            && !self.at_ddl_word("CONSTRAINT")
            && !self.at_ddl_word("COLLATE")
            && !self.at_unsupported_column_clause()
        {
            self.expect_ident()?;
            parts += 1;
        }
        if parts == 0 {
            return Ok(String::new());
        }
        let has_parameters = self.eat(&Token::LParen);
        if has_parameters {
            // Validate one or two signed numeric parameters without rebuilding
            // the declaration: SQLite affinity sees its original SQL span.
            for parameter in 0..2 {
                if !self.eat(&Token::Minus) {
                    self.eat(&Token::Plus);
                }
                let num = self.bump();
                if !matches!(num.token, Token::Integer(_) | Token::Float(_)) {
                    return Err(self.syntax_err("expected numeric type parameter"));
                }
                if parameter == 0 && self.eat(&Token::Comma) {
                    continue;
                }
                break;
            }
            self.expect(&Token::RParen, "')' after type parameters")?;
        }
        if let Some(name) = first_quoted {
            // A single quoted type is dequoted as one name, preserving its
            // whitespace. SQLite's dequoting of a larger span can discard
            // trailing tokens; do not guess its affinity or rowid alias.
            // Also reject an explicitly empty/space-only quoted type: unlike
            // an omitted type it has NUMERIC affinity, not BLOB.
            if parts != 1 || has_parameters || name.trim().is_empty() {
                return Err(Error::UnsupportedFeature(
                    "complex or empty quoted column type".into(),
                ));
            }
            return Ok(name);
        }
        // SQLite derives affinity from the raw declared-type span up to the
        // final grammar token, including interior comments and whitespace.
        // A comment after the last type token is not part of the declaration.
        let end = self.tokens[self.pos - 1].span.end;
        Ok(self.src[start..end].to_owned())
    }

    fn parse_table_columns(&mut self) -> Result<Vec<ColumnDef>> {
        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut primary_declared = false;
        let mut table_primary: Option<String> = None;
        loop {
            let named_table_constraint = self.eat_ddl_word("CONSTRAINT");
            if named_table_constraint {
                self.expect_ident()?;
            }
            if self.eat(&Token::Primary) {
                self.expect(&Token::Key, "KEY")?;
                if primary_declared {
                    return Err(self.syntax_err("table has more than one PRIMARY KEY"));
                }
                primary_declared = true;
                self.expect(&Token::LParen, "'(' after table PRIMARY KEY")?;
                let name = self.expect_ident()?;
                // Unlike the column-level PRIMARY KEY DESC exception, a
                // single-column table PRIMARY KEY(id DESC) can alias rowid.
                if !self.eat(&Token::Desc) {
                    self.eat(&Token::Asc);
                }
                if self.eat(&Token::Comma) {
                    return Err(Error::UnsupportedFeature("composite PRIMARY KEY".into()));
                }
                self.expect(&Token::RParen, "')' after table PRIMARY KEY")?;
                table_primary = Some(name);
            } else {
                if named_table_constraint
                    || matches!(self.peek_tok(), Token::Unique)
                    || self.at_ddl_word("CHECK")
                    || self.at_ddl_word("FOREIGN")
                {
                    return Err(Error::UnsupportedFeature(
                        "unsupported table constraint".into(),
                    ));
                }
                if table_primary.is_some() {
                    return Err(self.syntax_err("column definition after table constraint"));
                }
                let name = self.expect_ident()?;
                if columns.len() == MAX_COLUMN {
                    return Err(Error::Schema("too many columns in table".into()));
                }
                if columns.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) {
                    return Err(Error::Schema(format!("duplicate column name: {name}")));
                }
                let declared_type = self.parse_declared_type()?;
                let mut not_null = false;
                let mut primary_key = false;
                let mut unique = false;
                while !matches!(self.peek_tok(), Token::Comma | Token::RParen | Token::Eof) {
                    if self.eat_ddl_word("CONSTRAINT") {
                        self.expect_ident()?;
                    }
                    if self.eat_ddl_word("COLLATE") {
                        self.parse_binary_collation()?;
                        continue;
                    }
                    match self.peek_tok() {
                        Token::Primary => {
                            self.bump();
                            self.expect(&Token::Key, "KEY")?;
                            if primary_declared {
                                return Err(self.syntax_err("table has more than one PRIMARY KEY"));
                            }
                            if self.eat(&Token::Desc) {
                                // SQLite's column-level INTEGER PRIMARY KEY DESC
                                // needs an implicit index: do not misidentify it as a rowid alias.
                                return Err(Error::UnsupportedFeature(
                                    "column PRIMARY KEY DESC".into(),
                                ));
                            }
                            self.eat(&Token::Asc);
                            primary_declared = true;
                            primary_key = true;
                        }
                        Token::Not => {
                            self.bump();
                            self.expect(&Token::Null, "NULL")?;
                            not_null = true;
                        }
                        Token::Unique => {
                            self.bump();
                            unique = true;
                        }
                        Token::Null => {
                            self.bump();
                        }
                        _ => {
                            return Err(Error::UnsupportedFeature(format!(
                                "unsupported column clause: {:?}",
                                self.peek_tok()
                            )));
                        }
                    }
                }
                columns.push(ColumnDef {
                    name,
                    declared_type,
                    not_null,
                    primary_key,
                    unique,
                });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        if columns.is_empty() {
            return Err(self.syntax_err("CREATE TABLE requires at least one column"));
        }
        if let Some(name) = table_primary {
            let column = columns
                .iter_mut()
                .find(|c| c.name.eq_ignore_ascii_case(&name))
                .ok_or_else(|| {
                    Error::Schema(format!("PRIMARY KEY references unknown column {name}"))
                })?;
            column.primary_key = true;
        }
        Ok(columns)
    }

    fn parse_create(&mut self) -> Result<Statement> {
        let start_byte = self.peek().span.start;
        self.expect(&Token::Create, "CREATE")?;
        let unique = self.eat(&Token::Unique);
        match self.peek_tok() {
            Token::Table => {
                if unique {
                    return Err(self.syntax_err("UNIQUE cannot precede TABLE"));
                }
                self.bump();
                let if_not_exists = self.optional_if_not_exists()?;
                let name = self.expect_ident()?;
                self.expect(&Token::LParen, "'('")?;
                let columns = self.parse_table_columns()?;
                let end_tok = self.expect(&Token::RParen, "')'")?;
                let raw_sql = self.src[start_byte..end_tok.span.end].to_string();
                Ok(Statement::CreateTable(CreateTableStmt {
                    name,
                    if_not_exists,
                    columns,
                    raw_sql,
                }))
            }
            Token::Index => {
                self.bump();
                let if_not_exists = self.optional_if_not_exists()?;
                let name = self.expect_ident()?;
                self.expect(&Token::On, "ON")?;
                let table_name = self.expect_ident()?;
                self.expect(&Token::LParen, "'('")?;
                let mut columns = Vec::new();
                loop {
                    let col = self.expect_ident()?;
                    if self.eat_ddl_word("COLLATE") {
                        self.parse_binary_collation()?;
                    }
                    let order = if self.eat(&Token::Desc) {
                        SortOrder::Desc
                    } else {
                        self.eat(&Token::Asc);
                        SortOrder::Asc
                    };
                    if columns.len() == MAX_COLUMN {
                        return Err(Error::Schema("too many columns in index".into()));
                    }
                    columns.push((col, order));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                let end_tok = self.expect(&Token::RParen, "')'")?;
                let raw_sql = self.src[start_byte..end_tok.span.end].to_string();
                Ok(Statement::CreateIndex(CreateIndexStmt {
                    name,
                    table_name,
                    unique,
                    if_not_exists,
                    columns,
                    raw_sql,
                }))
            }
            other => Err(self.syntax_err(format!("expected TABLE or INDEX, found {other:?}"))),
        }
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.expect(&Token::Drop, "DROP")?;
        self.expect(&Token::Table, "TABLE")?;
        let if_exists = if self.eat(&Token::If) {
            self.expect(&Token::Exists, "EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        Ok(Statement::DropTable { name, if_exists })
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect(&Token::Insert, "INSERT")?;
        self.expect(&Token::Into, "INTO")?;
        let table_name = self.expect_ident()?;

        let columns = if self.eat(&Token::LParen) {
            let mut cols = Vec::new();
            while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                cols.push(self.expect_ident()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen, "')'")?;
            Some(cols)
        } else {
            None
        };

        self.expect(&Token::Values, "VALUES")?;
        let mut values = Vec::new();
        loop {
            self.expect(&Token::LParen, "'('")?;
            let mut row = Vec::new();
            while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                row.push(self.parse_expr(0)?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen, "')'")?;
            values.push(row);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Insert(InsertStmt {
            table_name,
            columns,
            values,
        }))
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        self.expect(&Token::Select, "SELECT")?;
        let distinct = self.eat(&Token::Distinct);

        let mut projection = Vec::new();
        loop {
            if self.eat(&Token::Star) {
                projection.push(SelectItem::Wildcard);
            } else if self.peek_tok().is_identifier()
                && *self.peek_ahead(1) == Token::Dot
                && *self.peek_ahead(2) == Token::Star
            {
                let tbl = self.expect_ident()?;
                self.bump(); // .
                self.bump(); // *
                projection.push(SelectItem::TableWildcard(tbl));
            } else {
                let expr = self.parse_expr(0)?;
                let alias = if self.eat(&Token::As) || self.peek_tok().is_identifier() {
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                projection.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }

        let from = if self.eat(&Token::From) {
            Some(self.parse_table_ref()?)
        } else {
            None
        };

        let mut joins = Vec::new();
        loop {
            let kind = if self.eat(&Token::Inner) {
                self.expect(&Token::Join, "JOIN")?;
                JoinKind::Inner
            } else if self.eat(&Token::Left) {
                self.eat(&Token::Outer);
                self.expect(&Token::Join, "JOIN")?;
                JoinKind::Left
            } else if self.eat(&Token::Join) {
                JoinKind::Inner
            } else {
                break;
            };
            if from.is_none() {
                return Err(self.syntax_err("JOIN requires a FROM clause"));
            }
            let right = self.parse_table_ref()?;
            self.expect(&Token::On, "ON")?;
            let on = self.parse_expr(0)?;
            joins.push(JoinClause { kind, right, on });
        }

        let filter = if self.eat(&Token::Where) {
            Some(self.parse_expr(0)?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat(&Token::Group) {
            self.expect(&Token::By, "BY")?;
            loop {
                group_by.push(self.parse_expr(0)?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }

        let having = if self.eat(&Token::Having) {
            Some(self.parse_expr(0)?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat(&Token::Order) {
            self.expect(&Token::By, "BY")?;
            loop {
                let expr = self.parse_expr(0)?;
                let order = if self.eat(&Token::Desc) {
                    SortOrder::Desc
                } else {
                    self.eat(&Token::Asc);
                    SortOrder::Asc
                };
                order_by.push(OrderByItem { expr, order });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }

        let limit = if self.eat(&Token::Limit) {
            Some(self.parse_expr(0)?)
        } else {
            None
        };
        let offset = if self.eat(&Token::Offset) {
            if limit.is_none() {
                return Err(self.syntax_err("OFFSET requires a LIMIT clause"));
            }
            Some(self.parse_expr(0)?)
        } else {
            None
        };

        Ok(SelectStmt {
            distinct,
            projection,
            from,
            joins,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        let name = self.expect_ident()?;
        let alias = if self.eat(&Token::As) || self.peek_tok().is_identifier() {
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok(TableRef { name, alias })
    }

    fn parse_update(&mut self) -> Result<UpdateStmt> {
        self.expect(&Token::Update, "UPDATE")?;
        let table_name = self.expect_ident()?;
        self.expect(&Token::Set, "SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.expect_ident()?;
            self.expect(&Token::Eq, "'='")?;
            let expr = self.parse_expr(0)?;
            assignments.push((col, expr));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let filter = if self.eat(&Token::Where) {
            Some(self.parse_expr(0)?)
        } else {
            None
        };
        Ok(UpdateStmt {
            table_name,
            assignments,
            filter,
        })
    }

    fn parse_delete(&mut self) -> Result<DeleteStmt> {
        self.expect(&Token::Delete, "DELETE")?;
        self.expect(&Token::From, "FROM")?;
        let table_name = self.expect_ident()?;
        let filter = if self.eat(&Token::Where) {
            Some(self.parse_expr(0)?)
        } else {
            None
        };
        Ok(DeleteStmt { table_name, filter })
    }

    /// Pratt operator-precedence parser (`min_bp` = minimum left binding power).
    fn parse_expr(&mut self, min_bp: u8) -> Result<Expr> {
        let mut lhs = match self.peek_tok().clone() {
            Token::Integer(i) => {
                self.bump();
                Expr::Literal(Value::Integer(i))
            }
            Token::Float(f) => {
                self.bump();
                Expr::Literal(Value::from_f64(f))
            }
            Token::String(s) => {
                self.bump();
                Expr::Literal(Value::Text(s))
            }
            Token::Blob(b) => {
                self.bump();
                Expr::Literal(Value::Blob(Bytes::from(b)))
            }
            Token::Null => {
                self.bump();
                Expr::Literal(Value::Null)
            }
            // TRUE/FALSE are identifiers, except that a bare spelling
            // may fall back to a boolean literal during name resolution.
            Token::Ident(name)
                if (name.eq_ignore_ascii_case("true") || name.eq_ignore_ascii_case("false"))
                    && !matches!(self.peek_ahead(1), Token::Dot | Token::LParen) =>
            {
                self.bump();
                Expr::Boolean(name.eq_ignore_ascii_case("true"))
            }
            Token::Plus => {
                self.bump();
                Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(self.parse_expr(70)?),
                }
            }
            Token::Minus => {
                self.bump();
                // SQLite recognizes the exact decimal spelling of i64::MIN,
                // including an operand wrapped in parentheses or unary plus.
                // A general Float token may round to the same value, so check
                // the tokens consumed by the operand, not merely its f64 value.
                let start = self.pos;
                let rhs = self.parse_expr(70)?;
                // A leading minus cannot negate the high-bit hex minimum.
                // Check the spelling to leave -(-9223372036854775808) alone.
                let operand = &self.tokens[start..self.pos];
                if operand
                    .iter()
                    .any(|t| matches!(t.token, Token::Integer(i64::MIN)))
                    && operand.iter().all(|t| {
                        matches!(
                            t.token,
                            Token::Integer(i64::MIN) | Token::Plus | Token::LParen | Token::RParen
                        )
                    })
                {
                    return Err(self.syntax_err("hex literal too big"));
                }
                let mut magnitude_seen = false;
                let exact_magnitude = self.tokens[start..self.pos].iter().all(|token| match token
                    .token
                {
                    Token::LParen | Token::RParen | Token::Plus => true,
                    Token::Float(_)
                        if !magnitude_seen
                            && self.src[token.span.start..token.span.end]
                                .replace('_', "")
                                .trim_start_matches('0')
                                == "9223372036854775808" =>
                    {
                        magnitude_seen = true;
                        true
                    }
                    _ => false,
                }) && magnitude_seen;
                if exact_magnitude {
                    Expr::Literal(Value::Integer(i64::MIN))
                } else {
                    Expr::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(rhs),
                    }
                }
            }
            Token::Not => {
                self.bump();
                let rhs = self.parse_expr(25)?;
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(rhs),
                }
            }
            Token::LParen => {
                self.bump();
                let inner = self.parse_expr(0)?;
                self.expect(&Token::RParen, "')'")?;
                inner
            }
            Token::Ident(name) | Token::QuotedIdent(name) => {
                self.bump();
                if self.eat(&Token::LParen) {
                    let distinct = self.eat(&Token::Distinct);
                    let (wildcard, args) = if self.eat(&Token::Star) {
                        (true, Vec::new())
                    } else if *self.peek_tok() == Token::RParen {
                        (false, Vec::new())
                    } else {
                        let mut a = Vec::new();
                        loop {
                            a.push(self.parse_expr(0)?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        (false, a)
                    };
                    self.expect(&Token::RParen, "')'")?;
                    Expr::FuncCall {
                        name: name.to_ascii_uppercase(),
                        distinct,
                        wildcard,
                        args,
                    }
                } else if self.eat(&Token::Dot) {
                    let col = self.expect_ident()?;
                    Expr::Column {
                        table: Some(name),
                        name: col,
                    }
                } else {
                    Expr::Column { table: None, name }
                }
            }
            other => {
                return Err(self.syntax_err(format!("unexpected token in expression: {other:?}")));
            }
        };

        loop {
            // Postfix `IS [NOT] NULL`
            if *self.peek_tok() == Token::Is && min_bp <= 30 {
                self.bump();
                let negated = self.eat(&Token::Not);
                self.expect(&Token::Null, "NULL")?;
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated,
                };
                continue;
            }

            let Some((op, l_bp, r_bp)) = infix_binding_power(self.peek_tok()) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.bump();
            let rhs = self.parse_expr(r_bp)?;
            lhs = Expr::Binary {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }
}

fn infix_binding_power(tok: &Token) -> Option<(BinaryOp, u8, u8)> {
    match tok {
        Token::Or => Some((BinaryOp::Or, 10, 11)),
        Token::And => Some((BinaryOp::And, 20, 21)),
        Token::Eq => Some((BinaryOp::Eq, 30, 31)),
        Token::Ne => Some((BinaryOp::Ne, 30, 31)),
        Token::Lt => Some((BinaryOp::Lt, 40, 41)),
        Token::Le => Some((BinaryOp::Le, 40, 41)),
        Token::Gt => Some((BinaryOp::Gt, 40, 41)),
        Token::Ge => Some((BinaryOp::Ge, 40, 41)),
        Token::Like => Some((BinaryOp::Like, 30, 31)),
        Token::Concat => Some((BinaryOp::Concat, 65, 66)),
        Token::Plus => Some((BinaryOp::Add, 50, 51)),
        Token::Minus => Some((BinaryOp::Sub, 50, 51)),
        Token::Star => Some((BinaryOp::Mul, 60, 61)),
        Token::Slash => Some((BinaryOp::Div, 60, 61)),
        Token::Percent => Some((BinaryOp::Mod, 60, 61)),
        _ => None,
    }
}
