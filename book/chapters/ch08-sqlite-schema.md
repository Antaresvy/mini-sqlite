# 第 8 章：`sqlite_schema` 自举与数据库元数据目录

> **运行版本**　章末独立实验使用 `ch8`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

上一章末尾，我们已经用 `scan_table_all(&pager, PageId::ROOT)` 窥见了 SQLite 最优雅的“自举（Bootstrap）”魔法：**整个数据库的元信息（所有表、索引、视图、触发器的名字、根页号和建表 SQL），本身就存放在 Page 1 上的一张普通 Table B+Tree 里！** 这张内置系统表就是 `sqlite_schema`（在旧版 SQLite 中又称 `sqlite_master`）。

本章我们将完成 **M1 里程碑（只读兼容官方 `sqlite3`）的最后一块拼图**：在 `src/catalog/{table,index,schema}.rs` 中构建内存元数据目录 `Catalog`，精确实现 SQLite 的 5 条类型亲和度（`TypeAffinity`）判定规则，厘清极其容易踩坑的 `INTEGER PRIMARY KEY` 与 `INT PRIMARY KEY` 差异，并建立严格的 **最终引擎的 Fail-Safe 兼容性防线**——遇到 `WITHOUT ROWID`、`AUTOINCREMENT`、`TRIGGER`、`VIEW`、`STRICT`、`CHECK`、`DEFAULT`、`GENERATED` 或复合主键时，绝不静默误读或破坏数据，而是以清晰的 `Error::UnsupportedFeature` 礼貌拒绝！

---

## 8.1 Page 1 的自举奇迹：`sqlite_schema` 的固定五列结构

打开一个陌生的 `.db` 文件时，数据库引擎面临着经典的“先有鸡还是先有蛋”问题：要读表，必须先知道表的结构；要知道表的结构，又必须先读存储结构信息的表。

SQLite 用极简主义一锤定音：**Page 1 的偏移 100 字节处永远是一棵 Table B+Tree 的根页**，它的表结构被硬编码在每一个 SQLite 引擎里，固定包含以下 5 列：

```sql
CREATE TABLE sqlite_schema(
  type     TEXT,     -- cols[0]: 'table' | 'index' | 'view' | 'trigger'
  name     TEXT,     -- cols[1]: 对象名称（表与索引共享命名空间，触发器另有命名空间）
  tbl_name TEXT,     -- cols[2]: 所属表名（对表自身而言 name == tbl_name）
  rootpage INTEGER,  -- cols[3]: 该表或索引 B-Tree 的 1-based 根页号；视图/触发器为 0 或 NULL
  sql      TEXT      -- cols[4]: 经 SQLite 规范化的 CREATE DDL 文本；隐式自动索引为 NULL
);
```

这个设计的惊艳之处在于：
1. **复用同一套 B+Tree 引擎**：无需为系统目录设计单独的二进制格式，上一章刚写好的 `scan_table_all(&pager, PageId::ROOT)` 直接就能把整个数据库的目录全部扫出来！
2. **目录自身也能无限扩展**：当数据库包含几百张表、Page 1 的 3988 字节装不下时，Page 1 会改写成 `TableInterior` (`0x05`) 根节点，必要时可以指向一个更大容量的普通子页，或者指向多个子页（第 9 章我们将专门处理 Page 1 的根页下沉分裂！）。
3. **单一真相来源（Single Source of Truth）**：SQLite 不以二进制 Rust/C 元数据结构体保存列定义，而是把能重新解析的 DDL 文本存在 `sql` 列里。官方会规范化部分 SQL（例如大写开头的 CREATE TABLE、移除 IF NOT EXISTS）；mini 则保存经过完整语法验证的 SQL 输入片段，而不是承诺字节级复制官方目录文本。表与索引共享命名空间，触发器名称可与表同名，当前引擎不支持触发器/视图。

---

## 8.2 SQLite 的 5 条类型亲和度（`TypeAffinity`）规则

