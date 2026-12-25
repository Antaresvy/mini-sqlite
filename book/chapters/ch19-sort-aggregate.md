# 第 19 章：临时排序器（Sorter）、排序分组 `GROUP BY` 与聚合器

> **运行版本**　章末独立实验使用 `ch19`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **本章目标**：在上一章打通多表 `JOIN` 之后，我们的查询引擎已经能够把任意关系表拼装成宽行流。然而，分析型查询最核心的“临门一脚”——`ORDER BY`、`GROUP BY`、`HAVING`、五大聚合函数（`COUNT` / `SUM` / `AVG` / `MIN` / `MAX`）、`DISTINCT` 以及 `LIMIT / OFFSET`——尚未落地。本章将采用渐进式推导的方式，从“为什么流式分组会崩溃”出发，一步步构建 `EphemeralSorter`、`Accumulator`、排序分组归约器与完整的 VDBE 字节码管线，并复盘一个在 `ORDER BY COUNT(*) DESC` 场景下真实爆发的 **P1-2 级缺陷**。

---

## 19.1 开场问题：为什么不能对未排序输入做“流式分组”？

假设电商数据库里有一张订单表 `orders(dept TEXT, amount INTEGER)`，扫描出来的 6 行数据如下：

| 扫描序号 | `dept` | `amount` |
| :---: | :---: | :---: |
| 1 | `'A'` | `10` |
| 2 | `'B'` | `20` |
| 3 | `'A'` | `30` |
| 4 | `'C'` | `40` |
| 5 | `'B'` | `50` |
| 6 | `'A'` | `60` |

现在用户执行：

```sql
SELECT dept, COUNT(*), SUM(amount)
FROM orders
GROUP BY dept;
```

很多初学者在写第一个 SQL 引擎时，会下意识地写出“单遍流式分组（Naive Streaming Group-By）”逻辑：只在内存里维护一个 `current_key: Option<Value>` 和当前组的累加器；每来一行，如果 `row.dept == current_key` 就累加，否则把当前组吐出并重置累加器。

把上面的输入 `[A, B, A, C, B, A]` 喂给这个朴素实现，灾难立刻发生：

| 时刻 | 输入行 | `current_key` 变化 | 吐出的错误分组 |
| :---: | :---: | :---: | :---: |
| t1 | `(A, 10)` | `None -> A` | — |
| t2 | `(B, 20)` | `A -> B` | 提前冲刷 `(A, 1, 10)` |
| t3 | `(A, 30)` | `B -> A` | 提前冲刷 `(B, 1, 20)` |
| t4 | `(C, 40)` | `A -> C` | 提前冲刷 `(A, 1, 30)` |
| t5 | `(B, 50)` | `C -> B` | 提前冲刷 `(C, 1, 40)` |
| t6 | `(A, 60)` | `B -> A` | 提前冲刷 `(B, 1, 50)` |
| EOF | — | flush | 最后吐出 `(A, 1, 60)` |

结果竟然吐出了 **3 组 `A` 和 2 组 `B`**，完全违背了 `GROUP BY` 的数学定义！

要让相同分组键的行汇聚到同一个桶里，工业界数据库只有两条经典路径：
1. **Hash-Based Grouping（哈希分组）**：用哈希表把相同的 `group_key` 映射到同一个累加器。但 SQLite 的动态类型与排序规则（`Collation`）要求 `1` 与 `1.0` 在数值比较上等价、不同存储类有严格全序，给 `Value` 正确实现满足 `a == b => hash(a) == hash(b)` 的 `Hash` 极易埋雷（比如 `i64(1)` 与 `f64(1.0)` 的位模式完全不同！）。
2. **Sort-Based Grouping（排序分组）**：先按分组键执行与 SQLite 完全一致的全序比较排序（`compare_storage_values`），把所有等价的分组键物理上聚拢成连续切片 `[A, A, A, B, B, C]`，再线性扫描切分相邻等价组。

> **💡 SQLite 内核揭秘：为什么 SQLite 偏爱 Sort-Based Grouping？**
> 官方 SQLite 至今没有 Hash Join，也没有通用的 Hash Aggregate，而是坚定地采用 **Sorter + Sort-Based Grouping**。原因有三：第一，SQLite 的嵌入式内存预算极紧，外部归并排序（External Merge Sort）可以平滑溢写到临时文件，内存上限完全可控；第二，若分组键上恰好存在 B-Tree 索引，优化器甚至可以直接省略排序步骤，退化为有界辅助状态的流式分组（仍需保存当前键、累加器和必要的值）；第三，复用全序比较函数 `compare_storage_values` 天然保证了 `1` 与 `1.0`、以及自定义 `Collation` 下的等价性，彻底杜绝哈希不一致 Bug。

---

## 19.2 SQL 逻辑求值顺序与物理管线全貌

在动手写代码之前，必须把 SQL 标准的逻辑求值顺序刻进骨子里。很多人把 `LIMIT` 放到 `ORDER BY` 之前，或者在 `WHERE` 里误算聚合函数，导致结果南辕北辙。

以下七步描述 SELECT 的逻辑结果，而不是每条查询都必须执行的物理轨迹。优化器可以在保持语义时改变工作顺序，零 LIMIT 等例外可直接停止。

```text
[1] FROM / JOIN        ── 驱动表扫描与连接，产出原始宽行 ScopeRows
       │
       ▼
[2] WHERE              ── 行级过滤（不可包含聚合函数，3VL 仅保留 True）
       │
       ▼
[3] GROUP BY / HAVING  ── 按分组键排序聚拢 -> 组内求值 HAVING 过滤整组
       │
       ▼
[4] SELECT 投影         ── 在组上下文（或行上下文）中求值输出列
       │
       ▼
[5] DISTINCT           ── 按投影行去重（使用 SQLite 全序等价比较）
       │
       ▼
[6] ORDER BY           ── 按排序键（允许隐藏列与聚合表达式！）全序重排
       │
       ▼
[7] LIMIT / OFFSET     ── 最后才跳过前 offset 行并截断至多 limit 行
```

请特别留意步骤 `[4]`、`[6]`、`[7]` 之间的微妙关系：
- **隐藏排序列**：`SELECT name FROM users ORDER BY age DESC` 中，`age` 并不在 `SELECT` 投影列表里！如果先投影丢弃了 `age`，到第 6 步就无从排序。因此排序器必须把 **`(sort_keys, payload_row)`** 成对暂存。
- **聚合后按聚合值排序**：`SELECT v, COUNT(*) FROM t GROUP BY v ORDER BY COUNT(*) DESC`，或者更极端地 `SELECT v FROM t GROUP BY v ORDER BY SUM(x) DESC`——排序键本身是一个**只能在分组内部求值的聚合表达式**！这正是本章第 19.6 节真实踩坑案例 **P1-2** 的核心主角。
- **结果分页必须依据最终排序次序**：对正 LIMIT 的排序查询不能先截断任意物理行再排序。当前常规投影先去重后排序；聚合路径在 AggBufEval 内排序，然后按投影去重。若重复投影的隐藏排序键各不相同，应避免依赖该实现与 SQLite 选择的代表组一致。

