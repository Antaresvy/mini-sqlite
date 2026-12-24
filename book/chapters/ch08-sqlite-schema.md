# 第 8 章：`sqlite_schema` 自举与数据库元数据目录

上一章末尾，我们已经用 `scan_table_all(&pager, PageId::ROOT)` 窥见了 SQLite 最优雅的“自举（Bootstrap）”魔法：**整个数据库的元信息（所有表、索引、视图、触发器的名字、根页号和建表 SQL），本身就存放在 Page 1 上的一张普通 Table B+Tree 里！** 这张内置系统表就是 `sqlite_schema`（在旧版 SQLite 中又称 `sqlite_master`）。

本章我们将完成 **M1 里程碑（只读兼容官方 `sqlite3`）的最后一块拼图**：在 `src/catalog/{table,index,schema}.rs` 中构建内存元数据目录 `Catalog`，精确实现 SQLite 的 5 条类型亲和度（`TypeAffinity`）判定规则，厘清极其容易踩坑的 `INTEGER PRIMARY KEY` 与 `INT PRIMARY KEY` 差异，并建立严格的 **Fail-Safe 兼容性防线**——遇到 `WITHOUT ROWID`、`AUTOINCREMENT`、`TRIGGER`、`VIEW`、`STRICT`、`CHECK`、`DEFAULT`、`GENERATED` 或复合主键时，绝不静默误读或破坏数据，而是以清晰的 `Error::UnsupportedFeature` 礼貌拒绝！

---

## 8.1 Page 1 的自举奇迹：`sqlite_schema` 的固定五列结构

打开一个陌生的 `.db` 文件时，数据库引擎面临着经典的“先有鸡还是先有蛋”问题：要读表，必须先知道表的结构；要知道表的结构，又必须先读存储结构信息的表。

SQLite 用极简主义一锤定音：**Page 1 的偏移 100 字节处永远是一棵 Table B+Tree 的根页**，它的表结构被硬编码在每一个 SQLite 引擎里，固定包含以下 5 列：

```sql
CREATE TABLE sqlite_schema(
  type     TEXT,     -- cols[0]: 'table' | 'index' | 'view' | 'trigger'
  name     TEXT,     -- cols[1]: 对象名称（唯一）
  tbl_name TEXT,     -- cols[2]: 所属表名（对表自身而言 name == tbl_name）
  rootpage INTEGER,  -- cols[3]: 该表或索引 B-Tree 的 1-based 根页号；视图/触发器为 0 或 NULL
  sql      TEXT      -- cols[4]: 创建该对象时的原始 CREATE DDL 文本；隐式自动索引为 NULL
);
```

这个设计的惊艳之处在于：
1. **复用同一套 B+Tree 引擎**：无需为系统目录设计单独的二进制格式，上一章刚写好的 `scan_table_all(&pager, PageId::ROOT)` 直接就能把整个数据库的目录全部扫出来！
2. **目录自身也能无限扩展**：当数据库包含几百张表、Page 1 的 3988 字节装不下时，Page 1 会像普通表一样自然分裂成 `TableInterior` (`0x05`) 根节点并指向多个叶页（第 9 章我们将专门处理 Page 1 的根页下沉分裂！）。
3. **单一真相来源（Single Source of Truth）**：SQLite 不在磁盘上保存二进制序列化后的列结构结构体，而是直接把用户原始的 `CREATE TABLE ...` / `CREATE INDEX ...` 文本存在 `sql` 列里。每次打开数据库时重新解析这些 DDL 文本，从而保证了跨几十个 SQLite 大版本的永久向后兼容。

---

## 8.2 SQLite 的 5 条类型亲和度（`TypeAffinity`）规则

与其他强类型关系数据库（如 PostgreSQL）不同，SQLite 采用**动态类型（Dynamic Typing）+ 列类型亲和度（Type Affinity）**模型：列上声明的类型名（比如 `VARCHAR(255)`、`BIGINT`、`DECIMAL(10, 2)` 甚至 `MY_SUPER_STRING`）并不会像 C/Rust 那样做死板的枚举匹配，而是通过**子串匹配**映射到 5 种亲和度之一！

以下是 SQLite 官方文档（Datatype In SQLite §3.1 "Determination Of Column Affinity"）规定的**严格按顺序执行**的 5 条判定规则：

