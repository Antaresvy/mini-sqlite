# 第 11 章：手写零正则 SQL 词法分析器

> **运行版本**　章末独立实验使用 `ch11`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

经过前两篇的深潜，我们的存储引擎已经能够像真正的 SQLite 3 一样读写 4096 字节页、编解码变长记录、维护 3 层以上的 B+Tree 并回收 Freelist 空闲页。但到目前为止，驱动这一切的还是 Rust 函数调用（`table_btree_insert`、`scan_table_all`）。

从本章起，我们正式进入**第三篇：SQL 前端与三值逻辑语义（M3 SQL Frontend）**。用户输入给数据库的是一段原始 UTF-8 字符串，例如：

```sql
SELECT u.name, 'O''Reilly' AS pub, X'DEADBEEF'
FROM "user table" AS u -- 行注释
WHERE u.age >= 18 AND u.score <> 1.5e2;
```

编译器前端的第一道工序，就是**词法分析（Lexing / Tokenization）**：把一维字符流切分成带有行号、字节列号和字节范围（`Span`）的结构化 Token 流，同时剥离空白与注释、解码 SQL 专有字面量（单引号转义、十六进制 Blob、科学计数法浮点），并在遇到非法字符或未闭合字面量时立即给出人类可读的报错坐标。

本章我们将完全**不依赖任何正则表达式库或词法生成工具**，在 `src/sql/lexer.rs` 中用手写、单次线性推进的 Rust 代码实现支持当前 SQL 子集的词法器。

---

## 11.1 观察官方 `sqlite3`：SQL 词法的独特怪癖

如果你之前只写过 C 或 JSON 的 Lexer，直接套用到 SQLite 上会立刻踩坑。先在终端用官方 `sqlite3` 观察几个典型 SQL 词法现象：

```bash
sqlite3 :memory: <<'SQL'
-- 1. 字符串里的单引号不是用 \' 转义，而是双写 ''
SELECT 'It''s SQLite!';
-- 2. 十六进制 Blob 字面量支持大小写前缀 X'...' / x'...'
SELECT hex(X'DEADBEEF'), typeof(x'00ff');
-- 3. SQLite 兼容 4 种标识符引用风格（无引号、双引号、MySQL 反引号、MS SQL 方括号）
CREATE TABLE [my table] ("col 1" INT, `col 2` TEXT);
INSERT INTO [my table] VALUES (1, 'ok');
SELECT "col 1", `col 2` FROM [my table];
-- 4. 超过 i64 最大值的整数字面量会自动退化为 REAL (f64)！
SELECT typeof(9223372036854775807), typeof(9223372036854775808);
-- 5. 不等于号同时支持 != 和 <>，字符串拼接是 ||
SELECT (1 != 2), (1 <> 2), ('mini' || '-' || 'sqlite');
SQL
```



运行输出清晰地揭示了 SQLite 词法规范的五大要点：

| 语法特性 | 预期行为 | 常见误区 |
| :--- | :--- | :--- |
| **字符串转义** | `'It''s'` 解码为 `It's` | 误用 C 风格的 `\'` 反斜杠转义 |
| **Blob 字面量** | `X'DEADBEEF'` / `x'00ff'` 必须为偶数个十六进制字符 | 与标识符 `X` 混淆（必须向前看 1 字节确认紧跟 `'`） |
| **4 种标识符风格** | 裸标识符、`"..."`、`` `...` ``、`[...]` | 忘记处理 `]` 作为 `[` 的配对闭符号 |
| **超大整数字面量** | `9223372036854775808` 超出 `i64::MAX`，转为 `Float(f64)` | 直接报整数溢出语法错 |
| **双字符运算符** | `!=`、`<>`、`<=`、`>=`、`||` 需优先于单字符匹配 | 把 `<=` 误切成 `<` 和 `=` 两个 Token |

---

## 11.2 为什么手写 Lexer 而不是用 `regex`？

在 Rust 生态里，确实可以用 `regex` 或 `logos` 生成词法器。但在数据库内核（包括官方 SQLite 的 `tokenize.c`、PostgreSQL 的手写快速路径、rustc 自己的 `rustc_lexer`）中，**手写字节状态机**几乎是压倒性的工程选择，原因有三：

1. **零额外依赖与编译速度**：`regex` 引入数十个子 crate 和 NFA/DFA 编译状态机，显著拖慢冷编译时间；手写 Lexer 只依赖 `std`，单次线性扫描 O(n) 无任何回溯。
2. **UTF-8 安全与字节位置诊断**：SQL 语法关键字、运算符和标点**全部落在 ASCII 范围（`< 0x80`）**，这意味着大多数扫描可以直接在 `&[u8]` 切片上以单字节下标完成，在字符串和被引用标识符内部按 UTF-8 字符推进，避免把多字节中文字符劈成非法切片导致 panic。
3. **细粒度错误定位**：正则匹配失败通常只能告诉你“某处不匹配”，而手写 Lexer 在遇到未闭合的 `/* ...` 块注释、奇数长度的 `X'ABC'`、或未闭合的 `'hello` 字符串时，能够精准记录**起始行号与列号（`start_line`, `start_col`）**。

---

## 11.3 核心数据结构：`Span`、`SpannedToken` 与 `Token`

