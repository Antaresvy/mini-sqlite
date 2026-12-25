# 第 13 章：语义绑定器、三值逻辑与无损类型亲和性

> **运行版本**　章末独立实验使用 `ch13`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

经过第 11、12 章，任何一段合法 SQL 都已经被解析成了结构化的 AST（`Statement` 与 `Expr`）。但 AST 只是一棵**“盲树”**：
- 它不知道 `SELECT id, name FROM users` 里的 `users` 表到底存不存在、`id` 是第几列、是不是 `rowid` 别名、它的列亲和性（`TypeAffinity`）是 `INTEGER` 还是 `TEXT`；
- 它更不知道在运行时执行 `WHERE a = b` 时，为什么在 Rust 里看起来天经地义的 `lhs == rhs` 会把 SQL 语义改得面目全非！

本章是整个 SQL 前端的灵魂，也是区分“玩具 SQL 解释器”与“真正 SQLite 兼容引擎”的分水岭。我们将逐一攻克五大核心模块：
1. 为什么 Rust 的 `PartialEq` / `Ord` 会彻底破坏 SQL（`src/types/value.rs`）；
2. Kleene 三值逻辑 `TruthValue` 真值表与 `WHERE` 过滤规则（`src/sql/truth.rs`）；
3. SQLite 5 步列亲和性推导与比较亲和性转换矩阵（`src/catalog/table.rs`、`src/sql/affinity.rs`）；
4. 用 `i128` 实现的无损 `cmp_int_real`——彻底修复 `2^53` 精度丢失与 `i64::MAX` 向上舍入陷阱，并严格分离 `eval_sql_comparison` 与 `compare_storage_values`（`src/sql/comparison.rs`、`src/sql/collation.rs`）；
5. 语义绑定器 `Binder`：多表作用域、`rowid` 别名解析、歧义列拦截与聚合函数校验（`src/sql/binder.rs`）。

---

## 13.1 观察官方 `sqlite3`：六个颠覆直觉的 SQL 语义现场

在写任何比较和绑定代码之前，先把下面这 6 条查询丢给官方 `sqlite3`，亲眼看看它的输出：

```bash
sqlite3 -nullvalue NULL :memory: <<'SQL'
-- 1. NULL 不等于任何东西，甚至不等于它自己！
SELECT NULL = NULL, NULL != NULL, NOT (NULL = NULL);
-- 2. Kleene 三值逻辑的短路吸收律：FALSE AND NULL = 0, TRUE OR NULL = 1
SELECT (0 AND NULL), (1 AND NULL), (1 OR NULL), (0 OR NULL);
-- 3. 字面量无亲和性 vs 列有亲和性：1 = '1' 是 0，但 INTEGER 列 v = '1' 是 1！
CREATE TABLE t(v INTEGER);
INSERT INTO t VALUES (1);
SELECT (1 = '1'), (v = '1') FROM t;
-- 4. 跨类型精确比较：超过 2^53 的整数绝不能强转成 f64！
SELECT (9007199254740993 = 9007199254740992.0);
-- 5. i64::MAX 与其 f64 转换值比较：9223372036854775807 < 9223372036854775808.0！
SELECT (9223372036854775807 < 9223372036854775808.0);
-- 6. ORDER BY / GROUP BY / 索引里，NULL 却被视为“相等”且排在最前面！
SELECT quote(v) FROM (SELECT NULL AS v UNION ALL SELECT 1 UNION ALL SELECT 'a' UNION ALL SELECT X'01') ORDER BY v;
SQL
```

<!-- measured:13 -->

**本机实测**　第 13.1 节的 SQLite 输出，最后四行用 quote 显示不同存储类型。

```text
NULL|NULL|NULL
0|NULL|1|NULL
0|1
0
1
NULL
1
'a'
X'01'
```

<!-- end:13 -->


这短短 6 条查询，暴露了几乎所有初级数据库实现都会踩中的**四大语义地雷**。接下来我们逐一拆解。

---

## 13.2 为什么绝不能用 Rust 的 `PartialEq` / `Ord` 实现 SQL 比较？

在 Rust 中，`#[derive(PartialEq, PartialOrd)]` 似乎触手可及。但只要你给 `enum Value` 实现了面向 SQL 的 `PartialEq` 或 `Ord`，立刻就会陷入三重无法调和的矛盾：

1. **返回类型不对**：Rust 的 `PartialEq::eq(&self, other: &Self) -> bool` 只能返回两值 `bool`（`true` / `false`），根本无法表达 SQL 的第三态 `UNKNOWN`（`NULL`）！如果你为了迁就 `bool` 让 `Value::Null == Value::Null` 返回 `false`，那么 `NOT (NULL = NULL)` 就会被算成 `true`——而 SQL 要求它必须是 `UNKNOWN`！
2. **上下文缺失**：`1 = '1'` 的结果取决于操作数有没有来自表列的 `TypeAffinity`（无亲和性返回 `FALSE`，有 `INTEGER` 亲和性返回 `TRUE`），而 `PartialEq::eq` 的签名里根本传不进左右操作数的 `Option<TypeAffinity>` 和 `Collation`！
3. **两套完全不同的比较规则**：
   - **SQL 表达式比较（`WHERE a = b`）**：遵循三值逻辑（遇 `NULL` 得 `UNKNOWN`）+ 亲和性转换；
   - **存储级全序比较（B-Tree 索引键、`ORDER BY`、`GROUP BY`、`DISTINCT`）**：必须对比较等价类满足全序（Total Ordering），`NULL == NULL` 为 `Ordering::Equal`，且 `NULL < Numeric < Text < Blob`！

因此，打开 `src/types/value.rs`，你会看到一条斩钉截铁的设计注释与构造规范：

```rust
/// Dynamic runtime value matching SQLite's five storage classes.
///
/// Note: SQL comparison semantics (three-valued NULL logic, column type affinity,
/// and exact `i64` vs `f64` cross-type ordering) are intentionally NOT implemented via
/// Rust's `PartialEq` or `Ord` traits; see `crate::sql::comparison`.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Bytes),
}

impl Value {
    /// Construct a `Value::Real`, normalizing `NaN` to `Value::Null` per SQLite rules.
    #[inline]
    pub fn from_f64(v: f64) -> Self {
        if v.is_nan() {
            Self::Null
        } else {
            // The sign bit of zero affects NUMERIC/INTEGER storage affinity.
            // SQL comparison and text formatting still treat ±0 as equal.
            Self::Real(v)
        }
    }
```