---

## 19.3 临时排序器 `EphemeralSorter` 的设计与实现

在 `src/vdbe/sorter.rs` 中，我们为 VDBE 虚拟机打造了轻量、自包含的内存临时排序器 `EphemeralSorter`，支撑 `SorterOpen`、`SorterInsert`、`SorterSort`、`SorterData`、`SorterNext` 五条字节码指令。

```rust
// src/vdbe/sorter.rs
use std::cmp::Ordering;

use crate::catalog::SortOrder;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::types::Value;

/// In-memory ephemeral sorter backing VDBE `SorterOpen / SorterInsert / SorterSort / SorterNext`.
pub struct EphemeralSorter {
    orders: Vec<SortOrder>,
    rows: Vec<(Vec<Value>, Vec<Value>)>, // (sort_keys, payload_row)
    cursor: usize,
}

impl EphemeralSorter {
    pub fn new(orders: Vec<SortOrder>) -> Self {
        Self {
            orders,
            rows: Vec::new(),
            cursor: 0,
        }
    }

    pub fn insert(&mut self, keys: Vec<Value>, payload: Vec<Value>) {
        self.rows.push((keys, payload));
    }

    pub fn sort(&mut self) {
        let orders = &self.orders;
        self.rows.sort_by(|(ka, _), (kb, _)| {
            for (i, (a, b)) in ka.iter().zip(kb.iter()).enumerate() {
                let mut ord = compare_storage_values(a, b, Collation::Binary);
                if orders.get(i) == Some(&SortOrder::Desc) {
                    ord = ord.reverse();
                }
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        self.cursor = 0;
    }

    pub fn next_row(&mut self) -> Option<(&[Value], &[Value])> {
        if self.cursor >= self.rows.len() {
            return None;
        }
        let idx = self.cursor;
        self.cursor += 1;
        Some((&self.rows[idx].0, &self.rows[idx].1))
    }

    pub fn has_more(&self) -> bool {
        self.cursor < self.rows.len()
    }
}
```

这段 57 行的代码藏着三个非常值得品味的工程细节：

1. **键与载荷分离 `Vec<(Vec<Value>, Vec<Value>)>`**：
   每一项由 `(sort_keys, payload_row)` 组成。`sort_keys` 专供比较，哪怕 `ORDER BY` 引用了 `SELECT` 中未输出的隐藏列、或者复杂算术表达式 `price * qty`，都会在 `SorterInsert` 之前求值并放入 `keys`；而 `payload_row` 只保存最终要吐给用户的 `SELECT` 投影列。排序完成后，`SorterData` 直接把 `payload` 拷进输出寄存器即可，完全不需要回表重算。
2. **逐列独立控制 `ASC` / `DESC`**：
   多列排序 `ORDER BY dept ASC, salary DESC` 时，比较器按列索引 `i` 依次调用 `compare_storage_values(a, b, Collation::Binary)`；只有当第 `i` 列配置为 `SortOrder::Desc` 时才调用 `ord.reverse()`，遇到第一个非 `Ordering::Equal` 的列立即短路返回。
3. **`NULL` 的排序位置**：
   因为 `compare_storage_values` 遵循 SQLite 的存储类全序 `NULL < INTEGER/REAL < TEXT < BLOB`，所以 `ASC` 时 `NULL` 自动排在最前，`DESC` 时经由 `ord.reverse()` 自动排在最后——无需为 `NULL` 写任何额外分支，与官方 `sqlite3` 100% 一致！

> **🦀 Rust 惯用法与避坑：`slice::sort_by` 的稳定性与全序契约**
> Rust 标准库的 `Vec::sort_by` 采用 **TimSort / DriftSort 稳定排序算法**（时间复杂度 O(N log N)，对已近乎有序的输入可达 O(N)）。稳定排序意味着当两行的排序键完全相等时，它们保留原始扫描顺序。但切记：传入 `sort_by` 的比较函数必须满足**严格弱序（Strict Weak Ordering）**——绝不能像某些语言中那样直接写 `a.partial_cmp(b).unwrap()`，否则遇到 `f64::NaN` 会立刻 panic！在 `mini-sqlite` 中，我们已经在类型层保证 `Value::from_f64` 把 `NaN` 规范化为 `Value::Null`，从而使 `compare_storage_values` 成为严格的全序函数。

---

## 19.4 五大聚合函数与 `Accumulator` 状态机

SQL 聚合函数看似简单，但边界语义极多。如果漏掉哪怕一条，差分测试（Differential Testing）立刻就会把我们与官方 `sqlite3` 的输出差异揪出来。

先看一张必须严格对齐 SQLite 的**聚合语义边界清单**：

| 场景 | 必须遵循的 SQLite 行为 | 常见错误实现 |
| :--- | :--- | :--- |
| 无 `GROUP BY` + 空表 | 返回 **1 行**：`COUNT=0`，`SUM/AVG/MIN/MAX=NULL` | 直接返回 0 行（错！） |
| 有 `GROUP BY` + 空表 | 返回 **0 行** | 错误吐出 1 行 `(NULL, 0)` |
| `COUNT(*)` vs `COUNT(col)` | `COUNT(*)` 计入 `NULL` 行；`COUNT(col)` 跳过 `NULL` | 两者混用或把 `NULL` 也计入 `COUNT(col)` |
| `SUM` 全为 `NULL` | 返回 **`NULL`**（而非 `0`！） | 初始化 `sum = 0` 导致返回 `0` |
| `SUM` 整数累加溢出 `i64::MAX` | **纯整数累加溢出返回 `integer overflow`；后续 REAL 输入可清除标记** | 直接 `int_sum += i` 在 debug 模式 panic、release 模式静默回绕 |
| `AVG` 非空输入 | 无论输入是整数还是浮点，结果永远是 **`REAL`**（`f64`） | 用整数除法截断小数部分 |
| `MIN` / `MAX` 混合类型 | 按 SQLite 全序 `INTEGER/REAL < TEXT < BLOB` 比较，跳过 `NULL` | 遇到不同类型直接报错 |

下面是 `ch19` 中 `src/vdbe/aggregate.rs` 的实现。每个累加器只保存自己的状态，但分组过程还需要保存输入行。`step_extremum` 会返回是否需要更换代表行，防止普通列和最大值取自两条不同记录。

