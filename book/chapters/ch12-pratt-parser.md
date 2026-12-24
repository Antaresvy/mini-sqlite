# 第 12 章：递归下降与 Pratt 表达式语法分析器

第 11 章的词法分析器已经把一维 SQL 文本切分成了带有精确行列与字节跨度的 `Vec<SpannedToken>`。但扁平的 Token 序列里还没有结构——编译器并不知道 `1 + 2 * 3` 应该先算乘法，也不知道 `NOT a IS NULL AND b = 1` 中 `NOT` 到底修饰 `a` 还是修饰整个 `a IS NULL`。

本章我们将构建 SQL 编译器的第二道核心关卡：**语法分析器（Parser）**，由 `src/sql/ast.rs`（强类型抽象语法树）和 `src/sql/parser.rs`（混合解析引擎）共同构成：
- **外层语句（DDL / DML / 事务控制）**：采用直观、易调试的**递归下降（Recursive Descent）**解析 `CREATE TABLE`、`CREATE INDEX`、`DROP TABLE`、`INSERT`、`SELECT`（含 `JOIN` / `GROUP BY` / `HAVING` / `ORDER BY` / `LIMIT` / `OFFSET`）、`UPDATE`、`DELETE`、`BEGIN/COMMIT/ROLLBACK`、`EXPLAIN`、`PRAGMA`；
- **内层表达式（Expressions）**：采用优雅、无左递归膨胀的 **Pratt 运算符优先级解析（Top-Down Operator Precedence Parsing）**，用一张 15 行的绑定力表统一处理一元前缀、二元中缀与 `IS [NOT] NULL` 后缀运算符；
- **SQLite 兼容契约守卫**：利用第 11 章的 `Span` 字节偏移原样提取 `raw_sql` 写入 `sqlite_schema`，并在 `CREATE TABLE` 执行边界主动拦截隐式 `UNIQUE` / `INT PRIMARY KEY` 自动索引陷阱，确保永不产出损坏的 `.db` 文件。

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
SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema;
SQL
```

实验 2 的输出往往让很多资深开发者大吃一惊：

```text
table|t_rowid|t_rowid|2|CREATE TABLE t_rowid(id INTEGER PRIMARY KEY, name TEXT)
table|t_intpk|t_intpk|3|CREATE TABLE t_intpk(id INT PRIMARY KEY, name TEXT)
index|sqlite_autoindex_t_intpk_1|t_intpk|4|
table|t_uniq|t_uniq|5|CREATE TABLE t_uniq(id INTEGER PRIMARY KEY, email TEXT UNIQUE)
index|sqlite_autoindex_t_uniq_1|t_uniq|6|
```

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
> 原因在于 Rust 的枚举默认**按值内联（inline by value）**布局在栈上，其大小等于最大变体大小加上 discriminant 标签。如果 `Expr` 直接包含两个 `Expr`，它的字节大小满足方程 $\text{size}(Expr) \ge 2 \times \text{size}(Expr)$，编译期无法收敛。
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
            Token::Ident(name) => Ok(name),
            other => Err(Error::Syntax {
                line: st.span.line,
                column: st.span.column,
                message: format!("expected identifier, found {other:?}"),
            }),
        }
    }
}
```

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