与其他强类型关系数据库（如 PostgreSQL）不同，SQLite 采用**动态类型（Dynamic Typing）+ 列类型亲和度（Type Affinity）**模型：列上声明的类型名（比如 `VARCHAR(255)`、`BIGINT`、`DECIMAL(10, 2)` 甚至 `MY_SUPER_STRING`）并不会像 C/Rust 那样做死板的枚举匹配，而是通过**子串匹配**映射到 5 种亲和度之一！

以下是 SQLite 官方文档（Datatype In SQLite §3.1 "Determination Of Column Affinity"）规定的**严格按顺序执行**的 5 条判定规则：

| 优先顺序 | 声明类型名（转大写后）包含的子串 | 映射结果 (`TypeAffinity`) | 典型 SQL 声明示例 |
| :---: | :--- | :--- | :--- |
| 1 | 包含 `"INT"` | `Integer` | `INT`, `INTEGER`, `TINYINT`, `BIGINT`, `POINT` (!) |
| 2 | 包含 `"CHAR"` 或 `"CLOB"` 或 `"TEXT"` | `Text` | `VARCHAR(255)`, `CHARACTER(20)`, `NVARCHAR`, `TEXT` |
| 3 | 包含 `"BLOB"` 或没有声明类型 | `Blob` | `BLOB`, 省略类型 |
| 4 | 包含 `"REAL"` 或 `"FLOA"` 或 `"DOUB"` | `Real` | `REAL`, `DOUBLE`, `DOUBLE PRECISION`, `FLOAT` |
| 5 | 以上均不匹配 | `Numeric` | `NUMERIC`, `DECIMAL(10,5)`, `BOOLEAN`, `DATE`, `DATETIME` |

> **💡 SQLite 内核揭秘：`STRING` 和 `POINT` 在 SQLite 里分别是什么亲和度？**
> 这是一道经典的 SQLite 面试陷阱题：
> - 声明 `col STRING`：既不含 `INT`，也不含 `CHAR`/`CLOB`/`TEXT`，不含 `BLOB`，不含 `REAL`/`FLOA`/`DOUB`，最终落入第 5 条规则——**`Numeric` 亲和度**，而不是 `Text`！
> - 声明 `col POINT`：因为 `"POINT"` 里包含子串 `"INT"`，命中第 1 条规则——**`Integer` 亲和度**！
> - 声明 `col FLOATING POINT`：同样因为规则 1 优先于规则 4，包含 `"INT"`，所以竟然是 **`Integer`** 而非 `Real`！

用 SQLite 3.55.0 探测冲突的类型名：

```sql
CREATE TABLE t(a INTBLOB,b TEXTBLOB,c BLOB);
INSERT INTO t VALUES('001','001','001');
SELECT typeof(a),quote(a),typeof(b),quote(b),typeof(c),quote(c) FROM t;
```

官方输出 `integer|1|text|'001'|text|'001'`。由 mini 创建、写入并交接给官方 SQLite 查询，得到相同结果。这说明 INT 和 TEXT 的判定都应先于 BLOB。在 `src/catalog/table.rs` 中，类型字符串为空视为省略类型；Parser 对显式空引用类型另作拒绝，避免将两者混淆：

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
1. 完整声明类型的实际名称必须大小写不敏感地**精确等于 `"INTEGER"`**。词法符号之外的空白不属于类型名；引用类型内部的空格则不能 trim（例如 `"INTEGER "`、`INT`、`BIGINT`、`SMALLINT`、`UNSIGNED INTEGER` 都不是精确 INTEGER）；
2. 该列是表的**单列主键**（可以是列级 `id INTEGER PRIMARY KEY`，也可以是表级单列 `PRIMARY KEY (id)`，但**不能是复合主键** `PRIMARY KEY (id, name)`）；
3. 不能使用列级 `INTEGER PRIMARY KEY DESC`（历史例外，不会成为 `rowid` 别名；表级 `PRIMARY KEY(id DESC)` 不受此例外影响）；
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

