# 第 11 章：手写零正则 SQL 词法分析器

经过前两篇的深潜，我们的存储引擎已经能够像真正的 SQLite 3 一样读写 4096 字节页、编解码变长记录、维护 3 层以上的 B+Tree 并回收 Freelist 空闲页。但到目前为止，驱动这一切的还是 Rust 函数调用（`table_btree_insert`、`scan_table_all`）。

从本章起，我们正式进入**第三篇：SQL 前端与三值逻辑语义（M3 SQL Frontend）**。用户输入给数据库的是一段原始 UTF-8 字符串，例如：

```sql
SELECT u.name, 'O''Reilly' AS pub, X'DEADBEEF'
FROM "user table" AS u -- 行注释
WHERE u.age >= 18 AND u.score <> 1.5e2;
```

编译器前端的第一道工序，就是**词法分析（Lexing / Tokenization）**：把一维字符流切分成带有精确行列位置（`Span`）的结构化 Token 流，同时剥离空白与注释、解码 SQL 专有字面量（单引号转义、十六进制 Blob、科学计数法浮点），并在遇到非法字符或未闭合字面量时立即给出人类可读的报错坐标。

本章我们将完全**不依赖任何正则表达式库或词法生成工具**，在 `src/sql/lexer.rs` 中用不到 500 行清晰、零回溯的 Rust 代码，手写一个工业级 SQL 词法分析器。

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

1. **零额外依赖与编译速度**：`regex` 引入数十个子 crate 和 NFA/DFA 编译状态机，显著拖慢冷编译时间；手写 Lexer 只依赖 `std`，单次线性扫描 $O(n)$ 无任何回溯。
2. **UTF-8 安全与精确行列诊断**：SQL 语法关键字、运算符和标点**全部落在 ASCII 范围（`< 0x80`）**，这意味着大多数扫描可以直接在 `&[u8]` 切片上以单字节下标完成，只在字符串字面量内部按 UTF-8 字符推进，避免把多字节中文字符劈成非法切片导致 panic。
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
- `line` 与 `column`（从 1 开始）：用于向用户展示人类可读的语法错误（`Error::Syntax { line, column, message }`）；
- `start` 与 `end`（原始 `&str` 中的字节偏移 `[start..end)`）：为第 12 章的 Parser 埋下至关重要的伏笔！当解析 `CREATE TABLE ...` 或 `CREATE INDEX ...` 时，Parser 只需取出首尾 Token 的 `span.start` 与 `span.end`，就能直接从原始输入切片 `&self.src[start_byte..end_tok.span.end]` 零拷贝提取规范的 `raw_sql` 存入 `sqlite_schema`！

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
    True,
    False,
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

关键字识别通过 `Token::from_keyword(word: &str) -> Option<Self>` 完成：先调用 `word.to_ascii_uppercase()`，再在 47 个 SQL 关键字上进行静态 `match`；未命中则返回 `None`，由调用方回退为 `Token::Ident(word.to_string())`（保留标识符原始大小写，供表名、列名展示和后续大小写不敏感查找使用）。

> **💡 SQLite 内核揭秘：为什么 `Eof` 要显式放进 Token 列表末尾？**
> 许多初学者喜欢让 `Parser::peek()` 返回 `Option<&Token>`，结果语法分析器里到处都是 `match self.peek() { Some(Token::Comma) => ..., None => return Err(...) }`。把哨兵节点 `Token::Eof` 附在 `Vec<SpannedToken>` 末尾后，`peek_tok()` 永远返回 `&Token`，任何期望特定 Token 的 `expect()` 在文件提前结束时会自动报出 `"expected ')', found Eof"` 并附带精确的末尾行列号！

---

## 11.4 游标推进与注释剥离状态机

进入 `pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>>`。我们先构造一个极简的内部闭包 `advance`，集中维护字节位置 `pos`、当前行号 `line` 和列号 `col`，确保整个词法器里没有任何地方会忘记更新行列号：