> **🦀 Rust 惯用法与避坑：归一化 NaN，但保留零的符号位**
> IEEE-754 的 `NaN` 和 `-0.0` 对数据库排序提出了不同的要求。`NaN != NaN`，SQLite 将产生 NaN 的浮点运算结果视为 NULL；`Value::from_f64(v)` 因此将 NaN 归一化为 `Value::Null`。但 `-0.0` 与 `+0.0` 的位模式不同：V8 保留负零的符号位，因为它影响 NUMERIC/INTEGER 列是否将 REAL 转为 INTEGER 0。尽管保留表示差异，SQL 比较、索引、分组仍须把 ±0 视为数值相等，公开枚举手工构造的非规范 NaN 也须按 NULL 处理。需要核对结构或记录编码时使用 `Value::bit_identical(&self, other)`，不要把位相等误用于 SQL 值相等。

---

## 13.3 Kleene 三值逻辑：`TruthValue` 真值表

为了彻底杜绝 `bool` 与 SQL 三值逻辑混用，我们在 `src/sql/truth.rs` 中引入专有类型 `TruthValue`：

| `A` | `B` | `NOT A` | `A AND B` | `A OR B` |
| :---: | :---: | :---: | :---: | :---: |
| `True` | `True` | `False` | `True` | `True` |
| `True` | `False` | `False` | `False` | `True` |
| `True` | `Unknown` | `False` | **`Unknown`** | **`True`** |
| `False` | `True` | `True` | `False` | `True` |
| `False` | `False` | `True` | `False` | `False` |
| `False` | `Unknown` | `True` | **`False`** | **`Unknown`** |
| `Unknown` | `True` | **`Unknown`** | **`Unknown`** | **`True`** |
| `Unknown` | `False` | **`Unknown`** | **`False`** | **`Unknown`** |
| `Unknown` | `Unknown` | **`Unknown`** | **`Unknown`** | **`Unknown`** |

仔细看 `src/sql/truth.rs` 的全部 57 行实现，每个方法都标记为 `const fn`，零运行时开销：

```rust
/// Kleene three-valued logic (`TRUE`, `FALSE`, `UNKNOWN`) for SQL `NULL` predicate evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruthValue {
    True,
    False,
    Unknown,
}

impl TruthValue {
    #[inline]
    pub const fn from_bool(b: bool) -> Self {
        if b { Self::True } else { Self::False }
    }

    /// `WHERE`, `JOIN ON`, and `HAVING` retain a row if and only if the predicate evaluates to `True`.
    #[inline]
    pub const fn is_true(self) -> bool {
        matches!(self, Self::True)
    }

    #[inline]
    pub const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    #[inline]
    pub const fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    #[inline]
    pub const fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }

    /// Convert SQL predicate result into SQLite scalar expression value (`1`, `0`, or `NULL`).
    #[inline]
    pub const fn to_value(self) -> crate::types::Value {
        match self {
            Self::True => crate::types::Value::Integer(1),
            Self::False => crate::types::Value::Integer(0),
            Self::Unknown => crate::types::Value::Null,
        }
    }
}
```

请牢记 `is_true()` 的注释：**`WHERE`、`JOIN ON` 和 `HAVING` 仅在谓词结果为 `TruthValue::True` 时保留该行，`False` 和 `Unknown` 都会被过滤掉！** 但当谓词出现在 `SELECT` 投影列表里（如 `SELECT NULL = NULL;`）时，必须调用 `to_value()` 将 `Unknown` 映射为 `Value::Null`，绝不能提前折叠成 `0`！

---

## 13.4 SQLite 5 步 `TypeAffinity` 与比较亲和性转换矩阵

SQLite 采用独特的**动态类型（值有类型，列只有“亲和性”建议）**。列声明类型字符串到 5 种 `TypeAffinity` 的映射遵循官方著名的 **5 步子串匹配规则**（`src/catalog/table.rs`）：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeAffinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

impl TypeAffinity {
    /// Determine column affinity from declared SQL type string per SQLite's exact 5-step rule.
    pub fn from_declared_type(declared: &str) -> Self {
        let trimmed = declared.trim();
        if trimmed.is_empty() {
            return Self::Blob;
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.contains("INT") {
            Self::Integer
        } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
            Self::Text
        } else if upper.contains("BLOB") {
            Self::Blob
        } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
            Self::Real
        } else {
            Self::Numeric
        }
    }
}
```

举几个有趣的例子验证这 5 条规则：`VARCHAR(255)` 含 `"CHAR"` → `Text`；`POINT` 含 `"INT"` → `Integer`；`FLOATING POINT` 因为第 1 步先匹配 `"INT"` → 竟然是 **`Integer`**（官方 SQLite 确实如此！）；`DECIMAL(10,2)` 和 `BOOLEAN` 前 4 步均不命中 → `Numeric`。

写入新列值时，`apply_affinity` 按目标列决定存储类型。查询比较与索引定位使用下面单独的 `comparison_key`。

```rust
pub fn apply_affinity(val: &Value, affinity: TypeAffinity) -> Value {
    match affinity {
        TypeAffinity::Blob => val.clone(),

        TypeAffinity::Text => match val {
            Value::Null | Value::Text(_) | Value::Blob(_) => val.clone(),
            Value::Integer(i) => Value::Text(i.to_string()),
            Value::Real(_) => Value::Text(val.format_sqlite_text()),
        },

        TypeAffinity::Numeric | TypeAffinity::Integer => match val {
            Value::Integer(_) | Value::Null | Value::Blob(_) => val.clone(),
            // An already numeric REAL can be stored as the minimum i64.
            // Text-to-numeric affinity below uses a different SQLite path:
            // a decimal/exponent string at this boundary remains REAL.
            Value::Real(f) if *f == i64::MIN as f64 => Value::Integer(i64::MIN),
            Value::Real(f) => real_to_exact_int_if_whole(*f).unwrap_or_else(|| Value::from_f64(*f)),
            Value::Text(s) => parse_numeric_text(s).unwrap_or_else(|| val.clone()),
        },

        TypeAffinity::Real => match val {
            Value::Null | Value::Blob(_) | Value::Real(_) => val.clone(),
            Value::Integer(i) => Value::from_f64(*i as f64),
            Value::Text(s) => match parse_numeric_text(s) {
                Some(Value::Integer(i)) => Value::from_f64(i as f64),
                Some(Value::Real(f)) => Value::from_f64(f),
                _ => val.clone(),
            },
        },
    }
}

