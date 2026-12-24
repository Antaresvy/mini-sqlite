# 第 17 章：查询规划器、`EXPLAIN` 与索引下推的语义防线

> **对应代码模块**：`src/planner/logical.rs`、`src/planner/physical.rs`、`src/planner/optimizer.rs`、`src/vdbe/compiler.rs`、`tests/acceptance_review.rs`  
> **对应教学标签**：`ch17`。章末的阶段测试在此标签运行。正文的完整 CLI 与跨模块回归测试在 `ch24` 仓库根目录运行。

---

## 17.1 本章目标与架构位置：从“声明式 SQL”到“高效且语义等价的物理计划”

SQL 是一门**声明式语言（Declarative Language）**：用户只告诉数据库“我要什么”（`SELECT v FROM t WHERE v = 42`），却不指定“怎么找”（是逐页扫完全表，还是走主键 `rowid` 二分定位，还是查二级索引再回表）。把“要什么”翻译成“怎么找”的桥梁，正是数据库的**查询规划器（Query Planner / Optimizer）**。

在 `mini-sqlite` 中，这条翻译流水线被清晰地拆分为三个独立表示层：

```text
BoundSelect (已绑定作用域与列亲和性)
    │
    ▼ LogicalPlan::from_bound_select()
LogicalPlan (纯关系代数树：Scan / Join / Filter / Aggregate / Project / Distinct / Sort / Limit)
    │
    ▼ lower_logical(catalog, logical)
PhysicalPlan (具体访问路径：TableScan / RowidSeek / IndexScan / IndexNestedLoopJoin ...)
    │
    ▼ compile_plan_to_bytecode(plan, scope_count)
CompiledProgram (线性 VDBE 字节码：SeekRowid / IdxSeek / IfKeyPastUpper / ResultRow ...)
```

为什么要坚持将 `LogicalPlan` 与 `PhysicalPlan` 分离，而不是直接把 `BoundSelect` 翻译成字节码？
1. **关注点分离**：`LogicalPlan` 只负责表达 SQL 的**严格语义顺序**（例如 `FROM/JOIN` 必须在 `WHERE` 之前，`WHERE` 必须在 `GROUP BY` 之前，`ORDER BY` 必须在 `LIMIT` 之前），不掺杂任何物理存储细节。
2. **规则优化可组合、可验证**：从 `LogicalPlan` 下推到 `PhysicalPlan` 时，每条优化规则（如 `Filter(Scan) -> RowidSeek`、`Filter(Scan) -> IndexScan`）都是局部树变换，容易独立审查其语义等价性。
3. **可观测性（`EXPLAIN`）**：用户执行 `EXPLAIN SELECT ...` 时，既能看到高层树状的 `PhysicalPlan`（一目了然是否命中索引），又能看到底层 `CompiledProgram` 的完整 VDBE 指令。

关于性能预期，我们保持严谨中立的工程视角：全表扫描（`TableScan`）的时间复杂度和页读 I/O 随表大小呈 $O(N)$ 线性增长；主键定位（`RowidSeek`）沿 Table B+Tree 树高下降，只需 $O(\log N)$ 次页读；而二级索引范围扫描（`IndexScan` + 回表 `SeekRowid`）需要 $O(\log N + K \log N)$ 次定位（其中 $K$ 为命中区间内的记录数）。当表行数较大且谓词选择率较低（$K \ll N$）时，索引访问能大幅减少磁盘页扫描量；而当 $K$ 接近 $N$ 时，回表随机读反而可能不如顺序全表扫描划算。**优化器的第一铁律永远不是“盲目追求加速”，而是“优化后的计划与全表扫描的结果集在任何边界输入下都 100% 语义等价”！**

---

## 17.2 逻辑计划与物理计划的核心数据结构

### 17.2.1 纯关系代数树：`LogicalPlan`

`src/planner/logical.rs` 定义了 `LogicalPlan` 及其构造函数 `from_bound_select`。请注意它严格按照 SQL 标准求值顺序自底向上堆叠算子：`Scan` -> `Join` -> `Filter (WHERE)` -> `Aggregate / Project` -> `Distinct` -> `Sort (ORDER BY)` -> `Limit`：

```rust
// src/planner/logical.rs
#[derive(Debug, Clone)]
pub enum LogicalPlan {
    EmptyRow,
    Scan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
    },
    Join {
        kind: JoinKind,
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        on: BoundExpr,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: BoundExpr,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<(String, BoundExpr)>,
    },
    Project {
        input: Box<LogicalPlan>,
        projection: Vec<(String, BoundExpr)>,
    },
    Sort {
        input: Box<LogicalPlan>,
        order_by: Vec<(BoundExpr, SortOrder)>,
    },
    Distinct {
        input: Box<LogicalPlan>,
    },
    Limit {
        input: Box<LogicalPlan>,
        limit: Option<i64>,
        offset: Option<i64>,
    },
}
```

