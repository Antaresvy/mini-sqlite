# 第 24 章：差分测试、损坏文件防御与通往工业级内核之路

> **运行版本**　章末独立实验使用 `ch24`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

## 24.1 为什么“能跑通几个例子”远远不够？

数据库引擎最可怕的故障模式从来不是直接 `panic`，而是**安静地返回错误的结果，或者在磁盘上留下肉眼看不见的静默损坏**。一条 `DROP TABLE` 忘记回收二级索引页、一次 WAL 重新打开后从帧 1 覆盖写入、或者一个 `LEFT JOIN` 把外层 `WHERE` 误下推到 `ON` 条件中——这些 bug 在简单的冒烟测试里几乎全部“绿灯放行”，却会在真实生产负载下造成不可逆的数据丢失。

在 `mini-sqlite` 中，我们没有把测试当成写完代码后的点缀，而是围绕**不变量、数学模型、官方参照物、确定性故障与并发编排**构筑了七大核心自动化验证防线（外加专门验证 VDBE 真实字节码步进执行的 `tests/vdbe_execution.rs`）：

| 验证防线 | 对应测试文件 | 核心验证目标与不变量 |
| :--- | :--- | :--- |
| 全库结构自检 | `src/integrity/mod.rs` | 全量页归属唯一性（无孤儿页/无双重引用）、Freelist 无环、表树分隔符范围与叶深度、二级索引完整键与 rowid 一一对应、UNIQUE 前缀 |
| 十二项回归验收 | `tests/acceptance_review.rs` | 12 场真实世界边界事故：WAL 重开覆盖、阻塞交接、隐式索引、`CHECK` 防护、读错误不截断等 |
| 审核参考基准 | `tests/review_reference_cases.rs` | 1200B 索引溢出、1000 行索引内部键中序遍历、SQL 5 项比较边界、WAL 旧读者阻断 Checkpoint |
| B+Tree 属性模型 | `tests/btree_proptest.rs` | `1800/3000/1800` 三路分裂 + 对标 `BTreeMap`（强制 `tree_height >= 3`）+ 根收缩与 Freelist |
| SQL 双引擎差分 | `tests/differential.rs` | 有序精确序列比对 + 无序**保留重复计数多重集**比对官方 `sqlite3`、两阶段 `UPDATE` |
| 崩溃恢复矩阵 | `tests/crash_recovery.rs` | `StatementGuard` 局部回滚、Hot-Journal 恢复与双重崩溃（Double Crash）、撕裂头、WAL 尾帧截断 |
| 确定性并发与损坏防御 | `tests/concurrency.rs` + `tests/corruption.rs` | `Barrier` 零 `sleep` 编排 MVCC 快照隔离、`BusySnapshot`、11 类畸形/损坏输入零 `panic` 防御 |

本章将逐一拆解这套验证工程的设计哲学、真实代码与踩坑复盘，最后给出一份从 `mini-sqlite` 迈向工业级数据库内核的进阶路线图。

## 24.2 告别“假装 ok”：全库结构与语义自检

早期原型把完整性检查理解成了“表有多少行，树里就应该有多少项”。这只能证明一个计数等式。举例来说，表中两条记录的索引键均为 99，但索引标记为 UNIQUE；两条记录对应的两个索引键都存在，rowid 也一一匹配，计数和排序均正确，唯一约束却已经被破坏。另一个更隐蔽的场景：一个索引的两个真实条目都指向同一条表记录，丢失另一条的映射，只看计数也可能漏报。

新版完整性检查有相互独立的验证层：

- 物理页归属：从系统表、Freelist、所有表树、所有索引树及 overflow 链访问页。在 `owners` 中重复登记时报告问题并立即停止沿该重复引用继续递归，以抵御恶意循环及别名。最后对 (1..=total_pages) 扫描，缺少归属说明孤立页泄漏。
- 表记录行号与形状：逐叶及整个表树物理扫描严格递增；内节点 divider 和所有后代必须落在从祖先继承的下开上闭范围，所有叶深度一致，非根空页或普通零键内根非法。Page 1 因固定 100 字节数据库头可有零键内根、唯一子页的特殊布局；divider 不必等于删除后左子树仍存在的最大 rowid。
- 索引结构：通过独立递归检查非根索引页非空、所有索引叶深度一致、内节点及叶节点 overflow 归属正确；通过中序游标检查完整键（索引列＋rowid）的严格全序，以及索引列数量符合 schema。
- 索引和表一一对应：先根据 TableMeta 物化表记录（检查形状、可空短尾及 REAL 还原），再为每条记录独立抽取索引列值，特殊处理 INTEGER PRIMARY KEY 对应的 rowid；每个索引条目都验证指向的表行与索引键相等，并禁止同一 rowid 重复出现。每条表记录都必须出现一次，计数核对只是额外检查。
- 唯一约束检查：对 UNIQUE 索引本身的中序键序列，相邻非 NULL 前缀不得相等；还对表推导出的全部键独立排序并验证相同约束。比较只看索引列，不含 rowid。两层同时检查，意味着“索引与表均存在重复且彼此完全匹配”也必须报告问题。

下面是真正执行的当前 `src/integrity/mod.rs` 核心函数与语义辅助函数，而不是旧版的计数示意。

```rust
// src/integrity/mod.rs：当前函数原文
pub fn run_integrity_check(reader: &impl PageReader) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let total_pages = reader.page_count();
    let mut owners: BTreeMap<u32, String> = BTreeMap::new();

    // 1. Walk `sqlite_schema` (rooted at Page 1)
    walk_table_pages(
        reader,
        PageId::ROOT,
        "sqlite_schema",
        TableBounds::default(),
        &mut None,
        &mut owners,
        &mut problems,
    )?;

    // 2. Walk Freelist
    match collect_freelist_pages(reader) {
        Ok(free_pages) => {
            for pid in free_pages {
                let _ = claim_page(&mut owners, pid, "freelist", &mut problems);
            }
        }
        Err(e) => problems.push(format!("freelist error: {e}")),
    }

    // 3. Load Catalog and verify every Table & Index B-Tree + full index key/rowid consistency
    let catalog = Catalog::load(reader)?;
    for tbl in &catalog.tables {
        let tag = format!("table '{}'", tbl.name);
        walk_table_pages(
            reader,
            tbl.root_page,
            &tag,
            TableBounds::default(),
            &mut None,
            &mut owners,
            &mut problems,
        )?;
        let table_rows = scan_table_all(reader, tbl.root_page)?
            .into_iter()
            .map(|(rid, values)| Ok((rid, tbl.materialize_row(values)?)))
            .collect::<Result<Vec<_>>>()?;
        if table_rows.windows(2).any(|w| w[0].0 >= w[1].0) {
            problems.push(format!(
                "out-of-order or duplicate rowid in table {}",
                tbl.name
            ));
        }
        let row_map: BTreeMap<RowId, Vec<Value>> = table_rows.iter().cloned().collect();

        for ix in catalog.indexes_for_table(&tbl.name) {
            let ix_tag = format!("index '{}'", ix.name);
            let mut leaf_depth = None;
            walk_index_pages(
                reader,
                ix.root_page,
                &ix_tag,
                0,
                &mut leaf_depth,
                &mut owners,
                &mut problems,
            )?;

            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let ix_entries = scan_index_all(reader, ix.root_page, &orders)?;

            // Full keys include rowid as the final ascending tie breaker.
            // Their strict order and uniqueness are independent of SQL UNIQUE.
            for w in ix_entries.windows(2) {
                let ord = compare_index_key_slices(&w[0].0, &w[1].0, &orders, Collation::Binary)
                    .then_with(|| w[0].1.cmp(&w[1].1));
                if ord != Ordering::Less {
                    problems.push(format!(
                        "out-of-order or duplicate full key in index {}",
                        ix.name
                    ));
                    break;
                }
            }
            if ix.unique && has_duplicate_unique_prefix(&ix_entries, &orders) {
                problems.push(format!("non-unique entry in index {}", ix.name));
            }

            // Derive keys independently from each physical table row instead
            // of assuming that a row count match proves index correctness.
            let expected: BTreeMap<RowId, Vec<Value>> = row_map
                .iter()
                .map(|(rid, vals)| (*rid, expected_index_key(tbl, ix, *rid, vals)))
                .collect();
            if ix.unique {
                let mut table_keys = expected
                    .iter()
                    .map(|(r, v)| (v.clone(), *r))
                    .collect::<Vec<_>>();
                table_keys.sort_by(|a, b| {
                    compare_index_key_slices(&a.0, &b.0, &orders, Collation::Binary)
                        .then_with(|| a.1.cmp(&b.1))
                });
                if has_duplicate_unique_prefix(&table_keys, &orders) {
                    problems.push(format!(
                        "duplicate table keys violate UNIQUE index {}",
                        ix.name
                    ));
                }
            }

            let mut seen_rowids = HashSet::new();
            for (idx_cols, rid) in &ix_entries {
                if idx_cols.len() != ix.columns.len() {
                    problems.push(format!("wrong key arity in index {}", ix.name));
                }
                if !seen_rowids.insert(*rid) {
                    problems.push(format!("duplicate row {} in index {}", rid.get(), ix.name));
                }
                let Some(tbl_key) = expected.get(rid) else {
                    problems.push(format!(
                        "row {} in index {} missing from table {}",
                        rid.get(),
                        ix.name,
                        tbl.name
                    ));
                    continue;
                };
                if compare_index_key_slices(idx_cols, tbl_key, &orders, Collation::Binary)
                    != Ordering::Equal
                {
                    problems.push(format!(
                        "row {} missing from index {} (key mismatch)",
                        rid.get(),
                        ix.name
                    ));
                }
            }
            for (rid, _) in &table_rows {
                if !seen_rowids.contains(rid) {
                    problems.push(format!("row {} missing from index {}", rid.get(), ix.name));
                }
            }
            if ix_entries.len() != table_rows.len() {
                problems.push(format!(
                    "wrong # of entries in index {}: found {}, expected {}",
                    ix.name,
                    ix_entries.len(),
                    table_rows.len()
                ));
            }
        }
    }

    // 4. Verify EVERY physical page `1..=total_pages` is accounted for!
    for pno in 1..=total_pages {
        if !owners.contains_key(&pno) {
            problems.push(format!("Page {pno}: never used"));
        }
    }

    Ok(problems)
}

fn expected_index_key(tbl: &TableMeta, ix: &IndexMeta, rid: RowId, vals: &[Value]) -> Vec<Value> {
    ix.columns
        .iter()
        .map(|ic| {
            if tbl.rowid_alias_col == Some(ic.table_col_idx) {
                Value::Integer(rid.get())
            } else {
                vals.get(ic.table_col_idx).cloned().unwrap_or(Value::Null)
            }
        })
        .collect()
}

fn has_duplicate_unique_prefix(keys: &[(Vec<Value>, RowId)], orders: &[SortOrder]) -> bool {
    keys.windows(2).any(|w| {
        !w[0].0.iter().any(Value::is_null)
            && !w[1].0.iter().any(Value::is_null)
            && compare_index_key_slices(&w[0].0, &w[1].0, orders, Collation::Binary)
                == Ordering::Equal
    })
}
```