在 SQLite 中，`sqlite_schema` 的第 5 列 `sql` 存储的是**建表/建索引的原始 DDL 文本**（去掉末尾分号）。当用户写 `CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);` 时，我们完全不需要把 AST 费力地重新 pretty-print 成字符串，只需在 `parse_create` 开头记录 `start_byte = self.peek().span.start`，在末尾吃掉闭合括号 `end_tok = self.expect(&Token::RParen, "')'")?` 后，直接对源码做切片：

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
                let if_not_exists = if self.eat(&Token::If) {
                    self.expect(&Token::Not, "NOT")?;
                    self.expect(&Token::Exists, "EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.expect_ident()?;
                self.expect(&Token::LParen, "'('")?;
                let mut columns = Vec::new();
                while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                    let col_name = self.expect_ident()?;
                    let mut type_parts = Vec::new();
                    let mut not_null = false;
                    let mut primary_key = false;
                    let mut col_unique = false;

                    while !matches!(self.peek_tok(), Token::Comma | Token::RParen | Token::Eof) {
                        match self.peek_tok() {
                            Token::Primary => {
                                self.bump();
                                self.expect(&Token::Key, "KEY")?;
                                primary_key = true;
                                col_unique = true;
                            }
                            Token::Not => {
                                self.bump();
                                self.expect(&Token::Null, "NULL")?;
                                not_null = true;
                            }
                            Token::Unique => {
                                self.bump();
                                col_unique = true;
                            }
                            Token::Null => {
                                self.bump();
                            }
                            Token::Ident(_) => {
                                if let Token::Ident(t) = self.bump().token {
                                    type_parts.push(t);
                                }
                            }
                            other => {
                                return Err(self.syntax_err(format!(
                                    "unsupported column definition token: {other:?}"
                                )));
                            }
                        }
                    }
                    columns.push(ColumnDef {
                        name: col_name,
                        declared_type: type_parts.join(" "),
                        not_null,
                        primary_key,
                        unique: col_unique,
                    });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                let end_tok = self.expect(&Token::RParen, "')'")?;
                let raw_sql = self.src[start_byte..end_tok.span.end].to_string();
                Ok(Statement::CreateTable(CreateTableStmt {
                    name,
                    if_not_exists,
                    columns,
                    raw_sql,
                }))
            }
            // Token::Index 分支同理，以 `self.src[start_byte..end_tok.span.end]` 提取 raw_sql
```

这样做有一个巨大的额外好处：如果用户的建表语句是多词类型（如 `DOUBLE PRECISION` 或 `UNSIGNED BIG INT`），`type_parts.join(" ")` 与 `raw_sql` 都会原汁原味保留下来，官方 `sqlite3` 重开库时能 100% 识别出完全相同的 Schema！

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
            } else if matches!(self.peek_tok(), Token::Ident(_))
                && *self.peek_ahead(1) == Token::Dot
                && *self.peek_ahead(2) == Token::Star
            {
                let tbl = self.expect_ident()?;
                self.bump(); // .
                self.bump(); // *
                projection.push(SelectItem::TableWildcard(tbl));
            } else {
                let expr = self.parse_expr(0)?;
                let alias = if self.eat(&Token::As) || matches!(self.peek_tok(), Token::Ident(_)) {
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

随后 `parse_select` 按 SQL 标准子句顺序依次解析 `FROM`、`[INNER | LEFT [OUTER]] JOIN ... ON ...`、`WHERE`、`GROUP BY`、`HAVING`、`ORDER BY ... [ASC | DESC]`、`LIMIT`、`OFFSET`，把每一段表达式都委托给 `self.parse_expr(0)?`。

---

## 12.5 Pratt 表达式解析器：绑定力表与 `IS [NOT] NULL`

为什么表达式不用纯递归下降（为每个优先级写一个 `parse_or` → `parse_and` → `parse_cmp` → `parse_concat` → `parse_add` → `parse_mul` → `parse_unary` → `parse_primary`）？

纯递归下降每增加一个优先级，就多一层嵌套调用栈；哪怕解析一个简单的字面量 `42`，也要连续穿越 8 层函数调用。而 Vaughan Pratt 在 1973 年提出的 **Pratt Parsing（绑定力解析）** 只用**一个函数 `parse_expr(min_bp: u8)` + 一张绑定力查找表**，就彻底统一了所有运算符的优先级和结合性！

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
| 4 | `=`, `!=`/`<>`, `<`, `<=`, `>`, `>=`, `LIKE` | 中缀 | 30 | 31 | 左结合 |
| 4 | `IS [NOT] NULL` | **后缀** | **30** | — | 后缀（高于 `NOT`，同级于比较） |
| 5 | `\|\|` (`Concat`) | 中缀 | 40 | 41 | 左结合 |
| 6 | `+`, `-` | 中缀 | 50 | 51 | 左结合 |
| 7 | `*`, `/`, `%` | 中缀 | 60 | 61 | 左结合 |
| 8（最高） | `-x` (一元负号 `Neg`) | 一元前缀 | — | **70** | 右结合（高于 `* / %`） |

请重点欣赏表里两个精妙的数值设计：
1. **`NOT` 的右绑定力是 `25`，`IS [NOT] NULL` 的左绑定力是 `30`**：
   解析 `NOT x IS NULL` 时，`NOT` 以 `min_bp = 25` 递归解析右操作数；读到 `x` 后，紧接着遇到 `IS`，由于 `min_bp (25) <= 30`，内层会先吃掉 `IS NULL` 构成 `IsNull(x)`，再交回给外层 `NOT`，最终得到 **`Not(IsNull(x))`**——与 12.1 节官方 `sqlite3` 的 `SELECT NOT NULL IS NULL;` 返回 `0` 完全一致！
   而解析 `NOT a AND b` 时，`AND` 的 `l_bp = 20 < 25`，所以 `NOT` 只绑定 `a`，得到 **`(NOT a) AND b`**！
2. **一元负号 `-` 的右绑定力是 `70`**：高于 `* / %`（`60`），因此 `-2 * 3` 准确解析为 `(-2) * 3`。

来看 `src/sql/parser.rs` 中 `parse_expr` 与 `infix_binding_power` 的完整实现：

```rust
    /// Pratt operator-precedence parser (`min_bp` = minimum left binding power).
    fn parse_expr(&mut self, min_bp: u8) -> Result<Expr> {
        let mut lhs = match self.peek_tok().clone() {
            Token::Integer(i) => { self.bump(); Expr::Literal(Value::Integer(i)) }
            Token::Float(f) => { self.bump(); Expr::Literal(Value::from_f64(f)) }
            Token::String(s) => { self.bump(); Expr::Literal(Value::Text(s)) }
            Token::Blob(b) => { self.bump(); Expr::Literal(Value::Blob(Bytes::from(b))) }
            Token::Null => { self.bump(); Expr::Literal(Value::Null) }
            Token::True => { self.bump(); Expr::Literal(Value::Integer(1)) }
            Token::False => { self.bump(); Expr::Literal(Value::Integer(0)) }
            Token::Minus => {
                self.bump();
                let rhs = self.parse_expr(70)?;
                Expr::Unary { op: UnaryOp::Neg, expr: Box::new(rhs) }
            }
            Token::Not => {
                self.bump();
                let rhs = self.parse_expr(25)?;
                Expr::Unary { op: UnaryOp::Not, expr: Box::new(rhs) }
            }
            Token::LParen => {
                self.bump();
                let inner = self.parse_expr(0)?;
                self.expect(&Token::RParen, "')'")?;
                inner
            }
            Token::Ident(name) => {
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
                    Expr::Column { table: Some(name), name: col }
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
        Token::Lt => Some((BinaryOp::Lt, 30, 31)),
        Token::Le => Some((BinaryOp::Le, 30, 31)),
        Token::Gt => Some((BinaryOp::Gt, 30, 31)),
        Token::Ge => Some((BinaryOp::Ge, 30, 31)),
        Token::Like => Some((BinaryOp::Like, 30, 31)),
        Token::Concat => Some((BinaryOp::Concat, 40, 41)),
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

如果在 Parser 中接受了 `ColumnDef { primary_key: true, unique: true, .. }`，但执行层不做检查就直接建表，会发生什么？
1. 用户执行 `CREATE TABLE bad(id INT PRIMARY KEY, email TEXT UNIQUE);`；
2. 引擎只创建了 Table B+Tree，没有在 `sqlite_schema` 中写入 `sqlite_autoindex_bad_1` 与 `sqlite_autoindex_bad_2`；
3. 后续插入两条重复 `email` 时居然成功了，且官方 `sqlite3` 打开后查询优化器找不到应有的自动索引！

因此，在 `src/database.rs` 的 `exec_create_table` 中，我们显式校验每一列的 `is_rowid_alias` 条件，一旦发现需要隐式自动索引的列约束，立即返回清晰的 `Error::UnsupportedFeature`，并引导用户改用 `INTEGER PRIMARY KEY` 或显式 `CREATE UNIQUE INDEX`：

```rust
    // P0-7 fix: reject UNIQUE / non-rowid PRIMARY KEY (e.g. `INT PRIMARY KEY`) that require
    // implicit `sqlite_autoindex_*` B-Trees so we NEVER produce corrupt SQLite files!
    let pk_count = stmt.columns.iter().filter(|c| c.primary_key).count();
    for col in &stmt.columns {
        let is_rowid_alias =
            col.primary_key && pk_count == 1 && col.declared_type.trim().eq_ignore_ascii_case("INTEGER");
        if col.unique && !is_rowid_alias {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for UNIQUE or non-rowid PRIMARY KEY on '{}.{}' is not supported (use INTEGER PRIMARY KEY or CREATE UNIQUE INDEX)",
                stmt.name, col.name
            )));
        }
    }
```

同时，在 `Catalog::load`（`src/catalog/schema.rs`）打开外部 `.db` 文件时，如果检测到官方 `sqlite3` 生成的 `sql IS NULL` 的 `sqlite_autoindex_*` 记录，也会对称地返回 `Error::UnsupportedFeature`，严守“绝不静默破坏数据”的工程红线。

> **💡 SQLite 内核揭秘：为什么 `TRUE` 和 `FALSE` 在 AST 里直接变成了 `Value::Integer(1)` 和 `Value::Integer(0)`？**
> SQLite 没有独立的 Boolean 存储类！在 SQLite 3.23.0 引入 `TRUE`/`FALSE` 关键字之前，人们一直用 `1` 和 `0` 表示布尔值；引入后，官方文档明确规定 `TRUE` 就是整数字面量 `1` 的语法糖，`FALSE` 就是 `0` 的语法糖。你可以用官方 `sqlite3` 验证：`SELECT typeof(TRUE), TRUE + 1;` 输出 `integer|2`。因此我们的 Parser 直接将 `Token::True` / `Token::False` 归约为 `Expr::Literal(Value::Integer(1/0))`，与官方语义 100% 吻合。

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
> rm -f /tmp/parse_test.db
> # 1. 合法的 INTEGER PRIMARY KEY 建表，检查 sqlite_schema 中的 raw_sql
> cargo run --quiet -- /tmp/parse_test.db "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL);"
> sqlite3 /tmp/parse_test.db "SELECT sql FROM sqlite_schema WHERE name='users';"
> # 2. 尝试 INT PRIMARY KEY，确认被明确拒绝而非静默生成损坏库
> cargo run --quiet -- /tmp/parse_test.db "CREATE TABLE bad(id INT PRIMARY KEY);"
> # 3. 验证复杂优先级表达式计算结果与官方 sqlite3 一致
> cargo run --quiet -- /tmp/parse_test.db "SELECT 1 + 2 * 3, NOT NULL IS NULL, 'a' || 'b' = 'ab';"
> sqlite3 :memory: "SELECT 1 + 2 * 3, NOT NULL IS NULL, 'a' || 'b' = 'ab';"
> ```
> 第 2 条命令会返回清晰的 `UnsupportedFeature` 提示；第 3 条命令两端输出完全一致：`7|0|1`。

---

## 12.9 本章小结与延伸思考

本章对应仓库初版历史 Git Tag：**`ch12-pratt-parser`**。我们在 `src/sql/ast.rs` 与 `src/sql/parser.rs` 中完成了从扁平 Token 流到结构化 AST 的跨越：
- 用 `Box<Expr>` 解决了 Rust 递归枚举 `E0072` 问题，定义了覆盖 DDL/DML/查询全子句的强类型 AST；
- 用递归下降处理外层语句与 `t.*` 前瞻消歧，并借助 `Span` 字节偏移零拷贝捕获 `raw_sql`；
- 用一张 15 行的 Pratt 绑定力表优雅处理了算术、拼接、比较、`IS [NOT] NULL` 后缀、`NOT`/`-` 前缀以及 `AND`/`OR` 优先级；
- 在建表边界严密拦截隐式 `sqlite_autoindex_*` 陷阱，守住了二进制互操作底线。

但语法正确的 AST 还不一定语义合法——`SELECT ghost_col FROM users WHERE id = '1'` 能顺利通过 Parser，却可能引用了不存在的列，或者触及 SQLite 极具威力的三值逻辑与类型亲和性规则。下一章，我们将攻克整个 SQL 前端最硬核的一块阵地：**语义绑定器、Kleene 三值逻辑与无损跨类型比较**。

### 延伸练习

1. **支持 `BETWEEN ... AND ...` 运算符**：在 Pratt 解析循环中，`BETWEEN` 是一个特殊的“三元中缀运算符”（`x BETWEEN lo AND hi`），且其内部的 `AND` 不能被外层逻辑 `AND` 抢走！试思考：解析 `lo` 时应该传入多大的 `min_bp`（提示：高于 `BinaryOp::And` 的 `20`）？
2. **支持 `IN (v1, v2, ...)` 与 `NOT IN (...)`**：在 `parse_expr` 的后缀循环中，参考 `IS [NOT] NULL` 的实现，添加对 `IN` 列表表达式的解析。
3. **支持一元正号 `+x`**：目前 `parse_expr` 支持一元 `-x`（`bp = 70`），请补充一元 `+x` 的解析，并在 SQLite 中思考：`SELECT +'42';` 在 SQLite 里是原样返回字符串还是做数值转换？（提示：先用官方 `sqlite3` 验证！）

## 阶段源码实验（v2）

以下是从**独立的教学源码标签 `v2-ch12-pratt-parser`** 直接读取的完整测试文件。此版本是逐章可编译的阶段实现；本章其他较晚出现的 SQL 或综合审核实验应在 `v2-ch24-final` 中运行。在学习副本中切换标签，不要切换有未提交修改的工作区。

```bash
git switch --detach v2-ch12-pratt-parser
cargo test --offline --locked --test chapter_12
```

文件 `tests/chapter_12.rs`：

```rust
use mini_sqlite::sql::{Statement, parse_one_statement};
#[test]
fn parse_pratt() {
    let s = parse_one_statement("SELECT 1+2*3").unwrap();
    assert!(matches!(s, Statement::Select(_)));
    assert!(parse_one_statement("SELECT (1 +").is_err());
}
```

可进一步运行该阶段全部测试：`cargo test --offline --locked`。先阅读本阶段断言，再对照前一章的源码增量；如需复核全部阶段，无需手动切换主仓库，运行最终工程中的 `python3 book/verify_chapter_versions.py` 即可。