### 17.2.2 物理算子树：`PhysicalPlan` 与 `IndexRangeBound`

当进入物理规划层（`src/planner/physical.rs`），抽象的 `Scan` 分化为三种具体的物理访问路径，而 `IndexScan` 携带了描述索引查找边界的 `IndexRangeBound`：

```rust
// src/planner/physical.rs
#[derive(Debug, Clone)]
pub enum IndexRangeBound {
    Eq(Value),
    Range {
        low: Option<(Value, bool /* inclusive */)>,
        high: Option<(Value, bool /* inclusive */)>,
    },
}

#[derive(Debug, Clone)]
pub enum PhysicalPlan {
    EmptyRow,
    TableScan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
    },
    RowidSeek {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
        target_rowid: Value,
    },
    IndexScan {
        scope_idx: usize,
        table: TableMeta,
        alias: String,
        index: IndexMeta,
        bound: IndexRangeBound,
    },
    Filter {
        input: Box<PhysicalPlan>,
        predicate: BoundExpr,
    },
    // NestedLoopJoin, IndexNestedLoopJoin, SortGroupAggregate, Project, Distinct, Sort, Limit ...
}
```

下表总结了单表过滤 `Filter(Scan, predicate)` 在不同谓词形态下的物理下推决策：

| SQL 谓词示例 | 前提条件 | 下推后的物理访问路径 | 复杂度与说明 |
| :--- | :--- | :--- | :--- |
| `WHERE id = 42` | `id` 为 `INTEGER PRIMARY KEY` (`is_rowid_alias`) | `RowidSeek(target_rowid = 42)` | $O(\log N)$ 直接命中 Table B+Tree，无回表 |
| `WHERE id = 42 AND name = 'a'` | `id` 为 `rowid` 别名 | `Filter(RowidSeek(42), name = 'a')` | 拆出合取项，保留剩余谓词过滤 |
| `WHERE v = 10` | `v` 是某 `ASC` 索引前导列 | `Filter(IndexScan(Eq(10)), v = 10)` | $O(\log N + K \log N)$，保留残余过滤兜底 |
| `WHERE v >= 10` / `v > 10` | `v` 是某 `ASC` 索引前导列 | `Filter(IndexScan(Range { low: Some((10, inc)), high: None }), ...)` | `IdxSeek` 下界定位 + `IdxNext` 顺扫 |
| `WHERE v <= 10` / `v < 10` | `v` 是某 `ASC` 索引前导列 | `Filter(IndexScan(Range { low: None, high: Some((10, inc)) }), ...)` | `IdxRewind` 起扫 + `IfKeyPastUpper` 截断 |
| `WHERE v IS NULL` 或 `v + 1 = 10` | `NULL` 常量或非常量列比较 | `Filter(TableScan, ...)` | 保守回退全表扫描，确保绝对正确 |

---

## 17.3 规则下推引擎：`RowidSeek` 与 `IndexScan`

来看 `src/planner/optimizer.rs` 中 `lower_logical` 处理 `LogicalPlan::Filter` 的核心逻辑：

```rust
// src/planner/optimizer.rs
LogicalPlan::Filter { input, predicate } => {
    if let LogicalPlan::Scan {
        scope_idx,
        table,
        alias,
    } = *input
    {
        let conjuncts = split_conjuncts(&predicate);

        // 1. 优先检查 O(log N) 主键直达：RowidSeek
        for (i, cond) in conjuncts.iter().enumerate() {
            if let Some(val) = match_rowid_eq(cond, scope_idx) {
                let rest = rebuild_conjuncts(&conjuncts, i);
                let seek = PhysicalPlan::RowidSeek {
                    scope_idx,
                    table,
                    alias,
                    target_rowid: val,
                };
                return match rest {
                    Some(r) => PhysicalPlan::Filter {
                        input: Box::new(seek),
                        predicate: r,
                    },
                    None => seek,
                };
            }
        }

        // 2. 其次检查二级索引：匹配任意前导列为 ASC 的 IndexScan
        for ix in catalog.indexes_for_table(&table.name) {
            let Some(lead) = ix.columns.first() else {
                continue;
            };
            if lead.order != SortOrder::Asc {
                continue;
            }
            for (i, cond) in conjuncts.iter().enumerate() {
                if let Some(bound) =
                    match_index_bound(cond, scope_idx, lead.table_col_idx)
                {
                    let scan = PhysicalPlan::IndexScan {
                        scope_idx,
                        table: table.clone(),
                        alias: alias.clone(),
                        index: ix.clone(),
                        bound,
                    };
                    // 关键设计：始终保留外层 Filter 残余过滤，
                    // 确保 IndexScan 与 TableScan 在任何亲和性/边界条件下 100% 语义等价！
                    let _ = i;
                    return PhysicalPlan::Filter {
                        input: Box::new(scan),
                        predicate,
                    };
                }
            }
        }

        return PhysicalPlan::Filter {
            input: Box::new(PhysicalPlan::TableScan {
                scope_idx,
                table,
                alias,
            }),
            predicate,
        };
    }

    PhysicalPlan::Filter {
        input: Box::new(lower_logical(catalog, *input)),
        predicate,
    }
}
```