打开 `src/sql/lexer.rs`，首先定义词法单元及其源码位置信息：

```rust
use crate::error::{Error, Result};

/// Source location span for precise syntax error reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line: usize,
    pub column: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpannedToken {
    pub token: Token,
    pub span: Span,
}
```

请特别留意 `Span` 里同时保存了**两组坐标**：
- `line` 与 `column`（从 1 开始，列按原始 UTF-8 字节计数）：用于定位语法错误（`Error::Syntax { line, column, message }`）；
- `start` 与 `end`（原始 `&str` 中的字节偏移 `[start..end)`）：为第 12 章的 Parser 埋下至关重要的伏笔！当解析 `CREATE TABLE ...` 或 `CREATE INDEX ...` 时，Parser 只需取出首尾 Token 的 `span.start` 与 `span.end`，就能直接从原始输入切片 `&self.src[start_byte..end_tok.span.end]` 截取合法的 SQL 输入片段；Parser 随后用 `.to_string()` 生成有所有权的 `raw_sql`，避免将 AST 重新格式化为字符串！

接下来看 `Token` 枚举与大小写不敏感的关键字映射表（`src/sql/lexer.rs`）：

```rust
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Literals
    Integer(i64),
    Float(f64),
    String(String),
    Blob(Vec<u8>),
    Ident(String),
    /// Delimited identifier, never interpreted as a keyword or string literal.
    QuotedIdent(String),
    /// SQLite keyword without a dedicated grammar token in our SQL subset.
    ReservedKeyword(String),

    // Keywords
    Select,
    From,
    Where,
    Insert,
    Into,
    Values,
    Update,
    Set,
    Delete,
    Create,
    Drop,
    Table,
    Index,
    Unique,
    On,
    As,
    Join,
    Inner,
    Left,
    Outer,
    And,
    Or,
    Not,
    Is,
    Null,
    Group,
    By,
    Having,
    Order,
    Asc,
    Desc,
    Limit,
    Offset,
    Distinct,
    Primary,
    Key,
    Begin,
    Commit,
    Rollback,
    Transaction,
    Explain,
    Pragma,
    If,
    Exists,
    Like,

    // Punctuation & operators
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Concat,
    Eof,
}
```

### 11.3.1 为什么未实现的 SQL 关键字也需要识别？

最初的教学 Lexer 只枚举了它能够执行的少量 SQL 关键字，其余单词全部作为普通 Ident。这有个不明显但严重的后果。比如 `CREATE TABLE t(default TEXT)` 中 DEFAULT 是 SQLite 关键字，但我们还没实现 DEFAULT 约束；旧 Lexer 将其转换成 Ident("default")，Parser 便认为这是合法列名。随后原始建表 SQL 会进入 sqlite_schema，官方 SQLite 重开库时无法解析这个表，甚至连其他无关表都无法正常查询。

同理 `CREATE INDEX between ON existing(v)` 也不能因为 BETWEEN 运算符未实现就把 between 当成普通索引名。词法识别能力与引擎语义能力是不同的两个集合：引擎可以认出一个词是关键字，然后明确拒绝不支持的语法，不能认为「我不会执行它」就等于「它是普通标识符」。