| 优先顺序 | 声明类型名（转大写后）包含的子串 | 映射结果 (`TypeAffinity`) | 典型 SQL 声明示例 |
| :---: | :--- | :--- | :--- |
| 1 | 空字符串（未声明类型）或包含 `"BLOB"` | `Blob`（注意：规则 3 才判 `"BLOB"`，但空串提前落入） | `BLOB`, 无类型声明 |
| 1（精确） | 包含 `"INT"` | `Integer` | `INT`, `INTEGER`, `TINYINT`, `BIGINT`, `POINT` (!) |
| 2 | 包含 `"CHAR"` 或 `"CLOB"` 或 `"TEXT"` | `Text` | `VARCHAR(255)`, `CHARACTER(20)`, `NVARCHAR`, `TEXT` |
| 3 | 包含 `"BLOB"` 或声明为空 | `Blob` | `BLOB`, `""` |
| 4 | 包含 `"REAL"` 或 `"FLOA"` 或 `"DOUB"` | `Real` | `REAL`, `DOUBLE`, `DOUBLE PRECISION`, `FLOAT` |
| 5 | 以上均不匹配 | `Numeric` | `NUMERIC`, `DECIMAL(10,5)`, `BOOLEAN`, `DATE`, `DATETIME` |

> **💡 SQLite 内核揭秘：`STRING` 和 `POINT` 在 SQLite 里分别是什么亲和度？**
> 这是一道经典的 SQLite 面试陷阱题：
> - 声明 `col STRING`：既不含 `INT`，也不含 `CHAR`/`CLOB`/`TEXT`，不含 `BLOB`，不含 `REAL`/`FLOA`/`DOUB`，最终落入第 5 条规则——**`Numeric` 亲和度**，而不是 `Text`！
> - 声明 `col POINT`：因为 `"POINT"` 里包含子串 `"INT"`，命中第 1 条规则——**`Integer` 亲和度**！
> - 声明 `col FLOATING POINT`：同样因为规则 1 优先于规则 4，包含 `"INT"`，所以竟然是 **`Integer`** 而非 `Real`！

我们在 `src/catalog/table.rs` 中一字不差地实现了这 5 条规则：

```rust
// src/catalog/table.rs
/// SQLite 3 column type affinity (`https://www.sqlite.org/datatype3.html#type_affinity`).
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

---

## 8.3 `INTEGER PRIMARY KEY` vs `INT PRIMARY KEY` 与 Record `NULL` 槽位规则

这是 SQLite 存储引擎中最容易混淆、且直接关系到磁盘格式兼容性的一个核心语义：**究竟哪一列是物理 `rowid` 的别名（`is_rowid_alias`）？**

### 只有精确的 `INTEGER PRIMARY KEY` 才是 `rowid` 别名！

SQLite 规范定下了极其严格的四条准入条件，**缺一不可**：
1. 列的声明类型去掉首尾空白后，大小写不敏感地**精确等于 `"INTEGER"`**（不能是 `INT`、`BIGINT`、`SMALLINT`、`UNSIGNED INTEGER`！）；
2. 该列是表的**单列主键**（可以是列级 `id INTEGER PRIMARY KEY`，也可以是表级单列 `PRIMARY KEY (id)`，但**不能是复合主键** `PRIMARY KEY (id, name)`）；
3. 不能显式指定降序主键 `INTEGER PRIMARY KEY DESC`（这是 SQLite 历史遗留 quirk：`PRIMARY KEY DESC` 不会成为 `rowid` 别名）；
4. 表不能带有 `WITHOUT ROWID` 选项。

### 磁盘存储上的天壤之别

对比下面两张看似一模一样的表：

```sql
-- 表 A：精确 INTEGER PRIMARY KEY（别名 rowid）
CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO a VALUES (42, 'alice');

-- 表 B：INT PRIMARY KEY（不是 rowid 别名！）
CREATE TABLE b(id INT PRIMARY KEY, name TEXT);
INSERT INTO b VALUES (42, 'alice');
```

在磁盘上，官方 `sqlite3` 对它们的处理截然不同：