物理递归层实现如下：

```rust
// src/integrity/mod.rs：真实的物理层辅助函数节选
fn claim_page(
    owners: &mut BTreeMap<u32, String>,
    pid: PageId,
    owner: &str,
    problems: &mut Vec<String>,
) -> bool {
    if let Some(prev) = owners.get(&pid.get()) {
        problems.push(format!(
            "Page {}: referenced multiple times (by '{}' and '{}')",
            pid.get(),
            prev,
            owner
        ));
        return false;
    }
    owners.insert(pid.get(), owner.to_string());
    true
}

fn walk_overflow_pages(
    reader: &impl PageReader,
    first: Option<PageId>,
    owner: &str,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let mut cur = first;
    while let Some(pid) = cur {
        if !claim_page(owners, pid, owner, problems) {
            break;
        }
        let page = reader.read_page(pid)?;
        cur = PageId::from_be_bytes_opt([page[0], page[1], page[2], page[3]]);
    }
    Ok(())
}

/// Bounds inherited from all ancestors. Table dividers route rowids
/// `<= key` to the left and `> key` to the right. A divider need not
/// equal the surviving left subtree's maximum after deletion.
#[derive(Clone, Copy, Default)]
struct TableBounds {
    depth: usize,
    lower_exclusive: Option<RowId>,
    upper_inclusive: Option<RowId>,
}

impl TableBounds {
    fn contains(self, rowid: RowId) -> bool {
        self.lower_exclusive.is_none_or(|lower| rowid > lower)
            && self.upper_inclusive.is_none_or(|upper| rowid <= upper)
    }

    fn child(self, lower_exclusive: Option<RowId>, upper_inclusive: Option<RowId>) -> Self {
        Self {
            depth: self.depth + 1,
            lower_exclusive,
            upper_inclusive,
        }
    }
}

fn walk_table_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    bounds: TableBounds,
    leaf_depth: &mut Option<usize>,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let depth = bounds.depth;
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Table B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    if !claim_page(owners, pid, owner, problems) {
        return Ok(());
    }
    let buf = reader.read_page(pid)?;
    let view = parse_table_page(pid, &buf)?;
    // Empty root leaves are legitimate. Page 1 alone may also be a
    // zero-key interior virtual root, because its 100-byte database
    // header leaves less space than its ordinary-page child.
    if view.cell_count() == 0
        && (depth > 0 || (view.page_type().is_interior() && !pid.is_root_page()))
    {
        problems.push(format!("invalid empty table page {pid} in {owner}"));
    }
    match view.page_type() {
        BtreePageType::TableLeaf => {
            if let Some(expected_depth) = *leaf_depth {
                if depth != expected_depth {
                    problems.push(format!("unbalanced table leaf at {pid} in {owner}"));
                }
            } else {
                *leaf_depth = Some(depth);
            }
            let mut prev_rowid = None;
            for i in 0..view.cell_count() {
                let c = TableLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if let Some(prev) = prev_rowid
                    && c.rowid <= prev
                {
                    problems.push(format!("out-of-order rowid on {pid} in {owner}"));
                }
                if !bounds.contains(c.rowid) {
                    problems.push(format!(
                        "rowid {} outside table separator bounds on {pid} in {owner}",
                        c.rowid
                    ));
                }
                prev_rowid = Some(c.rowid);
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
            }
        }
        BtreePageType::TableInterior => {
            let mut lower = bounds.lower_exclusive;
            for i in 0..view.cell_count() {
                let c = TableInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                if !bounds.contains(c.key) || lower.is_some_and(|l| c.key <= l) {
                    problems.push(format!(
                        "out-of-order or out-of-bounds table separator {} on {pid} in {owner}",
                        c.key
                    ));
                }
                walk_table_pages(
                    reader,
                    c.left_child,
                    owner,
                    bounds.child(lower, Some(c.key)),
                    leaf_depth,
                    owners,
                    problems,
                )?;
                lower = Some(c.key);
            }
            walk_table_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                bounds.child(lower, bounds.upper_inclusive),
                leaf_depth,
                owners,
                problems,
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn walk_index_pages(
    reader: &impl PageReader,
    pid: PageId,
    owner: &str,
    depth: usize,
    leaf_depth: &mut Option<usize>,
    owners: &mut BTreeMap<u32, String>,
    problems: &mut Vec<String>,
) -> Result<()> {
    if depth >= MAX_BTREE_DEPTH {
        problems.push(format!("Index B-Tree depth exceeded at {pid} in {owner}"));
        return Ok(());
    }
    if !claim_page(owners, pid, owner, problems) {
        return Ok(());
    }
    let buf = reader.read_page(pid)?;
    let view = parse_index_page(pid, &buf)?;
    if depth > 0 && view.cell_count() == 0 {
        problems.push(format!("empty non-root index page {pid} in {owner}"));
    }
    match view.page_type() {
        BtreePageType::IndexLeaf => {
            if let Some(expected_depth) = *leaf_depth {
                if depth != expected_depth {
                    problems.push(format!("unbalanced index leaf at {pid} in {owner}"));
                }
            } else {
                *leaf_depth = Some(depth);
            }
            for i in 0..view.cell_count() {
                let c = IndexLeafCellRef::parse(view.cell_slice_from_offset(i)?)?;
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
            }
        }
        BtreePageType::IndexInterior => {
            for i in 0..view.cell_count() {
                let c = IndexInteriorCellRef::parse(view.cell_slice_from_offset(i)?)?;
                walk_overflow_pages(reader, c.first_overflow, owner, owners, problems)?;
                walk_index_pages(
                    reader,
                    c.left_child,
                    owner,
                    depth + 1,
                    leaf_depth,
                    owners,
                    problems,
                )?;
            }
            walk_index_pages(
                reader,
                view.right_most_child().unwrap(),
                owner,
                depth + 1,
                leaf_depth,
                owners,
                problems,
            )?;
        }
        _ => {}
    }
    Ok(())
}
```

举一个孤立页的案例：Page 1 是系统表、Page 2 表根、Page 3 索引根。如果 DROP TABLE 只删除系统表记录但不释放表页和索引页，遍历结束 owners 只剩 Page 1，最后检查会报告 Page 2、3 未使用。只有将这两页归还 Freelist 并更新头部计数，才可能返回 ok。

第四轮专项实验则更难：官方 SQLite 创建 1000 条具有完全相同索引列值的普通索引记录，然后仅在临时测试库中通过 writable_schema 将该索引的 DDL 改成 UNIQUE。表和索引的数量、rowid、完整键有序性均不受影响，但官方 sqlite3 的 `PRAGMA integrity_check` 报 `non-unique entry in index ix`。本版的索引扫描及从表推导的独立检查均能识别该违反唯一约束的数据库。本实验不可用于正式数据库或修复已有损坏文件；只是在临时目录制造测试反例。

```bash
cargo test --offline --locked --test index_integrity_v3 integrity_check_rejects_corresponding_duplicate_unique_keys_even_if_counts_match
cargo test --offline --locked --test index_integrity_v3
```

第七轮回归 tests/v7_btree.rs 刻意破坏表树一处分隔符但保持叶序、制造不等深或空非根页，并验证一个可合法保留的大子页 Page 1 零键内根；另验证删除后的旧 divider 仍然可用。这些实验防止把全扫描有序误认为按键查找也正确。

注意，这仍然是支持的 SQLite 格式/SQL 子集内的物理和语义检查，不表示遍历了工业级 SQLite 所有可能的文件损坏模式。超过支持范围的 schema 或读取失败会返回明确错误，而不是模拟成功。以独立 SQLite oracle 的完整性检查和实际查询差分作为交叉门禁。

## 24.3 十二场真实回归战役：`acceptance_review.rs` 深度复盘

如果说单元测试检验的是“我们以为会发生什么”，那么集成验收测试检验的就是“真实用户在最刁钻的边界条件下会怎么把引擎弄坏”。`tests/acceptance_review.rs` 记录了 `mini-sqlite` 在从 v1 迈向 `v2-engine-verified` 期间真实暴露并逐一攻克的 **12 个高危工程缺陷**。我们可以把它们归为四大战役：

| 编号 | 测试用例名 | 暴露出的真实缺陷根因 | 最终修复机制 |
| :--- | :--- | :--- | :--- |
| 1 | `reopened_wal_must_not_overwrite_next_commit` | 重开数据库恢复已提交 WAL 后，未将写帧游标推进到 `committed_frame`，导致下一次提交从第 1 帧覆盖旧提交 | WAL 恢复完成时同步推进 `next_frame_no` 与 `cumulative_crc`，保留有效前缀 |
| 2 | `handoff_must_report_blocked_checkpoint` | 存在活跃旧读者阻断 Checkpoint 时，`prepare_for_sqlite3()` 误返回 `Ok(())`，误导调用方以为 `.db` 主库已是最新状态 | `prepare_for_sqlite3()` 检查 `cp.busy || cp.log_frames > 0`，有阻塞时返回 `Error::DatabaseLocked` |
| 3 | `switch_mode_must_not_lose_commits` | 活跃读者存在时切换 `JournalMode::Wal -> RollbackJournal`，若强行切换会丢弃尚未回写主库的 WAL 帧 | 模式切换前执行 `Truncate` Checkpoint，若被读者阻断则拒绝切换并保持 WAL 状态不变 |
| 4 | `drop_reclaims_table_and_index_pages` | `DROP TABLE` 只删除了 `sqlite_schema` 记录，未释放表 B-Tree 页、溢出页及附属二级索引的所有页 | 递归收集并 `free_page` 释放表及全部附属索引的每一页与溢出链，`integrity_check` 回归 `"ok"` |
| 5 | `unique_ddl_must_create_autoindex_or_reject` | `CREATE TABLE t(v TEXT UNIQUE)` 被静默接受却未创建 `sqlite_autoindex`，导致官方 `sqlite3` 校验报错 | 严格边界策略：显式拒绝不支持的隐式索引 DDL（`Error::UnsupportedFeature`），且保证 `sqlite_schema` 不留残留 |
| 6 | `int_pk_must_create_autoindex_or_reject` | `INT PRIMARY KEY` 并非 `INTEGER PRIMARY KEY`（不是 `rowid` 别名），SQLite 要求为其建立自动唯一索引 | 同上：精确区分 `INTEGER PRIMARY KEY` 与 `INT PRIMARY KEY`，对后者显式拒绝而非静默错建 |
| 7 | `protect_official_check_constraint` | 打开官方 `sqlite3` 创建的含 `CHECK(v>0)` 表后，若忽略 `CHECK` 写入 `-1`，会破坏官方库的数据约束 | `Catalog::load` 解析表 DDL 中的 `CHECK` 约束标记，遇到未实现的约束时拒绝破坏性写入 |
| 8 | `index_must_preserve_affinity` | `CREATE INDEX ix ON t(v)` 后执行 `WHERE v='0'`，索引查找直接拿 `Text("0")` 比对 `Integer(0)` 导致漏行 | 单表索引常量边界由 optimizer::comparison_key 归一化，保留残余谓词；索引嵌套循环 JOIN 在 IdxSeek 前执行 ApplyAffinity |
| 9 | `sort_by_aggregate` | `SELECT v, count(*) FROM t GROUP BY v ORDER BY count(*) DESC` 的 `ORDER BY` 含聚合表达式，排序器无法对原始行求值 | 将 `ORDER BY` 表达式并入 `AggBufEval` 分组求值阶段，产出 `(order_keys, proj_row)` 后交由 `EphemeralSorter` 排序 |
| 10 | `update_collision_must_abort` | `UPDATE t SET id = id + 1` 在主键冲突时部分修改已落入写集，未整句回滚 | 两阶段更新配合 `StatementGuard` 保存点，冲突时整句 `ABORT`，原 `(1, 2)` 完好无损 |
| 11 | `wal_read_error_must_not_truncate_committed_frames` | WAL 恢复读取首帧遇到瞬时 `Error::Io` 时，误把 I/O 错当成“尾帧损坏”直接把 `-mini-wal` 截断归零 | Error::Io 向上传播，完整坏帧（任意位置的 CRC/格式/salt/保留位异常）报 Corrupt 并保留日志；仅已验证前缀之后确定的不完整或未提交尾部可安全截断 |
| 12 | `aborted_multi_page_commit_must_not_leak_into_next_transaction` | 回滚日志提交写入第 3 页失败后，连接若未及时从 Hot-Journal 恢复就接受下一条 DDL，新事务会把半截脏页持久化 | 提交失败后立即执行原地 Hot-Journal 恢复或将连接标记为需恢复，阻断脏页泄露 |