```rust
use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::sql::affinity::coerce_for_aggregate;
use crate::sql::binder::AggFuncKind;
use crate::sql::collation::Collation;
use crate::sql::comparison::compare_storage_values;
use crate::types::Value;

/// A shared SUM/AVG numeric state. Keep exact integers until a REAL operand
/// or integer overflow forces an approximate representation. Only SUM
/// reports a pending integer overflow; AVG always uses the approximation.
#[derive(Debug, Clone, Default)]
pub struct NumericSum {
    count: i64,
    int_sum: i64,
    running: f64,
    correction: f64,
    approximate: bool,
    integer_overflow: bool,
}

impl NumericSum {
    // Neumaier compensation preserves small values when opposite large
    // operands cancel. Nonfinite values are handled by IEEE addition.
    fn add_real(&mut self, value: f64) {
        let sum = self.running;
        let total = sum + value;
        if sum.is_finite() && value.is_finite() && total.is_finite() {
            self.correction += if sum.abs() >= value.abs() {
                (sum - total) + value
            } else {
                (value - total) + sum
            };
        }
        self.running = total;
    }

    // Retain all 64 integer bits on promotion: a single cast could lose
    // unit increments before the compensated summation sees them.
    fn add_integer_approx(&mut self, value: i64) {
        let low = value % 16_384;
        self.add_real((value - low) as f64);
        self.add_real(low as f64);
    }

    fn promote(&mut self) {
        if !self.approximate {
            self.approximate = true;
            self.add_integer_approx(self.int_sum);
        }
    }

    fn step(&mut self, value: &Value) {
        if value.is_null() {
            return;
        }
        let value = coerce_for_aggregate(value);
        self.count += 1;
        match value {
            Value::Integer(i) if !self.approximate => {
                if let Some(s) = self.int_sum.checked_add(i) {
                    self.int_sum = s;
                } else {
                    self.integer_overflow = true;
                    self.promote();
                    self.add_integer_approx(i);
                }
            }
            Value::Integer(i) => self.add_integer_approx(i),
            Value::Real(f) => {
                self.promote();
                // SQLite 3.55 keeps the approximation and clears an earlier
                // integer overflow when a later REAL/noninteger input appears.
                self.integer_overflow = false;
                self.add_real(f);
            }
            _ => {}
        }
    }

    fn as_real(&self) -> f64 {
        if !self.approximate {
            self.int_sum as f64
        } else if self.running.is_finite() && !self.correction.is_nan() {
            self.running + self.correction
        } else {
            self.running
        }
    }

    fn sum(&self) -> Result<Value> {
        if self.count == 0 {
            Ok(Value::Null)
        } else if self.integer_overflow {
            Err(Error::Execution("integer overflow".into()))
        } else if self.approximate {
            Ok(Value::from_f64(self.as_real()))
        } else {
            Ok(Value::Integer(self.int_sum))
        }
    }

    fn avg(&self) -> Value {
        if self.count == 0 {
            Value::Null
        } else {
            Value::from_f64(self.as_real() / self.count as f64)
        }
    }
}

/// Stateful streaming accumulator for SQL aggregate functions (COUNT, SUM,
/// AVG, MIN, MAX). Errors such as integer SUM overflow propagate via Result.
#[derive(Debug, Clone)]
pub enum Accumulator {
    Count { count: i64, wildcard: bool },
    Sum(NumericSum),
    Avg(NumericSum),
    Min { current: Option<Value> },
    Max { current: Option<Value> },
}

impl Accumulator {
    pub fn new(func: AggFuncKind, wildcard: bool) -> Self {
        match func {
            AggFuncKind::Count => Self::Count { count: 0, wildcard },
            AggFuncKind::Sum => Self::Sum(NumericSum::default()),
            AggFuncKind::Avg => Self::Avg(NumericSum::default()),
            AggFuncKind::Min => Self::Min { current: None },
            AggFuncKind::Max => Self::Max { current: None },
        }
    }

    pub fn step(&mut self, value: &Value) {
        match self {
            Self::Count { count, wildcard } => {
                if *wildcard || !value.is_null() {
                    *count += 1;
                }
            }
            Self::Sum(state) | Self::Avg(state) => state.step(value),
            Self::Min { .. } | Self::Max { .. } => {
                self.step_extremum(value);
            }
        }
    }

    /// Return whether this row supplies the bare columns. Equal non-NULL
    /// values keep the first winner. Until any non-NULL value appears,
    /// SQLite replaces the candidate on every row, including NULLs.
    pub(crate) fn step_extremum(&mut self, value: &Value) -> bool {
        let (current, better) = match self {
            Self::Min { current } => (current, Ordering::Less),
            Self::Max { current } => (current, Ordering::Greater),
            _ => unreachable!("only MIN/MAX select a representative row"),
        };
        if value.is_null() {
            return current.is_none();
        }
        if current
            .as_ref()
            .is_some_and(|cur| compare_storage_values(value, cur, Collation::Binary) != better)
        {
            return false;
        }
        *current = Some(value.clone());
        true
    }

    pub fn finalize(&self) -> Result<Value> {
        match self {
            Self::Count { count, .. } => Ok(Value::Integer(*count)),
            Self::Sum(state) => state.sum(),
            Self::Avg(state) => Ok(state.avg()),
            Self::Min { current } | Self::Max { current } => {
                Ok(current.clone().unwrap_or(Value::Null))
            }
        }
    }
}
```

本次 V3 复核发现旧版把整数 SUM 溢出直接提升为 REAL，导致用户本应收到错误时却得到失去精度的数字。新状态机把 **表示方式**（`approximate`）和 **整数溢出语义**（`integer_overflow`）分离。两者不能用同一个布尔值替代。

1. INTEGER 路径上的每次相加先执行 `checked_add`。溢出后保留近似累加结果，并置位 `integer_overflow`；后续仅有整数输入时该标记不会清除，最终 SUM 返回错误。
2. 任意 REAL 输入令状态进入近似模式，并清除此前的整数溢出标记。以 SQLite 3.55.0 的实测语义为准：即使 REAL 晚于溢出出现，也会使最终 SUM 取近似结果。
3. AVG 与 SUM 共享累计器，但调用 `avg()`，不会因整数溢出而返回错误。空组或全 NULL 用 `count == 0` 表示，两者都返回 NULL。
4. 近似累计使用 Neumaier 补偿，避免 `1e16 + 1 - 1e16` 丢失中间的 1。将大整数拆成 16384 的整数倍和余数分别送入浮点累计器，使整数提升不必先丢弃低位。
5. SUM 的 TEXT/BLOB 转换与算术表达式不同，参见第 13 章。完整整数字符串可以保持 INTEGER；'2.0'、'2x'、非数字文本和 BLOB 进入 REAL 路径，非数字文本的数值按 0 计，但仍不是 NULL。

`TOTAL()` 尚未实现，不要将 SUM 包装成 TOTAL。SQLite 的浮点结果与输入顺序、存储类相关；本书采用有界的、可验证的教学实现，不承诺浮点最后一位在所有平台和任意长序列上完全一致。

### V3 回归：整数溢出、平均值与相消

```sql
CREATE TABLE t(v);
INSERT INTO t VALUES (9223372036854775807),(1);
SELECT SUM(v) FROM t;
-- SQLite: Error: integer overflow

SELECT AVG(v) FROM t;
-- 浮点平均值；不是整数溢出错误。

INSERT INTO t VALUES (0.0);
SELECT SUM(v) FROM t;
-- 约 9.2233720368547758e+18；REAL 输入进入近似路径。

DELETE FROM t;
INSERT INTO t VALUES (1e16),(1),(-1e16);
SELECT SUM(v), AVG(v) FROM t;
-- 1.0 与约 0.33333333333333332
```