因此，最终版 `mini-sqlite` 在 `Catalog::load()` 中设置防御性的兼容边界：将错误严格区分为两类——
- **`Error::Corrupt`**：磁盘文件结构本身损坏（如列数不为 5、表 `rootpage == 0`、根页越界或目录身份不一致）；
- **`Error::UnsupportedFeature`**：使用了无法完整解析或解释的 SQLite DDL，或者使用了 `mini-sqlite` 当前子集之外的高级特性！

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

**阶段说明**：ch8 首先采用临时目录文本解析器；ch9、ch10 延续这一阶段，ch11 添加词法器，ch12 将目录迁移到同一 SQL Parser。下面的目录防御检查、AST 转换以及完整 CLI 实验展示最终 main 或 ch12 之后的实现，并不意味着 ch8 已实现所有这些守卫。ch8 的独立实验使用其实际标签源码。

打开 `src/catalog/schema.rs`，看看 `Catalog::load()` 如何用清晰的两阶段流程从 Page 1 自举整个目录：

```rust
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
```

> **🦀 Rust 惯用法与避坑：为什么索引要先收集进 `pending_indexes`，再在第二趟循环中解析？**
> 在 `sqlite_schema` 中，并不能保证所有 `table` 记录的 `rowid` 都一定排在所有 `index` 记录之前（例如经过 `ALTER TABLE` 或手动重排后，某个索引条目的 `rowid` 可能先于目标表出现）。把索引先暂存到 `pending_indexes`，等所有 `TableMeta` 都解析完毕后再统一做 `tbl.find_column(&col_name)` 绑定，既彻底消除了顺序依赖，又能精准检测“悬空索引指向不存在的表”的损坏场景。

---

## 8.6 解析 `sqlite_schema` 中的 DDL：一个共享语法入口，而非两个近似的解析器

第一版目录自举曾使用独立的文本切分器：手工寻找左括号和右括号、按顶层逗号拆列，再用大写字符串搜索约束词。它的优点是第 8 章的存储模块不用依赖稍后才详细讲解的 SQL Parser；然而生产中的一个关键约束却在这里被破坏了：**创建 DDL 的语法与重开数据库时解析 DDL 的语法必须完全一致**。

审查时发现了这样一组实实在在的反例：

```sql
CREATE TABLE t(a INTEGER);
CREATE INDEX nonunique_idx ON t(a);
INSERT INTO t VALUES(1),(1);
```

旧目录解析器使用 `prefix_up.contains("UNIQUE")` 确定索引是否唯一。第二条 SQL 中，NONUNIQUE_IDX 虽然只是一个索引名字，却包含子串 UNIQUE，于是 `IndexMeta.unique` 被错误设为 true。官方 SQLite 接受两个相同索引键（它们有不同 rowid），旧实现却错误地拒绝了第二个插入。更糟的是，错误的元数据还可能影响索引创建回填、外部 SQLite 生成文件的重开与后续数据维护。

再把这个反例稍微变化：

```sql
CREATE TABLE unique_table(a INTEGER);
CREATE /* UNIQUE */ INDEX ordinary_idx ON unique_table(a);
CREATE INDEX "UNIQUE" ON unique_table(a);
CREATE INDEX "paren(index) UNIQUE" ON unique_table(a);
```

这四条 CREATE INDEX 都是普通索引，而不是唯一索引。关键字处在注释或标识符内部，不具有约束语义。若使用 `sql.find('(')`，最后一个索引名中的左括号又会让我们误以为已经进入列清单。因此最终实现把真实 token parser 引入目录层：第 11 章实现 Lexer，第 12 章实现 Parser 并接入 Catalog。本章先比较目录接口的两种实现。这是一次必要的教学顺序调整：存储仍然从字节开始，但目录不能依赖脆弱的第二套 SQL 文法。

### 8.6.1 目录行的身份与根页约束

在最终版（ch12 起的共享解析路径）中，以下防御检查不可缺少。早期 ch8 阶段用手工 SQL 分割和未经充分检查的页号转换演示自举机制，不具有这里的完备目录校验。