### 17.3.1 合取拆解（CNF Conjunct Splitting）与对称比较翻转

一条 `WHERE` 子句往往由多个 `AND` 条件串在一起（例如 `WHERE amount > 50 AND user_id = 1`）。`split_conjuncts` 递归地把 `BinaryOp::And` 拆平成扁平的合取项列表 `Vec<BoundExpr>`，让规划器能够逐个扫描所有顶层合取条件，而不会因为 `user_id = 1` 写在 `AND` 右边就错失索引。

同时，用户既可能写 `WHERE v >= 10`，也可能反过来写 `WHERE 10 <= v`。`match_index_bound` 在匹配 `(Literal, Column)` 时会自动翻转比较方向（`Lt -> Gt`、`Le -> Ge`、`Gt -> Lt`、`Ge -> Le`、`Eq -> Eq`），让左右对称的写法享有完全一致的索引加速：

```rust
// src/planner/optimizer.rs
fn match_rowid_eq(expr: &BoundExpr, scope_idx: usize) -> Option<Value> {
    let BoundExpr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(c), BoundExpr::Literal(v @ Value::Integer(_)))
        | (BoundExpr::Literal(v @ Value::Integer(_)), BoundExpr::Column(c))
            if c.scope_idx == scope_idx && c.is_rowid_alias =>
        {
            Some(v.clone())
        }
        _ => None,
    }
}

fn match_index_bound(
    expr: &BoundExpr,
    scope_idx: usize,
    lead_col_idx: usize,
) -> Option<IndexRangeBound> {
    let BoundExpr::Binary { left, op, right } = expr else {
        return None;
    };
    let (col, lit, eff_op) = match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(c), BoundExpr::Literal(v)) => (c, v, *op),
        (BoundExpr::Literal(v), BoundExpr::Column(c)) => {
            let flipped = match op {
                BinaryOp::Eq => BinaryOp::Eq,
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Le => BinaryOp::Ge,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Le,
                _ => return None,
            };
            (c, v, flipped)
        }
        _ => return None,
    };

    if col.scope_idx != scope_idx || col.col_idx != lead_col_idx || lit.is_null() {
        return None;
    }
    // P1-1 核心修复：在构造索引搜索边界前，必须先对搜索字面量应用列的类型亲和性！
    let normalized = crate::sql::affinity::comparison_key(lit, col.affinity);
    match eff_op {
        BinaryOp::Eq => Some(IndexRangeBound::Eq(normalized)),
        BinaryOp::Ge => Some(IndexRangeBound::Range {
            low: Some((normalized, true)),
            high: None,
        }),
        BinaryOp::Gt => Some(IndexRangeBound::Range {
            low: Some((normalized, false)),
            high: None,
        }),
        BinaryOp::Le => Some(IndexRangeBound::Range {
            low: None,
            high: Some((normalized, true)),
        }),
        BinaryOp::Lt => Some(IndexRangeBound::Range {
            low: None,
            high: Some((normalized, false)),
        }),
        _ => None,
    }
}
```

---

## 17.4 将 `RowidSeek` 与 `IndexScan` 编译为 VDBE 字节码

规划器产出 `PhysicalPlan` 之后，`src/vdbe/compiler.rs` 负责把 `RowidSeek` 和 `IndexScan` 翻译成精准的线性指令序列。

### 17.4.1 `RowidSeek` 的点查路径

对于 `SELECT v FROM t WHERE id = 1`（`id INTEGER PRIMARY KEY`），本机 `EXPLAIN` 共输出 9 条指令。访问表用到 `OpenReadTable`、`LoadConst`、`SeekRowid`、`Close` 四条指令。命中时，`on_row` 生成的 `EvalExpr` 与 `ResultRow` 负责投影和输出。未命中时，地址 4 直接跳到地址 7 关闭游标。其余三条是 `Init`、`Transaction` 和 `Halt`。主键至多对应一行，因此不需要 `Rewind` 和 `Next` 循环。

