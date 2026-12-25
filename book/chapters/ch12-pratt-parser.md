# 第 12 章：递归下降与 Pratt 表达式语法分析器

> **运行版本**　章末独立实验使用 `ch12`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

第 11 章的词法分析器已经把一维 SQL 文本切分成了带有精确行列与字节跨度的 `Vec<SpannedToken>`。但扁平的 Token 序列里还没有结构——编译器并不知道 `1 + 2 * 3` 应该先算乘法，也不知道 `NOT a IS NULL AND b = 1` 中 `NOT` 到底修饰 `a` 还是修饰整个 `a IS NULL`。

本章我们将构建 SQL 编译器的第二道核心关卡：**语法分析器（Parser）**，由 `src/sql/ast.rs`（强类型抽象语法树）和 `src/sql/parser.rs`（混合解析引擎）共同构成：
- **外层语句（DDL / DML / 事务控制）**：采用直观、易调试的**递归下降（Recursive Descent）**解析 `CREATE TABLE`、`CREATE INDEX`、`DROP TABLE`、`INSERT`、`SELECT`（含 `JOIN` / `GROUP BY` / `HAVING` / `ORDER BY` / `LIMIT` / `OFFSET`）、`UPDATE`、`DELETE`、`BEGIN/COMMIT/ROLLBACK`、`EXPLAIN`、`PRAGMA`；
- **内层表达式（Expressions）**：采用优雅、无左递归膨胀的 **Pratt 运算符优先级解析（Top-Down Operator Precedence Parsing）**，用一张 15 行的绑定力表统一处理一元前缀、二元中缀与 `IS [NOT] NULL` 后缀运算符；
- **SQLite 兼容契约守卫**：利用第 11 章的 `Span` 字节偏移原样提取 `raw_sql` 写入 `sqlite_schema`，并在 `CREATE TABLE` 执行边界主动拦截隐式 `UNIQUE` / `INT PRIMARY KEY` 自动索引陷阱，避免已知的隐式索引遗漏问题。

---

## 12.1 观察官方 `sqlite3`：表达式优先级与隐式 Autoindex 陷阱

先用官方 `sqlite3` 做两个极具启发性的实验：

```bash
sqlite3 :memory: <<'SQL'
-- 实验 1：观察 SQLite 运算符优先级（NOT vs IS NULL vs AND vs OR）
SELECT NOT NULL IS NULL;           -- 0 (等价于 NOT (NULL IS NULL) = NOT 1 = 0)
SELECT 1 + 2 * 3, (1 + 2) * 3;     -- 7|9
SELECT 'a' || 'b' = 'ab';          -- 1 (|| 优先级高于 =)

-- 实验 2：观察 INTEGER PRIMARY KEY vs INT PRIMARY KEY / UNIQUE 的本质区别！
CREATE TABLE t_rowid(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE t_intpk(id INT PRIMARY KEY, name TEXT);
CREATE TABLE t_uniq(id INTEGER PRIMARY KEY, email TEXT UNIQUE);
SELECT type, name, tbl_name, rootpage, coalesce(sql,'') FROM sqlite_schema ORDER BY rowid;
SQL
```

<!-- measured:12 -->

**本机实测**　第 12.1 节实验 2 的 SQLite 目录记录。

```text
table|t_rowid|t_rowid|2|CREATE TABLE t_rowid(id INTEGER PRIMARY KEY, name TEXT)
table|t_intpk|t_intpk|3|CREATE TABLE t_intpk(id INT PRIMARY KEY, name TEXT)
index|sqlite_autoindex_t_intpk_1|t_intpk|4|
table|t_uniq|t_uniq|5|CREATE TABLE t_uniq(id INTEGER PRIMARY KEY, email TEXT UNIQUE)
index|sqlite_autoindex_t_uniq_1|t_uniq|6|
```

<!-- end:12 -->


看到了吗？在 SQLite 规范里：
- **只有精确写为单列 `INTEGER PRIMARY KEY`**（而不是 `INT PRIMARY KEY`！）才是 Table B+Tree 原生 `rowid` 的别名，**不生成任何额外索引页**；
- 一旦用户写了 `INT PRIMARY KEY`、`TEXT PRIMARY KEY` 或列级 `UNIQUE`，官方 `sqlite3` 会在 `sqlite_schema` 里偷偷插入一条 `sql IS NULL` 的 **`sqlite_autoindex_*`** 隐式 Index B-Tree 记录！
- 如果我们的教学引擎在解析 `CREATE TABLE` 时照单全收地把 `CREATE TABLE t(id INT PRIMARY KEY)` 写进 `sqlite_schema`，却没有同步创建对应的 `sqlite_autoindex_t_1` 索引树，官方 `sqlite3` 打开这个文件后会发现 Schema 声明和物理索引树不一致，直接产生损坏或约束静默失效！

记住这个重要发现，我们将在 12.7 节看到 `mini-sqlite` 如何优雅地守住这条底线。

---

## 12.2 AST 设计与 Rust `E0072` 递归类型难题

打开 `src/sql/ast.rs`。我们先定义顶层 `Statement` 与各语句节点：

```rust
use crate::catalog::SortOrder;
use crate::types::Value;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable(CreateTableStmt),
    CreateIndex(CreateIndexStmt),
    DropTable { name: String, if_exists: bool },
    Insert(InsertStmt),
    Select(SelectStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Begin,
    Commit,
    Rollback,
    Explain(Box<Statement>),
    Pragma { name: String, value: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    pub raw_sql: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub declared_type: String,
    pub not_null: bool,
    pub primary_key: bool,
    pub unique: bool,
}
```