SQLite 的[官方关键字列表](https://www.sqlite.org/lang_keywords.html)列出 147 个词。最终版 v8 特意将 TRUE 和 FALSE 留为普通标识符（不再生成独立的 True/False Token）：在表达式上下文中，它们可在名字解析失败后回退到布尔字面量；如果存在名为 true、false 的列或结果别名，则仍遵守正常解析规则。它们与须引用的保留关键字不能一概而论。第 12–13 章将展示 Parser/Binder 如何保留这种区别。官方完整语法有上下文相关的关键字回退机制，一些关键字在明确需要名称的位置可以不加引号；但我们的简化文法选择更严格的兼容子集：要求所有这些词作为名称时必须加引号，避免把非法 DDL 写进磁盘。已经有独立语法 Token 的关键词按原规则处理，其余关键词由 ReservedKeyword 存储。

在一个本机安装 SQLite 动态库的开发环境中，可以用官方 `sqlite3_keyword_count()`、`sqlite3_keyword_name()` 运行时 API 枚举当前版本的关键词，作为静态列表维护依据。构建 mini-sqlite 本身不依赖系统 SQLite 动态库；它只在回归测试时调用官方 sqlite3 命令行验证格式与结果。

```rust
impl Token {
    pub(crate) fn is_identifier(&self) -> bool {
        matches!(self, Self::Ident(_) | Self::QuotedIdent(_))
    }

    fn from_keyword(word: &str) -> Option<Self> {
        let upper = word.to_ascii_uppercase();
        match upper.as_str() {
            "SELECT" => Some(Self::Select),
            "FROM" => Some(Self::From),
            "WHERE" => Some(Self::Where),
            "INSERT" => Some(Self::Insert),
            "INTO" => Some(Self::Into),
            "VALUES" => Some(Self::Values),
            "UPDATE" => Some(Self::Update),
            "SET" => Some(Self::Set),
            "DELETE" => Some(Self::Delete),
            "CREATE" => Some(Self::Create),
            "DROP" => Some(Self::Drop),
            "TABLE" => Some(Self::Table),
            "INDEX" => Some(Self::Index),
            "UNIQUE" => Some(Self::Unique),
            "ON" => Some(Self::On),
            "AS" => Some(Self::As),
            "JOIN" => Some(Self::Join),
            "INNER" => Some(Self::Inner),
            "LEFT" => Some(Self::Left),
            "OUTER" => Some(Self::Outer),
            "AND" => Some(Self::And),
            "OR" => Some(Self::Or),
            "NOT" => Some(Self::Not),
            "IS" => Some(Self::Is),
            "NULL" => Some(Self::Null),
            "GROUP" => Some(Self::Group),
            "BY" => Some(Self::By),
            "HAVING" => Some(Self::Having),
            "ORDER" => Some(Self::Order),
            "ASC" => Some(Self::Asc),
            "DESC" => Some(Self::Desc),
            "LIMIT" => Some(Self::Limit),
            "OFFSET" => Some(Self::Offset),
            "DISTINCT" => Some(Self::Distinct),
            "PRIMARY" => Some(Self::Primary),
            "KEY" => Some(Self::Key),
            "BEGIN" => Some(Self::Begin),
            "COMMIT" => Some(Self::Commit),
            "ROLLBACK" => Some(Self::Rollback),
            "TRANSACTION" => Some(Self::Transaction),
            "EXPLAIN" => Some(Self::Explain),
            "PRAGMA" => Some(Self::Pragma),
            "IF" => Some(Self::If),
            "EXISTS" => Some(Self::Exists),
            "LIKE" => Some(Self::Like),
            _ if SQLITE_KEYWORDS.binary_search(&upper.as_str()).is_ok() => {
                Some(Self::ReservedKeyword(upper))
            }
            _ => None,
        }
    }
}
```

以上实现的三个返回路径：

| 原始输入 | 词法 Token | 是否允许用于本项目名称位置 |
| :--- | :--- | :--- |
| `hello` | Ident("hello") | 是 |
| `SeLeCt` | Select | 否，语法关键字 |
| `between` | ReservedKeyword("BETWEEN") | 否，尚未实现的关键词 |
| `DEFAULT` | ReservedKeyword("DEFAULT") | 否 |
| `"between"` | QuotedIdent("between") | 是，被明确引用 |
| `[default]` | QuotedIdent("default") | 是，被明确引用 |
| `'default'` | String("default") | 否，是字符串而非名称 |

ReservedKeyword 保留标准化的大写表示；原始拼写、大小写与引号还可以通过 Span 访问。这种区分不会改变 SQLite 的名称匹配规则：一旦得到 AST 中的名称，仍然按 ASCII 大小写不敏感比较。但是，在词法与语法层，引用状态必须保留到 Parser 执行名称规则之后。若在 Lexer 就把 `"default"` 和裸的 `default` 混为 Ident，后续就无法区分合法标识符与不合法的关键字误用。



> **💡 SQLite 内核揭秘：为什么 `Eof` 要显式放进 Token 列表末尾？**
> 许多初学者喜欢让 `Parser::peek()` 返回 `Option<&Token>`，结果语法分析器里到处都是 `match self.peek() { Some(Token::Comma) => ..., None => return Err(...) }`。把哨兵节点 `Token::Eof` 附在 `Vec<SpannedToken>` 末尾后，`peek_tok()` 永远返回 `&Token`，任何期望特定 Token 的 `expect()` 在文件提前结束时会自动报出 `"expected ')', found Eof"` 并附带精确的末尾行列号！

---

## 11.4 游标推进与注释剥离状态机

进入 `pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>>`。我们先构造一个极简的内部闭包 `advance`，集中维护字节位置 `pos`、当前行号 `line` 和列号 `col`，确保整个词法器里没有任何地方会忘记更新行列号：

```rust
pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>> {
    let bytes = input.as_bytes();
    // A NUL is not a valid character in SQLite SQL text. Allowing it inside
    // raw CREATE text can create a sqlite_schema statement SQLite cannot parse.
    if let Some(offset) = bytes.iter().position(|&b| b == 0) {
        let line = bytes[..offset].iter().filter(|&&b| b == b'\n').count() + 1;
        let column = offset
            - bytes[..offset]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |n| n + 1)
            + 1;
        return Err(Error::Syntax {
            line,
            column,
            message: "NUL in SQL input".into(),
        });
    }
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut out = Vec::new();

    let advance = |p: &mut usize, l: &mut usize, c: &mut usize| {
        if bytes[*p] == b'\n' {
            *l += 1;
            *c = 1;
        } else {
            *c += 1;
        }
        *p += 1;
    };
```

**注意坐标含义**：现在的 `advance` 是逐字节推进，虽能安全解码 UTF-8 字符，但 `column` 并非 Unicode 字符序号或屏幕列号。例如 `SELECT '你好' @` 的 @ 在第 13 个字符处，实际 mini 报 line 1, column 17。NUL 预检同样采用字节坐标。

正式扫描前新增 NUL 检查。即使 NUL 位于引号内部，也不能把它保存到 CREATE SQL：SQLite 的 SQL 接口不接受这样的原始文本，字段中的二进制 0 应使用合法 Blob 或外部值绑定机制表达，而不能嵌入 SQL 中。NUL 预检报告原始字节的行列位置。

主循环的第一步是跳过所有空白符与两类 SQL 注释：
1. **空白符**：`ch.is_ascii_whitespace()`（空格、`\t`、`\n`、`\r`、`\x0c`）；
2. **单行注释 `-- ...`**：向前看 1 字节确认 `bytes[pos + 1] == b'-'`，一直吞到 `\n` 或输入末尾；
3. **块注释 `/* ... */`**：先记录注释起点 `(start_line, start_col)`，跳过开头的 `/*`，然后扫描直到遇到 `*/`。注意循环条件是 `while pos + 1 < bytes.len()`，避免 `bytes[pos + 1]` 越界；如果直到末尾仍未闭合（`!closed`），立即返回指向注释开头的 `Error::Syntax { line: start_line, column: start_col, message: "unterminated block comment" }`。

```rust
    while pos < bytes.len() {
        let ch = bytes[pos];

        // Skip whitespace
        if ch.is_ascii_whitespace() {
            advance(&mut pos, &mut line, &mut col);
            continue;
        }

        // Skip `--` single-line comments
        if ch == b'-' && pos + 1 < bytes.len() && bytes[pos + 1] == b'-' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                advance(&mut pos, &mut line, &mut col);
            }
            continue;
        }

        // Skip `/* ... */` block comments
        if ch == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'*' {
            let start_line = line;
            let start_col = col;
            advance(&mut pos, &mut line, &mut col);
            advance(&mut pos, &mut line, &mut col);
            let mut closed = false;
            while pos + 1 < bytes.len() {
                if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    advance(&mut pos, &mut line, &mut col);
                    advance(&mut pos, &mut line, &mut col);
                    closed = true;
                    break;
                }
                advance(&mut pos, &mut line, &mut col);
            }
            if !closed {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: "unterminated block comment".into(),
                });
            }
            continue;
        }
```

---

## 11.5 字面量扫描：Hex Blob、UTF-8 字符串转义与数值退化

跳过空白与注释后，我们记录当前 Token 的起始快照：

```rust
        let start = pos;
        let start_line = line;
        let start_col = col;
```

接下来按**严格优先级**分发，注意**先后顺序绝不能颠倒**！

### 1. Hex Blob 字面量（`X'...'` / `x'...'`）必须排在标识符之前

如果把标识符扫描放在前面，`X'DEADBEEF'` 里的 `X` 就会被先吃成一个 `Token::Ident("X")`，后面的 `'DEADBEEF'` 变成一个字符串，导致语法彻底崩溃。因此必须先向前看 1 字节检查 `(ch == b'X' || ch == b'x') && pos + 1 < bytes.len() && bytes[pos + 1] == b'\''`：

```rust
        // Hex blob literal: X'...' or x'...'
        if (ch == b'X' || ch == b'x') && pos + 1 < bytes.len() && bytes[pos + 1] == b'\'' {
            advance(&mut pos, &mut line, &mut col);
            advance(&mut pos, &mut line, &mut col);
            let hex_start = pos;
            while pos < bytes.len() && bytes[pos] != b'\'' {
                advance(&mut pos, &mut line, &mut col);
            }
            if pos >= bytes.len() {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: "unterminated blob literal".into(),
                });
            }
            let hex_str = &input[hex_start..pos];
            advance(&mut pos, &mut line, &mut col); // closing quote
            let blob = decode_hex(hex_str, start_line, start_col)?;
            out.push(SpannedToken {
                token: Token::Blob(blob),
                span: Span {
                    line: start_line,
                    column: start_col,
                    start,
                    end: pos,
                },
            });
            continue;
        }
```

配套的 `decode_hex` 负责严格校验偶数个十六进制字符、合法 UTF-8 以及每个字节对的 `radix 16` 解析：

```rust
fn decode_hex(s: &str, line: usize, column: usize) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return Err(Error::Syntax {
            line,
            column,
            message: "blob literal must have an even number of hex digits".into(),
        });
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let pair = std::str::from_utf8(&b[i..i + 2]).map_err(|_| Error::Syntax {
            line,
            column,
            message: "invalid UTF-8 in hex literal".into(),
        })?;
        let val = u8::from_str_radix(pair, 16).map_err(|_| Error::Syntax {
            line,
            column,
            message: format!("invalid hex byte '{pair}'"),
        })?;
        out.push(val);
    }
    Ok(out)
}
```

### 2. 单引号字符串字面量与 UTF-8 安全推进

SQL 字符串中的单引号转义规则是 `''` 表示一个字面量 `'`。更关键的是字符串内容可能包含任意中文、Emoji 等多字节 UTF-8 字符！如果按 `bytes[pos] as char` 逐字节 `push` 到 `String`，一个 3 字节的汉字 `"中"`（`0xE4 0xB8 0xAD`）会被错误地解码成 3 个 Latin-1 乱码字符 `ä¸­`！

来看 `src/sql/lexer.rs` 如何正确结合 UTF-8 字符解码与字节游标推进：

```rust
        // Single-quoted string literal ('' escapes a single quote)
        if ch == b'\'' {
            advance(&mut pos, &mut line, &mut col);
            let mut s = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                if bytes[pos] == b'\'' {
                    advance(&mut pos, &mut line, &mut col);
                    if pos < bytes.len() && bytes[pos] == b'\'' {
                        s.push('\'');
                        advance(&mut pos, &mut line, &mut col);
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    let ch_str = input[pos..].chars().next().unwrap();
                    s.push(ch_str);
                    for _ in 0..ch_str.len_utf8() {
                        advance(&mut pos, &mut line, &mut col);
                    }
                }
            }
            if !closed {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: "unterminated string literal".into(),
                });
            }
            out.push(SpannedToken {
                token: Token::String(s),
                span: Span {
                    line: start_line,
                    column: start_col,
                    start,
                    end: pos,
                },
            });
            continue;
        }
```

> **🦀 Rust 惯用法与避坑：`&input[pos..]` 何时一定不会 panic？**
> 在 Rust 中，对 `&str` 按字节下标切片时，如果 `pos` 落在某个多字节 UTF-8 字符的中间字节上，程序会立刻 panic。在上面的循环中，我们维护了一个严格的不变量：**每次进入 `else` 分支时，`pos` 一定位于某个 UTF-8 字符的起始字节边界**——因为开头 `'` 是 1 字节 ASCII，而每次处理完非引号字符 `ch_str` 后，我们恰好推进了 `ch_str.len_utf8()` 个字节！因此 `input[pos..].chars().next().unwrap()` 100% 永远安全，既保留了完整的 Unicode 字符，又精确同步了字节偏移 `pos`。

### 3. 四种标识符风格与引用标识符

除了后面扫描的裸标识符（`[A-Za-z_][A-Za-z0-9_]*`），本子集使用 ASCII 裸标识符；SQLite 的裸标识符规则更宽松。当前 Lexer 另外允许用双引号 `"..."`、反引号 `` `...` `` 或方括号 `[...]` 包裹包含空格或与关键字同名的标识符（例如 `CREATE TABLE "select" ([user id] INT)`）：

```rust
        // Quoted identifier: "..." / `...` / [...]. SQLite doubles the
        // closing quote inside double-quoted and backtick identifiers, but
        // bracket identifiers end at the first ']'.
        if matches!(ch, b'"' | b'`' | b'[') {
            let end_byte = if ch == b'[' { b']' } else { ch };
            advance(&mut pos, &mut line, &mut col);
            let mut ident = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                if bytes[pos] == end_byte {
                    advance(&mut pos, &mut line, &mut col);
                    if ch != b'[' && bytes.get(pos) == Some(&end_byte) {
                        ident.push(end_byte as char);
                        advance(&mut pos, &mut line, &mut col);
                        continue;
                    }
                    closed = true;
                    break;
                }
                let c = input[pos..].chars().next().expect("UTF-8 char boundary");
                ident.push(c);
                for _ in 0..c.len_utf8() {
                    advance(&mut pos, &mut line, &mut col);
                }
            }
            if !closed {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: "unterminated quoted identifier".into(),
                });
            }
            out.push(SpannedToken {
                token: Token::QuotedIdent(ident),
                span: Span {
                    line: start_line,
                    column: start_col,
                    start,
                    end: pos,
                },
            });
            continue;
        }