这 12 场战役中，第 11 项和第 12 项最具系统编程教科书价值。我们来看看第 11 项是如何用不到 25 行自定义 `Storage` 包装器精准复现瞬时磁盘读故障的：

```rust
// 只模拟瞬时读错误，磁盘上的所有字节都保持完好。恢复器必须保留再次尝试的机会。
struct ReadFault(Arc<MemoryStorage>);
impl Storage for ReadFault {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> mini_sqlite::error::Result<()> {
        if off == 32 {
            return Err(Error::Io(std::io::Error::other(
                "first WAL frame read failed",
            )));
        }
        self.0.read_at(off, buf)
    }
    fn write_at(&self, off: u64, b: &[u8]) -> mini_sqlite::error::Result<()> { self.0.write_at(off, b) }
    fn set_len(&self, n: u64) -> mini_sqlite::error::Result<()> { self.0.set_len(n) }
    fn sync(&self) -> mini_sqlite::error::Result<()> { self.0.sync() }
    fn len(&self) -> mini_sqlite::error::Result<u64> { self.0.len() }
}
```

当 `Database::open_with_storages` 通过 `ReadFault` 打开已有已提交帧的 WAL 时，读取偏移 `32`（第 1 帧）返回 `Error::Io`。此时恢复器**绝不能**调用 `wal.set_len(32)` 截断文件，因为磁盘上的字节是完好的——仅仅是本次系统调用遇到了瞬时错误（如 NFS 抖动或 EIO）。测试随后断言 `w.len() == len` 未被破坏，并用正常的 `w` 重新打开数据库，成功读回之前提交的数据。

而第 12 项（`aborted_multi_page_commit_must_not_leak_into_next_transaction`）则直击 Rollback Journal 的状态机漏洞：事务同时修改表 `a` 和表 `b`，在提交写主库第 3 页时注入写失败（`main.set_fail_on_write(Some(3))`），此时 Page 1 和表 `a` 已经写进主库文件而表 `b` 未写。故障解除后，调用方在同一连接上立刻执行 `CREATE TABLE c(x INTEGER)`。如果连接没有在失败路径上把主库从 Hot-Journal 恢复回提交前状态，表 `a` 的半截修改就会永久泄露并被新事务当作合法基线！以下是该测试的完整核心逻辑：

```rust
#[test]
fn aborted_multi_page_commit_must_not_leak_into_next_transaction() {
    let main = Arc::new(FaultInjectionStorage::new());
    let j = Arc::new(FaultInjectionStorage::new());
    let w = Arc::new(MemoryStorage::new());
    let open = || {
        Database::open_with_storages(main.clone(), j.clone(), w.clone(), JournalMode::RollbackJournal).unwrap()
    };
    let db = open();
    db.execute("CREATE TABLE a(v INTEGER);CREATE TABLE b(v INTEGER);INSERT INTO a VALUES(0);INSERT INTO b VALUES(0);").unwrap();
    db.execute("BEGIN;UPDATE a SET v=1;UPDATE b SET v=1;").unwrap();
    // 页 1 和表 a 写出，表 b 写入失败。连接必须先恢复或拒绝后续写入。
    main.set_fail_on_write(Some(3));
    assert!(db.execute("COMMIT;").is_err());
    main.set_fail_on_write(None);
    let next = db.execute("CREATE TABLE c(x INTEGER);");
    drop(db);
    let db = open();
    let a = db.execute("SELECT v FROM a").unwrap().to_sqlite_list();
    let b = db.execute("SELECT v FROM b").unwrap().to_sqlite_list();
    assert_eq!((a, b), ("0".to_string(), "0".to_string()), "next write: {next:?}");
}
```

再看第 2 项（`handoff_must_report_blocked_checkpoint`）：在 Level 2 离线互操作模式下，应用层调用 `db.prepare_for_sqlite3()` 的语义契约是“请把所有 WAL 变更彻底落盘回主 `.db` 文件，接下来我要把 `.db` 交给官方 `sqlite3` 或直接拷贝发布”。如果此时仍有未释放的读快照 `old` 阻断 Checkpoint，而 `prepare_for_sqlite3()` 却静默返回 `Ok(())`，调用方拷贝出的 `published.db` 里读到的就是旧值 `0` 而不是已提交的新值 `1`。因此验收测试在受控、没有新写入的条件下检查成功准备后的主库副本，或要求明确返回错误（DatabaseLocked），待 drop(old) 后重试。生产调用方必须保证准备成功后不再写入并释放最后的所有连接、快照和存储句柄，再由官方 SQLite 打开；优先选择可报告失败且消费最后 Database 所有者的 close_for_handoff。

> **Rust 惯用法：用 `Error` 变体边界区分“不可恢复故障”与“可截断尾帧”**
> 在恢复代码中，切忌写 `if let Err(_) = read_frame(...) { truncate(); break; }` 这种吞掉错误类型的懒惰分支。必须显式区分：I/O 错误（`Error::Io`）立即 `?` 向上返回；非空短头、完整坏头、任意完整帧的 salt/CRC/帧格式/保留位/提交页号异常均报告 `Error::Corrupt` 并保留日志，不能根据错误在末尾就认定未提交。只有已验证的完整未提交尾帧和合法前缀后不足一整帧的字节才可以裁去；即使 WAL 当前为空或完整合法前缀未裁剪，也必须成功 sync 后才能发布恢复状态。

## 24.4 B+Tree 属性模型测试：以 `BTreeMap` 为预言机且强制 `tree_height >= 3`

B-Tree 是存储引擎中最容易隐藏深层 bug 的数据结构。很多实现只测了插入 100 条小记录——100 条 20 字节的记录连一页 4096B 都填不满，树高永远停留在 `1`，既测不到叶分裂，更测不到**内部节点递归分裂（`tree_height >= 3`）**和**变长记录三路分裂**。

在 `tests/btree_proptest.rs` 中，我们设计了两个互补的重型测试：

### 1. 极端变长记录三路分裂测试（`1800 / 3000 / 1800`）

常规 B-Tree 教材假设“一个满页最多分裂成 2 页”。但在 SQLite 变长记录世界里，如果一页中已有两条 `1800B` 记录（合计 ~3600B），此时在它们正中间插入一条 `3000B` 记录，总字节数约 `6600B`：
- 若分成 2 页，左页 `(1800 + 3000 = 4800B)` 超出 `4096B`，右页 `(3000 + 1800 = 4800B)` 同样超出 `4096B`！
- 唯一合法解是 **N-Way 分裂成 3 个叶节点**（`[1800]`, `[3000]`, `[1800]`），并在父节点同时提升 2 个分隔键。

`three_way_variable_length_split_1800_3000_1800_passes_sqlite3_integrity_check` 精确构造了这个场景，写盘后不仅调用官方 `sqlite3` 的 `PRAGMA integrity_check;`，还直接查询官方虚拟表 `dbstat` 验证物理页拓扑：

```rust
let dbstat_out = Command::new("sqlite3")
    .arg(tmp.path())
    .arg("SELECT pagetype, count(*) FROM dbstat WHERE name='c' GROUP BY pagetype ORDER BY pagetype;")
    .output()
    .unwrap();
let stat_text = String::from_utf8_lossy(&dbstat_out.stdout);
assert_eq!(stat_text.trim(), "internal|1\nleaf|3");
```

### 2. 三阶段 `BTreeMap` 模型对比与 `tree_height >= 3` 强约束

第二个测试 `property_test_table_btree_against_btreemap_height_ge_3_and_root_shrink` 使用标准库 `BTreeMap<i64, Vec<Value>>` 作为无懈可击的数学预言机（Reference Model），以固定随机种子 `StdRng::seed_from_u64(0x517E_2026_CAFE_BEEF)` 保证 100% 可复现，分三个阶段对 B+Tree 施加高强度压力：

- **阶段 1（强制达到至少 3 层树高 + 溢出页 + 极值 `rowid`）**：显式注入 `i64::MIN`, `-1_000_000_000_000`, `-1`, `0`, `1`, `i64::MAX` 与 1,144 个随机键，记录长度在 `2100..2600B` 之间，且每 20 行插入一条 `4800B` 溢出记录（触发 `> 4061B` Overflow 链）。为什么这组参数在数学上必然迫使树高达到 3 层？
  - 每个 4096B 叶页扣除 8B 页头后至多剩 4088B。除了每 20 条一个溢出记录（共 58 条），其余至少 1,092 条文本都超过 2100B 或等于该下界；记录头与槽位还会增加开销，任意两条这种完全内联的记录不会同页，因此至少需要 1,092 个叶页。
  - 单个普通 `TableInterior`（`0x05`）页的 12B 页头之外，每条路由 Cell 和指针槽至少需要 4B + 1B + 2B = 7B；即使每个 rowid varint 都只有 1B，也最多有 `floor(4084/7)=583` 个路由键，即 584 个子页指针。
  - 1,092 大于 584，因此全部叶页不可能直接挂在唯一根节点下，必须出现内部节点的分裂，树高至少为 3。固定种子实测并断言实际最大高度，不依赖 varint 平均尺寸的估计。