| 对比维度 | 表 A (`id INTEGER PRIMARY KEY`) | 表 B (`id INT PRIMARY KEY`) |
| :--- | :--- | :--- |
| 物理 `rowid` 的值 | 直接等于 `42` | 独立自动分配 `1` |
| Table Leaf Record 中的 `cols[0]` | **固定存储为 `NULL`（Serial Type 0，占 0 字节数据区）**！ | 真实存储整数 `42` |
| 是否自动创建隐式唯一索引 | **否**（`rowid` 本身在 Table B+Tree 中已唯一且有序） | **是**！自动在 `sqlite_schema` 插入一条 `sqlite_autoindex_b_1`（且其 `sql` 列为 `NULL`） |
| `SELECT id FROM ...` 取值来源 | 读出 Record 后发现 `rowid_alias_col == Some(0)`，用 Cell 头部的 `rowid` 替换 `cols[0]` | 直接取 Record 的 `cols[0]` |

> **💡 SQLite 内核揭秘：为什么 `INTEGER PRIMARY KEY` 要在 Record 里留一个 `NULL` 占位符？**
> 既然 `id` 已经存放在 Cell 头部的 `rowid` 里，为什么不在 Record 里直接把 `id` 那一列彻底删掉，只存 `[name]` 1 列呢？
> 答案是**保持列号（Column Index）与 DDL 声明的 1:1 映射**！假如 `INTEGER PRIMARY KEY` 声明在第 2 列（例如 `CREATE TABLE t(a TEXT, id INTEGER PRIMARY KEY, b INT)`），在 Record 中给 `id` 留一个 1 字节的 Serial Type `0`（`NULL`，数据区 0 字节），可以让执行引擎永远用 `record[col_idx]` 直接按索引访问任意列，不需要为每一列动态计算偏移减法。1 字节的元数据开销换来了整个执行器架构的极大简化！

我们在 `TableMeta` 和 `ColumnMeta`（`src/catalog/table.rs`）中显式记录了 `is_rowid_alias` 与 `rowid_alias_col: Option<usize>`：

```rust
// src/catalog/table.rs
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub declared_type: String,
    pub affinity: TypeAffinity,
    pub not_null: bool,
    pub primary_key: bool,
    /// True ONLY for exact `INTEGER PRIMARY KEY` (not `INT PRIMARY KEY` or composite PK).
    pub is_rowid_alias: bool,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMeta {
    pub name: String,
    pub root_page: crate::types::PageId,
    pub sql: String,
    pub columns: Vec<ColumnMeta>,
    /// Index of the column that aliases B-Tree `rowid` (`INTEGER PRIMARY KEY`), if any.
    pub rowid_alias_col: Option<usize>,
    /// Physical `rowid` inside `sqlite_schema` for DDL `DROP TABLE` updates.
    pub schema_rowid: crate::types::RowId,
}
```

而在 `src/catalog/index.rs` 中，每个二级索引的元数据用 `IndexMeta` 和 `IndexColumnMeta` 描述：

```rust
// src/catalog/index.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumnMeta {
    pub col_name: String,
    pub table_col_idx: usize,
    pub order: SortOrder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMeta {
    pub name: String,
    pub table_name: String,
    pub root_page: PageId,
    pub unique: bool,
    pub columns: Vec<IndexColumnMeta>,
    pub sql: String,
    pub schema_rowid: RowId,
}
```

---

## 8.4 严格的 Fail-Safe 兼容策略：宁可明确拒绝，绝不静默损坏

当一个教学级/精简版数据库引擎打开外部官方 `sqlite3` 生成的 `.db` 文件时，最危险的错误**不是报错，而是“悄悄忽略了它不理解的约束或存储特性”**！

试想以下几个灾难场景：
- 如果一个库包含 `WITHOUT ROWID` 表，它的磁盘结构根本不是 `Table B+Tree`（`0x0D`/`0x05`），而是 `Index B-Tree`（`0x0A`/`0x02`）！静默按普通表去读会直接报 `Corrupt` 或读出乱码。
- 如果一个库包含 `TRIGGER`（触发器）或 `FOREIGN KEY`（外键级联删除）或 `CHECK` 约束，而我们的引擎悄悄忽略了它们，随后执行 `INSERT`/`DELETE`，就会导致业务数据一致性被永久破坏！
- 如果一张表有 `sqlite_autoindex_...`（例如由 `INT PRIMARY KEY` 或列级 `UNIQUE` 自动创建的隐式索引，其在 `sqlite_schema` 中 `sql IS NULL`），而我们写入数据时没有同步更新这棵隐式索引树，之后再用官方 `sqlite3` 打开执行 `PRAGMA integrity_check` 就会立刻爆出索引与主表不一致的致命错误！
- 如果一张表带有 `AUTOINCREMENT`（会创建系统表 `sqlite_sequence`），静默写入但不更新 `sqlite_sequence` 同样会破坏官方 SQLite 的自增不变量。