```

因为 UTF-8 的设计保证任何多字节字符的后续字节高位都是 `10xxxxxx`（`>= 0x80`），永远不会与 ASCII 闭引号冲突；本版进一步用逐字符解码保留 Unicode 名称。而且被引号包裹的词永远生成 `Token::QuotedIdent`，绝不触发关键字查表。新的闭符号状态机在双引号或反引号连续出现两次时向名称写入一个闭符号，在仅出现一次时结束；方括号则在第一次 ] 结束，不支持 ]] 转义。按完整 UTF-8 字符复制非闭符号内容，保留原始 Span。

### 4. 数值字面量：整数、小数、科学计数法与溢出退化

数字扫描支持以 ASCII 数字开头的 `42`、`3.14`、`1e10`、`2.5E-3` 等形式，并且专门还原了 SQLite 的溢出退化规则——当一串纯数字超出 `i64` 范围（例如 `9223372036854775808`）时，自动回退解析为 `Token::Float(f64)`：

```rust
        // Numeric literal. Keep the original byte offsets even when
        // separators are removed for conversion.
        if ch.is_ascii_digit() || (ch == b'.' && bytes.get(pos + 1).is_some_and(u8::is_ascii_digit))
        {
            let hex = ch == b'0' && matches!(bytes.get(pos + 1), Some(b'x' | b'X'));
            let mut real = false;
            if hex {
                pos = digit_run(bytes, pos + 2, u8::is_ascii_hexdigit);
            } else {
                pos = digit_run(bytes, pos, u8::is_ascii_digit);
                if bytes.get(pos) == Some(&b'.') {
                    real = true;
                    pos = digit_run(bytes, pos + 1, u8::is_ascii_digit);
                }
                if matches!(bytes.get(pos), Some(b'e' | b'E')) {
                    real = true;
                    pos += 1;
                    if matches!(bytes.get(pos), Some(b'+' | b'-')) {
                        pos += 1;
                    }
                    pos = digit_run(bytes, pos, u8::is_ascii_digit);
                }
            }
            let invalid = || Error::Syntax {
                line: start_line,
                column: start_col,
                message: "invalid numeric literal".into(),
            };
            if bytes
                .get(pos)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                return Err(invalid());
            }
            col += pos - start;
            let lit = input[start..pos].replace('_', "");
            let token = if hex {
                // Hex integers use SQLite's signed two's-complement interpretation.
                Token::Integer(u64::from_str_radix(&lit[2..], 16).map_err(|_| invalid())? as i64)
            } else if !real && let Ok(i) = lit.parse::<i64>() {
                Token::Integer(i)
            } else {
                Token::Float(lit.parse::<f64>().map_err(|_| invalid())?)
            };
            out.push(SpannedToken {
                token,
                span: Span {
                    line: start_line,
                    column: start_col,
                    start,
                    end: pos,
                },
            });
            continue;
        }