再来看最核心的表达式抽象语法树 `Expr`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Like,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value),
    Boolean(bool),
    Column {
        table: Option<String>,
        name: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    FuncCall {
        name: String,
        distinct: bool,
        wildcard: bool,
        args: Vec<Expr>,
    },
}
```

> **🦀 Rust 惯用法与避坑：为什么 `Box<Expr>` 必不可少（解决 `E0072`）？**
> 如果你尝试把 `Binary` 写成 `Binary { left: Expr, op: BinaryOp, right: Expr }`，Rust 编译器会立刻抛出经典错误 `error[E0072]: recursive type 'Expr' has infinite size`。
> 原因在于 Rust 的枚举默认**按值内联（inline by value）**布局在栈上，其大小等于最大变体大小加上 discriminant 标签。如果 `Expr` 直接包含两个 `Expr`，它的字节大小满足方程 size(Expr) ≥ 2 × size(Expr)，编译期无法收敛。
> 用 `Box<Expr>` 把子节点放到堆上后，`Box<Expr>` 在 64 位平台上是一个固定 8 字节的独占指针（非空、可优化 niche），枚举大小瞬间收敛为常数！同理，`Statement::Explain(Box<Statement>)` 也使用了 `Box` 打破自递归，而 `FuncCall { args: Vec<Expr> }` 之所以不需要 `Box`，是因为 `Vec<T>` 内部本身就是 `(ptr, cap, len)` 三元组指针，同样具有固定大小（24 字节）。

---

## 12.3 `Parser` 游标基元与多语句切分

来看 `src/sql/parser.rs` 的入口与核心辅助方法。`Parser<'a>` 借用了原始源码 `&'a str`（用于截取 `raw_sql`），并持有第 11 章产出的 `Vec<SpannedToken>` 与当前下标 `pos`：

```rust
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
```

`Parser` 的 6 个基元方法让后续所有递归下降代码读起来像自然语言一样清爽：

```rust
impl<'a> Parser<'a> {
    fn peek(&self) -> &SpannedToken {
        self.tokens.get(self.pos).unwrap_or(self.tokens.last().unwrap())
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
}
```

在 v3 中，多语句切分还必须验证真正存在分号边界（除非已到 EOF）。否则像 `CREATE TABLE t(a) CREATE INDEX ix ON t(a)` 这种缺少分隔符的输入可能被误接受为两个 SQL；存储层的 DDL 重解析也就失去了严格消费输入的防线。

注意 `eat` 与 `expect` 的分工：
- `eat(&Token::Distinct)` 用于**可选子句**（有就吃掉并返回 `true`，没有就不动游标返回 `false`）；
- `expect(&Token::RParen, "')'")?` 用于**必选语法锚点**（不匹配时立刻借助 `self.peek().span` 抛出精确的行列语法错误）。

---

## 12.4 递归下降解析 DDL 与 DML 语句

顶层 `parse_stmt` 只需根据当前首个 Token 分发到对应子方法（LL(1)）：

```rust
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
```

### 捕获 `raw_sql` 字节切片存入 `sqlite_schema`

在 SQLite 中，`sqlite_schema` 的第 5 列 `sql` 存储的是**可重解析的 CREATE DDL 文本**，官方会规范化一部分 DDL（例如 `create table if not exists t(v)` 存为 `CREATE TABLE t(v)`）。mini 保存经验证的输入片段，不承诺与官方目录字节完全相同。当用户写 `CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);` 时，我们完全不需要把 AST 费力地重新 pretty-print 成字符串，只需在 `parse_create` 开头记录 `start_byte = self.peek().span.start`，在末尾吃掉闭合括号 `end_tok = self.expect(&Token::RParen, "')'")?` 后，直接对源码做切片：

```rust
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
```

这样做的额外好处是多词类型（如 `DOUBLE PRECISION` 或 `UNSIGNED BIG INT`）在 ColumnDef 中保留类型名，Schema 中则保留原始 raw_sql。我们还必须完整验证类型定义和 DDL 语句尾部，不能认为保留字符串就等于理解了所有 SQLite 语法。

### 语法状态不可在 AST 布尔槽位中丢失

上一节的解析规则看起来只需把 PRIMARY KEY 映射成 ColumnDef.primary_key=true。但第三轮实际回归中的错误正来自这里：

```sql
CREATE TABLE t(a INTEGER PRIMARY KEY PRIMARY KEY);
```

如果 parser 每吃一次 PRIMARY KEY 都执行 `primary_key = true`，两次声明与一次声明将产生完全相同的 AST。等到执行器计算「有多少个 column.primary_key=true」时，它会看见 1 而不是 2，重复约束已从 AST 中消失。SQLite 对这条语句返回「table has more than one primary key」。我们必须在还持有完整 token 流时判定。

更一般地，表级和列级 PRIMARY KEY 要共用一个状态变量。下面这些定义都是重复主键，而不允许因两个约束引用同一列就默默合并：

```sql
CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY);
CREATE TABLE t(a INTEGER PRIMARY KEY, PRIMARY KEY(a));
CREATE TABLE t(a INTEGER, PRIMARY KEY(a), PRIMARY KEY(a));
```

`primary_declared` 属于一张表的解析上下文，而不是某个列。解析器每遇到一个合法的 PRIMARY KEY，就检查此前是否已经解析过一个主键声明。表级单列主键还必须在读完定义列表后绑定到真实存在的列；对复合主键需要额外的隐式索引，我们在该语法位置拒绝。这个边界比最终数 bool 更强。

```rust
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
```

在读取一个列定义前，我们先消费可选的 CONSTRAINT 名称；这只是当前语法中受支持的约束名称，不表示支持任意命名约束。列级 `PRIMARY KEY DESC` 明确拒绝（不会成为 rowid 别名），但表级 `PRIMARY KEY(a DESC)` 保留正常 rowid 别名语义。对未实现的 DEFAULT、CHECK、REFERENCES、GENERATED、AS、AUTOINCREMENT 等约束，parser 不能把它们误当成声明类型的一部分然后忽略。

类型名本身是另一个观察点。SQLite 支持很多非固定类型名称，甚至多词名 `DOUBLE PRECISION`。因此语法解析器并不会枚举所有有效类型，而是读取声明中尚不构成约束的标识符，再消费可选的一个或两个数值参数，比如 `DECIMAL(10,2)`。这对 Catalog 的 TypeAffinity 判定已足够。因为 lexer 将带引号名称构造为独立的 Token::QuotedIdent，`at_ddl_word` 只匹配 Token::ReservedKeyword 中尚无专用枚举项的关键字。无需再从 Span 猜测某个 Ident 是否被引用。带引号的 `"constraint"` 是标识符，不是语法关键字。

### 12.4 中的名称解析：已识别关键字也必须拒绝错误用法

v4 进一步收紧名称位置。旧 parser 的 `expect_ident()` 接受一切 lexer 归为 Ident 的词，导致未实现的关键字可能变成列名或索引名，写入无法被官方 SQLite 解析的 sqlite_schema。例如 DEFAULT 关键字没有专用 Token，而 BETWEEN 运算符尚未实现，旧 Lexer 让二者作为普通 Ident 通过了 CREATE TABLE 和 CREATE INDEX。

现在 Lexer 根据官方 SQLite 关键字清单区分三类：Ident（普通未引用名称）、QuotedIdent（明确引用的名称）、ReservedKeyword 或其他专用语法 Token（关键字）。`expect_ident` 只接受前两种。未实现的关键字不能冒充合法名称，但同名引用标识符依然完全可读写。

```rust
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

    fn at_ddl_word(&self, word: &str) -> bool {
        matches!(self.peek_tok(), Token::ReservedKeyword(s) if s.eq_ignore_ascii_case(word))
    }