在运行时同时检查值、存储类及是否报错。真实 SQLite CLI 的浮点文本格式可能和 Rust 不同，测试不是仅比较字符串，而是核对类型和数值，允许极小的浮点表示舍入误差。

```bash
cargo test --offline --locked --test numeric_v3 sum_overflow_is_not_silently_changed_to_real
cargo test --offline --locked --test numeric_v3 aggregate_text_blob_and_compensated_real_inputs
```

---

## 19.5 Sort-Based Grouping 与组内表达式求值

`AggBufPush` 先把所有输入行保存在内存中。`AggBufEval` 对分组键排序，再按相邻的等价键生成分组。设输入行数为 N，平均保留宽度为 W。仅输入缓冲就占 O(NW) 空间，另有排序键、当前组的副本和输出缓冲。比较成本固定时，排序需要 O(N log N) 时间。即使只查询 `COUNT(*)`，当前执行路径也先收集输入。

V9 的 Group::new 收集投影、HAVING 与排序中所有不同的实际聚合调用，先完成累计与 finalize，再让 HAVING、投影和排序复用计算；不提前执行外围的普通投影表达式。当只有一个不同的 MIN 或 MAX 调用时，它还选出该极值的代表行。输入为 `('a',2)` 和 `('b',5)` 时，`SELECT x,MAX(y)` 应该给出 `b` 和 `5`。如果只保留第一行，就会把 `a` 和 `5` 拼到一起。

对简单、可从明确分组键判定的 HAVING 条件，在组求值前先滤掉与之不符的组（仍已收集分组输入，并非存储扫描的 WHERE 下推）；不能把任意普通列或表达式当作分组键，不能跳过全局聚合。并列非空极值保留本次遍历最早遇到的记录。整组都是 NULL 时选最后一行。多个不同极值并存时，本实现采用组首行，应用不应依赖这个选择。想稳定选行，可以在应用中增加确定性的排序条件并限制行数。

```rust
// src/vdbe/vm.rs：当前分组求值函数与辅助类型原文
fn eval_sort_group_aggregate_with_order(
    scope_rows: &[ScopeRows],
    group_by: &[BoundExpr],
    having: Option<&BoundExpr>,
    projection: &[BoundExpr],
    order_exprs: &[BoundExpr],
) -> Result<Vec<(Vec<Value>, Vec<Value>)>> {
    let mut extremum = None;
    // Aliases and result positions can clone the same aggregate into other
    // clauses. Multiple distinct extrema leave the bare row unspecified.
    if !projection
        .iter()
        .chain(having)
        .chain(order_exprs)
        .all(|e| record_single_extremum(e, &mut extremum))
    {
        extremum = None;
    }
    let mut calls = Vec::new();
    for expr in projection.iter().chain(having).chain(order_exprs) {
        collect_aggregate_calls(expr, &mut calls);
    }
    let mut key_filters = Vec::new();
    if !group_by.is_empty()
        && let Some(h) = having
    {
        collect_group_key_filters(h, group_by, &mut key_filters);
    }
    let mut out = Vec::new();
    let mut emit_group = |rows: &[ScopeRows]| -> Result<()> {
        // Simple predicates on the actual GROUP BY keys can reject a group
        // before its aggregates are evaluated, as a WHERE pushdown would.
        // Never skip a global aggregate or other row-dependent HAVING terms.
        if let Some(row) = rows.first() {
            for filter in &key_filters {
                if !to_truth(&eval_expr(filter, row)?).is_true() {
                    return Ok(());
                }
            }
        }
        // Finalize all bound aggregate calls even if HAVING rejects the group.
        // An overflow in a projection or ORDER BY aggregate is not hidden by
        // lazy evaluation. Do not evaluate outer scalar projection here.
        let group = Group::new(rows, extremum, &calls)?;
        if let Some(h) = having
            && !to_truth(&group.eval(h)?).is_true()
        {
            return Ok(());
        }
        let proj = group.eval_all(projection)?;
        out.push((group.eval_all(order_exprs)?, proj));
        Ok(())
    };
    if group_by.is_empty() {
        emit_group(scope_rows)?;
        return Ok(out);
    }
    if scope_rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut keyed: Vec<(Vec<Value>, usize)> = Vec::with_capacity(scope_rows.len());
    for (idx, sr) in scope_rows.iter().enumerate() {
        let mut gkey = Vec::with_capacity(group_by.len());
        for ge in group_by {
            gkey.push(eval_expr(ge, sr)?);
        }
        keyed.push((gkey, idx));
    }
    keyed.sort_by(|(ka, _), (kb, _)| cmp_row_slices(ka, kb));

    let mut start = 0usize;
    while start < keyed.len() {
        let mut end = start + 1;
        while end < keyed.len() && cmp_row_slices(&keyed[start].0, &keyed[end].0) == Ordering::Equal
        {
            end += 1;
        }
        let group_slice: Vec<ScopeRows> = keyed[start..end]
            .iter()
            .map(|(_, idx)| scope_rows[*idx].clone())
            .collect();

        emit_group(&group_slice)?;
        start = end;
    }

    Ok(out)
}

fn record_single_extremum<'a>(expr: &'a BoundExpr, found: &mut Option<&'a BoundExpr>) -> bool {
    match expr {
        BoundExpr::AggCall {
            func: AggFuncKind::Min | AggFuncKind::Max,
            ..
        } => *found.get_or_insert(expr) == expr,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            record_single_extremum(expr, found)
        }
        BoundExpr::Binary { left, right, .. } => {
            record_single_extremum(left, found) && record_single_extremum(right, found)
        }
        _ => true,
    }
}

/// Collect the distinct aggregate calls shared by projection, HAVING and
/// ORDER BY. Nested aggregates have already been rejected by the binder.
fn collect_aggregate_calls<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match expr {
        BoundExpr::AggCall { .. } => {
            if !out.contains(&expr) {
                out.push(expr);
            }
        }
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            collect_aggregate_calls(expr, out);
        }
        BoundExpr::Binary { left, right, .. } => {
            collect_aggregate_calls(left, out);
            collect_aggregate_calls(right, out);
        }
        _ => {}
    }
}

/// Recognize conservative HAVING terms made from the exact group key(s)
/// and scalar constants. Group-key comparisons and NULL/truth tests are
/// invariant within those groups. Avoid inferring equivalence of arbitrary
/// scalar expressions (e.g. grouping by g+0 does not make bare g a key).
/// Some(false) denotes a constant; it does not by itself authorize pushdown.
fn group_key_term(expr: &BoundExpr, keys: &[BoundExpr]) -> Option<bool> {
    if keys.contains(expr) {
        return Some(true);
    }
    match expr {
        BoundExpr::Literal(_) => Some(false),
        BoundExpr::IsNull { expr, .. } => group_key_term(expr, keys),
        BoundExpr::Unary { op, expr } => {
            let key = group_key_term(expr, keys)?;
            if *op == UnaryOp::Not || !key {
                Some(key)
            } else {
                None
            }
        }
        BoundExpr::Binary { left, op, right } => {
            let key = group_key_term(left, keys)? | group_key_term(right, keys)?;
            if !key
                || matches!(
                    op,
                    BinaryOp::And
                        | BinaryOp::Or
                        | BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                )
            {
                Some(key)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn collect_group_key_filters<'a>(
    expr: &'a BoundExpr,
    keys: &[BoundExpr],
    out: &mut Vec<&'a BoundExpr>,
) {
    if let BoundExpr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        collect_group_key_filters(left, keys, out);
        collect_group_key_filters(right, keys, out);
    } else if group_key_term(expr, keys) == Some(true) {
        out.push(expr);
    }
}

struct Group<'a> {
    representative: Option<&'a ScopeRows>,
    aggregates: Vec<(&'a BoundExpr, Value)>,
}

impl<'a> Group<'a> {
    fn new(
        rows: &'a [ScopeRows],
        extremum: Option<&'a BoundExpr>,
        calls: &[&'a BoundExpr],
    ) -> Result<Self> {
        let mut group = Self {
            representative: rows.first(),
            aggregates: Vec::with_capacity(calls.len()),
        };
        for &call in calls {
            let BoundExpr::AggCall {
                func,
                wildcard,
                arg,
            } = call
            else {
                unreachable!("collected expression is an aggregate call");
            };
            let mut acc = Accumulator::new(*func, *wildcard);
            let selects_representative = extremum == Some(call);
            for row in rows {
                let value = match arg {
                    Some(a) => eval_expr(a, row)?,
                    None => Value::Integer(1),
                };
                if selects_representative {
                    if acc.step_extremum(&value) {
                        group.representative = Some(row);
                    }
                } else {
                    acc.step(&value);
                }
            }
            group.aggregates.push((call, acc.finalize()?));
        }
        Ok(group)
    }

    fn eval_all(&self, exprs: &[BoundExpr]) -> Result<Vec<Value>> {
        exprs.iter().map(|e| self.eval(e)).collect()
    }

    fn eval(&self, expr: &BoundExpr) -> Result<Value> {
        match expr {
            BoundExpr::AggCall { .. } => self
                .aggregates
                .iter()
                .find(|(call, _)| *call == expr)
                .map(|(_, value)| value.clone())
                .ok_or_else(|| Error::Execution("aggregate result was not finalized".into())),
            BoundExpr::Unary { op, expr } => {
                let v = self.eval(expr)?;
                let wrapped = BoundExpr::Unary {
                    op: *op,
                    expr: Box::new(BoundExpr::Literal(v)),
                };
                eval_expr(&wrapped, &Vec::new())
            }
            BoundExpr::Binary { left, op, right } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                eval_binary_values(*op, l, left.affinity(), r, right.affinity())
            }
            BoundExpr::IsNull { expr, negated } => {
                let v = self.eval(expr)?;
                Ok(Value::Integer(
                    if (*negated && !v.is_null()) || (!*negated && v.is_null()) {
                        1
                    } else {
                        0
                    },
                ))
            }
            other => match self.representative {
                Some(sr) => eval_expr(other, sr),
                None => eval_expr(other, &Vec::new()),
            },
        }
    }
}
```