```rust
// src/vdbe/compiler.rs
PhysicalPlan::RowidSeek {
    scope_idx,
    table,
    target_rowid,
    ..
} => {
    let cur = self.alloc_cursor();
    self.scope_cursors[*scope_idx] = Some(cur);
    let r_key = self.alloc_reg();
    self.emit_open_read_table(cur, table);
    self.emit(Opcode::LoadConst {
        dest_reg: r_key,
        value: target_rowid.clone(),
    });
    let seek_addr = self.emit(Opcode::SeekRowid {
        cursor: cur,
        rowid_reg: r_key,
        jump_if_missing: 0,
    });
    on_row(self);
    let close_addr = self.emit(Opcode::Close { cursor: cur });
    self.ops[seek_addr] = Opcode::SeekRowid {
        cursor: cur,
        rowid_reg: r_key,
        jump_if_missing: close_addr,
    };
}
```

### 17.4.2 `IndexScan` 的“定位 -> 上界截断 -> 回表”闭环

二级索引扫描（`src/vdbe/compiler.rs`）会同时打开两个游标：`idx_cur`（指向 Index B-Tree）和 `tbl_cur`（指向基表 Table B+Tree），并把 `self.scope_cursors[*scope_idx]` 绑定为 `tbl_cur`（供上层 `Filter` 和 `Project` 读取完整行）。

整个循环体的指令骨架如下：

```rust
// src/vdbe/compiler.rs (核心循环体节选)
let loop_start = self.ops.len();
self.emit(Opcode::IdxKeyCol {
    cursor: idx_cur,
    col_idx: 0,
    dest_reg: cur_col_reg,
});
let upper_check = match bound {
    IndexRangeBound::Eq(v) => Some(self.emit(Opcode::IfKeyPastUpper {
        reg: cur_col_reg,
        upper: v.clone(),
        inclusive: true,
        target: 0, // 超出上界立即跳至 Close 终止扫描！
    })),
    IndexRangeBound::Range { high: Some((v, inc)), .. } => {
        Some(self.emit(Opcode::IfKeyPastUpper {
            reg: cur_col_reg,
            upper: v.clone(),
            inclusive: *inc,
            target: 0,
        }))
    }
    IndexRangeBound::Range { high: None, .. } => None,
};
self.emit(Opcode::IdxRowid {
    cursor: idx_cur,
    dest_reg: rid_reg,
});
let tbl_seek = self.emit(Opcode::SeekRowid {
    cursor: tbl_cur,
    rowid_reg: rid_reg,
    jump_if_missing: 0,
});
on_row(self);
let next_addr = self.emit(Opcode::IdxNext {
    cursor: idx_cur,
    jump_to: loop_start,
});
let close_addr = self.emit(Opcode::Close { cursor: idx_cur });
self.emit(Opcode::Close { cursor: tbl_cur });
```

注意 `IfKeyPastUpper` 在 `IndexRangeBound::Eq(v)` 下的精妙用法：对于等值查询 `WHERE v = 10`，我们先用 `IdxSeek(key=10, inclusive=true)` 定位到第一个 `>= 10` 的索引项，进入循环后立即检查 `IfKeyPastUpper(reg=cur_col_reg, upper=10, inclusive=true)`——只要当前索引键 `> 10`（包括根本不存在 `10`，`IdxSeek` 停在了 `11` 的情况），立刻跳出循环到 `Close`！这样就用一套统一的上界截断机制同时覆盖了等值查询与区间查询。

---

## 17.5 真实踩坑复盘（War Story P1-1）：建完索引后 `WHERE v = '0'` 竟然查不到数据了！

这是整本书最值得铭记的实战教训之一。请先看下面这段短短 5 行的 SQL：

```sql
CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
INSERT INTO t VALUES (1, 0);

-- 建索引前：走 TableScan，返回 0
SELECT v FROM t WHERE v = '0';

-- 建索引后：走 IndexScan！
CREATE INDEX ix ON t(v);
SELECT v FROM t WHERE v = '0';
```

在最初版本的 `optimizer.rs` 里，`match_index_bound` 直接把 AST 里的字面量 `lit`（也就是 `Value::Text("0")`）塞进了 `IndexRangeBound::Eq(lit.clone())`！结果灾难发生了：