```

注意 `at_ddl_word("CONSTRAINT")` 不会匹配列名 `"CONSTRAINT"`。后者为 QuotedIdent；前者为 ReservedKeyword，供 DDL 解析器决定约束分支。类似地，`DEFAULT` 在列类型后出现时不能被 `parse_declared_type` 当成多词类型的一部分；当前支持子集尚不实现默认值约束，所以必须明确拒绝。

这一原则也贯穿 SELECT 的列引用、表通配符与别名、INSERT 列名列表、UPDATE 赋值、DROP TABLE。识别名称的 helper 统一使用 `Token::is_identifier()`；不能只修 CREATE TABLE 却使刚建好的 `"select"` 表无法被查询。例如 `SELECT "q".* FROM "select" AS "q"` 的第一个 token 为 QuotedIdent，必须沿着通配符规则而非 FunctionCall 或 Literal 分支。

实际验证：

```bash
cargo test --offline --locked --test v4_review unquoted_keyword
cargo test --offline --locked --test identifier_regression
```

前一命令覆盖两个原样保留的 v4 反例，后一命令扩展到名称位置的多组关键字、引用、内部转义、Unicode 与外部文件重开。兼容性边界更严格：SQLite 完整文法会在某些位置允许裸关键字变成名称，本项目不实现这一回退机制，仅明确要求引用它们。旧数据库中的这类裸关键字定义可拒绝打开，但不能被错误解释后继续写入。

### 类型声明的原始拼写是 SQL 语义的一部分

Lexer 跳过注释，不意味着 Parser 可以将类型 token 以空格连接后替代原始声明。SQLite 的声明类型来自起始到最终语法 token 之间的原始文本：`FOO /* TEXT */ BAR` 中的 TEXT 参与亲和性判定，`FOO /* TEXT */` 的 TEXT 在最后一个类型 token 之后，不参与判定。参数中的空格及注释也必须保留；仅检查参数是一个或两个合法数字，而不重建其拼写。

位于开头的单个非空引用类型使用解码后的名称，并保留其中的首尾空格。`"INTEGER "` 类型具有整数亲和性，但不是精确的 INTEGER rowid 别名。当前版本拒绝以引用类型起首并含多个名称或参数，以及解码为空或纯空白的引用类型（`""`、`" "`、`[]`、双反引号空名）；它们不能和省略类型（BLOB affinity）混淆。这个拒绝是当前子集的兼容边界，不是 SQLite 本身的语法限制。否则可能因写入值的存储类错误而导致官方 SQLite 的索引完整性检查失败。

最终 main 的实际 Parser 方法如下。注意记录 start/end 的同时依旧完整消费、验证语法，不能为了保存原始 span 而接受任意非法 token：

```rust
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
```

以下实验使用最终 main，先由 Rust 创建库，明确正常关闭后，用官方 SQLite 查询真实磁盘内容与完整性：

```bash
lab=$(mktemp -d)
db="$lab/affinity.db"
cargo run --offline --locked -q -- "$db" "CREATE TABLE t(
  a FOO /* TEXT */ BAR,b FOO /* TEXT */,c \"INTEGER \",d FOO(1 /* TEXT */));
  INSERT INTO t VALUES('001','001','001','001');"
