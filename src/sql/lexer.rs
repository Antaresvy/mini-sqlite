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

// The upstream SQLite language keyword list (147 entries as of SQLite 3.55):
// https://www.sqlite.org/lang_keywords.html
// The parser deliberately requires quoting ALL these words in identifier
// positions, including those SQLite's full grammar permits via fallback.
// Keep sorted for binary search; validate against sqlite3_keyword_name when
// updating the supported SQLite language version.
const SQLITE_KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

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

/// Zero-regex hand-written SQL lexer with line/column diagnostics.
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

        let start = pos;
        let start_line = line;
        let start_col = col;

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

        // Identifier or keyword
        if ch.is_ascii_alphabetic() || ch == b'_' {
            while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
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
}

// A single underscore may separate two digits of the same numeric part.
fn digit_run(bytes: &[u8], mut pos: usize, digit: fn(&u8) -> bool) -> usize {
    while bytes.get(pos).is_some_and(digit) {
        pos += 1;
        if bytes.get(pos) == Some(&b'_') && bytes.get(pos + 1).is_some_and(digit) {
            pos += 1;
        }
    }
    pos
}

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