因此，`mini-sqlite` 在 `Catalog::load()` 中确立了**铁律级 Fail-Safe 边界**：将错误严格区分为两类——
- **`Error::Corrupt`**：磁盘文件结构本身损坏（如列数不为 5、表 `rootpage == 0`、括号不匹配）；
- **`Error::UnsupportedFeature`**：文件本身是合法的 SQLite 数据库，但使用了 `mini-sqlite` 当前子集之外的高级特性！

下表汇总了 `Catalog::load()` 拦截的全部不支持特性：

| 拦截对象 | 触发位置 | 返回错误类型 | 拦截原因 |
| :--- | :--- | :--- | :--- |
| `TRIGGER` | `sqlite_schema.type == "trigger"` | `UnsupportedFeature` | 写操作无法触发触发器，会导致数据不一致 |
| `VIEW` | `sqlite_schema.type == "view"` | `UnsupportedFeature` | 视图展开未实现 |
| `AUTOINCREMENT` | `sqlite_sequence` 表或列约束 | `UnsupportedFeature` | 需维护 `sqlite_sequence` 持久化计数器 |
| `sqlite_*` 内部表 | `entry.name.starts_with("sqlite_")` | `UnsupportedFeature` | 如 `sqlite_stat1` 等分析器内部表 |
| 隐式自动索引 | `type == "index"` 且 `sql IS NULL` | `UnsupportedFeature` | `INT PRIMARY KEY` / 匿名 `UNIQUE` 生成的内部索引 |
| `WITHOUT ROWID` | `CREATE TABLE` 尾部子句 | `UnsupportedFeature` | 底层是 Index B-Tree 聚簇存储，非 Table B+Tree |
| `STRICT` | `CREATE TABLE` 尾部子句 | `UnsupportedFeature` | 强类型校验模式（SQLite 3.37+） |
| `VIRTUAL TABLE` | `CREATE VIRTUAL TABLE` | `UnsupportedFeature` | FTS5 / R-Tree 等虚表扩展 |
| `FOREIGN KEY` / `REFERENCES` | 表级或列级约束 | `UnsupportedFeature` | 级联外键约束检查未实现 |
| `CHECK` / `DEFAULT` / `GENERATED` | 表级或列级约束 | `UnsupportedFeature` | 表达式求值约束与生成列未实现 |
| 非 `BINARY` 的 `COLLATE` | 列或索引排序规则 | `UnsupportedFeature` | 如 `NOCASE` / `RTRIM` 影响 B-Tree 键序 |
| 复合主键 `PRIMARY KEY (a, b)` | 表级约束 | `UnsupportedFeature` | 依赖复合隐式自动索引 |
| 部分索引 (`WHERE`) / 表达式索引 | `CREATE INDEX` | `UnsupportedFeature` | 需要索引过滤谓词与表达式键计算 |

---

## 8.5 逐行精读 `Catalog::load()`：两阶段扫描与关联

打开 `src/catalog/schema.rs`，看看 `Catalog::load()` 如何用清晰的两阶段流程从 Page 1 自举整个目录：

```rust
// src/catalog/schema.rs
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
                _ => return Err(Error::Corrupt("sqlite_schema.sql must be TEXT or NULL".into())),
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
```

> **🦀 Rust 惯用法与避坑：为什么索引要先收集进 `pending_indexes`，再在第二趟循环中解析？**
> 在 `sqlite_schema` 中，并不能保证所有 `table` 记录的 `rowid` 都一定排在所有 `index` 记录之前（例如经过 `ALTER TABLE` 或手动重排后，某个索引条目的 `rowid` 可能先于目标表出现）。把索引先暂存到 `pending_indexes`，等所有 `TableMeta` 都解析完毕后再统一做 `tbl.find_column(&col_name)` 绑定，既彻底消除了顺序依赖，又能精准检测“悬空索引指向不存在的表”的损坏场景。