```

数字分隔符只能出现在同一段的两位数字之间。保留原始跨度，让错误信息仍指向用户输入。若把 `0x10` 拆成数值 0 和别名 x10，查询会成功却算错。

```rust
fn digit_run(bytes: &[u8], mut pos: usize, digit: fn(&u8) -> bool) -> usize {
    while bytes.get(pos).is_some_and(digit) {
        pos += 1;
        if bytes.get(pos) == Some(&b'_') && bytes.get(pos + 1).is_some_and(digit) {
            pos += 1;
        }
    }
    pos
}
```

---

## 11.6 运算符最长匹配：双字符前瞻与单字符分发

标识符与关键字处理完毕后，剩下的就是运算符与标点符号。词法分析有一条黄金法则叫**最长匹配原则（Maximal Munch）**：遇到 `<=` 时必须先尝试匹配 2 字节运算符 `Token::Le`，匹配失败后才回退到 1 字节的 `Token::Lt`。

```rust
        // Identifier or keyword
        if ch.is_ascii_alphabetic() || ch == b'_' {
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_')
            {
                advance(&mut pos, &mut line, &mut col);
            }
            let word = &input[start..pos];
            let token = Token::from_keyword(word).unwrap_or_else(|| Token::Ident(word.to_string()));
            out.push(SpannedToken {
                token,
                span: Span {
                    line: start_line,
                    column: start_col,
                    start,
                    end: pos,
                },
            });
            continue;
        }

        // Two-character operators
        if pos + 1 < bytes.len() {
            let two = &bytes[pos..pos + 2];
            let maybe_tok = match two {
                b"!=" | b"<>" => Some(Token::Ne),
                b"<=" => Some(Token::Le),
                b">=" => Some(Token::Ge),
                b"||" => Some(Token::Concat),
                _ => None,
            };
            if let Some(token) = maybe_tok {
                advance(&mut pos, &mut line, &mut col);
                advance(&mut pos, &mut line, &mut col);
                out.push(SpannedToken {
                    token,
                    span: Span {
                        line: start_line,
                        column: start_col,
                        start,
                        end: pos,
                    },
                });
                continue;
            }
        }

        // Single-character punctuation/operators
        let token = match ch {
            b'(' => Token::LParen,
            b')' => Token::RParen,
            b',' => Token::Comma,
            b';' => Token::Semicolon,
            b'.' => Token::Dot,
            b'*' => Token::Star,
            b'+' => Token::Plus,
            b'-' => Token::Minus,
            b'/' => Token::Slash,
            b'%' => Token::Percent,
            b'=' => Token::Eq,
            b'<' => Token::Lt,
            b'>' => Token::Gt,
            other => {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: format!("unexpected character '{}'", other as char),
                });
            }
        };
        advance(&mut pos, &mut line, &mut col);
        out.push(SpannedToken {
            token,
            span: Span {
                line: start_line,
                column: start_col,
                start,
                end: pos,
            },
        });
    }

    out.push(SpannedToken {
        token: Token::Eof,
        span: Span {
            line,
            column: col,
            start: pos,
            end: pos,
        },
    });
    Ok(out)