- **建索引前**，查询走 `TableScan + Filter`。在表达式求值器 `eval_sql_comparison` 中，`v` 列携带 `Some(TypeAffinity::Integer)`，字面量 `'0'` 携带 `None`。按照 SQLite 比较亲和性规则，数值亲和性列与无亲和性操作数比较时，会对 `'0'` 应用 `INTEGER` 亲和性转为 `Value::Integer(0)`，然后 `Integer(0) == Integer(0)` 返回 `True`——查出 1 行 `0`！
- **建索引后**，规划器把它下推成了 `IndexScan(Eq(Value::Text("0")))`。在 Index B-Tree 中，表里那行数据的索引键存的是 `Value::Integer(0)`。当 `IdxSeek` 拿着 `Value::Text("0")` 去索引树里按原始存储类全序 `NULL < Numeric < Text < Blob` 二分查找时：
  $$\text{Value::Integer}(0) < \text{Value::Text}(\text{"0"})$$
  `IdxSeek` 认为 `Integer(0)` 严格小于目标键 `Text("0")`，于是**直接跳过了这一行**，返回空结果集 `""`！

**仅仅执行了一条 `CREATE INDEX`，同一条 `SELECT` 的查询结果竟然从 `"0"` 变成了空！** 在生产数据库里，这是最高等级的“索引静默破坏正确性”灾难。

### 17.5.1 修复方案：搜索前强制亲和性规范化 + 保留残余 `Filter`

在 **P1-1 修复** 中，我们加装了双层安全防线：

1. **第一层防线（防漏查 / False Negatives）**：在 `match_index_bound` 中，构造 `IndexRangeBound` 之前，**用索引列亲和性准备比较键**：
   ```rust
   let normalized = crate::sql::affinity::comparison_key(lit, col.affinity);
   ```
   这样 `WHERE v = '0'` 中的 `Text("0")` 在进入 `IdxSeek` 之前就被规范化为了 `Integer(0)`，精准命中索引树里的 `Integer(0)`！
2. **第二层防线（防误查 / False Positives）**：在 `lower_logical` 中，即便已经生成了 `IndexScan`，我们**依然在外层保留完整的 `PhysicalPlan::Filter { input: Box::new(scan), predicate }`**！

> **💡 SQLite 内核揭秘：为什么保留外层残余 `Filter` 是极其高明的保守工程策略？**  
> 思考一个更刁钻的边界场景：假设列 `v` 是 `TEXT` 亲和性，但表里通过某种历史写入或 `CAST` 混入了不同存储类的值，或者 SQL 里有 `WHERE v = 10 AND other_col > 5`。如果规划器激进地把整个 `Filter` 删掉，任何细微的亲和性差异或附加条件都会导致 `IndexScan` 产出多余的假阳性行。  
> 而保留残余 `Filter` 的代价极小——它只对已经通过索引筛选出来的 $K$ 条候选行执行内存表达式求值，却换来了铁一般的数学保证：**只要索引下界不漏行（No False Negatives），外层 `Filter` 就能 100% 保证最终结果与 `TableScan` 逐行一致！**

---

### 用索引前后的结果检查范围边界

有两个相邻的可表示浮点数 `9007199254740992.0` 与 `9007199254740994.0`，整数 `9007199254740993` 位于它们之间。对于谓词 `a < 9007199254740993`，若先把右侧转成 REAL，就会排除第一行。游标没有访问的记录无法靠后面的 Filter 找回来。范围端点、等值查找和索引 JOIN 因此都使用 `comparison_key`。

## 17.6 `EXPLAIN` 诊断输出全解析

为了让开发者和用户清晰洞察规划器与编译器的每一次决策，`src/planner/optimizer.rs` 中的 `explain_plan` 会递归格式化 `PhysicalPlan` 树，再由 `Database::execute_explain` 将它与 `format_bytecode(&compiled.ops)` 拼接输出。

```rust
// src/planner/optimizer.rs (节选)
pub fn explain_plan(plan: &PhysicalPlan, indent: usize) -> String {
    use std::fmt::Write;
    let pad = "  ".repeat(indent);
    let mut out = String::new();
    match plan {
        PhysicalPlan::TableScan { table, alias, .. } => {
            let _ = writeln!(
                &mut out,
                "{pad}TableScan table={} alias={} root=Page({})",
                table.name, alias, table.root_page.get()
            );
        }
        PhysicalPlan::RowidSeek { table, target_rowid, .. } => {
            let _ = writeln!(&mut out, "{pad}RowidSeek table={} rowid={target_rowid}", table.name);
        }
        PhysicalPlan::IndexScan { table, index, bound, .. } => {
            let _ = writeln!(
                &mut out,
                "{pad}IndexScan index={} on {} bound={bound:?} (with Rowid table lookup)",
                index.name, table.name
            );
        }
        PhysicalPlan::Filter { input, .. } => {
            let _ = writeln!(&mut out, "{pad}Filter");
            out.push_str(&explain_plan(input, indent + 1));
        }
        // ... 其余算子格式化
    }
    out
}
```

在 `ch24` 仓库根目录依次执行。每次独立执行一条 `EXPLAIN`，因为 CLI 只显示最近一个具有列元数据的结果表，之后的无结果 DML 或 COMMIT 不覆盖它；要比较多条 EXPLAIN，应分别执行。