sqlite3 -init /dev/null -list "$db" '
  SELECT typeof(a),quote(a),typeof(b),quote(b),typeof(c),quote(c),typeof(d),quote(d) FROM t;
  PRAGMA integrity_check;'
```

**本机实测**（SQLite 3.55.0）：四列的存储类和值与官方新建库完全相同；最后一行是磁盘完整性检查。

```text
text|'001'|integer|1|integer|1|text|'001'
ok
```

再运行：

```bash
cargo test --offline --locked --test v6_type_affinity_edges
```

五项回归覆盖中间及尾部注释、引用特殊类型的成功或明确拒绝、空类型与省略类型，以及打开外部数据库后继续更新和建索引。禁止把复杂类型猜成某种亲和性后继续写入不确定的库。

### 索引定义的唯一性来自结构位置

CREATE INDEX 和 CREATE UNIQUE INDEX 的分歧由 parse_create 的开头决定：先吃 CREATE，然后只在紧接该 token 的位置消费可选 Token::Unique。词法分析器已经去掉注释、识别出标识符，所以索引叫 `nonunique_idx`、名字带空格 `"ordinary UNIQUE"`，或使用 `CREATE /* UNIQUE */ INDEX` 时，unique 都为 false。

需要强调这是 DDL 执行与磁盘目录重开共用的解析入口。第 8 章曾经通过切分字符串重构 Catalog，但不可能在正式版本里继续保留两套规则；否则一次在 Parser 里正确创建的普通索引，又可能被 Catalog 的子串检测当成 UNIQUE。重开数据库不应该改变约束，统一 AST 解析规则才是合理结构。

| DDL 输入 | 解析关键状态 | 预期 |
| :--- | :--- | :--- |
| `CREATE INDEX nonunique_idx ON t(a)` | unique=false | 普通索引 |
| `CREATE /* UNIQUE */ INDEX "UNIQUE" ON t(a)` | unique=false | 普通索引 |
| `CREATE UNIQUE INDEX ordinary ON t(a)` | unique=true | 唯一索引 |
| `CREATE INDEX ix ON t(a COLLATE BINARY DESC)` | index column order=Desc | 支持 |
| `CREATE INDEX ix ON t(a COLLATE NOCASE)` | 未支持 collation | 拒绝 |
| `CREATE INDEX ix ON t(a) WHERE a>0` | 语句尚未完整结束 | 拒绝 |
| `CREATE TABLE t(id INTEGER, PRIMARY KEY(id))` | 一次表级主键声明 | 合法 rowid 别名 |
| `CREATE TABLE t(a INT PRIMARY KEY PRIMARY KEY)` | 重复 PRIMARY KEY token | 拒绝 |

第三轮回归在临时数据库中对照官方 sqlite3 观察错误和成功路径。以下测试可在最终仓库根目录独立执行：

```bash
cargo test --offline --locked --test v3_review repeated_primary_key
cargo test --offline --locked --test schema_dml_regression primary_key_occurrences_are_counted_across_columns_and_table_constraints
cargo test --offline --locked --test schema_dml_regression table_level_integer_primary_key_stays_a_rowid_alias_after_reopening
cargo test --offline --locked --test schema_dml_regression index_type_is_parsed_from_header_tokens_not_name_or_comment
```

这些用例不仅检查解析错误，还会验证未创建任何错误目录项，合法的主键元数据能正确写盘并由官方 SQLite 读出 rowid，普通索引的重复键不遭误拒绝。这样获得了比单纯匹配错误字符串更强的证据。



### `SELECT` 解析中的 LL(3) 消歧：`t.*` vs `t.col`

在 `parse_select` 解析投影列列表时，遇到标识符 `t` 开头有两种可能：
- 表级通配符 `t.*`（`SelectItem::TableWildcard("t")`）；
- 普通表达式 `t.id + 1`（`SelectItem::Expr`）。

这正是第 11 章我们选择一次性切分 `Vec<SpannedToken>` 的回报！借助 `peek_ahead(1)` 和 `peek_ahead(2)`，只需一行清晰的前瞻判断就能 0 回溯完成消歧：

```rust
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
```

随后 `parse_select` 依次解析 `FROM`、`[INNER | LEFT [OUTER]] JOIN ... ON ...`、`WHERE`、`GROUP BY`、`HAVING`、`ORDER BY ... [ASC | DESC]`、`LIMIT`、`OFFSET`，把每一段表达式都委托给 `self.parse_expr(0)?`。

**V9 复核：保证子句依赖，而不只是排列顺序。** 第十轮审查发现 v8 会静默接受无 FROM 的 JOIN 和无 LIMIT 的 OFFSET。现在 `src/sql/parser.rs` 在识别 JOIN 子句及 OFFSET 子句时分别验证前置条件：

```rust
// 位于 JOIN 循环的 kind 判定之后、读取右表之前。
if from.is_none() {
    return Err(self.syntax_err("JOIN requires a FROM clause"));
}
let right = self.parse_table_ref()?;
self.expect(&Token::On, "ON")?;
```

```rust
let offset = if self.eat(&Token::Offset) {
    if limit.is_none() {
        return Err(self.syntax_err("OFFSET requires a LIMIT clause"));
    }
    Some(self.parse_expr(0)?)
} else {
    None
};
```

独立对照 SQLite 3.55.0，`SELECT 1 JOIN missing_table ON 0;`、`SELECT 1 LEFT JOIN missing_table ON 1;` 与 `SELECT 1 OFFSET 1;` 均被拒绝，不再悄悄丢掉 JOIN 或偏移。其余语法仍受本书的 SQL 子集限制。注意这里检查的是 **是否写出了 LIMIT 子句**，不是 LIMIT 数值是否非负。所以 `LIMIT -1 OFFSET 1` 合法，负 LIMIT 在 Binder 中才归一化为不限制行数。完整引擎回归见 `cargo test --offline --locked --test v9_sql` 的 `joins_require_a_from_clause_even_for_constant_projection` 与 `offset_requires_a_limit_clause`。

---

## 12.5 Pratt 表达式解析器：绑定力表与 `IS [NOT] NULL`

为什么表达式不用纯递归下降（为每个优先级写一个 `parse_or` → `parse_and` → `parse_cmp` → `parse_concat` → `parse_add` → `parse_mul` → `parse_unary` → `parse_primary`）？

纯递归下降每增加一个优先级，就多一层嵌套调用栈；哪怕解析一个简单的字面量 `42`，也要连续穿越多层函数调用。而 Vaughan Pratt 在 1973 年提出的 **Pratt Parsing（绑定力解析）** 只用**一个函数 `parse_expr(min_bp: u8)` + 一张绑定力查找表**，就彻底统一了所有运算符的优先级和结合性！

### 绑定力（Binding Power）直觉模型

把每个中缀运算符想象成左右两只带磁力的手：
- **左绑定力 `l_bp`**：衡量它向左拉扯 `lhs` 的吸力；
- **右绑定力 `r_bp`**：衡量它向右拉扯 `rhs` 的吸力。

对于**左结合**运算符（SQL 中所有算术、比较、逻辑中缀运算符都是左结合的），只需令 **`r_bp = l_bp + 1`**！以 `1 - 2 - 3` 为例：
1. 最外层 `parse_expr(0)` 先读到 `lhs = 1`；
2. 看到第一个 `-`，查表得 `(l_bp = 50, r_bp = 51)`，因为 `50 >= 0`，消费 `-` 并递归调用 `parse_expr(51)`；
3. 内层读到 `2`，接着看到第二个 `-`（`l_bp = 50`）；因为 `50 < 51`，内层立刻 `break` 返回 `2`！
4. 外层先拼出 `(1 - 2)`，然后继续循环看到第二个 `-`（`50 >= 0`），最终拼出 **`((1 - 2) - 3)`**！

以下是 `src/sql/parser.rs` 完整的优先级与绑定力表：

| 优先级层级 | 运算符 | 位置 | `l_bp` | `r_bp` | 结合性 |
| :---: | :--- | :--- | :---: | :---: | :--- |
| 1（最低） | `OR` | 中缀 | 10 | 11 | 左结合 |
| 2 | `AND` | 中缀 | 20 | 21 | 左结合 |
| 3 | `NOT` | 一元前缀 | — | **25** | 右结合（高于 `AND`，低于比较与 `IS NULL`） |
| 4 | `=`、`!=`、`<>`、`LIKE` | 中缀 | 30 | 31 | 左结合 |
| 4 | `IS [NOT] NULL` | 后缀 | 30 | — | 与相等比较同层 |
| 5 | `<`、`<=`、`>`、`>=` | 中缀 | 40 | 41 | 左结合 |
| 6 | `+`、`-` | 中缀 | 50 | 51 | 左结合 |
| 7 | `*`、`/`、`%` | 中缀 | 60 | 61 | 左结合 |
| 8 | `\|\|`（Concat） | 中缀 | 65 | 66 | 左结合 |
| 9（最高） | `+x`、`-x` | 一元前缀 | — | 70 | 右结合 |

### 先画出树，再决定一行能否删除

```text
x = y < z                  1 + 2 || 3
     =                          +
    / \                        / \
   x   <                      1   ||
      / \                        /  \
     y   z                      2    3
