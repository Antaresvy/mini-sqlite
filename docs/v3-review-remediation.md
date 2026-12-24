# v3 候选稿：第四轮代码审核整改

基线：`f0a4d56`（522 页 PDF）。本次审核的 13 项用例来自用户提供的 `v3_review.rs`，原样复制到 `tests/v3_review.rs`；接手后立即执行该测试文件，独立复现 **0/13**。官方交叉验证使用本机 SQLite 3.55.0。不得以任何单轮测试通过作为正式发布许可。

## 审核项目、修复路径与验证

| 优先级 | 失败行为 | 修复验证入口 |
|---|---|---|
| P0 | 删除索引内部键时遗留索引记录 | `index_delete_all_including_pivots`；独立多层索引及随机 DML 回归 |
| P0 | UNIQUE 只比较含 RowId 记录、漏掉内部分隔键 | `unique_index_interior_key`；含 NULL、复合键、DESC、边界和数值等价 |
| P0 | integrity_check 未验证真正的唯一前缀 | 独立损坏文件及表/索引双向对应测试 |
| P0 | 首页落盘后主库长度未增长，打开失败 | `wal_reopen_after_first_page_only_checkpoint`；变长提交部分持久化矩阵 |
| P0 | WAL 完整中段校验失败导致静默截断 | `wal_interior_damage_must_not_silently_discard_commits`；逐帧/头损坏和 I/O 错误 |
| P0 | 表名与索引同名 | `table_must_not_shadow_index`；同名大小写和相反创建顺序 |
| P0 | 重复 PRIMARY KEY | `repeated_primary_key`；列级与表级约束组合 |
| P1 | 普通索引名中的 UNIQUE 被解释为约束 | `index_name_cannot_change_constraint`；语法标记、注释、引号与名称 |
| P1 | MIN / -1 与 MIN % -1 panic | `min_div_neg_one`、`min_mod_neg_one`；整数/浮点/零边界 |
| P1 | 浮点取模 | `real_remainder`；显式整数转换及结果类型 |
| P1 | SUM 纯整数溢出错误 | `sum_integer_overflow`；SUM 与 AVG 区分 |
| P1 | GROUP BY 投影列序号 | `group_by_result_column`；序号/别名/聚合合法性 |
| P1 | INSERT 重复目标列 | `duplicate_insert_columns`；普通列与 RowId 别名的特殊行为 |

## 综合差分

`tests/v3_integration.rs` 从官方 SQLite 创建包含 700 行、复合 UNIQUE 索引及第二个排序索引的真实文件开始。每种日志模式分别执行 12 轮固定种子的随机插入、更新、删除，每轮 8 次写入操作；故意在第二行引入 UNIQUE 冲突，验证第一行不会部分生效。每轮逐条验证有序结果、索引范围、投影位置分组、NULL 搜索，检查 mini-sqlite 完整性，再完成离线交接、关闭连接并由官方 SQLite 进行 `PRAGMA integrity_check` 及全表行对比。不是只对比行数或只验证最后一轮。

## 兼容性边界

本工程仍是教学型 SQLite 文件格式子集；不会与官方 SQLite 并发打开同一文件。真实磁盘故障超出模拟器模型，随机矩阵也非穷尽证明。任何尚未确认的日志损坏不能被解释为旧值正常返回。本版为整改候选，需用户独立审核后才能考虑正式发布。

## 2026-12-24 实测结果（候选版）

| 测试组 | 通过数 |
|---|---:|
| f0a4d56 已有测试 | 65/65 |
| 用户原始第四轮审核 `v3_review.rs` | 13/13 |
| `index_integrity_v3.rs` | 3/3 |
| `schema_dml_regression.rs` | 7/7 |
| `numeric_v3.rs` | 7/7 |
| `wal_recovery_extended.rs` | 7/7 |
| `v3_integration.rs` | 3/3 |
| **主线总计** | **105/105** |

```sh
cargo test --offline --locked --all-targets
cargo fmt --all -- --check
cargo clippy --offline --locked --all-targets -- -D warnings
```

以上三条实际返回 0，Clippy 无警告。新增专项用例还覆盖：

- 索引：深层变长记录、复合键、两棵索引、96 次随机增删改分 8 轮交叉验证、最终删空及根收缩；构造原先合法的非唯一索引树，修改元数据为 UNIQUE 后检测重复前缀。
- Schema：大小写同名、表索引相反创建顺序、IF NOT EXISTS、重复主键组合、不同合法 RowId 声明、普通索引名称和注释、损坏 rootpage、元数据与预期一致性；缺失预期索引项时验证语句回滚。
- 数值：约 70 项 SQLite 类型、值与错误交叉样本；负零等价、除法/取模极值、文本与 BLOB 前缀转换、SUM 与 AVG 溢出、浮点补偿累加、GROUP BY 位置和别名。
- WAL：40 种增长主库部分持久化前缀、40 种部分页面落盘（含长度调整和 sync 失败）；多种 WAL 头、每个完整帧损坏、短头、有效 CRC 但 Page 1 语义矛盾、I/O 读/长度失败、缺失页无 WAL 版本。验证日志不丢、可恢复者值精确匹配。
- 集成：两种日志模式下每轮真实官方 SQLite 完整性检查、约束失败后的语句原子性；此外修复 CLI 显式 `:memory:` 被误当磁盘路径（回归测试先失败后通过）。

上述结果并未将引擎等同于官方 SQLite，也未取得下一轮独立审核通过的结论。

逐章源代码已新增独立 `v3-chapters` 分支，24 个标签逐个从独立干净克隆通过测试。最后一章 135 项（105 项正式＋30 个阶段实验）；旧历史保持。完整记录见 [v3 逐章验收](chapter-versions-v3.md)。书中 24 份阶段实验直接读取该标签的测试文件，并逐字对比。

修订候选 PDF：`dist/mini-sqlite-book.pdf`，A4 **562 页**（28,838,523 字节）。325/325 个实际 PDF 命名目录目标两轮稳定，24/24 个阶段测试清单与标签内容一致；书稿中的 Cargo 测试命令全部实际运行，最终文件重新验证通过。第 10、13、16、19、22–24 章及相关第 8、12、15 章、附录 B 均同步复核。封面明确标注“修订候选稿”，本次不发布正式版本、不推送。