```bash
plan_lab=$(mktemp -d)
plan_db="$plan_lab/plan.db"
cargo run --offline --locked --quiet -- "$plan_db" \
  "CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER); INSERT INTO t VALUES(1,0); EXPLAIN SELECT v FROM t WHERE v = '0';"
cargo run --offline --locked --quiet -- "$plan_db" \
  "CREATE INDEX ix ON t(v); EXPLAIN SELECT v FROM t WHERE v = '0';"
```

**建索引前**

```text
plan
-- Physical Plan --
Project [v]
  Filter
    TableScan table=t alias=t root=Page(2)

-- VDBE Bytecode --
addr  opcode
----  ------------------------------------------------------------
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  OpenReadTable { cursor: 0, root_page: PageId(2) }
0003  Rewind { cursor: 0, jump_if_empty: 9 }
0004  EvalExpr -> r[2]
0005  IfZero { reg: 2, target: 8 }
0006  EvalExpr -> r[1]
0007  ResultRow { start_reg: 1, count: 1 }
0008  Next { cursor: 0, jump_to: 4 }
0009  Close { cursor: 0 }
0010  Halt
```

**建索引后**

```text
plan
-- Physical Plan --
Project [v]
  Filter
    IndexScan index=ix on t bound=Eq(Integer(0)) (with Rowid table lookup)

-- VDBE Bytecode --
addr  opcode
----  ------------------------------------------------------------
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  OpenReadIndex { cursor: 0, root_page: PageId(3), orders: [Asc] }
0003  OpenReadTable { cursor: 1, root_page: PageId(2) }
0004  LoadConst { dest_reg: 3, value: Integer(0) }
0005  IdxSeek { cursor: 0, key_reg: 3, inclusive: true, jump_if_missing: 15 }
0006  IdxKeyCol { cursor: 0, col_idx: 0, dest_reg: 4 }
0007  IfKeyPastUpper { reg: 4, upper: Integer(0), inclusive: true, target: 15 }
0008  IdxRowid { cursor: 0, dest_reg: 5 }
0009  SeekRowid { cursor: 1, rowid_reg: 5, jump_if_missing: 14 }
0010  EvalExpr -> r[2]
0011  IfZero { reg: 2, target: 14 }
0012  EvalExpr -> r[1]
0013  ResultRow { start_reg: 1, count: 1 }
0014  IdxNext { cursor: 0, jump_to: 6 }
0015  Close { cursor: 0 }
0016  Close { cursor: 1 }
0017  Halt
```

建索引后，地址 4 和 7 使用同一个整数键 `Integer(0)`。地址 10 和 11 重新执行完整的 WHERE 条件，防止把索引候选直接当作查询结果。

> **🦀 Rust 惯用法与避坑：为什么 `if lead.order != SortOrder::Asc { continue; }` 是必要的？**  
> 在 `lower_logical` 中，我们目前只为前导列是 `ASC` 的索引启用 `IndexScan` 与 `IndexNestedLoopJoin`。因为如果索引前导列是 `DESC`，逻辑上的“下界 `v >= 10`”在索引树物理顺序中实际上变成了“从头扫描直到遇到 `< 10` 的截断上界”，`IdxSeek` 与 `IfKeyPastUpper` 的方向必须全部反转。在尚未实现反向范围下推前，显式 `continue` 回退到 `TableScan` 是最安全的工程选择——宁可多扫几页，绝不返回错误结果！

---

## 17.7 与系统其余模块的集成

查询规划器处于 SQL 前端（`src/sql/binder.rs`）和 VDBE 执行层（`src/vdbe/`）的枢纽位置：
- **上游输入**：依赖 `Binder` 在 `BoundColumnRef` 中精准填入 `is_rowid_alias` 和 `affinity`，以及 `Catalog::indexes_for_table` 返回的最新索引元数据。
- **下游输出**：直接交付给 `compile_plan_to_bytecode`（执行路径）与 `explain_plan`（诊断路径）。下一章的多表 `JOIN` 优化（`IndexNestedLoopJoin`）也将在同一个 `lower_logical` 函数中自然生长出来。

---

## 17.8 测试验证与 sqlite3 互测

在 `tests/acceptance_review.rs` 中，我们专门为 **P1-1 索引亲和性不变式**编写了回归测试：在建索引前运行 `SELECT v FROM t WHERE v='0'`，建索引后再运行完全相同的 SQL，强制断言结果必须逐字节一致！