```

让 `x`、`y`、`z` 都等于 2。解析等号右侧时，最低绑定力为 31，`<` 的左绑定力 40 足够高，因而先算 `2 < 2` 得到 0。外层 `2 = 0` 为假，DELETE 保留这一行。若两个运算符设成同级，则得到 `(2 = 2) < 2`，错误地删除这行。

右图中，连接先生成文本 `'23'`，加法随后把它转换为数值 23，结果为 24。调换优先级会产生文本 `'33'`。在最终版本运行 `cargo test --offline --locked --test v5_boundaries generated_precedence_matrix_matches_sqlite`，可以对照 169 个双运算符表达式。

再看一元运算符的绑定力。

1. **`NOT` 的右绑定力是 `25`，`IS [NOT] NULL` 的左绑定力是 `30`**：
   解析 `NOT x IS NULL` 时，`NOT` 以 `min_bp = 25` 递归解析右操作数；读到 `x` 后，紧接着遇到 `IS`，由于 `min_bp (25) <= 30`，内层会先吃掉 `IS NULL` 构成 `IsNull(x)`，再交回给外层 `NOT`，最终得到 **`Not(IsNull(x))`**——与 12.1 节官方 `sqlite3` 的 `SELECT NOT NULL IS NULL;` 返回 `0` 完全一致！
   而解析 `NOT a AND b` 时，`AND` 的 `l_bp = 20 < 25`，所以 `NOT` 只绑定 `a`，得到 **`(NOT a) AND b`**！
2. **一元负号 `-` 的右绑定力是 `70`**：高于 `* / %`（`60`），因此 `-2 * 3` 准确解析为 `(-2) * 3`。

来看 `src/sql/parser.rs` 中 `parse_expr` 与 `infix_binding_power` 的完整实现：

```rust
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
```

```rust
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
```

---

## 12.6 隐蔽反例与边界守卫：拦截隐式 Autoindex 陷阱

回到 12.1 节我们在官方 `sqlite3` 中观察到的惊人现象：`INT PRIMARY KEY`、复合 `PRIMARY KEY` 以及列级 `UNIQUE` 都会迫使 SQLite 创建隐式的 `sqlite_autoindex_*` 索引 B-Tree。

如果在 Parser 中接受了 `primary_key`（非精确 INTEGER 的列）或 `unique`（显式 UNIQUE 约束），但执行层不做检查就直接建表，会发生什么？
1. 用户执行 `CREATE TABLE bad(id INT PRIMARY KEY, email TEXT UNIQUE);`；
2. 引擎只创建了 Table B+Tree，没有在 `sqlite_schema` 中写入 `sqlite_autoindex_bad_1` 与 `sqlite_autoindex_bad_2`；
3. 后续插入两条重复 `email` 时居然成功了，且官方 `sqlite3` 打开后查询优化器找不到应有的自动索引！

因此，在 `src/database.rs` 的 `exec_create_table` 中，我们显式校验每一列的 `is_rowid_alias` 条件，一旦发现需要隐式自动索引的列约束，立即返回清晰的 `Error::UnsupportedFeature`，并引导用户改用 `INTEGER PRIMARY KEY` 或显式 `CREATE UNIQUE INDEX`：

```rust
    let mut seen_cols = HashSet::new();
    let pk_count = stmt.columns.iter().filter(|c| c.primary_key).count();
    for col in &stmt.columns {
        if !seen_cols.insert(col.name.to_ascii_lowercase()) {
            return Err(Error::Schema(format!(
                "duplicate column name: {}",
                col.name
            )));
        }
        let is_rowid_alias = col.primary_key
            && pk_count == 1
            && col.declared_type.eq_ignore_ascii_case("INTEGER");
        if col.unique || (col.primary_key && !is_rowid_alias) {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for UNIQUE or non-rowid PRIMARY KEY on '{}.{}' is not supported (use INTEGER PRIMARY KEY or CREATE UNIQUE INDEX)",
                stmt.name, col.name
            )));
        }
    }