从磁盘解码 row value 时看到 `rootpage` 是 `i64`，但页号结构 `PageId` 内部是 `u32`。这里千万不要写成 `PageId::new(n as u32)`。例如恶意或损坏记录中的 4294967298（$2^{32}+2$）会经截断变成 2，指向一个完全不同的真实用户页。我可能把错误目录的表写进另一张表的树，且这次错误未必会立即触发 I/O 越界。

因此首先执行 `u32::try_from`，其次拒绝 Page 1 作为用户表或索引根页，最后检查上界 `reader.page_count()`。这里必须使用调用者事务视角的 PageReader，不能直接以主数据库文件当前长度为上界，否则 WAL 中已经提交的新页但尚未 Checkpoint 的合法页可能被误拒绝。

目录扫描阶段还维护两个集合：ASCII 大小写折叠后的对象名称，已使用的表/索引根页。表与索引共享一个名称命名空间，共用一页作为根也不合法。表行的 `tbl_name` 必须与自己的 `name` 一致。目录列里的名称和 SQL 内部各自独立提供的名称还需要交叉比对，否则攻击者或损坏的记录可能诱导目录错误地把某个索引的写操作分派到另一个表。

下表总结了 v3 的身份验证：

| 目录风险 | 验证规则 | 失败后处理 |
| :--- | :--- | :--- |
| rootpage 超过 u32 | `u32::try_from(n)` | Corrupt |
| 用户对象根页指向 Page 1 或当前视图外 | `1 < rootpage <= page_count()` | Corrupt |
| 表/索引同名或大小写不同但实为同名 | `HashSet<String>` 保存小写名 | Corrupt |
| 两个目录对象拥有同一根页 | `HashSet<PageId>` 检查重复 | Corrupt |
| 表的 name 与 tbl_name 不匹配 | `eq_ignore_ascii_case` | Corrupt |
| 列清单、对象类型或 SQL 身份不匹配 | 结构化 AST 与目录身份交叉校验 | 错误退出 |
| 无法解释的 DDL 语法 | 不自动回退到猜测或忽略 | UnsupportedFeature 或 Corrupt |

这些约束不仅是 CREATE TABLE 的输入校验，也是打开官方 SQLite 数据库时的保护性校验。对不受支持的合法 SQL 与损坏 DDL，有些语法错误只能保守地归类为 UnsupportedFeature；不能在没有完整 SQLite 语法覆盖的情况下假装总能区分两者。我们的可观察保证是：不从无法解释的文本构造可写目录，错误必须向上传播。

### 8.6.2 一个入口解析有效 AST

这里的 `parse_schema_statement` 直接调用 `src/sql/parser.rs` 的 `parse_one_statement`，要求单条完整语句：

```rust
fn parse_schema_statement(sql: &str, name: &str) -> Result<Statement> {
    parse_one_statement(sql).map_err(|err| match err {
        Error::UnsupportedFeature(_) => err,
        Error::Schema(_) => Error::Corrupt(format!("invalid schema '{name}': {err}")),
        _ => Error::UnsupportedFeature(format!("unsupported schema '{name}': {err}")),
    })
}
```

它接受单个 SQL Statement，并且消费完整的语句内容。若末尾还有 `WHERE ...`（部分索引）、`STRICT`、`WITHOUT ROWID` 等未实现的子句，共享解析器不会只提取前缀成功就忽略尾部。这样，旧实现中的手工逗号切分与「是否包含某关键词」的片段式推测全部被替换。

引擎识别的数据结构来自 AST 而不是未验证的字符串。举例来说，`DECIMAL(10,2)` 是一个包含两个数值参数的声明类型，不是两个列定义。带引号的名称（例如 `"item,id"`）来自一个识别好的标识符 Token；内容里的逗号不参与列清单的语法定界。键字 UNIQUE 也只有出现在 CREATE 后的合法语法位置时，才会令 `CreateIndexStmt.unique = true`。