```rust
// tests/acceptance_review.rs
#[test]
fn index_must_preserve_affinity() {
    let db = Database::open_in_memory().unwrap();
    db.execute(INIT).unwrap(); // CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES(1,0);
    let sql = "SELECT v FROM t WHERE v='0'";
    let before = db.execute(sql).unwrap().to_sqlite_list();
    assert_eq!(before, "0");
    db.execute("CREATE INDEX ix ON t(v);").unwrap();
    assert_eq!(db.execute(sql).unwrap().to_sqlite_list(), before);
}
```

> **🔬 动手与 sqlite3 互测：验证官方 SQLite 的 `EXPLAIN QUERY PLAN` 与 `Affinity` 指令**  
> 在终端运行以下命令，观察官方 `sqlite3` 如何在走索引前处理 `v = '0'`：
> ```bash
> sqlite3 -batch -bail -init /dev/null :memory: "
>   CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
>   INSERT INTO t VALUES(1, 0);
>   CREATE INDEX ix ON t(v);
>   EXPLAIN QUERY PLAN SELECT v FROM t WHERE v = '0';
>   EXPLAIN SELECT v FROM t WHERE v = '0';
>   SELECT v FROM t WHERE v = '0';
> "
> ```
> SQLite 3.55.0 实测计划为 `SEARCH t USING COVERING INDEX ix (v=?)`。地址 3 的 `Affinity` 为地址 4 的 `SeekGE` 准备数值键，查询返回 `0`。项目 CLI 在规划阶段调用 `comparison_key`，还会按 rowid 回表。运行 `cargo test --offline --locked --test acceptance_review index_must_preserve_affinity` 验证结果。


### V8/V9：逻辑 LIMIT、空输入短路与精确执行边界

WHERE、ORDER BY 与 LIMIT 的关系仍是 SQL 的逻辑处理顺序，不意味着每个物理算子都必须执行。V8 的 Binder 接受有符号整数直接量，负 LIMIT 归一化为不限额，负 OFFSET 归一化为 0。在绑定完成后，编译器可识别 LIMIT 0，无需打开 TableScan、IndexScan 或分组聚合的输入，仍返回完整的输出列元数据。

```rust
// Accept signed integer literals in this SQL subset. SQLite treats a
// negative LIMIT as unlimited and a negative OFFSET as zero.
let limit = bind_signed_integer_term(stmt.limit.as_ref(), "LIMIT")?.filter(|n| *n >= 0);
let offset = bind_signed_integer_term(stmt.offset.as_ref(), "OFFSET")?.map(|n| n.max(0));
```

例如 `SELECT x FROM t LIMIT -1 OFFSET -2` 对 t 中按普通扫描顺序的 11、22、33 三行全部返回，官方与本版实测一致。对同一表查看 `EXPLAIN SELECT x FROM t LIMIT 0`，物理计划仍可显示 TableScan 子树，而 VDBE 实际只发射 Init、Transaction、Halt。这不是计划与执行两张皮：计划表示语义，编译器在已知输出为空时省掉无意义的工作。

本版支持的是有符号整数直接量，并不是 SQLite 全部 LIMIT 表达式。V9 已明确拒绝无 LIMIT 的独立 OFFSET，见 v9_sql。对非 DISTINCT 的流式 SELECT，V9 发射 LimitCheck 后才计算投影，以便 OFFSET 跳过不需计算的行；DISTINCT 仍在投影去重之后计数。最后一个有效 ResultRow 令 PC 直接指向 Halt，不会继续扫描下一候选（第14章及 v9_execution）。正 LIMIT 的排序或聚合路径仍一般先物化数据，不能据此宣称所有查询都只读取指定数量的输入行。

---

## 17.9 本章小结

本章构建了清晰的三层查询规划与字节码编译架构：

1. **逻辑与物理分离**：`LogicalPlan` 严格固化 SQL 语义顺序，`PhysicalPlan` 专注访问路径选择，二者经 `EXPLAIN` 与 `CompiledProgram` 完整呈现。
2. **精准的访问路径下推**：实现了合取项拆解、比较方向对称翻转、`RowidSeek` 主键直达以及 `IndexScan`（含 `IdxSeek` + `IfKeyPastUpper` + `SeekRowid` 闭环）。
3. **语义等价性防线（P1-1 复盘）**：通过 `comparison_key(lit, col.affinity)` 消除索引搜索时的类型亲和性错配（防漏查），通过保留外层残余 `Filter` 消除任何边界假阳性（防误查）。

单表查询的规划与索引下推已经就绪。接下来在第 18 章，我们将把战场扩展到**多表连接（`INNER JOIN` 与 `LEFT JOIN`）**——看作用域如何消除跨表列名歧义，以及如何利用 **`IndexNestedLoopJoin`** 减少候选访问。在右侧候选数很少、回表成本有限时，主要定位成本近似 $O(N \log M)$；重复键、输出和回表成本不能省略，第 18 章将给出更完整的模型。