没有 `GROUP BY` 时，空输入也构成一个组。它没有代表行，普通列求值为 NULL，`COUNT(*)` 得到 0。有分组键而没有输入时，分组循环不会执行，因此没有输出。

### V3 回归：GROUP BY 的数字是输出列序号

`GROUP BY 1` 中的整数不是每行相同的常量 1，而是**展开星号投影之后**的第一个结果列。旧 Binder 直接把它绑定成 `BoundExpr::Literal(1)`，所有记录自然被归为同组。解决问题的地方不是排序器，而是绑定器：在生成关系计划前，将序号替换成目标列的完整绑定表达式；负数、零、越界序号，以及指向聚合表达式的序号，都必须在绑定阶段拒绝。

- `GROUP BY 1`、`GROUP BY +1`、`GROUP BY (1)` 引用第一列。
- `GROUP BY 1.0`、`GROUP BY TRUE`、`GROUP BY 1+0` 是普通常量表达式。
- GROUP BY 中输入列名称优先于同名输出别名；ORDER BY 的简单输出别名有优先权；HAVING 可引用输出别名。
- GROUP BY、WHERE、JOIN ON 中禁止聚合调用；聚合参数内不能再嵌套聚合函数。HAVING 本身不把非聚合查询变成聚合查询。

对应完整实现见 `src/sql/binder.rs` 的 `result_position`、`bind_result_term`；执行器不会重新解释整数含义。

```sql
CREATE TABLE t(a INTEGER,b INTEGER);
INSERT INTO t VALUES(1,2),(2,2),(1,3);
SELECT a, COUNT(*) FROM t GROUP BY 1 ORDER BY a;
-- 1|2
-- 2|1
SELECT a AS x, COUNT(*) AS c FROM t GROUP BY x + 0 HAVING c > 1;
-- 1|2
SELECT a, COUNT(*) FROM t GROUP BY 2;
-- SQLite: aggregate functions are not allowed in the GROUP BY clause
```

```bash
cargo test --offline --locked --test numeric_v3 group_by_result_positions_and_aliases_follow_sqlite
```

---

## 19.6 真实踩坑复盘（P1-2）：为什么 `ORDER BY COUNT(*) DESC` 会崩溃？

在 `mini-sqlite` 完成第一版 VDBE 编译器后，外部验收测试 `tests/acceptance_review.rs` 中的下面这条 SQL 当场翻车：

```sql
CREATE TABLE t(v INTEGER);
INSERT INTO t VALUES (1), (2), (2);
SELECT v, count(*) FROM t GROUP BY v ORDER BY count(*) DESC;
```

官方 `sqlite3` 返回 `2|2\n1|1`，而第一版引擎要么报错 `unexpected AggCall in row eval_expr`，要么吐出未倒序的 `1|1\n2|2`。

### 根因与修复：把 `order_by` 下推到 `Opcode::AggBufEval`

第一版 `src/vdbe/compiler.rs` 把 `PhysicalPlan::Sort` 与 `SortGroupAggregate` 割裂编译：内层 `AggBufEval` 只算完 `projection` 便丢弃了分组切片 `group_slice`，外层 `Sort` 试图拿 `BoundExpr::AggCall` 去调行级 `eval_expr`，导致既无法求值聚合函数，也无法支持 `SELECT v FROM t GROUP BY v ORDER BY SUM(x) DESC` 这类隐藏聚合排序键。

修复方案是在 `src/vdbe/opcode.rs` 中将 `order_by` 与 `orders` 直接融合进 `Opcode::AggBufEval`：

```rust
// src/vdbe/opcode.rs
    AggBufEval {
        buf_id: usize,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<BoundExpr>,
        order_by: Vec<BoundExpr>,
        orders: Vec<SortOrder>,
    },
```