---

## 8.6 解析 `sqlite_schema` 中的原始 DDL：词法切分与精确校验

细心的读者可能会问：我们现在才在第 8 章，完整的 SQL 词法分析器（第 11 章）和 Pratt 语法分析器（第 12 章）还没写呢，怎么解析 `sqlite_schema.sql` 里的 `CREATE TABLE` 和 `CREATE INDEX` 语句？

这是一个非常好的架构分层问题！`sqlite_schema` 是**存储与目录层**的职责，它不应该反向依赖尚未诞生的 SQL 查询编译器。我们在 `src/catalog/schema.rs` 中编写了一个轻量级、零外部依赖的专用 DDL 解析器，重点攻克三个难点：

### 难点 1：带嵌套括号与引号的顶层逗号切分

考虑这样一个完全合法的 SQLite 建表语句：
```sql
CREATE TABLE products(
    "item,id" INTEGER PRIMARY KEY,
    price DECIMAL(10, 2) NOT NULL,
    note TEXT
)
```
如果傻傻地调用 `body.split(',')`，`"item,id"` 和 `DECIMAL(10, 2)` 都会被拦腰斩断！因此 `split_top_level_commas()` 同时追踪括号深度 `depth` 和 SQLite 支持的四种标识符/字符串引号（`'`、`"`、`` ` `` 以及 `[...]` 方括号）：

```rust
// src/catalog/schema.rs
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
```

### 难点 2：识别 `INTEGER PRIMARY KEY`、`PRIMARY KEY DESC` 与表级 `PRIMARY KEY (id)`

在 `parse_create_table_ddl()` 中，每一项切分完成后，我们先判断它是否是表级约束（以 `CONSTRAINT | PRIMARY | UNIQUE | CHECK | FOREIGN` 开头），再对列定义提取声明类型（遇到第一个列约束关键字前的所有 Token 拼起来，例如 `DOUBLE PRECISION`），最后精确判定 `is_rowid_alias`：

```rust
// src/catalog/schema.rs（节选核心列判定与表级主键回填逻辑）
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
        let is_exact_integer = declared_type.trim().eq_ignore_ascii_case("INTEGER");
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
            if col.declared_type.trim().eq_ignore_ascii_case("INTEGER") {
                col.is_rowid_alias = true;
            }
        }
    } else if table_pk_cols.len() > 1 {
        return Err(Error::UnsupportedFeature(format!(
            "composite PRIMARY KEY on table '{expected_name}' is not supported"
        )));
    }