```

同时，在 `Catalog::load`（`src/catalog/schema.rs`）打开外部 `.db` 文件时，如果检测到官方 `sqlite3` 生成的 `sql IS NULL` 的 `sqlite_autoindex_*` 记录，也会对称地返回 `Error::UnsupportedFeature`，严守“绝不静默破坏数据”的工程红线。

> **💡 SQLite 内核揭秘：为什么 TRUE/FALSE 不应当在词法阶段直接变成整数？**
>
> SQLite 没有独立的 Boolean 存储类。未绑定到名称的 TRUE/FALSE 可表示整数 1/0，但实际列名、限定列名和结果别名必须优先依照各子句的解析规则处理。因此 v8 Lexer 不再生成独立 True/False Token，Parser 仅对未限定、非函数名的裸拼写构造 `Expr::Boolean`。Binder 发现真实列或别名时，不直接返回整数，而是重新走正常名字绑定；没有名称时才作为布尔字面量。GROUP BY TRUE 是布尔常量（除非实际名字遮蔽），GROUP BY 1 则是第一个结果列的序号。

两引擎运行真实 SQL：

```sql
CREATE TABLE t(true INTEGER,false INTEGER);
INSERT INTO t VALUES(9,8);
SELECT true,false FROM t;
SELECT TRUE,FALSE;
```

第一条 SELECT 的行值为 9|8，第二条（无 FROM）为 1|0。普通列与布尔回退的区别也会影响 JOIN ON、GROUP BY 与 ORDER BY。最终版用 `cargo test --offline --locked --test v8_sql` 验证包含布尔别名与真实输入列优先级的多处回归。

另一个词法与语义协作的边界是 i64 最小值：`-9223372036854775808` 的正数部分在 Lexer 中已成为 Float。v8 Parser 根据右操作数**已消费的完整 token 原始拼写**识别只有括号或一元正号包裹的精确十进制 magnitude，而不是只检查下一个 token 的 f64。否则 `-(9223372036854775808)` 与 `-+9223372036854775808` 会丢失整数类型，近邻的超界整数字面量亦可能由于 f64 舍入被误判。真实 SQLite 和 v8 对这两个表达式均返回精确整数下界；可运行 `cargo test --offline --locked --test v8_sql signed_minimum_literal`，其中还检查关闭交接后由 SQLite 读取的真实类型，不能仅凭打印的数字判断。这里的整数**字面量**解析与 DML 的主键类型校验是不同机制。v9 进一步修复了由 TEXT 转换后仍为 REAL 的负零与最小整数边界不得赋给 INTEGER PRIMARY KEY 的规则；真正的 REAL -0.0 与 -2^63 则可赋值（见第 15 章）。这不意味着完整 SQLite 的全部类型和约束语法都已实现。

---

## 12.7 工程权衡：手写混合 Parser vs `Lemon` / `nom` / `pest`

| 方案 | 优势 | 劣势 | 适用场景 |
| :--- | :--- | :--- | :--- |
| **手写递归下降 + Pratt（本书采用）** | 零外部依赖、报错信息完全可控、极易调试、容易嵌入 `raw_sql` 切片与定制消歧 | 新增语法需手动维护代码 | SQLite 教学内核、rustc、go、CockroachDB/TiDB 等主流编译器/数据库 |
| **Lemon LALR(1)（官方 SQLite 采用）** | 语法规则集中在 `parse.y`，状态表高度压缩 | 移进/归约冲突难排查，Rust 生态缺乏等价成熟工具 | 完整 ANSI SQL + SQLite 全量扩展语法 |
| **PEG / 组合子（`pest`/`nom`）** | 声明式写法紧凑 | 左递归和优先级处理繁琐，错误恢复体验较弱 | 配置文件、小型 DSL |

值得一提的是，在 `src/sql/ast.rs` 顶部你还会看到一行 `#[allow(clippy::large_enum_variant)]`：这是因为 `Statement::Select(SelectStmt)` 含有 10 个字段（大小约 240 字节），而 `Statement::Begin` 是 0 字节。由于 `Statement` 只在每次执行 SQL 时在栈上存活极短时间（不会被放进百万元素的数组里），我们接受这一栈空间占用，避免为每个 `SelectStmt` 多做一次无谓的 `Box` 堆分配。