编译器在 `compile_root` 解包外层 `Limit / Sort / Distinct` 后，若核心节点是 `SortGroupAggregate`，直接将 `sort_cfg` 的表达式与排序方向下推给 `AggBufEval`；`Vm::step()` 执行 `AggBufEval` 时，在每组 `group_slice` 存活期内同时求值投影列与隐藏排序键，再交由 `EphemeralSorter::new(orders)` 排序：

```rust
// src/vdbe/vm.rs (Opcode::AggBufEval 执行体)
Opcode::AggBufEval {
    buf_id,
    group_by,
    having,
    projection,
    order_by,
    orders,
} => {
    let buf = &mut self.agg_buffers[buf_id];
    let grouped = eval_sort_group_aggregate_with_order(
        &buf.captured,
        &group_by,
        having.as_ref(),
        &projection,
        &order_by,
    )?;
    if !order_by.is_empty() {
        let mut sorter = EphemeralSorter::new(orders);
        for (keys, row) in grouped {
            sorter.insert(keys, row);
        }
        sorter.sort();
        let mut sorted_rows = Vec::new();
        while let Some((_, r)) = sorter.next_row() {
            sorted_rows.push(r.to_vec());
        }
        buf.results = sorted_rows;
    } else {
        buf.results = grouped.into_iter().map(|(_, r)| r).collect();
    }
    buf.cursor = 0;
}
```

这一修复不仅根治了 `ORDER BY COUNT(*) DESC`，还顺带支持了 `ORDER BY SUM(amount) * -1 ASC` 等任意复杂的聚合后隐藏排序键。

---

## 19.7 `DISTINCT` 与 `LIMIT / OFFSET` 的 VDBE 字节码实现

聚合与排序之后，收尾的两块拼图是 `DISTINCT` 与 `LIMIT / OFFSET`。在 `src/vdbe/opcode.rs` 与 `src/vdbe/vm.rs` 中，它们各自只需两条极简的寄存器指令：

### 1. `DistinctOpen` 与 `DistinctSkipIfSeen`

```rust
// src/vdbe/vm.rs
Opcode::DistinctOpen { set_id } => {
    if set_id >= self.distinct_sets.len() {
        self.distinct_sets.resize_with(set_id + 1, Vec::new);
    }
    self.distinct_sets[set_id].clear();
}
Opcode::DistinctSkipIfSeen {
    set_id,
    start_reg,
    count,
    jump_if_dup,
} => {
    let row = self.registers.slice(start_reg, count);
    let seen = &mut self.distinct_sets[set_id];
    if seen.iter().any(|r| cmp_row_slices(r, &row) == Ordering::Equal) {
        self.pc = jump_if_dup;
    } else {
        seen.push(row);
    }
}
```

注意这里同样使用 `cmp_row_slices`（内部调用 `compare_storage_values`）判断两行是否等价：
- `NULL` 与 `NULL` 在 `DISTINCT` 中被视为**相等**（只保留一行 `NULL`），与 `WHERE NULL = NULL` 返回 `UNKNOWN` 截然不同！因为 `compare_storage_values(&Value::Null, &Value::Null, _)` 返回 `Ordering::Equal`，`DISTINCT` 自然只留一个 `NULL`。
- `1` 与 `1.0` 在 `DISTINCT` 中也等价，只保留先出现的那一行。

### 2. `LimitCheck`：一条指令同时搞定 `OFFSET` 跳过与 `LIMIT` 提前停机

```rust
// src/vdbe/vm.rs（实际 match 分支）
Opcode::LimitCheck {
    counter_reg,
    offset,
    limit,
    jump_skip,
    jump_halt,
} => {
    let cur = match self.registers.get(counter_reg) {
        Value::Integer(n) => *n,
        _ => 0,
    };
    self.registers
        .set(counter_reg, Value::Integer(cur.saturating_add(1)));
    if cur < offset {
        self.pc = jump_skip;
    } else if let Some(lim) = limit {
        let emitted = cur - offset;
        if emitted >= lim {
            self.pc = jump_halt;
        } else if emitted == lim - 1 {
            // The following ResultRow completes the limit.
            // Terminate without reading/evaluating another candidate.
            self.halt_after_result = Some(jump_halt);
        }
    }
}

Opcode::ResultRow { start_reg, count } => {
    if let Some(target) = self.halt_after_result.take() {
        self.pc = target;
    }
    return Ok(StepResult::Row(self.registers.slice(start_reg, count)));
}
```

编译器进入循环前准备计数寄存器 counter_reg，从零计数。对普通流式投影，符合 WHERE 后先调用 LimitCheck，再求输出列；若有 DISTINCT 则先求投影并去重，再计数。LimitCheck 当 cur < offset 时跳过当前候选；当已超额时跳往 Halt。对于即将发出的最后一行，它把 Halt 目标保存到 halt_after_result，ResultRow 发出该行前改写 pc，下一次 step 直接结束。无需处理另一个候选来探测配额是否耗尽。

排序或聚合仍经过物化阶段，LimitCheck 不会让已发生的排序/累计凭空变成有界输入扫描。

### 第九版边界：signed LIMIT/OFFSET 与零 LIMIT

本实现仍只接纳绑定可识别的带符号整数常量，而不宣称完整 SQLite 的任意 LIMIT 表达式。负 LIMIT 表示不设上限；负 OFFSET 按零处理（包括最小 i64）。真实 Binder 节选如下。

```rust
// Accept signed integer literals in this SQL subset. SQLite treats a
// negative LIMIT as unlimited and a negative OFFSET as zero.
let limit = bind_signed_integer_term(stmt.limit.as_ref(), "LIMIT")?.filter(|n| *n >= 0);
let offset = bind_signed_integer_term(stmt.offset.as_ref(), "OFFSET")?.map(|n| n.max(0));
```

LIMIT 0 先绑定、验证合法 SQL 和输出列，再在编译阶段仅保留列名，不打开输入游标、不计算 SUM。以下是编译器实际节选，外层随后添加 Halt。

```rust
// Binding has already validated all expressions and resolved the output
// columns. A zero LIMIT is an empty query, even when the planned input
// would read pages or evaluate an overflowing aggregate. Emit metadata
// only; the enclosing compiler emits Halt without opening any cursors.
if matches!(limit_cfg, Some((Some(0), _))) {
    if let PhysicalPlan::SortGroupAggregate { projection, .. }
    | PhysicalPlan::Project { projection, .. } = cur
    {
        self.columns = projection.iter().map(|(n, _)| n.clone()).collect();
    }
    return;
}
```

`SELECT SUM(x) FROM t LIMIT 0` 即使输入的整数 SUM 会溢出，也应返回空行集（普通不带 LIMIT 的 SUM 仍报错）。`tests/v8_limit_zero.rs` 实测绑定失败仍报错、零行列名正确、输入页实际读取次数为零，以及 DISTINCT、ORDER BY、HAVING 和 GROUP BY 的零限制。

### V9 执行修复：正 LIMIT 与 HAVING