```rust
pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>> {
    let bytes = input.as_bytes();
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

除了后面扫描的裸标识符（`[A-Za-z_][A-Za-z0-9_]*`），SQLite 还允许用双引号 `"..."`、反引号 `` `...` `` 或方括号 `[...]` 包裹包含空格或与关键字同名的标识符（例如 `CREATE TABLE "select" ([user id] INT)`）：

```rust
        // Quoted identifier ("..." or `...` or [...])
        if matches!(ch, b'"' | b'`' | b'[') {
            let end_byte = if ch == b'[' { b']' } else { ch };
            advance(&mut pos, &mut line, &mut col);
            let id_start = pos;
            while pos < bytes.len() && bytes[pos] != end_byte {
                advance(&mut pos, &mut line, &mut col);
            }
            if pos >= bytes.len() {
                return Err(Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: "unterminated quoted identifier".into(),
                });
            }
            let ident = input[id_start..pos].to_string();
            advance(&mut pos, &mut line, &mut col);
            out.push(SpannedToken {
                token: Token::Ident(ident),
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

因为 UTF-8 的设计保证任何多字节字符的后续字节高位都是 `10xxxxxx`（`>= 0x80`），永远不会与 ASCII 闭引号 `"` / `` ` `` / `]` 冲突，所以 `bytes[pos] != end_byte` 同样天然满足 UTF-8 边界安全！而且被引号包裹的词永远生成 `Token::Ident`，绝不触发关键字查表。

### 4. 数值字面量：整数、小数、科学计数法与溢出退化

数字扫描支持 `42`、`3.14`、`1e10`、`2.5E-3` 等全部标准形式，并且专门还原了 SQLite 的溢出退化规则——当一串纯数字超出 `i64` 范围（例如 `9223372036854775808`）时，自动回退解析为 `Token::Float(f64)`：

```rust
        // Numeric literal
        if ch.is_ascii_digit() {
            let mut is_float = false;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                advance(&mut pos, &mut line, &mut col);
            }
            if pos < bytes.len() && bytes[pos] == b'.' {
                is_float = true;
                advance(&mut pos, &mut line, &mut col);
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    advance(&mut pos, &mut line, &mut col);
                }
            }
            if pos < bytes.len() && matches!(bytes[pos], b'e' | b'E') {
                is_float = true;
                advance(&mut pos, &mut line, &mut col);
                if pos < bytes.len() && matches!(bytes[pos], b'+' | b'-') {
                    advance(&mut pos, &mut line, &mut col);
                }
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    advance(&mut pos, &mut line, &mut col);
                }
            }
            let lit = &input[start..pos];
            let token = if is_float {
                let f = lit.parse::<f64>().map_err(|e| Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: format!("invalid float literal '{lit}': {e}"),
                })?;
                Token::Float(f)
            } else if let Ok(i) = lit.parse::<i64>() {
                Token::Integer(i)
            } else {
                let f = lit.parse::<f64>().map_err(|e| Error::Syntax {
                    line: start_line,
                    column: start_col,
                    message: format!("invalid integer literal '{lit}': {e}"),
                })?;
                Token::Float(f)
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
| **1** | `SELECT -9223372036854775808` | 词法阶段 `-` 与数字分离，`9223372036854775808` 超过 `i64::MAX` | 词法器先产出 `Minus` + `Float(9223372036854775808.0)`，避免整数解析报错（见练习 2 进一步精确处理 `i64::MIN`） |
| **2** | `SELECT ''''` | 4 个单引号极易写错状态机 | 外层开闭引号各吃 1 个，中间 `''` 转义为 1 个 `'` → `Token::String("'")` |
| **3** | `SELECT '你好，世界!'` | 多字节 UTF-8 导致列号错位或字符切碎 | `chars().next()` 完整读取每个中文字符，按 `len_utf8()` 同步推进 `pos` |
| **4** | `SELECT X'ABC'` | 奇数长度十六进制 | `decode_hex` 检查 `!s.len().is_multiple_of(2)`，返回精确行列的 `Error::Syntax` |
| **5** | `SELECT 1 /* unclosed` | 块注释缺 `*/` 导致越界 panic | `while pos + 1 < bytes.len()` 安全退出并返回注释起点的 `unterminated block comment` |
| **6** | `SELECT 1--comment\n+2` | `1` 与 `--` 之间没有空格 | 数字扫描停在 `-`，下轮循环进入 `--` 注释跳过至 `\n`，随后正确产出 `Plus` 和 `Integer(2)` |

---

## 11.8 工程权衡：`Vec<SpannedToken>` vs 流式 `Iterator`

在设计 Lexer 接口时，存在两种流派：
1. **一次性切分**：`pub fn tokenize(input: &str) -> Result<Vec<SpannedToken>>`；
2. **惰性迭代器**：`struct Lexer<'a>` 实现 `Iterator<Item = Result<SpannedToken>>`，由 Parser 按需拉取。

在 `mini-sqlite` 中我们果断选择了**一次性切分为 `Vec<SpannedToken>`**：
- SQL 语句通常只有几十字节到几 KB，分配一个 `Vec<SpannedToken>` 的开销微乎其微（微秒级）；
- 下游的 `Parser` 可以用 `self.peek_ahead(2)` 在 $O(1)$ 时间内任意向前看 2~3 个 Token（例如第 12 章区分 `t.*` 表通配符和普通 `t.col` 列引用），无需在 Lexer 上维护复杂的环形前瞻缓冲区（Ring Buffer）；
- 任何词法错误（如未闭合字符串）在进入语法分析之前就被彻底拦截，职责边界一清二楚。

> **💡 SQLite 内核揭秘：官方 SQLite 的 `sqlite3GetToken()` 是怎么做的？**
> 官方 SQLite 的 C 词法器 `tokenize.c` 采用无堆分配的单步扫描函数 `sqlite3GetToken(const unsigned char *z, int *tokenType)`，只返回当前 Token 的长度和类型码，然后直接把 `(z, len)` 喂给 Lemon 生成的 LALR(1) 移进-归约分析器。由于 SQLite 是 C 语言编写且追求极致内存占用（嵌入式设备甚至只有几十 KB RAM），零分配切片非常关键；而在 Rust 中，若未来希望进一步消除 `Token::Ident(String)` 的堆分配，也可以把 `Token` 改为带生命周期的 `Token<'a>`，让未转义的字符串和标识符直接借用 `&'a str`（仅在包含 `''` 转义时用 `Cow<'a, str>` 分配）。

---

## 11.9 单元测试与官方 `sqlite3` 交叉验证

我们可以编写覆盖全部词法分支的测试来验证 `tokenize()` 的精确度（例如验证关键字大小写无关、`''` 转义、UTF-8 中文字符串、`X'DEADBEEF'`、4 种引号标识符、双字符运算符以及未闭合块注释报错坐标）：

```rust
#[test]
fn lexer_handles_sqlite_literals_quotes_comments_and_spans() {
    let sql = "SELECT 'It''s 中文', X'DEADBEEF', [col 1], `col 2`, \"col 3\" -- tail\nWHERE a <> 1.5e2 /* ok */ AND b <= 10;";
    let tokens = mini_sqlite::sql::lexer::tokenize(sql).unwrap();

    assert_eq!(tokens[0].token, Token::Select);
    assert_eq!(tokens[0].span.line, 1);
    assert_eq!(tokens[0].span.column, 1);

    assert_eq!(tokens[1].token, Token::String("It's 中文".into()));
    assert_eq!(tokens[3].token, Token::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]));
    assert_eq!(tokens[5].token, Token::Ident("col 1".into()));
    assert_eq!(tokens[7].token, Token::Ident("col 2".into()));
    assert_eq!(tokens[9].token, Token::Ident("col 3".into()));

    // Second line starts at WHERE
    let where_tok = tokens.iter().find(|t| t.token == Token::Where).unwrap();
    assert_eq!(where_tok.span.line, 2);
    assert_eq!(where_tok.span.column, 1);
}
```

> **🔬 动手与 sqlite3 互测：验证转义字符串与 Hex Blob 的端到端一致性**
> 在终端分别用 `mini-sqlite` 和官方 `sqlite3` 执行同一组包含单引号转义、中文 UTF-8 与 `X'...'` Blob 的 SQL，比对输出结果：
> ```bash
> rm -f /tmp/lex_test.db
> cargo run --quiet -- /tmp/lex_test.db "CREATE TABLE s(id INTEGER PRIMARY KEY, txt TEXT, raw BLOB);"
> cargo run --quiet -- /tmp/lex_test.db "INSERT INTO s VALUES (1, 'It''s 你好', X'DEADBEEF');"
> sqlite3 /tmp/lex_test.db "SELECT id, txt, hex(raw) FROM s;"
> ```
> 预期官方 `sqlite3` 输出：
> ```text
> 1|It's 你好|DEADBEEF
> ```
> 你的词法器产出的 `Token::String` 与 `Token::Blob` 经过 Parser、执行器与 Record 编码写入磁盘后，被官方 `sqlite3` 丝毫不差地还原了出来！

---

## 11.10 本章小结与延伸思考

本章对应仓库初版历史 Git Tag：**`ch11-lexer`**。我们从零构建了 `src/sql/lexer.rs`：
- 用 `Span { line, column, start, end }` 同时服务于精准报错与 `CREATE` 语句源码切片；
- 正确处理了 SQL 独有的 `''` 单引号转义、`X'...'` 十六进制 Blob、4 种标识符风格、超大整数向 `f64` 退化、双字符前瞻运算符以及 `--` / `/* ... */` 注释；
- 在纯字节扫描与 UTF-8 字符解码之间建立了严格不变量，保证中文与 Emoji 绝不 panic 或乱码。

下一章，我们将把这一串扁平的 `Vec<SpannedToken>` 交给 **递归下降 + Pratt 运算符优先级语法分析器**，构建出强类型的 SQL 抽象语法树（AST）。

### 延伸练习

1. **用 `Cow<'a, str>` 减少堆分配**：尝试将 `Token::Ident(String)` 和 `Token::String(String)` 改写为 `Cow<'a, str>`。只有在字符串内真正出现 `''` 转义时才调用 `.to_mut()` 分配新内存，普通无转义字符串与标识符实现零拷贝切片。
2. **双引号标识符内部的 `""` 转义**：SQLite 允许在双引号标识符内部用 `""` 表示字面量双引号（例如 `"a""b"` 解析为 `a"b`）。参考单引号字符串的写法，为 `src/sql/lexer.rs` 的双引号标识符分支补上 `""` 转义支持。
3. **支持十六进制整数字面量 `0x1A`**：SQLite 3.8.6+ 支持 `0x` / `0X` 前缀的十六进制整数（如 `SELECT 0xFF;` 返回 `255`）。如何在不破坏普通数字扫描的前提下，将其加入到数值字面量分支中？

## 阶段源码实验（v2）

以下是从**独立的教学源码标签 `v2-ch11-lexer`** 直接读取的完整测试文件。此版本是逐章可编译的阶段实现；本章其他较晚出现的 SQL 或综合审核实验应在 `v2-ch24-final` 中运行。在学习副本中切换标签，不要切换有未提交修改的工作区。

```bash
git switch --detach v2-ch11-lexer
cargo test --offline --locked --test chapter_11
```

文件 `tests/chapter_11.rs`：

```rust
use mini_sqlite::sql::{Token, tokenize};
#[test]
fn quote_and_token() {
    let t = tokenize("SELECT 'don''t'").unwrap();
    assert!(matches!(&t[0].token, Token::Select));
    assert!(matches!(&t[1].token,Token::String(x) if x=="don't"));
    assert!(tokenize("SELECT 'unfinished").is_err());
}
```

可进一步运行该阶段全部测试：`cargo test --offline --locked`。先阅读本阶段断言，再对照前一章的源码增量；如需复核全部阶段，无需手动切换主仓库，运行最终工程中的 `python3 book/verify_chapter_versions.py` 即可。