---

## 17.10 动手练习与思考题

1. **双边区间合并（Range Intersection）**：当前 `lower_logical` 遇到 `WHERE v >= 10 AND v <= 20` 时，只会把第一个匹配到的合取项（`v >= 10`）下推为 `Range { low: Some((10, true)), high: None }`，而把 `v <= 20` 留给外层 `Filter`（导致索引扫完整个右半区）。请改造 `lower_logical`，合并同一索引前导列上的上下界，生成 `Range { low: Some((10, true)), high: Some((20, true)) }`，并通过 `EXPLAIN` 验证生成的字节码同时包含 `IdxSeek` 和 `IfKeyPastUpper`！
2. **支持 `DESC` 索引范围扫描**：为前导列为 `SortOrder::Desc` 的索引设计正确的 `IndexRangeBound` 映射与字节码截断逻辑（提示：在降序索引上，`v >= 10` 应该从 `IdxRewind` 开始扫描，并在 `cur_col < 10` 时提前停止）。
3. **思考题（为什么 `WHERE v = 'abc'` 在 `v INTEGER` 上要小心处理）**：假设 `t(v INTEGER)` 中有一行合法插入的文本 `'abc'`（SQLite 动态类型允许 `INTEGER` 列存放无法转成整数的字符串）。执行 `SELECT v FROM t WHERE v = 'abc'` 时，`comparison_key(&Value::Text("abc".into()), TypeAffinity::Integer)` 会返回什么？此时走 `IndexScan` 能正确命中这行吗？请结合 `src/sql/affinity.rs` 推演验证。
4. **思考题（何时不该走索引）**：假设表 `t` 有 10 万行，`v` 列只有 `0` 和 `1` 两个值各占 5 万行。执行 `SELECT * FROM t WHERE v = 1` 时，我们的规则优化器依然会选择 `IndexScan`。请分析在这种高选择率（50% 命中）场景下，`IndexScan` 的随机回表 I/O 为什么可能比全表扫描更慢，以及基于统计信息（如 SQLite 的 `ANALYZE` / `sqlite_stat1`）的代价优化器（CBO）会如何做出不同选择。

## 阶段源码实验

在干净的学习副本内切换到 `ch17`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch17
cargo test --offline --locked --test chapter_17
cargo test --offline --locked
```

下面是 `ch17` 中的 `tests/chapter_17.rs` 全文。

```rust
use mini_sqlite::{
    catalog::Catalog,
    planner::build_physical_plan,
    sql::{Statement, binder::bind_select, parse_one_statement},
    storage::{MemoryStorage, Pager},
    vdbe::{Vm, compile_plan_to_bytecode},
};
use std::sync::Arc;
#[test]
fn plan_to_real_vm() {
    let Statement::Select(q) = parse_one_statement("SELECT 1+2*3").unwrap() else {
        panic!()
    };
    let cat = Catalog::default();
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let reader = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "7");
}

#[test]
fn real_vm_materializes_old_short_records_with_snapshot_schema() {
    use mini_sqlite::storage::FileStorage;
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER PRIMARY KEY); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT; INSERT INTO t VALUES(2,'present')").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) = parse_one_statement("SELECT a,b FROM t").unwrap() else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(program, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "1|NULL\n2|present");
}

#[test]
fn limit_zero_compiles_metadata_only_for_streaming_projection() {
    let Statement::Select(q) = parse_one_statement("SELECT 1 AS v LIMIT 0").unwrap() else {
        panic!()
    };
    let cat = Catalog::default();
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    assert_eq!(program.columns, ["v"]);
    assert!(!program.ops.iter().any(|op| matches!(
        op,
        mini_sqlite::vdbe::Opcode::EvalExpr { .. }
            | mini_sqlite::vdbe::Opcode::OpenReadTable { .. }
    )));
    let reader = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let result = Vm::new(program, &reader).run().unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(result.columns, ["v"]);
}

#[test]
fn stream_limit_does_not_read_or_project_a_later_candidate() {
    use mini_sqlite::storage::FileStorage;
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'FF'); CREATE TABLE s(x); INSERT INTO s VALUES(X'FF'),(X'41')").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    for sql in [
        "SELECT x||'' FROM t LIMIT 1",
        "SELECT x||'' FROM t WHERE x||''='A' LIMIT 1",
        "SELECT x||'' FROM s LIMIT 1 OFFSET 1",
    ] {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &b);
        let result = Vm::new(compile_plan_to_bytecode(&plan, b.tables.len()), &p)
            .run()
            .unwrap();
        assert_eq!(result.to_sqlite_list(), "A", "{sql}");
    }
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