下面节选保留测试逻辑，叶页容量的注释按上述严格字节下界重新表述。

```rust
let mut keys: Vec<i64> = vec![i64::MIN, -1_000_000_000_000, -1, 0, 1, i64::MAX];
while keys.len() < 1_150 {
    let k = rng.gen_range(-500_000i64..500_000i64);
    if !keys.contains(&k) {
        keys.push(k);
    }
}
for (step, k) in keys.into_iter().enumerate() {
    let text_len = match step % 20 {
        0 => 4800,                      // 触发 >4061B Overflow 溢出页链！
        _ => rng.gen_range(2100..2600), // 大型内联记录不能两条同页，强制高树！
    };
    let body = format!("k={k}:{}", "R".repeat(text_len));
    let row = vec![Value::Null, Value::Integer(step as i64), Value::Text(body)];
    let encoded = encode_record(&row).unwrap();
    table_btree_insert(&mut tx, table_root, RowId(k), &encoded, false).unwrap();
    model.insert(k, row);
    if step % 100 == 0 {
        observed_max_height = observed_max_height.max(table_tree_height(&tx, table_root).unwrap());
    }
}
assert!(
    observed_max_height >= 3,
    "property test MUST exercise recursive interior node splits (tree_height >= 3), got {observed_max_height}"
);
verify_sqlite3_integrity_ok(tmp.path());
```
- **阶段 2（跨重开边界的随机混合读写）**：连续 3 轮重新打开数据库文件，每轮执行 200 次随机操作（45% 删除、30% 插入/替换含 8% 溢出大行、25% 点查），每次点查用 `Value::bit_identical` 校验比特级一致，每轮提交后执行 `collect_freelist_pages` 与官方 `sqlite3 PRAGMA integrity_check`。
- **阶段 3（全量删除、根收缩与 Freelist 精确守恒）**：将模型中剩余的全部键逐一删除，断言树高干净地收缩回 `table_tree_height == 1`，全表扫描为空，且所有非根页（`page_count() - 2`）分毫不差地回到 Freelist 中：
  ```rust
  assert_eq!(table_tree_height(&tx, table_root).unwrap(), 1);
  let free = collect_freelist_pages(&tx).unwrap();
  assert!(free.len() as u32 == tx.page_count() - 2);
  ```

## 24.5 SQL 双引擎差分测试：有序精确比对与保留重复计数的多重集比对

差分测试（Differential Testing）是验证 SQL 语义最强大的武器：我们把同一套 DDL、DML 和查询语句分别喂给 `mini-sqlite` 和宿主机上真实的官方 `sqlite3` CLI（以 `-batch -bail -init /dev/null -list -nullvalue NULL` 固定输出格式），直接比对两者的结果集。

然而，写 SQL 差分测试有一个经典陷阱：**如果查询没有 `ORDER BY`，如何比对两个引擎的输出？**
- 直接比较 `Vec<String>` 会因为索引扫描顺序或连接算法不同而误报失败；
- 如果图省事把结果塞进 `HashSet<String>`，又会**丢弃重复行计数**——假如 `mini-sqlite` 把本该出现 2 次的 `Alice|50` 错算成了 1 次或 3 次，`HashSet` 会完全放过！

因此，我们在 `tests/differential.rs` 中将查询严格划分为两类：
1. **有序查询（含确定性 `ORDER BY` 或单行标量聚合）**：直接断言 `assert_eq!(mini_rows, ref_rows)`，验证本组确定性查询行序、空表聚合行为（这里无 GROUP BY 且无 HAVING/LIMIT 过滤，返回 0|0|NULL；有 GROUP BY 返回 0 行）与已有正 LIMIT/OFFSET 用例。
2. **无序查询（`INNER JOIN`、`LEFT JOIN`、`DISTINCT` 等）**：转换为**保留重复计数的多重集** `BTreeMap<&str, usize>` 再断言相等：

```rust
fn to_multiset(rows: &[String]) -> BTreeMap<&str, usize> {
    let mut m = BTreeMap::new();
    for r in rows {
        *m.entry(r.as_str()).or_insert(0) += 1;
    }
    m
}
```

带 ORDER BY 但排序键存在并列时，例如仅按 dept 排序，同一 dept 内顺序未保证；测试可按类型正确解码的排序键切分连续等价组，在组间核对全序、组内核对有重复计数的多重集。如果 LIMIT 截断并列组，不能强求相同代表行；若需要确定结果，增加唯一的最终排序键。

这里的 list 文本仅适合受控样本，不能将 `split('|')` 当成可靠通用解码器。不同的 ('a|b','c') 与 ('a','b|c') 会被官方和 mini CLI 同样打印为 a|b|c；NULL 与字符串 'NULL' 在 -nullvalue NULL 下也显示一样。真实差分工具应带存储类型、无歧义转义或长度编码，并在比较键中使用精确的数值等价与 Collation。必要时单独携带未投影的排序键；不能从显示文本猜它。

**跨日志模式的验收也必须是独立预言机。** 若两个私有日志同时非空，说明模式切换的先后历史存在歧义，不能先清理某一个再猜另一个是新日志。本版在打开阶段、实际重放前检查两者长度，报告 Corrupt 并保留双方与主库，参见 `tests/journal_recovery_extended.rs::simultaneous_nonempty_rollback_and_wal_preserve_both_in_ambiguous_legacy_state`。这一保护不同于检测官方 SQLite 侧车；后者另报 ExternalJournalPresent。

此外，`tests/differential.rs` 还在末尾专门执行了两阶段 `UPDATE users SET id = id + 10;`（验证不存在万圣节问题），在测试中先检查 prepare_for_sqlite3 成功，再释放最后的 Database 句柄，之后才让官方 sqlite3 打开，确认 `PRAGMA integrity_check` 返回 `ok` 且 `SELECT id FROM users ORDER BY id ASC` 精确输出 `11..15`。

> **动手与 sqlite3 互测：在终端里亲眼见证双引擎差分**
> 你可以在仓库根目录执行以下命令单独运行差分测试与审核参考基准：
> ```bash
> cargo test --offline --test differential -- --nocapture
> cargo test --offline --test review_reference_cases -- --nocapture
> ```
> 如果你想验证 `LEFT JOIN` 中最容易写错的“外层 `WHERE` 过滤 `NULL` 补齐行”陷阱，可以观察 `differential.rs` 第 81~82 行：
> `SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE o.amount > 100.0;`
> 与 `WHERE o.amount IS NULL;` 在两个引擎下返回完全一致的多重集。

## 24.6 十点崩溃矩阵与确定性故障注入：`FaultInjectionStorage` 实战

靠人工拔电源或随机 `kill -9` 测试崩溃恢复既不可复现又无法覆盖微秒级窗口。在 `src/storage/io.rs` 中，我们实现的 `FaultInjectionStorage` 显式维护两份内存镜像：
- `volatile_image`：记录所有 `write_at` / `set_len` 写入（模拟操作系统页缓存 OS Page Cache）；
- `durable_image`：仅当 `sync()` 成功时，才把 `volatile_image` 复制过来（模拟磁盘持久化介质）。

调用 `simulate_power_loss()` 会瞬间将 `volatile_image` 回滚为 `durable_image`，精确模拟突然断电丢失未 `fsync` 数据。配合 `set_fail_on_write(Some(n))` 、`set_fail_on_sync(Some(n))`、`set_fail_on_read(Some(n))` 和 `set_fail_on_set_len(Some(n))`，可对事务生命周期构造以下关键故障类型：

| 崩溃点编号 | 所属模式 | 故障注入时机 | 预期恢复结果与核心不变量 |
| :--- | :--- | :--- | :--- |
| C1 | 语句级 `ABORT` | 多行 `INSERT` 第 3 行违反主键唯一约束 | `StatementGuard` 撤销第 1~2 行，保留同事务前序已成功语句 |
| C2 | Rollback Journal | 写入日志备份页中途断电（未到第 4 步 Hot-Journal 点） | 重开检测到零头/未就绪头，忽略日志，主库保持原状 |
| C3 | Rollback Journal | 日志头仅写入前 10 字节即断电（Torn Header） | 仅支持历史短初始头测试情形，清理并 sync；有效 HOT 头后的缺失记录不得丢弃 |
| C4 | Rollback Journal | 第 4 步 Hot-Journal `sync` 后、第 5 步写主库中途失败 | 重开触发 `recover_hot_journal`，按 CRC32 校验后回放原始页并截断回 `orig_db_pages` |
| C5 | Rollback Journal | **双重崩溃（Double Crash）**：Hot-Journal 恢复写主库中途再次断电 | 恢复在 `main_db.sync()` 前绝不清零日志，二次重开幂等重试仍完美恢复 |
| C6 | Rollback Journal | 第 6 步主库 `sync` 后、第 7 步清零日志前断电 | 日志仍为 Hot，重开回滚至旧一致状态（宁可丢未确认提交，绝不撕裂数据库） |
| C7 | WAL 模式 | 写入非提交中间帧（`db_pages_on_commit == 0`）后断电 | 恢复只接纳最后一个 `db_pages_on_commit > 0` 的完整提交前缀，截断未提交尾帧 |
| C8 | WAL 模式 | 尾部追加半帧撕裂字节（`WAL_FRAME_SIZE / 2`）后重开 | 校验完已提交帧后截断撕裂尾部，恢复已提交数据且 `integrity_check == ok` |
| C9 | WAL 模式 | WAL 恢复读取第 1 帧时遇到瞬时 `Error::Io`（`ReadFault`） | 向上返回 `Error::Io`，**绝不截断 `-mini-wal`**，故障解除后重开成功恢复 |
| C10 | WAL 模式 | Checkpoint 写主库中途断电（未执行 `TRUNCATE`） | 已提交帧仍在 WAL 中，重开按 WAL 索引重新覆盖主库对应页，应恢复已确认提交的数据 |

`tests/crash_recovery.rs` 中的 `rollback_journal_recovers_from_hot_journal_and_double_crash` 完整演练了 C4 与 C5 的连环故障：

```rust
// 第一次崩溃：主库写第 1 页失败 + 阻止原地清理 Hot Journal，再模拟断电
main_db.set_fail_on_write(Some(1));
journal.set_fail_on_sync(Some(3));
assert!(db.execute("UPDATE acct SET bal = 999 WHERE id = 1;").is_err());
main_db.simulate_power_loss();
journal.simulate_power_loss();
assert!(journal.len().unwrap() > 0);

// 第二次崩溃（Double Crash）：Hot-Journal 恢复写主库第 1 页时再次注入失败！
main_db.set_fail_on_write(Some(1));
assert!(Database::open_with_storages(main_db.clone(), journal.clone(), wal.clone(), JournalMode::RollbackJournal).is_err());
main_db.simulate_power_loss();
journal.simulate_power_loss();
assert!(journal.len().unwrap() > 0);

// 第三次重开：幂等恢复顺利完成，账户余额精确回到 (100, 200)！
let recovered = Database::open_with_storages(main_db, journal, wal, JournalMode::RollbackJournal).unwrap();
assert_eq!(recovered.execute("SELECT id, bal FROM acct ORDER BY id ASC;").unwrap().to_sqlite_list(), "1|100\n2|200");
```

