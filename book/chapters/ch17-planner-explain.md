# 第 17 章：从全表扫描到索引查找——查询规划与 `EXPLAIN`

## 17.1 为什么不承诺“百倍加速”？

索引到底能加速多少倍，取决于表的数据量、谓词选择性（命中的行比例）、是否需要回表（Table Lookup）、缓存命中率与存储介质。有时对 80% 都命中的低选择性列走二级索引回表，反而比顺序全表扫描慢得多。本章的重点是搭建清晰的 **逻辑计划 → 物理计划 → 字节码** 三阶段管线，并用 `EXPLAIN` 亲眼观察优化器的选路决策。

## 17.2 `LogicalPlan` 与 `PhysicalPlan` 分层

```rust
pub enum PhysicalPlan {
    EmptyRow,
    TableScan { scope_idx: usize, table: TableMeta, alias: String },
    RowidSeek { scope_idx: usize, table: TableMeta, alias: String, target_rowid: Value },
    IndexScan { scope_idx: usize, table: TableMeta, alias: String, index: IndexMeta, bound: IndexRangeBound },
    Filter { input: Box<PhysicalPlan>, predicate: BoundExpr },
    NestedLoopJoin { kind: JoinKind, left: Box<PhysicalPlan>, right: Box<PhysicalPlan>, on: BoundExpr },
    SortGroupAggregate { input: Box<PhysicalPlan>, group_by: Vec<BoundExpr>, having: Option<BoundExpr>, projection: Vec<(String, BoundExpr)> },
    Project { input: Box<PhysicalPlan>, projection: Vec<(String, BoundExpr)> },
    Distinct { input: Box<PhysicalPlan> },
    Sort { input: Box<PhysicalPlan>, order_by: Vec<(BoundExpr, SortOrder)> },
    Limit { input: Box<PhysicalPlan>, limit: Option<i64>, offset: Option<i64> },
}
```

在 `src/planner/optimizer.rs` 的 `lower_logical()` 中，我们实施两条高收益且语义安全的规则：
1. `rowid = <const>` 或 `INTEGER PRIMARY KEY = <const>` → 降维为 O(log N) **`RowidSeek`**；
2. 索引首列 `ASC` 满足 `=`, `>`, `>=`, `<`, `<=` 常量边界 → 降维为 **`IndexScan` + 回表 `SeekRowid`**，同时**保留残余 `Filter` 谓词**确保在混合数值/文本亲和性边界下，索引扫描与全表扫描结果 100% 语义等价。

本章对应 Git Tag：`ch17-planner-explain`。