这里展示的是最终实现以及第 12 章接入共享 Parser 后的代码，而非第 8 章教学标签的原样代码。第 8 章教学阶段仍用局部文本解析器进行只读目录自举，ch11 引入 Lexer，ch12 才引入共享 Parser。请勿把前一阶段的临时解析器作为任意外部 schema 的完备安全边界，更不要基于它直接实现 SQL 写入。

### 8.6.2.1 为什么词法上的关键字误判会变成文件格式问题

在关系数据库中，SQL 语法不是存储格式之外的一个附属功能：SQLite 将能重新解析的 CREATE SQL 存放在系统目录里，重开数据库时必须重新解析它。因此错误地接受一条 DDL，即使它尚未修改任何用户数据，也可能让官方 SQLite 无法正常读取整份 Schema。

v4 的实际回归使用两个例子：`CREATE TABLE t(default TEXT)` 以及 `CREATE INDEX between ON existing(v)`。早期 Lexer 仅识别自己支持的语法关键字，DEFAULT 和 BETWEEN 被误当作名称，最终存入目录的 CREATE SQL 在官方 SQLite 中报语法错误。v4 维护 SQLite 官方关键字表，并在名称位置要求这些词必须明确引用。对于合法的 `CREATE TABLE "select"("default" INTEGER)`，Lexer 识别成 QuotedIdent 而非 SELECT/DEFAULT 关键字。

只要 Catalog 与普通 DDL 使用同一个 Parser，即使外部库中有损坏的未引用关键字 SQL，或者合法 SQLite 库使用本项目未实现的关键字回退机制，也会拒绝继续写入。不是所有合法 SQLite DDL 都属于我们的明确子集；安全拒绝优于静默解释。

下表概括目录身份规则的扩充：

| 场景 | 本项目行为 |
| :--- | :--- |
| 裸 `default`、`between` 等关键词作为新名称 | 语法拒绝，主库未变 |
| 引用关键词 `"select"`、`[group]` | 支持 |
| 双引号内 `"a""b"` 或反引号内双写闭符号 | 解码逻辑名称，对应原始 Span 不变 |
| 引号中的 Unicode 名称 | 逐 UTF-8 字符读取，目录名称与 SQL 身份一致 |
| 外部库允许裸关键词的上下文回退 | 明确不支持，不试图猜测 |
| 原始 SQL 文本含 NUL | 语法拒绝，避免 C 端解析截断 |

原始 raw_sql 保留合法的引号和内部转义，而目录 `name` 字段存储解码后的名称；例如 `CREATE TABLE "a""b"(v INTEGER)` 的 name 字段为实际的 a"b，不带外侧引号、内部只保留一个双引号。重开时共享 Parser 解码同样的名称，再和目录字段做交叉验证。这就是为何不能通过简单的字符串 replace 去掉所有引号：那会改变真实对象名。

可在最终版本运行：

```bash
cargo test --offline --locked --test identifier_regression quoted_keywords_and_escaped_names_roundtrip_through_sqlite_schema
cargo test --offline --locked --test identifier_regression external_quoted_schema_and_keyword_fallback_are_handled_fail_closed
```

这两项实际使用 SQLite CLI 创建和重开数据库，验证引用后关键词、含双引号和反引号的名称、方括号名称、Unicode 名称的 DDL 与 DML 往返，以及外部库在未支持的上下文回退情况下主文件保持原字节不变。

### 8.6.3 将 CREATE TABLE AST 转换为列元数据

列 AST 的 `primary_key` 不能仅靠最后检查 bool 计数。比如 `a INTEGER PRIMARY KEY PRIMARY KEY` 只有一列，两次声明最终都会令同一个布尔值为 true；事后计算一共有几列 primary_key 根本发现不了重复声明。因此 parser 在读取每个 PRIMARY KEY token 时维护全表状态 `primary_declared`。重复出现时在 AST 完成前立刻报错。列级和表级 PRIMARY KEY 共用该状态，且表级单列 PRIMARY KEY 解析结束后还必须查找实际存在的目标列。