### 第三轮审核补强：可枚举边界，而非手工挑选一次故障

在 `tests/durability_matrix.rs` 中，测试真正循环枚举边界。Rollback Journal 的主库测试写操作 1–5、同步 1–2、长度修改 1–2；journal 测试写操作 1–8、同步 1–4、长度修改 1–3，共 24 次。WAL 提交测试第 1–5 次写与第 1–2 次同步，共 7 次。Checkpoint 主库测试第 1–5 次写、第 1–2 次同步、第 1 次长度修改，WAL 测试第 1 次长度修改与第 1 次同步，共 10 次。因此总计 **41 次实际边界执行**（其中包含未触发故障的超范围对照，不能把 41 次全部称为崩溃点）。每轮独立初始化存储并断言两张表的状态原子、已成功提交不丢失，重启后完整性检查为 ok；另外 7 个专项回归覆盖会话级并发、恢复失败封锁、旧 WAL 尾部、失败的快照登记及缓存驱逐后的 Truncate。

```bash
# 当前工程根目录，须已具备 Cargo.lock 对应的本地依赖缓存
cargo test --offline --locked --test durability_matrix
```

实际运行（第三轮修复后）：`running 10 tests`，最终 `10 passed; 0 failed; 0 ignored`。测试结果描述的是这个确定性存储模型，不意味着生产数据库已经通过跨文件系统、真实电源切断、坏扇区和长期并发压力测试。

### 第四轮补强：物理页前缀、损坏保留与完整提交的边界

`tests/wal_recovery_extended.rs` 新增七组测试。上一轮的 `FaultInjectionStorage` 多数测试将未同步变化全部丢弃；真实断电可能只有部分变化落盘。本轮使用同一份已提交 WAL 和每次重新构造的主库字节镜像，分别覆盖：

| 测试族 | 变化空间 | 核心断言 |
| :--- | :--- | :--- |
| Checkpoint 增长前缀 | 每个页写失败位置，持久化 0/1/100/4095/4096/4097 字节及各页边界、边界后 113 字节 | 合并视图可读全部长文本；完整性 OK；完成 Truncate 后独立主库重启仍正确 |
| 长度更新/同步错误 | 每页各持久化 1/99/4095/4096 字节，其他未同步变化不落盘 | 即使物理文件已延伸，WAL 覆盖的实际数据仍正确 |
| WAL 损坏 | 非空短头、完整头多个字段、每个完整帧的页号/提交标记/salt/CRC/保留字节/正文 | 明确 Corrupt，日志 volatile 与 durable 字节均不改变 |
| 未确认追加边界 | sync 返回错误的三页事务只落盘一部分，枚举帧边界及前后 1 字节 | 没有完整有效提交则恢复旧事务，完整有效提交则恢复新事务 |
| 读取及文件长度查询 | WAL 头及各完整帧读取，主库/日志/WAL 文件大小读失败 | I/O 错误向上传播，不误删除日志，故障解除可重开 |
| 已缺失主库页 | 截短主库使未被本轮 WAL 修改的表页丢失 | 不被 WAL 覆盖的缺页使打开明确失败，原 WAL 保留 |
| 有效 CRC 但逻辑页数矛盾 | 将最后一个 Page 1 版本的页数字段改成 0 或 u32 最大值，再重算全部链式 CRC | 仍然报 Corrupt，不能用主库长度推断覆盖 WAL 显式提交标记 |

```bash
cargo test --offline --locked --test v3_review wal_
cargo test --offline --locked --test wal_recovery_extended -- --nocapture
```

实际运行：两项原始 WAL 审核用例通过；扩展套件 7/7 通过，其中 Checkpoint 写入失败后的 40 个字节前缀变体与长度/同步失败后的 40 个页面片段变体均通过。

与第 22 章一致：完整异常帧或非空短头既可能是撕裂写，也可能是介质破坏曾经确认的提交；在没有额外外部持久水位的自有格式中，不猜测并删除。这样有时会拒绝一份原本可以通过人工判断修复的日志，但不会把存在的字节证据悄悄清除。这个行为特意区分了可用性与数据安全。

### 第五轮补强：失效屏障后的故障状态，而不只是一次崩溃

单次故障矩阵不能证明连续事务之间的故障状态传播正确。审查中的 Rollback Journal 反例说明，一次最终 sync 失败如果留下易失空日志，但持久日志仍 HOT，后面的 WAL 提交即使完全成功也可能在下一次断电时被旧日志撤销。`tests/journal_recovery_extended.rs` 新增六组测试：

| 测试族 | 独立变化 | 验证条件 |
| :--- | :--- | :--- |
| 最终日志失效失败 | 写零头、set_len、最后 sync 各失败，分别直接重开和先断电（6 种序列） | 旧句柄禁读写、切模式、Checkpoint、交接；新句柄先持久清理旧日志，再确认 WAL 新事务能跨断电保留 |
| 连续清理失败 | volatile 已空、durable 仍 HOT，新打开的 sync 连续失败三次，轮换请求的日志模式 | 无一次失败打开被接受为 Ready；成功同步后才可执行新事务 |
| HOT 记录截断 | 在有效头之后改变多处记录边界与边界前后长度 | 报错并保持主库、日志 durable/volatile 字节原样 |
| HOT 内容损坏 | 分别翻转完整头及每条记录的页号、CRC、页内容等字节 | 所有记录校验结束前无任何主库重放，错误不清日志 |
| 连续恢复故障 | 读取各记录、长度查询、回放各备份页过程中失败并重复重启 | 旧 HOT 保留、恢复可幂等重试，最后完成一笔新的 WAL 提交并再次验证 |
| 私有日志并存 | 有效 HOT、零占位、短头各与有效 WAL 同时非空，分别以两种模式尝试打开 | 不猜测历史顺序，拒绝打开；两个日志与主库均逐字节保留 |

```bash
cargo test --offline --locked --test v4_review journal_
cargo test --offline --locked --test journal_recovery_extended
```

本次实际运行通过 2/2 原始 journal 审核与 6/6 扩展测试；此前的 4 项崩溃、10 项耐久矩阵仍通过。测试范围是明确的 volatile/durable 模型、持续失败与交叉日志模式，而不是对真实磁盘介质全部损坏的形式证明。

## 24.7 拒绝 `thread::sleep`：基于 `Barrier` 的确定性并发与 MVCC 验证

多线程并发测试中最糟糕的写法就是到处塞 `thread::sleep(Duration::from_millis(50))`——在空闲开发机上它可能碰巧按你预想的交错顺序执行，但放到高负载 CI 容器里就会频发偶发失败（Flaky Test），更无法精确锁定“旧读者刚刚捕获快照、写者恰好提交并触发 Checkpoint、旧读者随后首次读取目标页”这一最严苛的竞态窗口。

在 `tests/concurrency.rs` 中，我们使用标准库 `std::sync::Barrier` 编排了 3 个线程（读者 `r1`、试图升级写事务的读者 `r2`、主线程写者）之间的**零 `sleep` 确定性同步点**：

```text
时间线   读者 r1 (mark=0)            读者 r2 (mark=0)             主线程写者
  |     begin_read_snapshot()       begin_read_snapshot()
  +--- [Barrier: b_snap_taken (3)] -------------------------------------------+
  |                                                               UPDATE val=200
  |                                                               wal_checkpoint(Passive) -> busy=true!
  +--- [Barrier: b_writer_done (3)] ------------------------------------------+
  |     SELECT val -> 仍为 100!      check_snapshot_upgrade()      SELECT val -> 200 (新快照)
  |                                 -> Err(Error::BusySnapshot)!
  +--- [Barrier: b_readers_verified (3)] -------------------------------------+
  |     drop(snap) (RAII 注销)       drop(snap) (RAII 注销)         r1.join(); r2.join()
  |                                                               active_reader_count() == 0
  |                                                               wal_checkpoint(Truncate) -> log_frames=0!
```

这个不到 85 行的测试一口气确定性地验证了 6 项核心并发不变量：
1. 快照捕获与注册表登记是原子的（`read_mark() == 0`）；
2. 写者提交新版本 `200` 后，新读者立即可见 `200`；
3. 写者并发调用 `CheckpointMode::Passive` 时，因为 `min(readers) == 0`，Checkpoint 必须安全停手并汇报 `cp_mid.busy == true`，绝不覆盖旧读者所依赖的主库基线页；
4. 旧读者 `r1` 在 `Checkpoint` 之后才第一次读取 `state` 表，依然读到快照一致性视图 `100`；
5. 旧读者 `r2` 试图将过期快照升级为写事务时，`check_snapshot_upgrade` 精准拦截并返回 `Error::BusySnapshot`（对应 `SQLITE_BUSY_SNAPSHOT`）；
6. 两个 `ReadSnapshot` 离开作用域经由 RAII `Drop` 自动注销后，`active_reader_count()` 精确归零，随后的 `CheckpointMode::Truncate` 一次性将全部帧刷回主库并把 WAL 截断至 `0` 帧。

下面节选 `tests/concurrency.rs` 中写者线程与读者线程通过三个 `Barrier` 严丝合缝交错推进的核心骨架：

```rust
let b_snap_taken = Arc::new(Barrier::new(3));
let b_writer_done = Arc::new(Barrier::new(3));
let b_readers_verified = Arc::new(Barrier::new(3));

// 读者线程 r2：在写者提交后尝试升级过期快照，必须返回 Error::BusySnapshot
let r2 = thread::spawn(move || {
    let snap = db_r2.begin_read_snapshot().unwrap();
    assert_eq!(snap.read_mark(), 0);
    bs2.wait(); // 等价于通知写者：“我的快照水位已锁定在 0”
    bw2.wait(); // 等待写者提交新版本 200 并尝试 PASSIVE Checkpoint
    assert!(matches!(
        db_r2.check_snapshot_upgrade(&snap),
        Err(Error::BusySnapshot)
    ));
    br2.wait();
    drop(snap); // RAII 自动从 WalState::readers 注销
});

// 主线程写者：在 r1/r2 锁定快照后提交更新并尝试 PASSIVE Checkpoint
b_snap_taken.wait();
db.execute("UPDATE state SET val = 200 WHERE id = 1;").unwrap();
let cp_mid = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
assert!(cp_mid.busy, "checkpoint must stop before overwriting active readers' base pages");
b_writer_done.wait();
assert_eq!(db.execute("SELECT val FROM state WHERE id = 1;").unwrap().to_sqlite_list(), "200");
b_readers_verified.wait();
r1.join().unwrap();
r2.join().unwrap();

assert_eq!(db.active_reader_count(), 0);
let cp_final = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
assert!(!cp_final.busy);
assert_eq!(cp_final.log_frames, 0);
```