```

---

## 11.7 隐蔽边界反例攻防表

写完词法器后，必须用一批“刁钻输入”来拷问自己的实现。下面列出 6 个经典的词法边界反例，以及我们的 `tokenize()` 是如何化解它们的：

| 序号 | 刁钻输入 | 潜在翻车点 | `mini-sqlite` 处理结果 |
| :--- | :--- | :--- | :--- |
| **1** | `SELECT -9223372036854775808` | 词法阶段 `-` 与数字分离，`9223372036854775808` 超过 `i64::MAX` | 词法器先产出 `Minus` + `Float(9223372036854775808.0)`，避免整数解析报错（第 12 章结合原始整数 token 字面拼写精确处理 `i64::MIN`） |
| **2** | `SELECT ''''` | 4 个单引号极易写错状态机 | 外层开闭引号各吃 1 个，中间 `''` 转义为 1 个 `'` → `Token::String("'")` |
| **3** | `SELECT '你好，世界!'` | 不能错误切碎 UTF-8；注意列号以字节计 | `chars().next()` 完整读取每个中文字符，按 `len_utf8()` 同步推进 `pos` |
| **4** | `SELECT X'ABC'` | 奇数长度十六进制 | `decode_hex` 检查 `!s.len().is_multiple_of(2)`，返回精确行列的 `Error::Syntax` |
| **5** | `SELECT 1 /* unclosed` | 块注释缺 `*/` 导致越界 panic | `while pos + 1 < bytes.len()` 安全退出并返回注释起点的 `unterminated block comment` |
| **6** | `SELECT 1--comment\n+2` | `1` 与 `--` 之间没有空格 | 数字扫描停在 `-`，下轮循环进入 `--` 注释跳过至 `\n`，随后正确产出 `Plus` 和 `Integer(2)` |

---

本章词法器与官方 SQLite 的完整语法存在有意的教学子集边界：前导小数点 `.5`、非 ASCII 裸标识符等尚未支持，未闭合的块注释也会明确报错。实际 SQLite 3.55.0 对 `SELECT .5` 输出 0.5，对 `SELECT 1 /* unclosed` 输出 1；v8 则分别报告 unexpected Dot、unterminated block comment。它们是当前的明确拒绝，不应把这两种输入列为已完整兼容的 SQL 格式。引用标识符可包含有效 UTF-8。

## 11.8 工程权衡：`Vec<SpannedToken>` vs 流式 `Iterator`

在设计 Lexer 接口时，存在两种流派：
1. **一次性切分**：`pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>>`；
2. **惰性迭代器**：`struct Lexer<'a>` 实现 `Iterator<Item = Result<SpannedToken>>`，由 Parser 按需拉取。

在 `mini-sqlite` 中我们果断选择了**一次性切分为 `Vec<SpannedToken>`**：
- SQL 语句通常只有几十字节到几 KB，分配一个 `Vec<SpannedToken>` 的开销微乎其微（微秒级）；
- 下游的 `Parser` 可以用 `self.peek_ahead(2)` 在 O(1) 时间内任意向前看 2~3 个 Token（例如第 12 章区分 `t.*` 表通配符和普通 `t.col` 列引用），无需在 Lexer 上维护复杂的环形前瞻缓冲区（Ring Buffer）；
- 任何词法错误（如未闭合字符串）在进入语法分析之前就被彻底拦截，职责边界一清二楚。

> **💡 SQLite 内核揭秘：官方 SQLite 的 `sqlite3GetToken()` 是怎么做的？**
> 官方 SQLite 的 C 词法器 `tokenize.c` 采用无堆分配的单步扫描函数 `sqlite3GetToken(const unsigned char *z, int *tokenType)`，只返回当前 Token 的长度和类型码，然后直接把 `(z, len)` 喂给 Lemon 生成的 LALR(1) 移进-归约分析器。由于 SQLite 是 C 语言编写且追求极致内存占用（嵌入式设备甚至只有几十 KB RAM），零分配切片非常关键；而在 Rust 中，若未来希望进一步消除 `Token::Ident(String)` 的堆分配，也可以把 `Token` 改为带生命周期的 `Token<'a>`，让未转义的字符串和标识符直接借用 `&'a str`（仅在包含 `''` 转义时用 `Cow<'a, str>` 分配）。

---

## 11.9 单元测试与官方 `sqlite3` 交叉验证

我们可以编写覆盖全部词法分支的测试来验证 `tokenize()` 的精确度（例如验证关键字大小写无关、`''` 转义、UTF-8 中文字符串、`X'DEADBEEF'`、4 种引号标识符、双字符运算符以及未闭合块注释报错坐标）：

```rust
#[test]
fn lexer_handles_sqlite_literals_quotes_comments_and_spans() {
    use mini_sqlite::sql::lexer::Token;
    let sql = "SELECT 'It''s 中文', X'DEADBEEF', [col 1], `col 2`, \"col 3\" -- tail\nWHERE a <> 1.5e2 /* ok */ AND b <= 10;";
    let tokens = mini_sqlite::sql::lexer::tokenize(sql).unwrap();

    assert_eq!(tokens[0].token, Token::Select);
    assert_eq!(tokens[0].span.line, 1);
    assert_eq!(tokens[0].span.column, 1);

    assert_eq!(tokens[1].token, Token::String("It's 中文".into()));
    assert_eq!(tokens[3].token, Token::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]));
    assert_eq!(tokens[5].token, Token::QuotedIdent("col 1".into()));
    assert_eq!(tokens[7].token, Token::QuotedIdent("col 2".into()));
    assert_eq!(tokens[9].token, Token::QuotedIdent("col 3".into()));

    // Second line starts at WHERE
    let where_tok = tokens.iter().find(|t| t.token == Token::Where).unwrap();
    assert_eq!(where_tok.span.line, 2);
    assert_eq!(where_tok.span.column, 1);
}
```

> **🔬 动手与 sqlite3 互测：验证转义字符串与 Hex Blob 的端到端一致性**
> 在终端分别用 `mini-sqlite` 和官方 `sqlite3` 执行同一组包含单引号转义、中文 UTF-8 与 `X'...'` Blob 的 SQL，比对输出结果：
> ```bash
> lab=$(mktemp -d)
> db="$lab/lex_test.db"
> cargo run --quiet -- "$db" "CREATE TABLE s(id INTEGER PRIMARY KEY, txt TEXT, raw BLOB);"
> cargo run --quiet -- "$db" "INSERT INTO s VALUES (1, 'It''s 你好', X'DEADBEEF');"
> sqlite3 "$db" "SELECT id, txt, hex(raw) FROM s;"
> ```

<!-- measured:11 -->

**本机实测**　Rust 完成写入后，SQLite 读出的 id、文本和 BLOB 十六进制值。

```text
1|It's 你好|DEADBEEF
```

<!-- end:11 -->
> 预期官方 `sqlite3` 输出：
> ```text
> 1|It's 你好|DEADBEEF
> ```
> 你的词法器产出的 `Token::String` 与 `Token::Blob` 经过 Parser、执行器与 Record 编码写入磁盘后，被官方 `sqlite3` 丝毫不差地还原了出来！

---

### 11.9.1 关键字与引用状态回归实验

```bash
cargo test --offline --locked --test identifier_regression lexer_preserves_quoteness_and_decodes_escaped_delimiters
cargo test --offline --locked --test identifier_regression keywords_cannot_be_emitted_as_unquoted_schema_identifiers
cargo test --offline --locked --test identifier_regression quoted_keywords_and_escaped_names_roundtrip_through_sqlite_schema
```

第一项验证 Token 类型、`"a""b"` 解码为内部名称 a"b、反引号转义、方括号引用、NUL 与未闭合输入拒绝。第二项在真实临时库尝试多个关键字作为表、列、索引名称，每项应拒绝；交接后官方 integrity_check 仍为 ok，原有表读取不变。第三项验证通过引用后的同名关键词可完整创建、写入、查询、排序、更新和删除，包含 Unicode 名称和内部引号，官方 SQLite 重开与完整性检查均通过。

## 11.10 本章小结与延伸思考

本章对应教学标签：**`ch11`**。我们从零构建了 `src/sql/lexer.rs`：
- 用 `Span { line, column, start, end }` 同时服务于精准报错与 `CREATE` 语句源码切片；
- 正确处理了 SQL 独有的 `''` 单引号转义、`X'...'` 十六进制 Blob、4 种标识符风格、超大整数向 `f64` 退化、双字符前瞻运算符以及 `--` / `/* ... */` 注释；
- 在纯字节扫描与 UTF-8 字符解码之间建立了严格不变量，在字符串及引用名称中按 UTF-8 字符解码；列号仍按字节计，非 ASCII 裸标识符尚未支持。

下一章，我们将把这一串扁平的 `Vec<SpannedToken>` 交给 **递归下降 + Pratt 运算符优先级语法分析器**，构建出强类型的 SQL 抽象语法树（AST）。

### 延伸练习

1. **用 `Cow<'a, str>` 减少堆分配**：尝试将 `Token::Ident(String)` 和 `Token::String(String)` 改写为 `Cow<'a, str>`。只有在字符串内真正出现 `''` 转义时才调用 `.to_mut()` 分配新内存，普通无转义字符串与标识符实现零拷贝切片。
2. **双引号标识符内部的 `""` 转义**：本版已实现，请研究如何保留原始 Span 的完整边界，并在无转义时尝试零拷贝、需要转义时构造独立字符串。
3. **验证十六进制整数的边界**。比较 `0xFF`、`0xF_F` 和 `0x_1`，解释为什么第三种输入应报错。

## 阶段源码实验

在干净的学习副本内切换到 `ch11`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch11
cargo test --offline --locked --test chapter_11
cargo test --offline --locked
```

下面是 `ch11` 中的 `tests/chapter_11.rs` 全文。

```rust
use mini_sqlite::sql::{Token, tokenize};
#[test]
fn quote_and_token() {
    let t = tokenize("SELECT 'don''t'").unwrap();
    assert!(matches!(&t[0].token, Token::Select));
    assert!(matches!(&t[1].token,Token::String(x) if x=="don't"));
    assert!(tokenize("SELECT 'unfinished").is_err());
}

#[test]
fn lexer_distinguishes_quoted_identifiers_from_reserved_words() {
    let tokens =
        tokenize(r#""default" "a""b" [group] `esc``ape` DEFAULT between plain SELECT"#).unwrap();
    assert!(matches!(&tokens[0].token,Token::QuotedIdent(s) if s=="default"));
    assert!(matches!(&tokens[1].token,Token::QuotedIdent(s) if s=="a\"b"));
    assert!(matches!(&tokens[2].token,Token::QuotedIdent(s) if s=="group"));
    assert!(matches!(&tokens[3].token,Token::QuotedIdent(s) if s=="esc`ape"));
    assert!(matches!(&tokens[4].token,Token::ReservedKeyword(s) if s=="DEFAULT"));
    assert!(matches!(&tokens[5].token,Token::ReservedKeyword(s) if s=="BETWEEN"));
    assert!(matches!(&tokens[6].token,Token::Ident(s) if s=="plain"));
    assert!(matches!(tokens[7].token, Token::Select));
}

#[test]
fn true_and_false_are_contextual_identifiers() {
    let tokens = tokenize("true FALSE").unwrap();
    assert!(matches!(&tokens[0].token,Token::Ident(name) if name=="true"));
    assert!(matches!(&tokens[1].token,Token::Ident(name) if name=="FALSE"));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
