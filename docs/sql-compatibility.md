# SQL 语法与执行语义规范

## 1. 动态类型、类型亲和性（Affinity）与比较语义

`mini-sqlite` 严格区分以下四类比较场景，绝不将 Rust 原生 `PartialEq`/`Ord` 直接用于 SQL 求值：

1. **表达式与 `WHERE / ON / HAVING` 过滤（三值逻辑 `TruthValue`）**
   - 任何操作数为 `NULL` 时，`=`, `!=`, `<`, `<=`, `>`, `>=` 均产出 `TruthValue::Unknown`（`IS NULL` / `IS NOT NULL` 除外）。
   - `WHERE`、`JOIN ON` 与 `HAVING` 仅当谓词求值为 `TruthValue::True` 时保留行。
   - **列亲和性转换**：当列具有 `INTEGER` / `NUMERIC` / `REAL` / `TEXT` 亲和性且与字面量或表达式比较时，按 SQLite 规则先向目标亲和性尝试无损转换（例如 `INTEGER` 列 `v = '1'` 将 `'1'` 转为 `1` 后比较得 `True`，而无亲和性的字面量 `1 = '1'` 不跨类转换得 `False`）。
   - **精确 `i64` 与 `f64` 混合比较**：采用 IEEE-754 指数/尾数精确比对，绝不将 `i64` 粗暴强转为 `f64`，确保 `9007199254740993 = 9007199254740992.0` 返回 `False`，而 `1 = 1.0` 返回 `True`。
2. **`ORDER BY`、B-Tree 索引键与 `GROUP BY` 分组等价（全序存储比较）**
   - 遵循严格全序：`NULL < Numeric (i64/f64 精确混合序) < Text (BINARY Collation) < Blob`。
   - 在 `ORDER BY`、`GROUP BY` 与唯一索引/普通索引键排序中，`NULL` 与 `NULL` 位于同一等价位置（默认 `ASC` 下 `NULLS FIRST`）。

## 2. 关键语句边界语义

- **`INTEGER PRIMARY KEY`**：作为底层 B-Tree `rowid` 的精确别名；在磁盘 Record 载荷中该列位置存储为 `NULL`（Serial Type `0`）以节省空间并与官方 `sqlite3` 一致。插入 `NULL` 时自动分配 `max_rowid + 1`（空表为 `1`）；允许显式插入负数 `rowid`。注意：`INT PRIMARY KEY` 不作为 `rowid` 别名（按普通整数列 + 唯一性处理或明确区分）。
- **两阶段 `UPDATE` 与 `DELETE`**：统一先扫描收集满足 `WHERE` 的目标 `rowid` 列表（及新行值），再脱离扫描游标执行 B-Tree 更新与二级索引同步维护，彻底避免 `UPDATE users SET id = id + 1` 的游标重复访问（万圣节问题）。
- **`LEFT OUTER JOIN`**：严格保持 `ON` 连接条件与外层 `WHERE` 过滤条件的两阶段顺序——仅当右表无任何满足 `ON` 的行时生成一行右表全 `NULL` 的补齐行，随后再交由外层 `WHERE` 过滤。
- **`GROUP BY` 与聚合函数**：先按分组键排序（Sort-Based Grouping），再对相邻等价组执行流式累加器（`COUNT(*)`, `COUNT(expr)`, `SUM`, `AVG`, `MIN`, `MAX`）；无 `GROUP BY` 时空输入表仍返回单行聚合结果（如 `COUNT(*) = 0`, `SUM = NULL`），有 `GROUP BY` 时空输入表返回 0 行。
- **语句冲突处理（`ABORT`）**：单条语句执行多行修改中途违反唯一性/主键约束时，回滚该语句已产生的所有修改，保持当前显式事务仍处于活跃可继续或可回滚状态。