## 24.8 十一类损坏文件防御与静态门禁（`clippy -D warnings`）

面向不可信磁盘文件，零信任解析的设计目标是明确报错而非 panic、越界、整数回绕、死循环或不受控预分配。下列测试覆盖具体反例，不证明任意字节均满足该目标。

下表汇总了 `mini-sqlite` 在解析层与 `tests/corruption.rs` 中布防的 **11 类典型损坏/越界输入**：

| 类别 | 畸形输入构造方式 | 防御位置与触发机制 | 返回错误变体 |
| :--- | :--- | :--- | :--- |
| 1. 魔数损坏 | Page 1 前 16 字节非 `"SQLite format 3\0"` | `DatabaseHeader::parse` | `Error::Corrupt` |
| 2. 文件头截断 | 输入长度 `< 100` 字节 | `DatabaseHeader::parse` | `Error::Corrupt` |
| 3. 保留字节/分数畸形 | 字节 `21..24 != (64, 32, 32)` 或 `72..92` 非零 | `DatabaseHeader::parse` | `Error::Corrupt` |
| 4. 合法但不支持特性 | 页大小 `8192`、UTF-16、`auto_vacuum`、`WITHOUT ROWID` | `DatabaseHeader::validate_supported` / `Catalog::load` | `Error::UnsupportedFeature` |
| 5. 截断 Varint | 连续 8 字节最高位均为 `1` 且后续无字节（`[0xFF; 8]`） | `decode_varint` 边界检查 | `Error::Corrupt` |
| 6. 保留 Serial Type | Record 头含 Serial Type `10` 或 `11` | `SerialType::from_code` | `Error::Corrupt` |
| 7. Cell 指针越界/重叠 | Cell 指针偏移落入页头区或小于 `cell_content_area` | `SlottedPageRef::parse` | `Error::Corrupt` |
| 8. Freeblock 成环 | 页内空闲块链表 `next` 指向自身或回退重叠 | `SlottedPageRef::validate_freeblock_chain` | `Error::Corrupt` |
| 9. B-Tree 内部页成环 | `TableInterior` 的 `right_most_child` 指向本页自身 | `MAX_BTREE_DEPTH` 深度熔断 | `Error::Corrupt` |
| 10. Overflow 成环与 OOM | 溢出链成环，或声称 `total_len` 超出全库物理容量 | `read_payload` 预先校验 `max_possible` + `HashSet` 判环 | `Error::Corrupt` |
| 11. 外部官方日志并存 | 打开 `external.db` 时同目录存在 `external.db-wal/-shm/-journal` | `Database::open` 侧车文件扫描 | `Error::ExternalJournalPresent` |

在 `tests/corruption.rs` 中，第 4 项（越界 Cell 指针）与第 5 项（自指 B-Tree 内部页成环）展示了如何用手工拼装的 4096B 字节切片精准敲打解析器的每一处边界守卫：

```rust
// 4. Cell 指针指向偏移 100（落入 cell_content_area=4000 之外！）
let mut p = [0u8; PAGE_SIZE];
p[0] = 0x0D;
p[3..5].copy_from_slice(&1u16.to_be_bytes());    // cell_count = 1
p[5..7].copy_from_slice(&4000u16.to_be_bytes()); // cell_content_area = 4000
p[8..10].copy_from_slice(&100u16.to_be_bytes()); // 非法越界指针！
assert!(matches!(
    SlottedPageRef::parse(PageId::new(2).unwrap(), &p),
    Err(Error::Corrupt(_))
));

// 5. 自指 TableInterior 成环：Page 2 的 right_most_child 指向 Page 2 自身！
let mut db_bytes = vec![0u8; PAGE_SIZE * 2];
DatabaseHeader::new_default(2).encode(&mut db_bytes[..100]).unwrap();
db_bytes[100] = 0x0D;
db_bytes[105..107].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
let p2 = &mut db_bytes[PAGE_SIZE..PAGE_SIZE * 2];
p2[0] = 0x05; // TableInterior
p2[3..5].copy_from_slice(&0u16.to_be_bytes());
p2[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
p2[8..12].copy_from_slice(&2u32.to_be_bytes()); // right_most_child = Page 2 -> 死循环陷阱！
let pager = Pager::open(Arc::new(MemoryStorage::from_bytes(db_bytes))).unwrap();
assert!(matches!(
    scan_table_all(&pager, PageId::new(2).unwrap()),
    Err(Error::Corrupt(_))
));
```

在静态质量门禁方面，整个仓库要求在提交前必须通过零警告的 Clippy 全目标检查（包含主库、二进制、测试与示例）：

```bash
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked --all-targets
```

> **Rust 惯用法：警惕恶意长度字段引发的 `Vec::with_capacity` OOM**
> 在解析二进制格式时，最隐蔽的 DoS 漏洞之一就是直接把文件里读出的 `u64` 传给 `BytesMut::with_capacity(declared_len)`——一个仅 4KB 的损坏文件声称某条记录长 4GB，就会瞬间把进程撑爆。在 `src/storage/overflow.rs` 的 `read_payload` 中，我们坚持先计算物理上限 `max_possible = local_bytes.len() + max_db_pages * 4092`，确认 `total_len <= max_possible` 后才分配缓冲区。

## 24.9 通往工业级内核的五条进阶路线与全书收官练习

当你亲手跑完 `cargo test --offline`，并用系统里的官方 `sqlite3` 打开自己引擎写出的数据库、看到那句简洁的 `ok` 时，关系型数据库对你而言就已经不再是神秘的黑盒。当然，从约 8,000 行教学级 Rust 内核迈向 30 万行工业级 SQLite，前方还有五座极其迷人的高峰等着你继续攀登：

1. **迈向 Level 3 实时跨进程并发**：将当前的进程级 `flock` 升级为 SQLite 标准的 POSIX `fcntl` 字节范围锁五态状态机（锚定在 1GB 偏移 `0x4000_0000` 处的 `PENDING_BYTE`、`RESERVED_BYTE` 与 `SHARED_FIRST` 区间），并实现基于 `mmap` 共享内存的 `-shm` WAL-index 哈希表，实现与官方 `sqlite3` 进程同库实时并发读写：
   ```text
   UNLOCKED ──(读请求)──▶ SHARED ──(准备写)──▶ RESERVED
      ▲                      │                    │
      │                      └─(仅读结束)         ▼ (缓存满/准备提交，阻断新读者)
      │                                        PENDING
      │                                           │ (等待所有既有 SHARED 读者退出)
      └───────────(提交完成/释放全部锁)────────── EXCLUSIVE
   ```
2. **基于成本的查询优化器（CBO）**：实现 `ANALYZE` 语句与 `sqlite_stat1` 表，收集各索引的基数与选择率（Selectivity）直方图，用真实的 I/O + CPU 成本函数权衡“二级索引扫描 + 随机回表”与“顺序全表扫描”的临界点，并支持多表连接顺序重排（动态规划 / 贪心）与覆盖索引（Covering Index）免回表优化。
3. **覆盖率引导模糊测试（`cargo-fuzz`）**：使用 `cargo-fuzz`（libFuzzer）为 `DatabaseHeader::parse`、`decode_varint`、`decode_record`、`SlottedPageRef::parse` 以及 `parse_sql` 编写 Fuzz Target，用官方 `sqlite3` 生成的合法 `.db` 文件作为初始语料库（Corpus），跑上亿次变异输入，系统性扫除边界整数溢出与切片越界隐患。一个典型的 Fuzz Target 只需十余行代码：
   ```rust
   #![no_main]
   use libfuzzer_sys::fuzz_target;
   use mini_sqlite::format::{DatabaseHeader, decode_record, decode_varint};
   use mini_sqlite::storage::SlottedPageRef;
   use mini_sqlite::types::PageId;

   fuzz_target!(|data: &[u8]| {
       let _ = DatabaseHeader::parse(data);
       let _ = decode_varint(data);
       let _ = decode_record(data);
       if data.len() == 4096 {
           let buf: &[u8; 4096] = data.try_into().unwrap();
           let _ = SlottedPageRef::parse(PageId::new(2).unwrap(), buf);
       }
   });
   ```
4. **完备 SQL 能力与外部归并排序**：补全 `UNIQUE` / `INT PRIMARY KEY` 隐式 `sqlite_autoindex`、表达式 `CHECK` 约束、`FOREIGN KEY` 引用完整性、`VIEW`、关联子查询（Correlated Subquery）、`NOCASE` 排序规则，以及当排序/分组数据超出内存预算时自动溢写临时文件的**外部归并排序（External Merge Sort）**。
5. **热点剖析与零拷贝极致优化**：使用 `cargo flamegraph` 或 `perf` 对百万行批量插入与范围查询进行火焰图剖析，定位 B-Tree 分裂时的整页重组开销、记录编解码的内存拷贝热点以及页缓存锁竞争，尝试引入无锁读页缓存分片与更精细的就地槽位更新（In-Place Slotted Update）。

### 本章与全书收官练习

1. **扩展 `integrity_check`**：在 `src/integrity/mod.rs` 的 `walk_index_pages` 中增加**索引键严格有序性校验**——使用 `compare_storage_values` 验证每个索引页内相邻 Cell 以及跨内部节点分隔键满足 `prev_key < cur_key`（按索引定义的 `SortOrder`），并构造一个故意颠倒两个索引 Cell 顺序的损坏页测试，确认 `run_integrity_check` 能精准捕获。
2. **扩大部分落盘矩阵**：在 `tests/wal_recovery_extended.rs` 已有 `CheckpointMode::Truncate` 多页增长崩溃矩阵基础上，再加入旧快照仍存活的 Passive Checkpoint、删除大记录后的 freelist 复用和物理尾页变化，用真实查询结果与完整性检查核验。
3. **编写你的第一个 Fuzz Target**：在本地安装 `cargo-fuzz`（或编写基于 `StdRng` 的随机字节变异循环），对 `decode_record` 连续投喂 1,000,000 份随机变异字节切片，验证其 0 `panic`、0 死循环且内存占用恒定。
4. **设计 `Tie-Group` 差分比对器**：在 `tests/differential.rs` 中实现 `assert_ordered_with_ties(mini_rows, ref_rows, key_cols)`，用于验证 `SELECT id, dept FROM users ORDER BY dept ASC` 这类 `ORDER BY` 存在并列键的查询（`dept` 严格有序，相同 `dept` 内的 `id` 集合构成多重集相等）。

> **最后一句寄语**
> 造轮子的意义从来不是取代 SQLite——SQLite 是计算机工程史上经受过数十亿台设备考验的奇迹。造轮子的意义在于：从此以后，当你再写下一条 `SELECT ... LEFT JOIN ... GROUP BY` 或开启一个 `WAL` 事务时，你脑海里浮现的不再是模糊的八股名词，而是一页页真实、精密、清晰运转的 4096 字节。

