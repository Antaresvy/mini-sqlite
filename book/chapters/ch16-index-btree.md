# 第 16 章：Index B-Tree（`0x0A`/`0x02`）：内部节点存键与中序游标

## 16.1 全书最容易踩的存储坑：SQLite 索引树不是 B+Tree！

如果你按照教科书上的 B+Tree 去实现 SQLite 二级索引——以为“顺序遍历只需沿着叶节点 `0x0A` 一路向右扫”——**你一定会悄悄漏数据！**

[[DIAGRAM:table_vs_index_btree]]

我们在本机官方 `sqlite3 3.55.0` 上做了一个铁证如山的实验：建一张 1000 行的表并创建普通二级索引 `ix_b`，用 `dbstat` 查看物理布局：

| 对象 | 内部页 (`0x02`) Cell 数 | 叶页 (`0x0A`) Cell 数 | 总计 |
| :--- | ---: | ---: | ---: |
| **Table `b`** | 2（仅路由 `rowid`） | **1000** | 1000 |
| **Index `ix_b`** | **2（真实索引记录！）** | **998** | **998 + 2 = 1000** |

这就是为什么我们在 `src/storage/btree/` 中彻底拆分了 `table.rs` 和 `index.rs`：

1. **分裂提升规则**：`Index B-Tree` 分裂时，中位完整索引项 `[cols..., rowid]` 被 **移动（Move）** 至父节点 `0x02`，**子节点绝不重复保留**；
2. **中序遍历游标**：`IndexBtreeCursor` 离开某个已耗尽叶页时，不跳过父节点，而是停留在父节点 `parent.slot_idx` **先产出该内部节点自身的真实索引记录**，随后再下探其右邻子树；
3. **内部节点删除**：如果待删键恰好位于 `0x02` 内部节点中，先调用 `pop_rightmost_entry()` 提取其左子树最右叶页的最大前驱键替换该内部槽位，保证树序与高度不变量完好无损。

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo test --test review_reference_cases review_case_2`：插入 1000 行并建索引，`count_index_cells_by_level` 精确确认 `interior > 0` 且 `leaf + interior == 1000`，范围扫描返回完整的 **1000 行**，官方 `PRAGMA integrity_check` 返回 `ok`！本章对应 Git Tag：`ch16-index-btree`。