```

> **🦀 Rust 惯用法与避坑：`slice::windows(2)` 与 `windows(3)` 匹配多词 SQL 关键字**
> 相比手动维护游标索引 `if i + 1 < len && tokens[i] == "PRIMARY" && tokens[i+1] == "KEY"`，使用标准库的 `upper_tokens.windows(2).any(|w| w[0] == "PRIMARY" && w[1] == "KEY")` 不仅彻底消除了越界风险，而且读起来就像自然语言规范一样清晰！如果切片长度小于 2，`windows(2)` 会安全地返回一个空迭代器，`any()` 直接得 `false`。

### 难点 3：索引 DDL 解析与 `ASC` / `DESC` 排序方向

在 `parse_create_index_ddl()` 中，我们除了检查并拒绝部分索引（尾部含 `WHERE`）、表达式索引（含 `(`、`+`、`-`）和非 `BINARY` 排序规则外，还会把每个索引列名绑定到目标表的 `table_col_idx: usize` 以及排序方向 `SortOrder::Asc` / `SortOrder::Desc`。这样在第 16 章实现 Index B-Tree 时，比较索引键就能直接用整数下标访问列值，无需在热路径上反复做字符串表查找！

---

## 8.7 端到端追踪：官方 `sqlite3` 目录自举全流程

假设我们用官方 `sqlite3` 执行了以下三条 DDL：
```sql
CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT NOT NULL, score REAL);
CREATE TABLE logs(ts INTEGER, payload BLOB);
CREATE INDEX idx_users_email ON users(email);
```
此时 `Page 1` 上的 `sqlite_schema` 共有 3 条 Record：

| `schema_rowid` | `type` | `name` | `tbl_name` | `rootpage` | `sql` |
| :---: | :--- | :--- | :--- | :---: | :--- |
| `1` | `"table"` | `"users"` | `"users"` | `2` | `"CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT NOT NULL, score REAL)"` |
| `2` | `"table"` | `"logs"` | `"logs"` | `3` | `"CREATE TABLE logs(ts INTEGER, payload BLOB)"` |
| `3` | `"index"` | `"idx_users_email"` | `"users"` | `4` | `"CREATE INDEX idx_users_email ON users(email)"` |

调用 `Catalog::load(&pager)` 后的内存结果：
- `catalog.tables[0]`（`users`）：`root_page = Page(2)`，`rowid_alias_col = Some(0)`，3 列亲和度依次为 `[Integer, Text, Real]`，且 `columns[0].is_rowid_alias = true`、`columns[1].not_null = true`；
- `catalog.tables[1]`（`logs`）：`root_page = Page(3)`，`rowid_alias_col = None`（隐式 `rowid` 表），2 列亲和度为 `[Integer, Blob]`；
- `catalog.indexes[0]`（`idx_users_email`）：`root_page = Page(4)`，`unique = false`，`columns = [IndexColumnMeta { col_name: "email", table_col_idx: 1, order: Asc }]`。

---

## 8.8 单元测试与官方 `sqlite3` 互测验证

来看 `src/catalog/schema.rs` 中的真实集成测试，它既验证了对标准官方库的完整自举，又验证了面对 `WITHOUT ROWID` 和 `TRIGGER` 时精准返回 `Error::UnsupportedFeature`（而不是误报 `Error::Corrupt`）：

```rust
// src/catalog/schema.rs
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
        assert!(Command::new("sqlite3").arg(tmp.path()).arg(sql).status().unwrap().success());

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
```

> **🔬 动手与 sqlite3 互测：亲眼观察 `INT PRIMARY KEY` 生成的隐式自动索引**
> 在终端执行以下命令，直观对比 `INTEGER PRIMARY KEY` 与 `INT PRIMARY KEY` 在 `sqlite_schema` 中的差异：
> ```bash
> sqlite3 :memory: "
>   CREATE TABLE t_integer(id INTEGER PRIMARY KEY, v TEXT);
>   CREATE TABLE t_int(id INT PRIMARY KEY, v TEXT);
>   .mode box
>   SELECT type, name, tbl_name, rootpage, coalesce(sql, '<NULL>') AS sql FROM sqlite_schema;
> "
> ```
> 你会看到 `t_integer` 只有 1 条 `table` 记录；而 `t_int` 却多出了一条 `type = 'index'`、`name = 'sqlite_autoindex_t_int_1'`、`sql = <NULL>` 的隐式自动索引记录！如果把这张库交给 `mini-sqlite` 的 `Catalog::load()`，它会立刻在 `sql.is_none()` 处安全拦截并返回 `UnsupportedFeature`，避免你在不知情的情况下写坏官方自动索引。

---

## 8.9 工程权衡与常见陷阱

1. **为什么 `Catalog` 查找表名和列名全部采用 `eq_ignore_ascii_case()`？**
   SQL 标准与 SQLite 规定未加引号的标识符（表名、列名、索引名）默认**大小写不敏感**（`SELECT * FROM USERS` 与 `SELECT * FROM users` 等价）。在 `find_table()`、`indexes_for_table()` 和 `find_column()` 中统一使用 `eq_ignore_ascii_case()`，可以避免无数大小写不一致引起的“table not found”错误。
2. **注意 `CREATE TABLE` 中 `NOT NULL` 与 `PRIMARY KEY` 的微妙区别**：
   在标准 SQL 中 `PRIMARY KEY` 隐含 `NOT NULL`，但在 SQLite 中，由于历史 Bug 演变成了正式特性，非 `INTEGER PRIMARY KEY` 的主键列竟然**允许插入 `NULL`**（除非显式写了 `NOT NULL`）。而 `INTEGER PRIMARY KEY` 插入 `NULL` 时，SQLite 会自动为其分配一个新的自增 `rowid`！我们在 `ColumnMeta` 中把 `not_null` 与 `primary_key` 分开存储，正是为了准确还原这一语义。
3. **Catalog 缓存与 `schema_cookie` 失效**：
   打开数据库加载一次 `Catalog` 后，如果执行了 `CREATE TABLE`、`DROP TABLE` 或 `CREATE INDEX`（或者外部进程修改了表结构并递增了文件头偏移 40 处的 `schema_cookie`），内存里的 `Catalog` 必须同步重新加载（`Catalog::load()`），否则上层查询会持有陈旧的 `root_page` 甚至读到已释放的 Freelist 页！

---

## 8.10 本章小结与动手练习

至此，本书 **第一大里程碑（M1：只读二进制兼容官方 `sqlite3`）圆满达成**！从第 1 章到第 8 章，我们从零构建了文件头、分页缓存、Varint/Record、Slotted Page、Overflow 链、Table B+Tree 游标以及 `sqlite_schema` 自举目录。

下一章（第 9 章），我们将跨入 **M2 里程碑：从只读迈向可写**——直面数据库存储引擎中最硬核、也最具成就感的算法挑战：**变长记录的 B+Tree 插入与 3-Way 分裂！**

**本章对应初版历史 Git Tag：`ch08-sqlite-schema`**。

### 动手练习

1. **亲和度魔鬼测试用例**：
   在 `src/catalog/table.rs` 中添加单元测试，验证以下 8 个容易混淆的声明类型通过 `TypeAffinity::from_declared_type()` 后与官方 SQLite 100% 一致：
   `"INT"`, `"INTEGER"`, `"VARCHAR(255)"`, `"STRING"`, `"POINT"`, `"FLOATING POINT"`, `"DECIMAL(10, 2)"`, `""`（空串）。
2. **扩充 Fail-Safe 拦截矩阵测试**：
   在 `src/catalog/schema.rs` 的 `tests` 模块中，用官方 `sqlite3` 分别创建包含以下特性的临时库，并断言 `Catalog::load()` 全部返回 `Err(Error::UnsupportedFeature(_))`：
   - `CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x TEXT);`
   - `CREATE TABLE t(a INT, b INT, PRIMARY KEY(a, b));`
   - `CREATE TABLE t(x INT CHECK(x > 0));`
   - `CREATE TABLE t(x INT) STRICT;`
   - `CREATE TABLE t(a INT); CREATE INDEX ix ON t(a) WHERE a > 10;`
3. **验证表级单列 `PRIMARY KEY (id)` 识别**：
   用 `parse_create_table_ddl()` 解析 `CREATE TABLE orders(title TEXT, order_id INTEGER, PRIMARY KEY (order_id))`，断言 `orders.rowid_alias_col == Some(1)` 且 `orders.columns[1].is_rowid_alias == true`；再将 `INTEGER` 改为 `INT`，断言 `rowid_alias_col == None`。
4. **动手把官方库里的任意表打印成漂亮表格**：
   结合第 7 章和第 8 章，写一个小工具函数：给定任意官方 `sqlite3` 文件路径，调用 `Catalog::load()` 列出所有表，然后对每张表调用 `scan_table_all()`，当 `table.rowid_alias_col == Some(idx)` 时把 `rowid` 填回 `cols[idx]`，打印出与 `sqlite3 .mode box` 一模一样的表头与行数据！

## 阶段源码实验（v2）

以下是从**独立的教学源码标签 `v2-ch08-sqlite-schema`** 直接读取的完整测试文件。此版本是逐章可编译的阶段实现；本章其他较晚出现的 SQL 或综合审核实验应在 `v2-ch24-final` 中运行。在学习副本中切换标签，不要切换有未提交修改的工作区。

```bash
git switch --detach v2-ch08-sqlite-schema
cargo test --offline --locked --test chapter_08
```

文件 `tests/chapter_08.rs`：

```rust
use mini_sqlite::{
    catalog::Catalog,
    storage::{FileStorage, Pager},
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn load_named_schema() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE people(id INTEGER PRIMARY KEY,name TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    assert_eq!(Catalog::load(&p).unwrap().tables[0].name, "people");
}
```

可进一步运行该阶段全部测试：`cargo test --offline --locked`。先阅读本阶段断言，再对照前一章的源码增量；如需复核全部阶段，无需手动切换主仓库，运行最终工程中的 `python3 book/verify_chapter_versions.py` 即可。