全书正文完。本版最终完整教学工程对应 `ch24`，属于 `chapters` 教学分支。


## 24.10 第四轮审核：为什么 65 项测试通过仍然不够？

这一版不是用增加页数代替工程验证。真实的 SQLite 3.55.0 交叉审查对上一版追加了 13 个最小反例，初次重跑时 13 个全部失败。这些是有意挑选的反例，不能把 0/13 当成全系统的错误率。同样，原有 65 项全部通过亦不能证明安全性。应先锁定可复现的失败，再扩展测试覆盖同一不变量的邻近边界。

| 审核反例 | 以前为什么漏过 | 现在如何复核 |
|---|---|---|
| 索引删空仍留两个内部键 | 把前驱为空解释为目标不存在，调用侧忽略删除结果 | 检查表及所有索引记录的双向对应，运行多轮官方完整性检查；第 16 章介绍本地替换及保守重建 |
| UNIQUE 重复内部键 | 用索引列加 RowId 定位，检查了错误前缀 | 独立前缀下界查找及从表推导键验证，含复合 DESC、NULL 和负零 |
| 检查器返回 ok 但索引有重复 | 仅依赖键与记录数量 | 验证完整键严格顺序、RowId 双射和两套 UNIQUE 前缀验证 |
| Checkpoint 仅首页落盘后重启失败 | 先用物理长度打开 Pager，误拒绝 WAL 能补齐的页面 | 先恢复 WAL 再校验合并逻辑视图；第 22–23 章包含扩容及部分落盘实验 |
| WAL 中段损坏丢掉两次已确认提交 | 把所有 CRC 错误当作正常尾部 | 完整坏帧失败封锁，保存原始日志，不报告旧结果为成功 |
| 表索引同名、重复主键、普通索引误认唯一 | 分离对象名称空间、布尔约束丢失重复次数、字符串 contains 判断语法 | 统一名称检查、正式 Lexer/Parser 与元数据约束；第 8、12、15 章 |
| 整数除法、取模溢出；浮点取模；SUM 溢出 | Rust 原生运算和浮点自动转换并不等价于 SQLite | checked_div/checked_rem、整数转换规则、SUM 与 AVG 分离；第 13、19 章 |
| GROUP BY 1 | 把整数位置当普通常量 | 绑定到第一个投影表达式，验证范围和别名 |
| INSERT 重复列 | 每次覆盖同一赋值槽 | 普通列首项保留，RowId 别名对照 SQLite 的特殊行为，并保留表达式求值 |

### 先看真实失败，再运行新版本

上一版的 13 项用例现在原样保留在 `tests/v3_review.rs`。它们并非被修改成适配本引擎行为。

```bash
cargo test --offline --locked --test v3_review
cargo test --offline --locked --test index_integrity_v3
cargo test --offline --locked --test schema_dml_regression
cargo test --offline --locked --test numeric_v3
cargo test --offline --locked --test wal_recovery_extended
cargo test --offline --locked --test v3_integration
```

这里的最后一项综合测试从官方 SQLite 建库开始。在两种日志模式下各进行 12 轮随机 DML，每轮 8 次写操作；每轮制造多行语句第二条记录的 UNIQUE 冲突，检查第一条操作也被还原。查询包括范围、NULL、有序结果和 GROUP BY 列序号。每轮都先在内核内运行完整性检查，再同步主库、关闭 mini-sqlite，改由 SQLite 官方 CLI 进行完整性检查及所有数据行对比。这样可以发现只有某个子系统独立通过，组合起来却损坏数据库的问题。

### 验收记录不是证明

第四轮运行 Rust 全目标 105 项测试，包括原有 65 项、用户新增 13 项、针对这些问题增加的 27 项。严格格式、Clippy 检查通过。恢复矩阵增加 40 个持久化前缀和 40 个部分页面落盘变体，还有逐帧损坏、短头、逻辑矛盾及 I/O 错误。随机测试固定种子便于复现，每轮都保留断言；增加种子和输入规模仍然有意义。

结果只说明这些已执行测试场景全部通过，不是对 SQLite 所有语法、每种实际文件系统异常或并发协议的形式化证明。书及引擎仍为待独立复审的教学候选版本，不要直接使用真实业务数据试验故障注入。


## 24.11 第五轮审核：把验证从单个操作推广到状态序列

候选版已经通过 105 项测试，仍被新的 9 项独立针对性测试推翻。最危险的反例并不是某一条 UPDATE 的值不对，而是一次提交报错后的状态不安全，随后不同协议下已确认的提交在断电重启后回退。这说明测试应覆盖 **连续事务、模式切换、断电、恢复、对外交接** 的状态序列。

| 新反例 | 不变量 | 新实验 |
|---|---|---|
| 最后一次 journal sync 失败之后继续写 WAL | 不确定的旧日志不能与后续确认写入共享同一 Ready 状态 | journal_recovery_extended |
| 有效 HOT 头的记录体不完整 | 验证全部证据后才能重放，禁止暴露半事务 | journal_recovery_extended |
| 启动检查之后 WAL 发生损坏 | 每次实际使用帧均复核 CRC 和已验证的元数据，缓存不例外 | wal_live_integrity |
| DDL 关键字被作为未引用标识符 | 支持的 Schema 必须可被官方解析，不支持的合法回退明确拒绝 | identifier_regression |
| SQLite ALTER ADD COLUMN 后短 Record | 在访问列之前按 Schema 验证并物化安全行值 | dml_v4 |
| 重复 UPDATE 列及 rowid 上限 | 仅最后有效赋值约束检查；自动 rowid 碰撞不得覆盖原记录 | dml_v4 |
| File Drop 与跨引擎交接混为一谈 | 只有显式成功确认的关闭才授权交接 | close_handoff_v4 |

### 实际新增验证

```bash
cargo test --offline --locked --test v4_review
cargo test --offline --locked --test journal_recovery_extended
cargo test --offline --locked --test wal_live_integrity
cargo test --offline --locked --test identifier_regression
cargo test --offline --locked --test dml_v4
cargo test --offline --locked --test close_handoff_v4
cargo test --offline --locked --all-targets
```

特别地，非正常退出实验不再把普通 `drop(db)` 当断电；它用真实子进程直接 exit，绕过析构，验证磁盘上的私有 WAL 经重开恢复后仍能正确提交和交给官方 SQLite。日志介质损坏实验先保存确认状态，再在冷、热缓存条件下修改某一物理字节或重算错误元数据，验证 Checkpoint 在主库写入前拒绝并保留日志。其中每次确认提交后的持久状态是独立预期值，而不是简单地用同一个解码器自证。

第五轮主线包含 144 项测试。第六轮保留这些测试，另加入 10 项原始复审用例和 10 项专项验证。Clippy 严格检查与格式检查成功。教学标签也针对引入算法的阶段编译执行相应实验。不要把这些可复现的结果当作对不受支持的 Schema、真实硬件所有故障或所有时序的证明。

### 第六轮实验：比较最终数据与每次确认的提交

```bash
cargo test --offline --locked --test v5_review
cargo test --offline --locked --test v5_boundaries
```

先运行 `generated_writes_match_full_rows_and_integrity`。同一组比较表达式分别驱动 UPDATE 和 DELETE，按 rowid 对照所有列，再检查索引。两台引擎即使都返回执行成功，最终留下的记录也可能不同。

再运行 `every_acknowledged_write_survives_reopen_schedule`。每轮先在 WAL 模式下提交，再注入截断同步失败，选择立即重开或先模拟断电。重开后改用回滚日志提交新值并再次断电。三轮共有八条路径，逐次以最近确认值为预期。符号链接实验另用子进程直接退出，避免普通析构替程序完成回写。



### 第七轮实验 · 让错误跨过重开和交接边界

在 `ch24` 运行下面七个测试文件。头两个保留原始审核用例，其余验证修复边界和复审新增问题。

```bash
cargo test --offline --locked --test v6_recovery
cargo test --offline --locked --test v6_sql
cargo test --offline --locked --test v6_storage_edges
cargo test --offline --locked --test v6_sql_edges
cargo test --offline --locked --test v6_type_affinity_edges
cargo test --offline --locked --test v6_binder_edges
cargo test --offline --locked --test v6_independent_storage
```

恢复实验同时读取两张表。写入前后的合法组合分别是 `(2,0)` 和 `(1,1)`，单独看一列无法识别 `(2,1)`。文件实验在临时目录中检查交接后的主库长度和真实内容。SQL 实验调用本机 SQLite 比较结果，并在关闭 Rust 句柄后运行完整性检查。上述断电均由故障注入后端模拟。 独立复审进一步覆盖声明类型原文、同名限定符中实际列优先于隐式 rowid、无 FROM 通配符，以及快照跨 Database 所有者生命周期保留全部文件锁。

### 第八、九轮引擎修复：将兼容性边界写进回归

第九轮引擎修复对应历史提交 916eecf。在包含这些修复的完整代码中分别运行：

```bash
cargo test --offline --locked --test v7_btree
cargo test --offline --locked --test v7_page_count
cargo test --offline --locked --test v7_sql
cargo test --offline --locked --test v8_sql
cargo test --offline --locked --test v8_limit_zero
cargo test --offline --locked --test v8_api
```

| 新增回归 | 检查的真实边界 |
| --- | --- |
| v7_btree | 表树分隔符祖先范围、叶等深、空非根页及 Page 1 虚拟内根；删除后仍可能存在合法的宽松 separator |
| v7_page_count | 合法陈旧 Page 1 页数字段必须从物理完整长度推导快照，Rollback Journal/WAL 提交及官方接收后 20,000 字节原值仍在 |
| v7_sql | 数值存储边界、TRUE/FALSE 与真实列或名称绑定 |
| v8_sql | 结果别名包括上下文布尔值、JOIN ON 右向作用域拒绝、精确 signed i64::MIN 与负零比较/存储、带符号 LIMIT/OFFSET |
| v8_limit_zero | 零限制仍绑定合法表达式及列名，但不读取待查询数据页，也不计算会溢出的聚合 |
| v8_api | 批次保留最后结果表（包括零行）；默认会话元数据不泄漏其他未提交事务并尊重固定旧快照 |

这些属于第八、九轮已验证的引擎修复，不是所有 SQLite 语法/日志行为的证明。更进一步独立审查候选 916eecf 时，发现新的六类明确反例；下面的 v9 整改保留其历史失败并引入实际回归，而不是更改预言机或把旧失败解释为正确行为。

### 第十轮引擎整改：六类历史反例与回归

上一版引擎 v9（引擎修正提交 `0d47298`）处理了第十轮审查中确认的六类缺陷。任何一次代码修订都应说明之前测试为何没有覆盖、如何保留最小失败输入、修复后是否仍满足相邻正向情形。