fn real_to_exact_int_if_whole(f: f64) -> Option<Value> {
    // SQLite preserves negative-zero REALs, including text underflow, as
    // REAL rather than replacing them with INTEGER 0.
    if !f.is_finite() || f.fract() != 0.0 || (f == 0.0 && f.is_sign_negative()) {
        return None;
    }
    // SQLite's text-to-numeric conversion excludes both endpoints. The
    // storage-affinity caller handles the exact -2^63 REAL separately.
    if f > -9_223_372_036_854_775_808.0 && f < 9_223_372_036_854_775_808.0 {
        Some(Value::Integer(f as i64))
    } else {
        None
    }
}
```

这两个入口有意保留差别：

1. **直接 REAL 与文本数字的下界不同**：2⁶³ 精确可表示为 f64，却超出 i64 上界，不能仅用 Rust 饱和转换 `as i64`。已经是 REAL 的精确 -2⁶³ 在 INTEGER/NUMERIC 列可存为 INTEGER（v7 修复）；十进制或指数形式的文本 `'-9223372036854775808.0'` 则仍为 REAL，普通整数字符串 `'-9223372036854775808'` 仍由整数解析路径得到 INTEGER。
2. **负零属于 REAL**：v8 避免把 `-0.0` 及文本负下溢得到的负零转换成 INTEGER 0。打印可能显示 `0.0`，不能因此推断成 INTEGER；比较时正负零仍等价。
3. **不能直接把全部文本交给 Rust 浮点解析器**：SQLite 不将文本 'inf'、'infinity'、'nan' 当作数字。第三轮整改后的 `parse_numeric_text` 先识别完整 ASCII 十进制语法；合法指数溢出得到的 Inf 才可成为 REAL。查询比较采用后面的 `comparison_key`，不应直接使用写入转换压缩或舍入原有数字。

以下是 SQLite 3.55.0 与本版完整 CLI 对拍的普通列实验：

```sql
CREATE TABLE t(x INTEGER);
INSERT INTO t VALUES(-9223372036854775808.0),(-0.0),('-9223372036854775808.0');
SELECT x,x/2 FROM t ORDER BY rowid;
```

两边数据行一致：

```text
-9223372036854775808|-4611686018427387904
0.0|0.0
-9.2233720368547758e+18|-4.6116860184273879e+18
```

注意，普通列存储亲和性与行号约束并非同一回事：V9 的 `integer_rowid` 保留原始值类型，TEXT 必须经亲和性变成 INTEGER 才能赋予行号；原本是区间内可表示为整数的 REAL 仍可用于主键。第 15 章通过失败的多行 INSERT 和 UPDATE 展示这一区别。上述普通列实验在 V9 中保持原有结果。

### V3 复核：为什么算术不能直接复用列亲和性？

旧实现调用 `parse_numeric_text` 转换全部数值，将形如 `'5.0'`、`'5e0'` 的字符串压成 INTEGER 5。这个转换适用于 NUMERIC 列的写入，却使算术表达式 `'5.0' / 2` 错误变成 2。SQLite 3.55.0 的实际行为如下：

| SQL 表达式 | 值 | 存储类 |
|---|---:|---|
| `'5' / 2` | 2 | integer |
| `'5.0' / 2` | 2.5 | real |
| `'5e0' / 2` | 2.5 | real |
| `'5e1x' + 1` | 51.0 | real |
| `X'32FF' + 1` | 3 | integer |
| `'foo' + 1` | 1 | integer |
| `(-9223372036854775807 - 1) / -1` | 9223372036854775808（浮点近似） | real |
| `(-9223372036854775807 - 1) % -1` | 0 | integer |
| `5.5 % 2` | 1.0 | real |
| `5 % 0.5` | NULL | null |
| `'6e1' % 7` | 6.0 | real |
| `6e1 % 7` | 4.0 | real |

最后两行尤其值得停下来：取模不会使用已四舍五入的浮点操作数；SQLite 首先将原始操作数转换为整数。TEXT/BLOB 的整数读取停在第一个非十进制数字，因此字符串 `'6e1'` 取出 6，REAL 60.0 则取出 60；数值运算的类型分类仍认为两个操作数中的指数形式属于 REAL。Rust 对 `i64::MIN / -1` 与 `i64::MIN % -1` 都可能 panic，所以处理除零后应使用 `checked_div` 和 `checked_rem`。对于整数加减乘溢出，算术表达式升级到 REAL；SUM 聚合规则不同，见第 19 章。

实现明确拆成三个入口：列亲和性 `parse_numeric_text` 要求全串匹配；算术 `coerce_for_arithmetic` 保留浮点语法并允许合法前缀；聚合 `coerce_for_aggregate` 独立判断完整整数字符串，其余文本/BLOB 进入浮点累计。以下是第 13 章的源码接口：

```rust
/// SQLite numeric affinity uses the entire numeric string; arithmetic and
/// aggregates instead have different coercion rules (see below).
pub fn parse_numeric_text(s: &str) -> Option<Value> {
    let bytes = trim_sql_space(s.as_bytes());
    let (number, real_syntax) = scan_numeric_prefix(bytes)?;
    if number.len() != bytes.len() {
        return None;
    }
    match parse_number(number, real_syntax) {
        Value::Real(f) => real_to_exact_int_if_whole(f).or(Some(Value::Real(f))),
        val => Some(val),
    }
}

/// Arithmetic preserves REAL syntax even for whole-looking values such as
/// "5.0" and "5e0", accepts an ASCII numeric prefix, and maps nonnumeric
/// strings to INTEGER 0. It does not apply column affinity.
pub fn coerce_for_arithmetic(val: &Value) -> Value {
    match val {
        Value::Null => Value::Null,
        Value::Integer(_) | Value::Real(_) => val.clone(),
        Value::Text(s) => arithmetic_bytes(s.as_bytes()),
        Value::Blob(b) => arithmetic_bytes(b.as_ref()),
    }
}

