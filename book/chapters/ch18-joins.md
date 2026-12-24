# 第 18 章：多表连接：Nested Loop Join 与 `LEFT JOIN` 陷阱

## 18.1 `LEFT JOIN` 中绝不能乱移 `WHERE`！

看看下面两条极易混淆的查询：

```sql
-- 查询 A：ON 条件过滤右表，未匹配行仍保留并补 NULL
SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id AND o.amount > 100;

-- 查询 B：WHERE 严格在 JOIN 之后执行，会把右表补齐的 NULL 行直接过滤掉！
SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE o.amount > 100;
```

在 `LogicalPlan::from_bound_select()` 中，我们用树结构天然锁死这个不变量：**外层 `Filter`（`WHERE`）节点永远构建在所有 `Join` 节点之上**，从架构层面杜绝错误谓词下推！

## 18.2 作用域向量 `ScopeRows` 与 `NullRow` 补齐

执行层为当前查询维护一个长度等于表数量的 `ScopeRows = Vec<Option<(RowId, Vec<Value>)>>`：
- 左表每取出一行，遍历右表寻找满足 `ON`（`eval_predicate` 返回 `TruthValue::True`）的行并合并作用域槽位；
- 若右表无任何匹配行且连接类型为 `JoinKind::Left`，则保留右表槽位为 `None`——当投影或 `WHERE` 读取该槽位列时，`eval_expr` 自动返回 `Value::Null`！

> **🔬 动手与 sqlite3 互测**
> `tests/differential.rs` 同时对比 `INNER JOIN`、`LEFT JOIN`、`LEFT JOIN ... WHERE o.amount > 100.0` 与 `LEFT JOIN ... WHERE o.amount IS NULL` 的**保留重复计数多重集合（Multiset）**，与官方 `sqlite3` 分毫不差！本章对应 Git Tag：`ch18-joins`。