目录读取 AST 后，再用与 DDL 执行对称的支持范围检查决定 rowid 别名。下面是一段完整的目录表转换函数：

```rust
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
            col.primary_key && col.declared_type.eq_ignore_ascii_case("INTEGER");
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
```

列级 `INTEGER PRIMARY KEY DESC` 是 SQLite 的历史例外：它不是 rowid 别名，需隐式索引，本实现明确拒绝。表级 `PRIMARY KEY(id DESC)` 则不同，只要 id 的声明类型为精确 INTEGER，仍可为 rowid 别名；表级单列定义由 parser 折叠进对应 ColumnDef。普通 `INTEGER PRIMARY KEY ASC` 同样支持。对于复合主键、未知列引用或多次主键声明，我们不会产出一个不完整的 TableMeta。

`ColumnDef.unique` 表示用户明确的列级 UNIQUE，`ColumnMeta.unique` 表示已经验证过的逻辑唯一性（在本子集里只可能是 rowid 主键列）。不应把所有 PRIMARY KEY 在 AST 中直接设成 `unique=true`，否则 DDL 保护层会把合法 rowid 别名也当成需要禁用的隐式索引。

### 8.6.4 CREATE INDEX AST 转换与索引列解析

```rust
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
```

注意两个检查：第一，Schema 行的 name 与实际 AST 中 index name 必须一致；第二，Schema 行的 tbl_name 已用于找到 TableMeta，AST 中 `table_name` 也必须匹配。这样无法通过篡改两套来源中的一个，让程序错误地使用另外一张表的列序号。

索引列的 `table_col_idx` 已映射到 Catalog 中的实际列号，而排序方向由 AST 的 `SortOrder` 提供。二级索引查找无需在运行期重复字符串解析。当前只支持普通列索引，包括 BINARY 排序规则与 ASC/DESC；非 BINARY collation、表达式索引和部分索引属于明确拒绝的子集。

### 8.6.5 再次尝试普通索引反例

在最终版本仓库根目录，使用临时数据库执行以下命令：

```bash
lab=$(mktemp -d)
sqlite3 "$lab/test.db" \
  'CREATE TABLE unique_table(a INTEGER); CREATE INDEX nonunique_idx ON unique_table(a); INSERT INTO unique_table VALUES(1),(1);'
cargo run --offline --locked --quiet -- "$lab/test.db" \
  'INSERT INTO unique_table VALUES(1); SELECT a FROM unique_table ORDER BY a;'
sqlite3 "$lab/test.db" 'PRAGMA integrity_check; SELECT a FROM unique_table;'
```

官方 SQLite 预期读取三条相同普通索引值，`PRAGMA integrity_check` 返回 ok；mini-sqlite 默认显示一个列标题 a，之后三行均为 1。这项实验证明目录中普通索引不会被名称改变唯一性。反过来把声明改成真正的 CREATE UNIQUE INDEX，再插入重复非 NULL 键，应当报错。

同样可直接运行阶段回归：

```bash
cargo test --offline --locked --test schema_dml_regression index_type_is_parsed_from_header_tokens_not_name_or_comment
cargo test --offline --locked --test schema_dml_regression table_level_integer_primary_key_stays_a_rowid_alias_after_reopening
cargo test --offline --locked --test schema_dml_regression catalog_refuses_malformed_or_uninterpreted_schema_without_mutating_files
```

最后一个测试使用官方 sqlite3 的 writable_schema 修改**测试生成的临时副本**，故意造出错误目录：名字错位、重复根页、越界页号、错误主键声明或不支持的表达式。随后检验打开/写操作失败，原文件字节完全不变。这类故障注入不能在正常业务数据库上执行。它把「Fail-Safe」从抽象愿景变成了可以重复观察的行为。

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
> sqlite3 -box :memory: "
>   CREATE TABLE t_integer(id INTEGER PRIMARY KEY, v TEXT);
>   CREATE TABLE t_int(id INT PRIMARY KEY, v TEXT);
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