---

## 12.8 单元测试与官方 `sqlite3` 交叉验证

下面是一组直击 Pratt 优先级、`IS NOT NULL` 后缀与 `raw_sql` 切片的单元测试范例：

```rust
#[test]
fn parser_precedence_and_raw_sql_capture() {
    // 1. 算术与逻辑优先级：NOT x IS NULL AND 1 + 2 * 3 = 7
    let stmt = parse_one_statement("SELECT NOT x IS NULL AND 1 + 2 * 3 = 7;").unwrap();
    let Statement::Select(sel) = stmt else { panic!("expected SELECT") };
    let SelectItem::Expr { expr, .. } = &sel.projection[0] else { panic!() };
    // 顶层必为 AND，左侧必为 Unary(Not, IsNull(x))，右侧必为 Eq(Add(1, Mul(2, 3)), 7)
    assert!(matches!(
        expr,
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } if matches!(left.as_ref(), Expr::Unary { op: UnaryOp::Not, .. })
          && matches!(right.as_ref(), Expr::Binary { op: BinaryOp::Eq, .. })
    ));

    // 2. CREATE TABLE 精准捕获 raw_sql（不含前后空白与末尾分号）
    let ddl = parse_one_statement("  CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT) ; ").unwrap();
    let Statement::CreateTable(ct) = ddl else { panic!() };
    assert_eq!(ct.raw_sql, "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT)");
}
```

> **🔬 动手与 sqlite3 互测：验证 `raw_sql` 与隐式 Autoindex 拦截**
> ```bash
> lab=$(mktemp -d)
> db="$lab/parse_test.db"
> # 1. 合法的 INTEGER PRIMARY KEY 建表，检查 sqlite_schema 中的 raw_sql
> cargo run --quiet -- "$db" "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL);"
> sqlite3 "$db" "SELECT sql FROM sqlite_schema WHERE name='users';"
> # 2. 尝试 INT PRIMARY KEY，确认被明确拒绝而非静默生成损坏库
> cargo run --quiet -- "$db" "CREATE TABLE bad(id INT PRIMARY KEY);"
> # 3. 验证复杂优先级表达式计算结果与官方 sqlite3 一致
> cargo run --quiet -- "$db" "SELECT 1 + 2 * 3, NOT NULL IS NULL, 'a' || 'b' = 'ab';"
> sqlite3 :memory: "SELECT 1 + 2 * 3, NOT NULL IS NULL, 'a' || 'b' = 'ab';"
> ```
> INT PRIMARY KEY 建表命令预期退出码为 1，返回清晰的 `UnsupportedFeature`；最后两条查询的结果行一致：`7|0|1`。Rust CLI 还打印了 `expr|expr|expr` 列名行，不能拿整段 stdout 做相等断言。

---

## 12.9 本章小结与延伸思考

本章对应教学标签：**`ch12`**。我们在 `src/sql/ast.rs` 与 `src/sql/parser.rs` 中完成了从扁平 Token 流到结构化 AST 的跨越：
- 用 `Box<Expr>` 解决了 Rust 递归枚举 `E0072` 问题，定义了覆盖 DDL/DML/查询全子句的强类型 AST；
- 用递归下降处理外层语句与 `t.*` 前瞻消歧，并借助 `Span` 字节偏移截取 `raw_sql` 并复制为有所有权的 String；
- 用一张 15 行的 Pratt 绑定力表优雅处理了算术、拼接、比较、`IS [NOT] NULL` 后缀、`NOT`/`-` 前缀以及 `AND`/`OR` 优先级；
- 在建表边界严密拦截隐式 `sqlite_autoindex_*` 陷阱，守住了二进制互操作底线。

但语法正确的 AST 还不一定语义合法——`SELECT ghost_col FROM users WHERE id = '1'` 能顺利通过 Parser，却可能引用了不存在的列，或者触及 SQLite 极具威力的三值逻辑与类型亲和性规则。下一章，我们将攻克整个 SQL 前端最硬核的一块阵地：**语义绑定器、Kleene 三值逻辑与无损跨类型比较**。

### 延伸练习