第十轮的三个原始差分路径已在 `tests/v9_execution.rs` 通过 SQLite 3.55.0 对照：

- 表 t(x) 含 X'41'、X'FF'，SELECT x||'' AS text FROM t LIMIT 1 两台引擎均返回 A；反向插入两值，LIMIT 1 OFFSET 1 也只求值返回 A 的投影。DISTINCT 必须先求投影以去重，但满额后同样不再访问下一候选。非法 UTF-8 的实际求值仍应显式拒绝。
- 表 t(x) 含 9223372036854775807 与 1，SELECT SUM(x) FROM t HAVING COUNT(*)=0 在两台引擎中均报整数溢出；聚合 SUM 若出现在 ORDER BY 中也不能被 HAVING 跳过。组内真实聚合调用预先收集/完成累计并缓存最终值，无需重复计算同一项。
- 表 t(g,x) 含 (1, 9223372036854775807)、(1, 1)、(2, 3)，SELECT g,SUM(x) FROM t GROUP BY g HAVING COUNT(*)=1 两台都报溢出；改为 HAVING g=2 或 HAVING g>1 AND COUNT(*)=1 时均正常返回 2|3，因为可以先根据实际分组键条件拒绝第一组。不能以“总是提前计算所有组”简单修复。

仍须区分 SQL 逻辑语义与 SQLite 的特殊优化器求值时机。当前正 LIMIT 的排序聚合一般先物化所有组，SQLite 在某些按组键排序 LIMIT 1 的计划中可避免后续组；HAVING 中特定常量折叠（例如与字面量整数 0 的 AND）也可能引起不同的求值路径，这些未作为完全等同的保证。重复投影组具有不同的隐藏排序键时，`CREATE TABLE t(g,x); INSERT INTO t VALUES('a',100),('b',25),('b',25),('c',1); SELECT DISTINCT COUNT(*) AS n FROM t GROUP BY g ORDER BY SUM(x);` 在 SQLite 3.55.0 输出 2、1，而当前 mini 先排序再 DISTINCT，输出 1、2；请选择由投影唯一决定的排序键，不依赖这种代表组差异。

```bash
cargo test --offline --locked --test v8_limit_zero
cargo test --offline --locked --test v9_execution
```

> **🦀 Rust 惯用法与避坑：`SorterSort` 之后的游标重置**
> 观察 `src/vdbe/vm.rs` 的 `Opcode::SorterSort`、`SorterData`、`SorterNext` 三条指令的协作：
> - `SorterSort` 对 `EphemeralSorter` 排序，如果为空则跳转到 `jump_if_empty`；
> - 循环体首部 `SorterData` 调用 `s.next_row()` 取出当前行并把 `cursor` 前移 1，写入输出寄存器；
> - 循环体尾部 `SorterNext` 检查 `s.has_more()`，只要还有剩余行就跳回 `SorterData` 继续吐出。
> 这种“前取后判”的字节码结构非常干净，完全不需要在 `SorterData` 里做额外的边界判空。

---

## 19.8 动手与 `sqlite3` 互测验证

我们可以直接运行验收测试中的 `sort_by_aggregate`，把 `mini-sqlite` 的输出与系统里安装的官方 `sqlite3` 进行逐字节比对：

```rust
// tests/acceptance_review.rs
#[test]
fn sort_by_aggregate() {
    let db = Database::open_in_memory().unwrap();
    let sql = "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(1),(2),(2);SELECT v,count(*) FROM t GROUP BY v ORDER BY count(*) DESC;";
    assert_eq!(
        db.execute(sql).unwrap().to_sqlite_list(),
        official(Path::new(":memory:"), sql)
    );
}
```

测试只断言查询结果，并不打印执行计划。要查看实际生成的读取字节码，使用完整 CLI（`ch24`），在新建数据库中执行：

```bash
aggregate_lab=$(mktemp -d)
cargo run --offline --locked --quiet -- "$aggregate_lab/agg.db" \
  "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(1),(2),(2);EXPLAIN SELECT v,count(*) FROM t GROUP BY v ORDER BY count(*) DESC;"
cargo run --offline --locked --quiet -- "$aggregate_lab/agg.db" \
  "SELECT v,count(*) FROM t GROUP BY v ORDER BY count(*) DESC;"
```

本机实际输出（完整计划与指令）：

```text
plan
-- Physical Plan --
Sort (keys=1)
  SortGroupAggregate (group_keys=1)
    TableScan table=t alias=t root=Page(2)

-- VDBE Bytecode --
addr  opcode
----  ------------------------------------------------------------
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  AggBufOpen { buf_id: 0 }
0003  OpenReadTable { cursor: 0, root_page: PageId(2) }
0004  Rewind { cursor: 0, jump_if_empty: 7 }
0005  AggBufPush { buf_id: 0, scope_cursors: [Some(0)] }
0006  Next { cursor: 0, jump_to: 5 }
0007  Close { cursor: 0 }
0008  AggBufEval buf=0 groups=1 proj=2 order_keys=1
0009  AggBufNext { buf_id: 0, out_start: 1, count: 2, jump_if_done: 12 }
0010  ResultRow { start_reg: 1, count: 2 }
0011  Goto { target: 9 }
0012  Halt
```

```text
v|COUNT(*)
2|2
1|1
```

> **🔬 动手与 sqlite3 互测：验证 5 大边界场景**
> 两台引擎分别建立相同测试数据库。下列为数据行，不含 mini-sqlite CLI 的列标题；官方 sqlite3 使用 `-nullvalue NULL`，否则 NULL 默认显示为空字符串。第 2 项复用第 1 项的 e 表，第 4、5 项复用前面实验的 t 表（1、2、2）。
> 1. 空表标量聚合：`CREATE TABLE e(x INT); SELECT COUNT(*), SUM(x), AVG(x), MIN(x), MAX(x) FROM e;` → `0|NULL|NULL|NULL|NULL`。
> 2. 空表分组聚合：`SELECT x, COUNT(*) FROM e GROUP BY x;` → 0 行（mini-sqlite 仍显示列标题）。
> 3. `COUNT(*)` 与 `COUNT(col)` 区分：`CREATE TABLE n(x INT); INSERT INTO n VALUES(1),(NULL),(2); SELECT COUNT(*), COUNT(x), SUM(x), AVG(x) FROM n;` → `3|2|3|1.5`。
> 4. 聚合后隐藏排序：`SELECT v FROM t GROUP BY v ORDER BY COUNT(*) DESC, v ASC;` → 两行，依次为 `2`、`1`。
> 5. `DISTINCT` + `ORDER BY` + `LIMIT/OFFSET` 组合：`SELECT DISTINCT v FROM t ORDER BY v DESC LIMIT 1 OFFSET 1;` → `1`。

---

## 19.9 本章小结与关键不变量