**本章对应教学标签：`ch8`**。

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
   用 `parse_create_table_ddl()` 解析 `CREATE TABLE orders(title TEXT, order_id INTEGER, PRIMARY KEY (order_id))`，检查 rowid 别名；在 ch8 阶段将 INTEGER 改为 INT 时临时元数据解析器不会把它当 rowid 别名，但不能保证直接拒绝，真实 SQLite 文件包含的隐式 autoindex 会由 Catalog 拦截。回到 ch12 或最终版再断言直接解析 INT PK 返回 `Error::UnsupportedFeature`。
4. **动手把官方库里的任意表打印成漂亮表格**：
   结合第 7 章和第 8 章，写一个小工具函数：给定属于当前兼容子集的官方 `sqlite3` 文件路径，调用 `Catalog::load()` 列出所有表，然后对每张表调用 `scan_table_all()`，当 `table.rowid_alias_col == Some(idx)` 时把 `rowid` 填回 `cols[idx]`，用相同列名与行数据生成表格。历史短 Record 应先由 TableMeta 做逻辑行物化，然后补回 rowid 别名；不支持的 schema 明确报错！

### 类型名中的空格会改变表结构

在最终 `main` 运行 `cargo test --offline --locked --test v6_sql quoted_type_with_trailing_space`。`"INTEGER "` 中的末尾空格属于引号内的类型名。它仍具有整数亲和性，但没有精确匹配 `INTEGER`，所以不能省略普通主键的隐式索引。本引擎尚未实现这种索引，建表和目录加载都会拒绝它。

同一个 Parser 将原始声明类型的 span 交给 Catalog，例如 `FOO /* TEXT */ BAR` 的中间注释参与 SQLite 的字符串亲和性判定，`FOO /* TEXT */` 的尾随注释却不在类型 span 中。对单个非空引用类型保留解码后的精确拼写；复杂或空引用类型明确拒绝，不能用 trim、拼接 token 或猜测亲和性再继续写库。详见第 12 章新增实测及 `main` 中的 `cargo test --offline --locked --test v6_type_affinity_edges`，其中包含重开外部文件、写入与索引完整性检查。

<!-- measured:8 -->

**本机实测**　将目录表投影为类型、名称和根页号，按根页号排序。

```text
table|t_integer|2
table|t_int|3
index|sqlite_autoindex_t_int_1|4
```

<!-- end:8 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch8`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch8
cargo test --offline --locked --test chapter_08
cargo test --offline --locked
```

下面是 `ch8` 中的 `tests/chapter_08.rs` 全文。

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

#[test]
fn ordinary_index_name_does_not_imply_unique() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER); CREATE INDEX nonunique_idx ON t(a); INSERT INTO t VALUES(1),(1)").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let catalog = Catalog::load(&p).unwrap();
    assert_eq!(catalog.indexes[0].name, "nonunique_idx");
    assert!(!catalog.indexes[0].unique);
}

#[test]
fn catalog_materializes_short_records_after_add_column() {
    use mini_sqlite::{storage::btree::scan_table_all, types::Value};
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let rows = scan_table_all(&p, table.root_page).unwrap();
    let raw = rows[0].1.clone();
    assert_eq!(raw.len(), 1, "ALTER TABLE need not rewrite old records");
    let logical = table.materialize_row(raw).unwrap();
    assert_eq!(logical.len(), 2);
    assert!(logical[0].bit_identical(&Value::Integer(1)));
    assert!(logical[1].is_null());
    assert!(table.materialize_row(vec![Value::Null; 3]).is_err());
}

#[test]
fn table_catalog_lookup_is_ascii_case_insensitive() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE People(Name TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let catalog = Catalog::load(&p).unwrap();
    assert!(
        catalog
            .find_table("people")
            .unwrap()
            .find_column("name")
            .is_some()
    );
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