| 第十轮曾复现的缺陷（916eecf） | v9 实际修正及需要保持的对照 | 新回归 |
| --- | --- | --- |
| INTEGER PRIMARY KEY 接受本应报错的负零/最小整数的 REAL 形式文本 | `integer_rowid` 只允许原始 REAL 类型进入区间内的整型浮点分支；TEXT 必须经亲和性成功转为 INTEGER。直接 REAL -0.0 和 -2^63 仍可成为整数行号；普通 INTEGER/NUMERIC 列保留 v7/v8 语义。多行 INSERT/UPDATE 中途错误须整句 ABORT，索引不残留。 | `v9_sql` |
| 未声明的隐式 `_rowid_` / `oid` 被输出别名覆盖而静默错筛 | Binder 统一处理 `rowid`、`_rowid_`、`oid`，先解析真实声明列、再找隐式行号、再找别名；真实列歧义仍为错误，简单 ORDER BY 保留输出别名优先。 | `v9_sql` |
| 无 FROM 的 JOIN、没有 LIMIT 的 OFFSET 误被接受 | Parser 直接检查子句依赖；负 LIMIT 仍是合法的 LIMIT 子句（绑定归一化为不限行）。 | `v9_sql` |
| 流式正 LIMIT 输出满额后继续扫描/投影、OFFSET 跳过的行仍计算投影 | 无 DISTINCT 的流式查询先 LimitCheck 后 EvalExpr，DISTINCT 必须先投影去重再计算分页；LimitCheck 标记最后一个结果，ResultRow 在返回前直接将 PC 置为停机目标，不再读取或筛选下一候选。 | `v9_execution` |
| HAVING 拒绝分组时吞掉实际 SUM 溢出 | 在未被安全的精确分组键条件排除的组上，先收集并终结投影/HAVING/ORDER BY 依赖的聚合调用，再执行剩余 HAVING，最后才计算投影外围标量表达式。保留 `HAVING g=2` 对 `GROUP BY g` 的安全提前排除对照；不任意把列 g 当成分组键 g+0。 | `v9_execution` |
| BEGIN 与并发 COMMIT 交错造成当前快照被误认旧版本 | 同一提交门闩下发布提交版本和逻辑页数，读者登记时同时捕获版本、水位及页数；会话基线来自该快照，而非先另取数据库版本。真正旧快照仍被拒绝；rollback/checkpoint/模式切换不递增提交版本。 | `v9_snapshot` |

在最终完整代码中运行：

```bash
cargo test --offline --locked --test v9_sql
cargo test --offline --locked --test v9_execution
cargo test --offline --locked --test v9_snapshot
```

实际冻结后的专项回归分别通过 14/14、7/7、6/6（共 27 项），正向和错误分支均使用确定性断言。另有执行器定向回归 63 项全部通过（包括既有用例，不能与新增 27 项简单相加）。SQL 新增测试在 rollback/WAL 两种模式下检查多行主键错误的语句回滚，并在释放句柄、正式移交后交由官方 SQLite 3.55.0 核验原数据及索引完整性。BEGIN 的自然竞态对照各模式三轮四百次，共 2,400 次，观察到新快照被误拒 0 次（旧 916eecf 复现 65 次）；实际的竞争写者、旧快照拒绝及成功新快照升级仍作为控制，不能把有限的调度试验等同于穷尽时序证明。 0d47298 最终引擎全套 Rust 测试实际 275/275 通过，格式与严格 Clippy 检查通过；另独立重放 46 个 SQLite 差分场景，均符合预期。这里的 46 为差分场景数，不与 Rust 测试数量直接合并。

例如，以下两种先前引擎成功返回错误结果或报错的例子，现在与官方 SQLite 一致：

```sql
CREATE TABLE t(x);
INSERT INTO t VALUES(1),(2);
SELECT 7 AS _rowid_,x FROM t WHERE _rowid_=7 ORDER BY x;
```

WHERE 中实际隐式行号只有 1、2，返回零行，不再将输出别名 7 错当成行号。

```sql
CREATE TABLE t(x);
INSERT INTO t VALUES(X'41'),(X'FF');
SELECT x||'' AS text FROM t LIMIT 1;
```

两边都只返回 A，而不是计算被 LIMIT 排除的第二条非 UTF-8 文本。若第二条值实际需要计算，仍应报告不支持的非 UTF-8 文本，不能用提前停机掩盖必要求值的错误。

**尚不承诺的执行顺序边界**：正 ORDER BY/GROUP BY 和某些聚合 LIMIT 仍可能在产生结果前物化输入/计算更多组；官方优化器可能通过特定索引、分组键、LIMIT 或额外常量折叠减少求值，故不保证所有可优化的溢出或错误发生时机相同。聚合 DISTINCT 与隐藏排序键组合仍采用先排序组再去重，重复投影却具有不同隐藏排序键时，不应宣称等同 SQLite 的代表选择或行序。精细的优化器等价性、非法 UTF-8 文本支持、生产级跨进程 SQLite 锁协议等仍在本教学子集之外或需要进一步验证。

<!-- measured:24 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
CREATE TABLE t(x TEXT); INSERT INTO t VALUES('%abc'),('x');
DELETE FROM t WHERE NOT x LIKE '%';
SELECT COUNT(*) AS remaining FROM t;
```

```text
remaining
2
```

<!-- end:24 -->

### 第十一轮复测 · 从一次错误排序追到列名绑定

在空库中先执行 `CREATE TABLE t(x); INSERT INTO t VALUES(1),(2);`。下面是本机 SQLite 3.55.0 和引擎 `0d681cc` 分别执行后得到的数据行，省略列头。每一行用同样的初始数据独立运行。

| 查询 | SQLite | mini-sqlite |
|---|---|---|
| `SELECT 0x10, 1_000, 1.0_9, 1e1_0` | 16，1000，1.09，10000000000.0 | 16，1000，1.09，10000000000.0 |
| `SELECT x>0x10 FROM t ORDER BY x` | 两行均为 0 | 两行均为 0 |
| `SELECT *, -x AS x FROM t ORDER BY x LIMIT 1` | 1，−1 | 1，−1 |
| `SELECT COUNT(*) FROM t GROUP BY 2147483648` | 2 | 2 |
| `SELECT COUNT() FROM t` | 2 | 2 |

第三条查询里，旧版选择了 (2, −2)。把排序条件改成 ORDER BY 1，旧版便能取对第一行。排序器比较数字的能力没有变，改变的是它拿到的键。这个对照把问题缩小到了展开星号和绑定同名列的步骤。现在把星号换成 t.*，两个引擎也都取到 (1, −1)。

再做一次真实文件交接。在 1999、2000 和 2001 三个宽度下分别建表和建索引。前两组成功，最后一组在写目录前被拒绝。每次显式关闭后用官方 SQLite 检查，三次均得到 ok，预先插入的行仍为 1。另一个独立样本中，第 2 页偏移 4092 同时落在记录与空闲块中，两个引擎都检出了重复占用。只断言进程退出码会漏掉官方工具打印的诊断，因此文件测试还要比较输出内容。

在主线执行下面四组回归。它们分别覆盖 SQL、隐藏行号写入、存储与快照、真实文件交接。

```bash
cargo test --offline --locked --test v10_sql
cargo test --offline --locked --test v10_dml
cargo test --offline --locked --test v10_storage
cargo test --offline --locked --test v10_handoff
```

本机依次通过 9、4、6、1 项。另有一项编译失败测试，验证调用者不能改写快照水位。运行 `cargo test --offline --locked` 时主线共通过 296 项，ch24 共通过 376 项，均包含上述回归和文档测试。24 个标签分别在隔离副本中完成本章实验、全量测试、格式及严格 Clippy 检查。逐章结果见主线 `docs/chapter-versions-v10.md`。

## 阶段源码实验

在干净的学习副本内切换到 `ch24`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch24
cargo test --offline --locked --test chapter_24
cargo test --offline --locked
```

下面是 `ch24` 中的 `tests/chapter_24.rs` 全文。

```rust
use mini_sqlite::{Database, JournalMode};
use std::process::Command;

#[test]
fn end_to_end_sqlite_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE items(id INTEGER PRIMARY KEY, qty INTEGER); INSERT INTO items VALUES(1,4),(2,7)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let a = db.connect();
    let b = db.connect();
    a.execute("BEGIN").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "4"
    );
    b.execute("UPDATE items SET qty=9 WHERE id=1").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "4"
    );
    a.execute("COMMIT").unwrap();
    assert_eq!(
        a.execute("SELECT qty FROM items WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "9"
    );
    drop(a);
    drop(b);
    db.close_for_handoff().unwrap();

    let out = Command::new("sqlite3")
        .args(["-init", "/dev/null", "-bail", "-batch"])
        .arg(&path)
        .arg("PRAGMA integrity_check; SELECT id,qty FROM items ORDER BY id;")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "ok\n1|9\n2|7\n");
}

#[test]
fn handoff_keeps_blob_concatenation_as_text() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("blob.db");
    let db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE t(v TEXT);INSERT INTO t VALUES(X'4142'||'c')")
        .unwrap();
    db.close_for_handoff().unwrap();
    let out = Command::new("sqlite3")
        .arg(p)
        .arg("SELECT v FROM t")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        out.stdout,
        b"ABc
"
    );
}

#[test]
fn transaction_batch_keeps_last_query_result_through_commit() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(v);INSERT INTO t VALUES(42)")
        .unwrap();
    let result = db.execute("BEGIN;SELECT v FROM t;COMMIT").unwrap();
    assert_eq!(result.columns, ["v"]);
    assert_eq!(result.to_sqlite_list(), "42");
    let result = db
        .execute("SELECT v FROM t;SELECT v AS empty FROM t WHERE v=0;BEGIN;ROLLBACK")
        .unwrap();
    assert_eq!(result.columns, ["empty"]);
    assert!(result.rows.is_empty());
}

#[test]
fn full_dml_rejects_invalid_text_rowid_atomically_and_keeps_epoch() {
    let db = Database::open_in_memory().unwrap();
    for mode in [JournalMode::RollbackJournal, JournalMode::Wal] {
        db.set_journal_mode(mode).unwrap();
        db.execute(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'original')",
        )
        .unwrap();
        let version = db.begin_read_snapshot().unwrap().committed_version();
        assert!(
            db.execute("INSERT INTO t VALUES(2,'good'),('-0.0','bad')")
                .is_err()
        );
        assert_eq!(
            db.begin_read_snapshot().unwrap().committed_version(),
            version
        );
        assert_eq!(
            db.execute("SELECT id,v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "1|original"
        );
        db.execute("INSERT INTO t VALUES(-0.0,'real')").unwrap();
        assert_eq!(
            db.begin_read_snapshot().unwrap().committed_version(),
            version + 1
        );
        db.execute("DROP TABLE t").unwrap();
    }
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
