# 第 19 章：临时排序器（Sorter）、排序分组 `GROUP BY` 与聚合器

## 19.1 为什么不能直接对未排序输入做“流式分组”？

假设输入行的分组键依次为 `A, B, A, C, B, A`。如果只维护一个“当前组累加器”，遇到 `B` 就冲刷 `A`，结果会错误地吐出 **3 组 `A` 和 2 组 `B`**！

在 `src/vdbe/vm.rs` 的 `eval_sort_group_aggregate()` 中，我们严格采用 **先按分组键全序排序（`compare_storage_values`），再按相邻等价组切分归约** 的 **Sort-Based Grouping** 策略；`ORDER BY` 则统一经由 `EphemeralSorter`（按各列 `ASC`/`DESC` 独立反转比较结果，并支持排序未出现在 `SELECT` 投影列表中的隐藏列！）。

## 19.2 聚合函数的边界语义清单

| 场景 | 必须遵循的 SQL 标准行为 | `Accumulator` 实现 |
| :--- | :--- | :--- |
| 无 `GROUP BY` + 空表 | 返回 **1 行**：`COUNT=0`, `SUM/AVG/MIN/MAX=NULL` | `if group_by.is_empty() { vec![eval_one_group(...)] }` |
| 有 `GROUP BY` + 空表 | 返回 **0 行** | `if scope_rows.is_empty() { return Ok(vec![]) }` |
| `COUNT(*)` vs `COUNT(col)` | `*` 计入 `NULL` 行；`col` 跳过 `NULL` | `if wildcard \|\| !value.is_null() { count += 1 }` |
| `SUM` 全为 `INTEGER` 溢出 | 自动平滑升级为 `REAL` 累加，不 panic | `int_sum.checked_add(*i)` 失败时切 `use_real = true` |

> **🦀 Rust 惯用法与避坑：`ORDER BY` 之后才执行 `LIMIT` / `OFFSET`**
> 无论是逻辑计划构建还是物理执行，顺序永远是 `FROM/JOIN → WHERE → GROUP BY/HAVING → SELECT 投影 → DISTINCT → ORDER BY → LIMIT/OFFSET`。

本章对应 Git Tag：`ch19-sort-aggregate`。至此 **M4 关系查询引擎里程碑** 正式收官！