/// SUM's numeric_type test accepts a full integer string as INTEGER,
/// but nonnumeric/partial strings and blobs enter its floating path.
/// AVG uses the same numeric interpretation, independently of integer overflow.
pub fn coerce_for_aggregate(val: &Value) -> Value {
    match val {
        Value::Text(s) => {
            let bytes = trim_sql_space(s.as_bytes());
            if let Some((number, false)) = scan_numeric_prefix(bytes)
                && number.len() == bytes.len()
                && let Value::Integer(i) = parse_number(number, false)
            {
                return Value::Integer(i);
            }
            Value::Real(numeric_f64(&arithmetic_bytes(bytes)))
        }
        Value::Blob(b) => Value::Real(numeric_f64(&arithmetic_bytes(b.as_ref()))),
        other => other.clone(),
    }
}

/// SQLite's '%' takes an integer value from the original operand, not
/// the rounded REAL produced by arithmetic coercion. TEXT/BLOB integer
/// conversion stops at the first non-digit (including a decimal/exponent).
pub fn integer_for_remainder(val: &Value) -> i64 {
    match val {
        Value::Null => 0, // caller propagates NULL before conversion
        Value::Integer(i) => *i,
        Value::Real(f) => *f as i64, // truncates toward zero and saturates at i64 bounds
        Value::Text(s) => integer_prefix(s.as_bytes()),
        Value::Blob(b) => integer_prefix(b.as_ref()),
    }
}
```

第 14 章执行器使用相同的转换规则，核心算术分支如下：

```rust
fn eval_arithmetic(op: BinaryOp, lhs: &Value, rhs: &Value) -> Result<Value> {
    let lv = coerce_for_arithmetic(lhs);
    let rv = coerce_for_arithmetic(rhs);
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    if op == BinaryOp::Mod {
        let a = integer_for_remainder(lhs);
        let b = integer_for_remainder(rhs);
        if b == 0 {
            return Ok(Value::Null);
        }
        // i64::MIN % -1 is mathematically zero; Rust checked_rem returns
        // None for this one overflowing quotient. Do not panic.
        let rem = a.checked_rem(b).unwrap_or(0);
        return if matches!((&lv, &rv), (Value::Integer(_), Value::Integer(_))) {
            Ok(Value::Integer(rem))
        } else {
            Ok(Value::from_f64(rem as f64))
        };
    }
    match (lv, rv) {
        (Value::Integer(a), Value::Integer(b)) => match op {
            BinaryOp::Add => Ok(a
                .checked_add(b)
                .map_or_else(|| Value::from_f64((a as f64) + (b as f64)), Value::Integer)),
            BinaryOp::Sub => Ok(a
                .checked_sub(b)
                .map_or_else(|| Value::from_f64((a as f64) - (b as f64)), Value::Integer)),
            BinaryOp::Mul => Ok(a
                .checked_mul(b)
                .map_or_else(|| Value::from_f64((a as f64) * (b as f64)), Value::Integer)),
            BinaryOp::Div => {
                if b == 0 {
                    Ok(Value::Null)
                } else {
                    Ok(a.checked_div(b)
                        .map_or_else(|| Value::from_f64((a as f64) / (b as f64)), Value::Integer))
                }
            }
            _ => unreachable!(),
        },
        (a, b) => {
            let fa = match a {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                _ => 0.0,
            };
            let fb = match b {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                _ => 0.0,
            };
            match op {
                BinaryOp::Add => Ok(Value::from_f64(fa + fb)),
                BinaryOp::Sub => Ok(Value::from_f64(fa - fb)),
                BinaryOp::Mul => Ok(Value::from_f64(fa * fb)),
                BinaryOp::Div => {
                    if fb == 0.0 {
                        Ok(Value::Null)
                    } else {
                        Ok(Value::from_f64(fa / fb))
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}
```

复现 SQL 并验证真实 SQLite 类型和值（以下筛选命令实际运行过，单项用例涵盖多个 SQL 表达式）：

```bash
cargo test --offline --locked --test numeric_v3 arithmetic_uses_checked_i64_and_sqlite_result_types
cargo test --offline --locked --test numeric_v3 arithmetic_prefix_and_affinity_are_distinct
cargo test --offline --locked --test numeric_v3 remainder_truncates_integer_values_before_calculation
cargo test --offline --locked --test numeric_v3 signed_zero_and_raw_nan_do_not_break_ordering
```

**比较器不变量**：REAL 的 -0.0 与 +0.0 数值相同，亦与 INTEGER 0 相同；若 REAL/REAL 使用 `total_cmp`，但 INTEGER/REAL 使用数学比较，会产生不传递的等价关系，破坏索引查找、唯一约束和分组。应在统一入口归一化原始 NaN 后使用 `partial_cmp`，使所有零的表示共享一个等价类。

### 先保住比较器的输入

将 `9007199254740992.0` 写入 REAL 列，再用整数 `9007199254740993` 查找。若先把后者转成 f64，两个输入已经相等，再精确的比较器也无法复原原整数。这里让已有数字保持原类型，仅对数字文本尝试解析，交给 `cmp_int_real` 完成异类数值比较。

```rust
pub fn comparison_key(val: &Value, affinity: TypeAffinity) -> Value {
    match affinity {
        TypeAffinity::Real | TypeAffinity::Integer | TypeAffinity::Numeric => match val {
            Value::Text(s) => parse_numeric_text(s).unwrap_or_else(|| val.clone()),
            _ => val.clone(),
        },
        _ => apply_affinity(val, affinity),
    }
}
```

交换谓词左右两侧，再给这一列建索引，命中的行应保持一致。这个例子也解释了为什么第 17 章的索引范围端点要复用同一函数。

### 比较表达式亲和性转换矩阵

在二元比较 `lhs <op> rhs` 中，并不是无脑对两边都施加亲和性，而是遵循 SQLite 官方文档的对称三规则（`apply_comparison_affinities`）：

| 左操作数亲和性 `lhs_aff` | 右操作数亲和性 `rhs_aff` | 施加的转换动作 | 典型案例 |
| :--- | :--- | :--- | :--- |
| `INTEGER` / `REAL` / `NUMERIC` | `None` / `TEXT` / `BLOB` | 按数值规则解析右侧文本，保留已有整数 | `v_int = '1'` → `'1'` 转为 `1` → **`TRUE`** |
| `None` / `TEXT` / `BLOB` | `INTEGER` / `REAL` / `NUMERIC` | 按数值规则解析左侧文本，保留已有整数 | `'1' = v_int` → `'1'` 转为 `1` → **`TRUE`** |
| `TEXT` | `None` | 对 `rhs` 施加 `Text` | `v_text = 1` → `1` 转为 `'1'` → **`TRUE`** |
| `None` | `TEXT` | 对 `lhs` 施加 `Text` | `1 = v_text` → `1` 转为 `'1'` → **`TRUE`** |
| 其余所有组合（含 `None` vs `None`） | 其余所有组合 | **不转换**，直接按存储类比较 | 字面量 `1 = '1'` → `Integer < Text` → **`FALSE`** |

---

## 13.5 终极精度攻防：用 `i128` 实现无损 `cmp_int_real`

现在来到本章最精彩的一段数学与底层代码。如何比较一个 `i64` 整数 `i` 和一个 IEEE-754 `f64` 浮点数 `f`？

**反例（90% 初学者写的错误代码）**：
```rust
// ❌ 严重错误！i as f64 在 |i| > 2^53 时会丢失低位精度！
fn bad_cmp_int_real(i: i64, f: f64) -> Ordering {
    (i as f64).total_cmp(&f)
}
```

为什么这段代码是灾难性的？因为 IEEE-754 双精度浮点数 `f64` 只有 **53 位有效尾数（mantissa）**：
- `9_007_199_254_740_993_i64`（即 2⁵³ + 1）在强转为 `f64` 时，最低位被舍入成了 `9_007_199_254_740_992.0`（即 2⁵³），于是 `bad_cmp_int_real` 会把两个明显不等的数判为 `Ordering::Equal`！
- `i64::MAX`（2⁶³ - 1）强转为 `f64` 时，会**向上舍入**成 2⁶³ = 9223372036854775808.0，于是 `i64::MAX` 与 `i64::MAX as f64` 明明前者更小，却被错判为相等！

怎么做到 **100% 数学精确、零精度损失、且代码不到 30 行**？利用 Rust 原生的 **`i128`**！

观察以下事实：
1. 若 `f < -2^63`（`-9_223_372_036_854_775_808.0`），任何 `i64` 都严格大于 `f` → `Ordering::Greater`；
2. 若 `f >= 2^63`（`9_223_372_036_854_775_808.0`），任何 `i64` 都严格小于 `f` → `Ordering::Less`；
3. 当 `-2^63 <= f < 2^63` 时，`f.trunc()` 一定是一个落在 `[-2^63, 2^63)` 内的精确数学整数——因为 `f64` 的每一个有限值都是二进制有理数 m · 2ᵉ，截断小数部分后的整数值可以**无损地精确转换为 `i128`**！
4. 把 `i as i128` 与 `f.trunc() as i128` 做精确整数比较；只有两者相等时，再看余下的纯小数 `fract = f - f.trunc()` 的正负号（`> 0.0` 说明 `i < f`，`< 0.0` 说明 `i > f`，`== 0.0` 才真正相等）！

来看 `src/sql/comparison.rs` 的真实实现：

```rust
/// Lossless comparison between signed 64-bit integer `i` and IEEE-754 `f64` `f`.
///
/// Crucially avoids `i as f64`, which loses precision for `|i| > 2^53`
/// (e.g. `9007199254740993_i64` vs `9007199254740992.0_f64` MUST return `Ordering::Greater`!).
pub fn cmp_int_real(i: i64, f: f64) -> Ordering {
    if f.is_nan() {
        // Note: NaN is normalized to Value::Null on Value construction; if ever passed raw, treat < Integer.
        return Ordering::Greater;
    }
    if f < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    if f >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }

    // Now `-2^63 <= f < 2^63`. `f.trunc()` is an exact mathematical integer representable in `i128`!
    let trunc_i = f.trunc() as i128;
    let lhs_i = i as i128;
    match lhs_i.cmp(&trunc_i) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            let fract = f - f.trunc();
            if fract > 0.0 {
                Ordering::Less
            } else if fract < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}
```

### 严格分离两套比较函数：`compare_storage_values` vs `eval_sql_comparison`

有了无损 `cmp_int_real` 和 `Collation::Binary`（按 UTF-8 字节序 `a.as_bytes().cmp(b.as_bytes())` 比较），我们就可以在 `src/sql/comparison.rs` 中将两套语义彻底分离：

```rust
/// Total storage-class ordering required by SQLite B-Tree index keys, `ORDER BY`, and `GROUP BY`:
/// `NULL < Numeric (exact Integer/Real mixed order) < Text (Collation) < Blob`.
pub fn compare_storage_values(lhs: &Value, rhs: &Value, collation: Collation) -> Ordering {
    // A public Value::Real may contain raw NaN even though normal constructors
    // normalize it. Treat it as NULL, keeping the comparator transitive.
    let lhs = if matches!(lhs, Value::Real(f) if f.is_nan()) {
        &Value::Null
    } else {
        lhs
    };
    let rhs = if matches!(rhs, Value::Real(f) if f.is_nan()) {
        &Value::Null
    } else {
        rhs
    };
    match (lhs, rhs) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,

        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Real(a), Value::Real(b)) => a.partial_cmp(b).expect("NaN normalized above"),
        (Value::Integer(i), Value::Real(f)) => cmp_int_real(*i, *f),
        (Value::Real(f), Value::Integer(i)) => cmp_int_real(*i, *f).reverse(),

        (Value::Integer(_) | Value::Real(_), Value::Text(_) | Value::Blob(_)) => Ordering::Less,
        (Value::Text(_) | Value::Blob(_), Value::Integer(_) | Value::Real(_)) => Ordering::Greater,

        (Value::Text(a), Value::Text(b)) => collation.compare_str(a, b),
        (Value::Text(_), Value::Blob(_)) => Ordering::Less,
        (Value::Blob(_), Value::Text(_)) => Ordering::Greater,

        (Value::Blob(a), Value::Blob(b)) => a.as_ref().cmp(b.as_ref()),
    }
}

/// Evaluate a SQL comparison expression (`=`, `!=`, `<`, `<=`, `>`, `>=`) under SQLite's
/// three-valued NULL semantics and operand affinity coercion rules.
pub fn eval_sql_comparison(
    op: CmpOp,
    lhs: &Value,
    lhs_affinity: Option<TypeAffinity>,
    rhs: &Value,
    rhs_affinity: Option<TypeAffinity>,
    collation: Collation,
) -> TruthValue {
    if lhs.is_null()
        || rhs.is_null()
        || matches!(lhs, Value::Real(f) if f.is_nan())
        || matches!(rhs, Value::Real(f) if f.is_nan())
    {
        return TruthValue::Unknown;
    }

    let (coerced_l, coerced_r) = apply_comparison_affinities(lhs, lhs_affinity, rhs, rhs_affinity);
    let ord = compare_storage_values(&coerced_l, &coerced_r, collation);

    let matched = match op {
        CmpOp::Eq => ord == Ordering::Equal,
        CmpOp::Ne => ord != Ordering::Equal,
        CmpOp::Lt => ord == Ordering::Less,
        CmpOp::Le => ord != Ordering::Greater,
        CmpOp::Gt => ord == Ordering::Greater,
        CmpOp::Ge => ord != Ordering::Less,
    };
    TruthValue::from_bool(matched)
}
```

此外，针对二级索引的复合键 `[col_0, ..., col_{k-1}, rowid]`，`compare_index_key_slices` 逐列调用 `compare_storage_values`，并对声明了 `SortOrder::Desc` 的列取 `.reverse()`，而末尾的 `rowid` 决胜列默认按 `ASC` 排列——这与官方 SQLite Index B-Tree 的物理排序完全一致。

> **💡 SQLite 内核揭秘：为什么 B-Tree 索引的 `compare_storage_values` 不受 `NULL != NULL` 影响？**
> B-Tree 要求比较等价类之间具有一致的全序，否则二分查找和范围扫描就会失效。INTEGER 1 与 REAL 1.0、正负零等不同内存表示可以属于同一等价类；完整索引键再由末尾的 rowid 区分记录。因此 SQLite 在索引与 `ORDER BY` 中把 `NULL` 统一排在所有非空值之前，且在索引键比较时视两个 `NULL` 相等（以便按末尾 `rowid` 决胜唯一性）；而在 `UNIQUE` 索引约束检查时，再由上层特殊放行多个 `NULL` 值（SQL 标准允许 `UNIQUE` 列出现多个 `NULL`）。

---

## 13.6 语义绑定器 `Binder`：作用域、`rowid` 别名与聚合校验

现在我们把目录元数据（`Catalog`）和未绑定的 `SelectStmt` 连接起来，产出带有完整类型亲和性与列偏移坐标的 `BoundSelect`（`src/sql/binder.rs`）。

### 从“按名字找列”到“按 `(scope_idx, col_idx)` 索引列”

如果把未绑定的 `Expr::Column { table: Some("u"), name: "age" }` 直接交给执行引擎，每扫描 100 万行都要做 100 万次哈希表/字符串查找！`Binder` 在编译期一次性完成所有名称解析，把列引用替换成紧凑的整数坐标 `BoundColumnRef`：

```rust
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
```

留意 `BoundExpr::affinity()` 这个 5 行方法：它精准还原了 SQLite 的表达式亲和性规则——**只有直接的列引用（`BoundExpr::Column(c)`）携带列的 `TypeAffinity`，而字面量或复合算术表达式的亲和性为 `None`**！这就是为什么 `WHERE v = '1'` 会触发转换，而 `WHERE (v + 0) = '1'` 或 `WHERE 1 = '1'` 不会触发文本转数字！

### `bind_expr` 与 `rowid` 隐式列解析

来看 `src/sql/binder.rs` 中最核心的列解析与作用域消歧逻辑：

```rust
pub fn bind_expr(tables: &[BoundTable], expr: &Expr) -> Result<BoundExpr> {
    bind_expr_with_aliases(tables, expr, &[])
}

/// Read a signed constant before deciding whether it denotes a position.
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
```

别名取代原表名。例如 `FROM t a JOIN t ON a.x < t.x` 中，`a.x` 指向第一份表，`t.x` 指向第二份。若同时匹配两列，绑定器返回歧义错误。`a.*` 会按来源顺序展开同名来源的列。如果展开后出现重复的限定列名，也会报歧义错误。

若匹配作用域内存在实际声明的 `rowid`、`_rowid_` 或 `oid` 普通列，必须先完成所有来源的声明列解析，不得让另一个表的隐式行号抢占或制造假歧义。声明列匹配两个或更多来源时仍然报歧义；只有没有声明列匹配时才尝试这三种不区分 ASCII 大小写的隐式行号名称，且必须只有一个候选表。若有 `INTEGER PRIMARY KEY`，把这些隐式行号名称绑定到同一个主键坐标。这样 `SELECT v, MAX(id) FROM t HAVING MAX(rowid)>0` 只需要选择一条极值记录。没有主键别名才使用 `usize::MAX` 表示隐式行号，执行器从表树读取它。

#### V7/V8：上下文布尔名称与连接的完整作用域

裸写的 TRUE/FALSE 不是不可用作名称的保留关键字。解析器仅在没有限定符及函数调用的未引用裸名称处生成 `Expr::Boolean`，绑定器先查真实列及适用的投影别名，没有匹配项才回退为整数 1/0。歧义不能被字面量回退掩盖；双引号或限定名称始终按列名解析。ORDER BY 的简单输出别名优先，在 WHERE、GROUP BY、HAVING、JOIN ON 则是实际输入列优先。V8 先收集完整 FROM 和投影别名再绑定 ON，随后拒绝尚未参加执行的右侧作用域；第 18 章详述。

```sql
CREATE TABLE t("true","false");
INSERT INTO t VALUES(5,9);
SELECT true,false FROM t;
```

两边数据行均为 `5|9`，而不是旧版错误的 `1|0`。请在完整引擎运行 `cargo test --offline --locked --test v7_sql` 与 `cargo test --offline --locked --test v8_sql` 检查此类回归。

**V9 复核：隐式列优先于同名结果别名。** v8 只识别 `rowid` 这一个拼写，缺少 `_rowid_`、`oid` 的输入列解析导致它们错误回退到结果别名。V9 按上面的三拼写规则修复了如下反例：

```sql
CREATE TABLE t(x);
INSERT INTO t VALUES(1),(2);
SELECT 7 AS _rowid_,x FROM t WHERE _rowid_=7 ORDER BY x;
```

SQLite 3.55.0 和 V9 的 WHERE 中隐式行号都只有 1 和 2，因此均无数据行；将两处 `_rowid_` 换成 `oid`、`rowid` 或其 ASCII 大小写变体，结果仍为空。旧版误把输出常量 7 用于 WHERE，才得到 `7|1`、`7|2`。若表中实际声明了同名普通列，仍由普通列优先；ORDER BY 的简单输出别名规则也不改变。若查询没有 FROM，合法的输出别名仍可在适用的表达式中解析。完整引擎回归见 `cargo test --offline --locked --test v9_sql`，同时检查多表歧义、限定名、声明列遮蔽及 UPDATE/DELETE 谓词。以上是读取和表达式绑定规则；不代表已支持任意隐式列名作为 INSERT/UPDATE 写入目标。

另外，投影通配符 `SELECT *,1` 不允许省略 FROM；没有表时不能静默丢弃 `*`。这与聚合函数的 `COUNT(*)` 不同。阶段实验在 `ch13` 直接测试 Binder，完整引擎与 SQLite 的差分测试在 `ch24` 运行：

```bash
cargo test --offline --locked --test v6_binder_edges
```

## 13.7 自动化单元测试：锁定全部边界用例

在 `src/sql/comparison.rs` 底部，我们用 `verify_review_cases_sql_comparisons_and_2_pow_53_precision` 永久锁死了本章全部 5 个高危语义边界：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_review_cases_sql_comparisons_and_2_pow_53_precision() {
        // 1. NULL = NULL -> Unknown (SQL NULL)
        assert_eq!(
            eval_sql_comparison(CmpOp::Eq, &Value::Null, None, &Value::Null, None, Collation::Binary),
            TruthValue::Unknown
        );

        // 2. 1 = 1.0 -> True
        assert_eq!(
            eval_sql_comparison(CmpOp::Eq, &Value::Integer(1), None, &Value::Real(1.0), None, Collation::Binary),
            TruthValue::True
        );

        // 3. Literal 1 = '1' (no affinity) -> False
        assert_eq!(
            eval_sql_comparison(CmpOp::Eq, &Value::Integer(1), None, &Value::Text("1".into()), None, Collation::Binary),
            TruthValue::False
        );

        // 4. Column `v INTEGER` with value 1: `v = '1'` -> True!
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(1),
                Some(TypeAffinity::Integer),
                &Value::Text("1".into()),
                None,
                Collation::Binary
            ),
            TruthValue::True
        );

        // 5. Precision test: 9007199254740993 = 9007199254740992.0 -> False!
        assert_eq!(
            eval_sql_comparison(
                CmpOp::Eq,
                &Value::Integer(9_007_199_254_740_993),
                None,
                &Value::Real(9_007_199_254_740_992.0),
                None,
                Collation::Binary
            ),
            TruthValue::False
        );
        assert_eq!(
            cmp_int_real(i64::MAX, i64::MAX as f64),
            Ordering::Less,
            "i64::MAX as f64 rounds up to 2^63, so i64::MAX < (i64::MAX as f64)"
        );
    }
}
```

> **🔬 动手与 sqlite3 互测：验证三值逻辑、亲和性与 `2^53` 精度**
> 运行单元测试并与本机 `sqlite3` 对比：
> ```bash
> cargo test --lib sql::comparison::tests::verify_review_cases_sql_comparisons_and_2_pow_53_precision
> lab=$(mktemp -d)
> db="$lab/sem_test.db"
> cargo run --quiet -- "$db" "CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1);"
> cargo run --quiet -- "$db" "SELECT NULL = NULL, (0 AND NULL), (1 OR NULL), (1 = '1'), (v = '1'), (9007199254740993 = 9007199254740992.0) FROM t;"
> sqlite3 -nullvalue NULL "$db" "SELECT NULL = NULL, (0 AND NULL), (1 OR NULL), (1 = '1'), (v = '1'), (9007199254740993 = 9007199254740992.0) FROM t;"
> ```
> 两端结果行一致：`NULL|0|1|0|1|0`；Rust CLI 还显示六个表达式列名。按结果行而不是整段输出比较。

---

## 13.8 本章小结与延伸思考

本章对应教学标签：**`ch13`**。至此，整个 **第三篇（M3 SQL 前端与语义层）** 全部竣工：
- 我们用 `TruthValue` 彻底替代了 `bool`，实现了 Kleene 三值逻辑；
- 实现了 SQLite 5 步 `TypeAffinity` 与比较亲和性对称矩阵，并区分直接 REAL 下界、文本数字下界、负零和 `'nan'`/`'inf'` 解析陷阱；
- 用 `i128` 写出了无损的 `cmp_int_real`，并清晰分离了三值逻辑表达式比较 `eval_sql_comparison` 与 B-Tree 全序比较 `compare_storage_values`；
- 完成了 `Binder`，将未绑定 AST 转化为携带 `(scope_idx, col_idx, is_rowid_alias, affinity)` 的强类型 `BoundSelect`。

从第 14 章起，我们将进入令人振奋的**第四篇：VDBE 字节码虚拟机与查询执行引擎**，让这些绑定好的查询真正跑在我们的寄存器虚拟机和 B+Tree 存储引擎之上！

### 延伸练习

1. **支持 `NOCASE` 排序规则**：在 `src/sql/collation.rs` 中为 `Collation` 增加 `NoCase` 变体，按 SQLite 规范实现 ASCII 大小写不敏感比较（注意：SQLite 内置的 `NOCASE` 只折叠 ASCII 字母 `A-Z`，不折叠 Unicode 非 ASCII 字母！），并验证 `compare_storage_values` 和 `compare_index_key_slices` 自动透传该排序规则。
2. **研究 `SELECT` 别名已有的 ORDER BY 绑定**：在当前实现中，给 t(a,b) 插入 (1,2)、(3,4) 后，`SELECT a + b AS total FROM t ORDER BY total DESC;` 结果依次是 7、3。结合 `bind_select` 的投影别名收集流程，再构造别名与原表列同名的情况，与官方 SQLite 对比优先规则。
3. **思考题**：SQLite 中 `SELECT '10' < 2;` 与 `SELECT '10' < '2';` 各自返回什么？为什么当列 `c` 声明为 `TEXT` 且存有 `'10'` 时，`WHERE c < 2` 和 `WHERE '10' < 2` 的结果竟然相反？用本章的比较亲和性转换矩阵推演一遍，再用官方 `sqlite3` 验证你的推演！

### 同名结果列如何参与排序

对 `SELECT *, -x AS x FROM t ORDER BY x LIMIT 1`，先展开星号并按投影顺序登记名称。排序时最先匹配的是原来的 x。若忽略展开列，取出的会是最小的负数，恰好把原列的最大值挑了出来。普通未取别名的表达式与星号展开遵循不同规则。WHERE 和 GROUP BY 解析输入列时仍先检查真实列。

序号判断还要看去掉一元符号后的整数。只有原始数值落在 0 到 2147483647 时才尝试按位置绑定，位置 0 再由范围检查拒绝。更大的数是常量。高位为 1 的十六进制字面量在词法阶段已经成为负整数，也不能用来索引投影。LIMIT 和 OFFSET 不受这个序号范围限制。

## 阶段源码实验

在干净的学习副本内切换到 `ch13`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch13
cargo test --offline --locked --test chapter_13
cargo test --offline --locked
```

下面是 `ch13` 中的 `tests/chapter_13.rs` 全文。

```rust
use mini_sqlite::sql::{TruthValue, cmp_int_real};
use std::cmp::Ordering;
#[test]
fn null_logic_and_exact_comparison() {
    assert_eq!(
        TruthValue::Unknown.and(TruthValue::False),
        TruthValue::False
    );
    assert_eq!(TruthValue::Unknown.or(TruthValue::True), TruthValue::True);
    assert!(!TruthValue::Unknown.is_true());
    assert_eq!(
        cmp_int_real(9007199254740993, 9007199254740992.0),
        Ordering::Greater
    );
}

#[test]
fn binding_uses_declared_rowid_before_implicit_rowid_and_requires_wildcard_source() {
    use mini_sqlite::catalog::{Catalog, ColumnMeta, TableMeta, TypeAffinity};
    use mini_sqlite::sql::{
        Statement,
        binder::{BoundExpr, bind_select},
        parse_one_statement,
    };
    use mini_sqlite::types::{PageId, RowId};
    let table = |name: &str, column: &str, page: u32| TableMeta {
        name: name.to_owned(),
        root_page: PageId::new(page).unwrap(),
        sql: String::new(),
        columns: vec![ColumnMeta {
            name: column.to_owned(),
            declared_type: String::new(),
            affinity: TypeAffinity::Blob,
            not_null: false,
            primary_key: false,
            is_rowid_alias: false,
            unique: false,
        }],
        rowid_alias_col: None,
        schema_rowid: RowId::new(i64::from(page)),
    };
    let catalog = Catalog {
        raw_entries: vec![],
        tables: vec![table("t", "x", 2), table("s", "rowid", 3)],
        indexes: vec![],
    };
    let Statement::Select(select) =
        parse_one_statement("SELECT a.rowid,a.* FROM t a JOIN s a ON 1").unwrap()
    else {
        panic!("expected SELECT");
    };
    let bound = bind_select(&catalog, &select).unwrap();
    assert!(
        matches!(&bound.projection[0].1, BoundExpr::Column(c) if c.scope_idx == 1 && c.col_idx == 0)
    );
    let Statement::Select(no_source) = parse_one_statement("SELECT *,1").unwrap() else {
        panic!("expected SELECT");
    };
    assert!(bind_select(&catalog, &no_source).is_err());
}

#[test]
fn affinity_and_binding_observe_signed_limits_and_contextual_names() {
    use mini_sqlite::{
        catalog::{Catalog, TypeAffinity},
        sql::{
            Statement,
            affinity::apply_affinity,
            binder::{BoundExpr, bind_select},
            parse_one_statement,
        },
        types::Value,
    };
    assert!(
        apply_affinity(&Value::Real(-0.0), TypeAffinity::Numeric).bit_identical(&Value::Real(-0.0))
    );
    assert_eq!(
        apply_affinity(&Value::Real(i64::MIN as f64), TypeAffinity::Integer),
        Value::Integer(i64::MIN)
    );
    let Statement::Select(q) =
        parse_one_statement("SELECT 0 AS true WHERE true LIMIT -1 OFFSET -4").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&Catalog::default(), &q).unwrap();
    assert_eq!(bound.limit, None);
    assert_eq!(bound.offset, Some(0));
    assert!(matches!(
        bound.filter,
        Some(BoundExpr::Literal(Value::Integer(0)))
    ));
}

#[test]
fn implicit_rowid_names_precede_aliases_but_declared_names_shadow_them() {
    use mini_sqlite::{
        catalog::Catalog,
        sql::{
            Statement,
            binder::{BoundExpr, bind_select},
            parse_one_statement,
        },
        storage::{FileStorage, Pager},
    };
    use std::{process::Command, sync::Arc};
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(x); CREATE TABLE s(oid TEXT,_rowid_ TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    for name in ["rowid", "_rowid_", "oid"] {
        let Statement::Select(q) =
            parse_one_statement(&format!("SELECT 7 AS {name},x FROM t WHERE {name}=7")).unwrap()
        else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        assert!(
            matches!(b.filter,Some(BoundExpr::Binary{left,..}) if matches!(left.as_ref(),BoundExpr::Column(c) if c.is_rowid_alias))
        );
    }
    let Statement::Select(q) = parse_one_statement("SELECT oid,_rowid_,s.rowid FROM s").unwrap()
    else {
        panic!()
    };
    let b = bind_select(&cat, &q).unwrap();
    assert!(matches!(&b.projection[0].1,BoundExpr::Column(c) if !c.is_rowid_alias && c.col_idx==0));
    assert!(matches!(&b.projection[1].1,BoundExpr::Column(c) if !c.is_rowid_alias && c.col_idx==1));
    assert!(matches!(&b.projection[2].1,BoundExpr::Column(c) if c.is_rowid_alias));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