至此，**M4 关系查询引擎里程碑** 正式收官！我们的数据库已经能够完整解析、绑定、优化、编译并执行包含多表 `JOIN`、索引范围扫描、`GROUP BY / HAVING`、五大聚合函数、`DISTINCT`、`ORDER BY` 与 `LIMIT / OFFSET` 的复杂分析型 SQL。

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-19.1** | `EphemeralSorter` 必须严格使用 `compare_storage_values` 并按列独立反转 `DESC` | `src/vdbe/sorter.rs` |
| **I-19.2** | 无 GROUP BY 空输入生成一个全局聚合组，有 GROUP BY 空输入生成零组；最终输出还受 HAVING 与 LIMIT 影响 | `src/vdbe/vm.rs` |
| **I-19.3** | 实际聚合调用在 HAVING 前完成求值；纯整数溢出返回错误，REAL 输入为近似路径；明确分组键谓词可预先拒绝组，特殊优化器边界见 19.7 | `src/vdbe/aggregate.rs` |
| **I-19.4** | 聚合查询的 `ORDER BY` 表达式必须在 `AggBufEval` 内随每组切片同步求值 | `src/vdbe/compiler.rs`, `src/vdbe/vm.rs` |
| **I-19.5** | 逻辑分页依据最终结果；零 LIMIT 在绑定后直接 Halt；非 DISTINCT 流先处理 OFFSET，满额后 ResultRow 直接定位 Halt；排序与聚合仍有物化和优化器差异 | `src/vdbe/compiler.rs`, `src/vdbe/vm.rs` |

本章对应教学标签：`ch19`。从下一章开始，我们将迈入全书最硬核的 **Part 5：事务、崩溃恢复与并发控制**！

---

## 19.10 思考题与动手练习

1. **外部归并排序（External Merge Sort）扩展**：目前的 `EphemeralSorter` 把所有 `(keys, payload)` 缓存在内存 `Vec` 中。如果要对 10GB 的表执行 `ORDER BY`，如何给 `EphemeralSorter` 加上内存阈值（例如 `max_mem_bytes = 16MB`），超限时排序写出多个有序临时 Run 文件，并在 `next_row()` 时用 `BinaryHeap` 做 K 路归并（K-Way Merge）？
2. **索引消除排序优化**：如果表 `orders(dept TEXT, amount INT)` 上存在索引 `CREATE INDEX idx_dept ON orders(dept)`，执行 `SELECT dept, SUM(amount) FROM orders GROUP BY dept;` 时，扫描索引本身就已经按 `dept` 有序。思考：如何在 `Planner` 中识别这种“输入已按分组键有序”的属性，从而跳过全量缓冲，真正实现 O(1) 内存的流式分组？
3. **`COUNT(DISTINCT col)` 支持**：目前 `Accumulator` 支持 `COUNT(*)` 和 `COUNT(col)`。请尝试在 AST、Binder 和 `Accumulator::Count` 中增加 `distinct: bool` 标志，使其正确支持 `SELECT dept, COUNT(DISTINCT user_id) FROM orders GROUP BY dept;`（提示：去重集合同样不能用 `HashSet<Value>`，思考为什么？）。
4. **Top-N 堆排序优化**：当查询为 `SELECT * FROM logs ORDER BY ts DESC LIMIT 10` 时，目前 `EphemeralSorter` 会把全部 N 行排序（O(N log N)），再由 `LimitCheck` 截断前 10 行。如果把 `limit + offset` 传入 `EphemeralSorter`，改用大小为 K = limit + offset 的有界二叉堆，空间复杂度和时间复杂度各能降到多少？

<!-- measured:19 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
CREATE TABLE t(x TEXT,y INTEGER);
INSERT INTO t VALUES('a',2),('b',5);
SELECT x,MAX(y) AS peak FROM t;
```

```text
x|peak
b|5
```

<!-- end:19 -->

### COUNT 的空参数

在有 NULL 的列上同时试试 `COUNT()`、`COUNT(*)` 和 `COUNT(x)`。前两者都统计行数，所以绑定器把它们归一到相同的累加器。第三个只统计 x 非 NULL 的行。不要把这种空参数规则推广到 SUM。

## 阶段源码实验

在干净的学习副本内切换到 `ch19`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch19
cargo test --offline --locked --test chapter_19
cargo test --offline --locked
```

下面是 `ch19` 中的 `tests/chapter_19.rs` 全文。

```rust
use mini_sqlite::{
    catalog::Catalog,
    planner::build_physical_plan,
    sql::{Statement, binder::bind_select, parse_one_statement},
    storage::{FileStorage, Pager},
    vdbe::{Vm, compile_plan_to_bytecode},
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn group_sort_count() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE a(x); INSERT INTO a VALUES(2),(1),(2)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT x,count(*) FROM a GROUP BY x ORDER BY x").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "1|1\n2|2");
}

#[test]
fn group_by_ordinal_and_sum_overflow() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE a(x); INSERT INTO a VALUES(2),(1),(2); CREATE TABLE b(v); INSERT INTO b VALUES(9223372036854775807),(1);").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let query = |sql: &str| {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let bound = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &bound);
        Vm::new(compile_plan_to_bytecode(&plan, bound.tables.len()), &reader).run()
    };
    assert_eq!(
        query("SELECT x,count(*) FROM a GROUP BY 1 ORDER BY x")
            .unwrap()
            .to_sqlite_list(),
        "1|1\n2|2"
    );
    assert!(query("SELECT sum(v) FROM b").is_err());
}

#[test]
fn maximum_and_its_source_row() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE a(x,y); INSERT INTO a VALUES('a',2),('b',5)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) = parse_one_statement("SELECT x,max(y) FROM a").unwrap() else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "b|5");
}

#[test]
fn empty_limit_skips_overflowing_aggregate_but_keeps_column() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v);INSERT INTO t VALUES(9223372036854775807),(1)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT SUM(v) AS total FROM t LIMIT 0").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let result = Vm::new(compile_plan_to_bytecode(&plan, bound.tables.len()), &reader)
        .run()
        .unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(result.columns, ["total"]);
}

#[test]
fn group_aggregate_errors_and_distinct_limit_follow_execution_boundary() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(g,x);INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); CREATE TABLE s(x); INSERT INTO s VALUES(X'41'),(X'41'),(X'42'),(X'FF')").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let run = |sql: &str| {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &b);
        Vm::new(compile_plan_to_bytecode(&plan, b.tables.len()), &p).run()
    };
    assert!(
        run("SELECT SUM(x) FROM t HAVING COUNT(*)=0")
            .unwrap_err()
            .to_string()
            .contains("integer overflow")
    );
    assert!(
        run("SELECT g,SUM(x) FROM t GROUP BY g HAVING COUNT(*)=1")
            .unwrap_err()
            .to_string()
            .contains("integer overflow")
    );
    assert_eq!(
        run("SELECT g,SUM(x) FROM t GROUP BY g HAVING g=2")
            .unwrap()
            .to_sqlite_list(),
        "2|3"
    );
    assert_eq!(
        run("SELECT DISTINCT x||'' FROM s LIMIT 1 OFFSET 1")
            .unwrap()
            .to_sqlite_list(),
        "B"
    );
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
