# 第 13 章：Binder、类型亲和性、NULL 三值逻辑与精确比较

## 13.1 为什么绝不能直接对 `Value` 派生 `PartialEq` 和 `Ord`？

这是新手写 Rust 数据库最隐蔽、最致命的语义陷阱之一。请看下面四条官方 `sqlite3` 实测结果：

```sql
CREATE TABLE t(v INTEGER);
INSERT INTO t VALUES(1);
SELECT NULL = NULL, 1 = 1.0, 1 = '1', v = '1', 9007199254740993 = 9007199254740992.0 FROM t;
-- 官方 SQLite 输出：NULL|1|0|1|0
```

如果图省事给 `Value` 加上 `#[derive(PartialEq, Ord)]` 并把整数统一 `as f64` 比较，**这五列至少错四列**：
1. Rust `Null == Null` 返回 `true`，而 SQL 必须返回 `Unknown`（`NULL`）！
2. Rust `Integer(1) != Real(1.0)` 返回 `false`，而 SQL 返回 `1`！
3. `1 = '1'`（无亲和性）返回 `0`，而 `v = '1'`（`v` 具有 `INTEGER` 亲和性）返回 `1`！
4. `9007199254740993_i64 as f64 == 9007199254740992.0_f64` 为 `true`（超过 $2^{53}$ 后丢失精度！），而 SQLite 精确返回 `0`！

## 13.2 四场景分离与零损失 `cmp_int_real`

我们在 `src/sql/` 中把比较语义彻底拆分为独立模块：
- **`truth.rs`**：Kleene 三值逻辑 `TruthValue { True, False, Unknown }`（`WHERE`/`ON`/`HAVING` 只在 `is_true()` 时放行）。
- **`affinity.rs`**：严格实现 SQLite 5 步列类型亲和性转换规则。
- **`comparison.rs`**：提供无损 `cmp_int_real(i: i64, f: f64) -> Ordering`：

```rust
pub fn cmp_int_real(i: i64, f: f64) -> Ordering {
    if f < -9_223_372_036_854_775_808.0 { return Ordering::Greater; }
    if f >= 9_223_372_036_854_775_808.0 { return Ordering::Less; }
    let trunc_i = f.trunc() as i128;
    match (i as i128).cmp(&trunc_i) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            let fract = f - f.trunc();
            if fract > 0.0 { Ordering::Less }
            else if fract < 0.0 { Ordering::Greater }
            else { Ordering::Equal }
        }
    }
}
```

- **明确区分两个入口**：`eval_sql_comparison()` 服务于 `WHERE`/`ON`/`SELECT` 表达式；`compare_storage_values()`（严格全序 `NULL < Numeric < Text < Blob`）服务于 `ORDER BY`、`GROUP BY` 等价分组与 **Index B-Tree** 键序，保证走索引与全表扫描结果 100% 一致！

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test review_reference_cases review_case_3`，精确断言输出 `NULL|1|0|1|0`。本章对应 Git Tag：`ch13-binder-3vl`。