1. **支持 `BETWEEN ... AND ...` 运算符**：在 Pratt 解析循环中，`BETWEEN` 是一个特殊的“三元中缀运算符”（`x BETWEEN lo AND hi`），且其内部的 `AND` 不能被外层逻辑 `AND` 抢走！试思考：解析 `lo` 时应该传入多大的 `min_bp`（提示：高于 `BinaryOp::And` 的 `20`）？
2. **支持 `IN (v1, v2, ...)` 与 `NOT IN (...)`**：在 `parse_expr` 的后缀循环中，参考 `IS [NOT] NULL` 的实现，添加对 `IN` 列表表达式的解析。
3. **研究已支持的一元正号 `+x`**：当前 `parse_expr` 已能构造 UnaryOp::Plus。比较 `SELECT +'42';` 与 `SELECT -'42';`，并通过官方 SQLite 的 `typeof(+'42')` 观察一元正号为何保留文本类型；尝试设计同时覆盖不同存储类和嵌套运算符的回归用例。

### PRAGMA 参数的上下文

`DELETE` 在普通语句中是关键字。在 `PRAGMA journal_mode=DELETE` 中，它是模式名称。只在这个参数位置接受该关键字，既能切回回滚日志，也保留了对未引用保留名的限制。括号形式同样适用。用 `PRAGMA wal_checkpoint(PASSIVE)` 进行被动回写，再用 `PRAGMA wal_checkpoint(TRUNCATE)` 请求清空日志。拼错检查点模式会返回错误。

### 建表和重开数据库共用同一条边界

本机 SQLite 的编译选项包含 `MAX_COLUMN=2000`。我们在解析器中定义 `const MAX_COLUMN: usize = 2000;`。普通列与索引键分别计数，表级主键声明不额外占一列。建表和读取 sqlite_schema 复用同一解析器，才能在写入目录之前拒绝官方无法重开的定义。第 24 章的交接实验也检查失败后原有行是否完好。

## 阶段源码实验

在干净的学习副本内切换到 `ch12`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch12
cargo test --offline --locked --test chapter_12
cargo test --offline --locked
```

下面是 `ch12` 中的 `tests/chapter_12.rs` 全文。

```rust
use mini_sqlite::sql::{Statement, parse_one_statement};
#[test]
fn parse_pratt() {
    let s = parse_one_statement("SELECT 1+2*3").unwrap();
    assert!(matches!(s, Statement::Select(_)));
    assert!(parse_one_statement("SELECT (1 +").is_err());
}

#[test]
fn duplicate_primary_key_clause_rejected() {
    assert!(parse_one_statement("CREATE TABLE t(a INTEGER PRIMARY KEY PRIMARY KEY);").is_err());
}

#[test]
fn ddl_accepts_quoted_but_rejects_bare_reserved_identifiers() {
    assert!(parse_one_statement("CREATE TABLE t(default TEXT)").is_err());
    assert!(parse_one_statement("CREATE INDEX between ON t(a)").is_err());
    assert!(matches!(
        parse_one_statement(r#"CREATE TABLE "select"("default" TEXT)"#).unwrap(),
        Statement::CreateTable(_)
    ));
    assert!(matches!(
        parse_one_statement(r#"CREATE INDEX "between" ON "select"("default")"#).unwrap(),
        Statement::CreateIndex(_)
    ));
}

#[test]
fn comparison_before_equality() {
    use mini_sqlite::sql::{BinaryOp, Expr};
    let Statement::Delete(delete) = parse_one_statement("DELETE FROM t WHERE x=y<z").unwrap()
    else {
        panic!("expected DELETE")
    };
    let Some(Expr::Binary {
        op: BinaryOp::Eq,
        right,
        ..
    }) = delete.filter
    else {
        panic!("expected equality at the root")
    };
    assert!(matches!(
        *right,
        Expr::Binary {
            op: BinaryOp::Lt,
            ..
        }
    ));
}

#[test]
fn declared_type_retains_sql_span_and_rejects_unsound_quoted_forms() {
    let Statement::CreateTable(table) =
        parse_one_statement("CREATE TABLE t(x FOO /* TEXT */ BAR)").unwrap()
    else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(table.columns[0].declared_type, "FOO /* TEXT */ BAR");
    assert!(parse_one_statement(r#"CREATE TABLE t(x "FOO" "TEXT")"#).is_err());
    assert!(parse_one_statement(r#"CREATE TABLE t(x "")"#).is_err());
}

#[test]
fn exact_minimum_and_contextual_boolean_parse() {
    use mini_sqlite::{
        sql::{Expr, ast::SelectItem},
        types::Value,
    };
    let Statement::Select(q) =
        parse_one_statement("SELECT -(+9223372036854775808), true, t.false FROM t").unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        &q.projection[0],
        SelectItem::Expr {
            expr: Expr::Literal(Value::Integer(i64::MIN)),
            ..
        }
    ));
    assert!(matches!(
        &q.projection[1],
        SelectItem::Expr {
            expr: Expr::Boolean(true),
            ..
        }
    ));
    assert!(
        matches!(&q.projection[2],SelectItem::Expr{expr:Expr::Column{table:Some(t),name},..} if t=="t"&&name=="false")
    );
    assert!(parse_one_statement("CREATE TABLE t(true INTEGER,false TEXT)").is_ok());
}

#[test]
fn join_and_offset_require_their_own_leading_clauses() {
    for sql in [
        "SELECT 1 JOIN missing_table ON 0",
        "SELECT 1 LEFT JOIN missing_table ON 1",
        "SELECT 1 OFFSET 1",
    ] {
        assert!(parse_one_statement(sql).is_err(), "{sql}");
    }
    assert!(parse_one_statement("SELECT 1 LIMIT -1 OFFSET 1").is_ok());
    assert!(parse_one_statement("SELECT a.x FROM a JOIN b ON a.x=b.y").is_ok());
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
