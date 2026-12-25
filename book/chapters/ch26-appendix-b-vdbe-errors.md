# 附录 B：`mini-sqlite` VDBE 指令集、错误码与 SQL 兼容性速查

本附录系统梳理了 `mini-sqlite` 查询执行层、错误处理层与兼容性边界的完整参考规范，涵盖 `src/vdbe/opcode.rs` 中的全部 **37 条 VDBE 字节码指令**、`src/vdbe/dml.rs` 中的 **18 条写侧字节码指令**、`src/error.rs` 中的全部 **12 个 `Error` 错误变体**，以及源自 `docs/sql-compatibility.md` 与 `docs/file-compatibility.md` 的 **Level 2 SQL 与文件格式兼容性矩阵**。

## B.1 VDBE 虚拟机运行时架构与核心状态

在 `mini-sqlite` 中，每一条 `SELECT` 查询都会经由 `LogicalPlan → PhysicalPlan → CompiledProgram` 编译为扁平的寄存器字节码序列 `Vec<Opcode>`，并由 `src/vdbe/vm.rs` 中的 `Vm<'r, R: PageReader>` 逐条步进执行。更重要的是，`EXPLAIN SELECT ...` 打印的正是 `Vm::step()` 真实执行的同一份指令序列，不存在“解释计划与执行器脱节”的双轨问题。

```rust
pub struct Vm<'r, R: PageReader> {
    program: CompiledProgram,
    reader: &'r R,
    pc: usize,                          // 下一条待执行指令的程序计数器
    registers: RegisterFile,            // 通用寄存器堆 r[0..num_registers]
    cursors: Vec<VmCursor>,             // 表游标 (TableBtreeCursor) 与索引游标 (IndexBtreeCursor)
    sorters: Vec<Option<EphemeralSorter>>, // 内存临时排序器 (ORDER BY)
    distinct_sets: Vec<Vec<Vec<Value>>>,// 去重集合 (SELECT DISTINCT)
    agg_buffers: Vec<AggBuffer>,        // 排序分组聚合缓冲 (GROUP BY / HAVING / ORDER BY agg)
    halt_after_result: Option<usize>,    // v9: 最后允许的结果行返回后直接停机
    pub trace_pcs: Vec<usize>,          // 执行轨迹记录，供测试与调试观测
}
```

`Vm::step()` 在每条指令取出后立即将 `self.pc += 1`，随后执行指令动作；若指令触发跳转则直接改写 `self.pc`。调用方按拉取（Pull-Based）迭代器模式驱动虚拟机：
- 遇到 `Opcode::ResultRow` 时立即暂停并返回 `Ok(StepResult::Row(values))`；若 LimitCheck 已标记为最后允许的行，则先设置 PC 为停机目标再返回该行，避免多执行一次读取/筛选；
- 遇到 `Opcode::Halt` 或 `pc >= ops.len()` 时返回 `Ok(StepResult::Done)`。

## B.2 全量 37 条 VDBE `Opcode` 语义速查表

下面按功能域将 `src/vdbe/opcode.rs` 中的全部 37 条读取指令分七组列出，精确标明每条指令的操作数、寄存器/游标副作用以及 `PC` 跳转规则。

### 1. 控制流与事务生命周期（4 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `Init { jump_to }` | 无 | `pc = jump_to` | 程序入口（固定 `addr = 0`），跳转至主执行段或初始化区 |
| `Halt` | 无 | 终止执行 | 立即令 `Vm::step()` 返回 `StepResult::Done` |
| `Transaction { write }` | 无（读事务已由外部 `PageReader` 快照持有） | 顺序 `pc + 1` | 声明事务读写属性，对齐官方 SQLite 字节码约定 |
| `Goto { target }` | 无 | `pc = target` | 无条件绝对跳转，用于循环回边与跳过分支 |

### 2. 游标生命周期与 Table B+Tree 导航（7 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `OpenReadTable { cursor, root_page }` | 在槽位 `cursor` 初始化 `VmCursor::Table` | 顺序 | 打开指向 `root_page` 的只读表游标，重置 `current = None, null_row = false` |
| `OpenReadIndex { cursor, root_page, orders }` | 在槽位 `cursor` 初始化 `VmCursor::Index` | 顺序 | 打开只读索引游标，绑定各索引列的 `SortOrder`（`Asc`/`Desc`） |
| `Close { cursor }` | 将 `cursors[cursor]` 置为 `VmCursor::Closed` | 顺序 | 释放游标槽位状态 |
| `Rewind { cursor, jump_if_empty }` | 表游标定位至最小 `rowid`，按快照 schema 物化并加载 `current` | 若表空则 `pc = jump_if_empty` | 清除 `null_row` 标志；用于全表扫描入口 |
| `Next { cursor, jump_to }` | 表游标前进至下一行并加载 `current` | 若有下一行则 `pc = jump_to` | 清除 `null_row` 标志；耗尽后落入下一条指令 |
| `SeekRowid { cursor, rowid_reg, jump_if_missing }` | 读取 `r[rowid_reg]`（须为 `Value::Integer`），O(log N) 查找后按快照 schema 物化并加载 `current` | 非整数或未命中则 `pc = jump_if_missing` | 用于主键点查及二级索引回表（Index-to-Table Lookup） |
| `NullRow { cursor }` | 将表游标置为 `current = None, null_row = true` | 顺序 | `LEFT OUTER JOIN` 右表无匹配时生成全 `NULL` 补齐行 |

### 3. Index B-Tree 导航与键值提取（5 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `IdxRewind { cursor, jump_if_empty }` | 索引游标中序定位至首项并加载 `current` | 若索引为空则 `pc = jump_if_empty` | 覆盖内部页 `0x02` 与叶页 `0x0A` 的完整中序首元素 |
| `IdxSeek { cursor, key_reg, inclusive, jump_if_missing }` | 以 `r[key_reg]` 为前缀定位首个 `>=`（`inclusive=true`）或 `>`（`false`）的索引项 | 键为 `NULL` 或无匹配则 `pc = jump_if_missing` | 配合 `ApplyAffinity` 与 `IfKeyPastUpper` 实现等值/范围索引扫描 |
| `IdxNext { cursor, jump_to }` | 索引游标中序前进至下一项并加载 `current` | 若有下一项则 `pc = jump_to` | 严格按“左子树 → 内部键 → 右子树”顺序遍历，不遗漏内部节点键 |
| `IdxKeyCol { cursor, col_idx, dest_reg }` | 提取当前索引项第 `col_idx` 列写入 `r[dest_reg]` | 顺序 | 若游标无效则写 `Value::Null` |
| `IdxRowid { cursor, dest_reg }` | 提取当前索引项尾部的 `rowid` 写入 `r[dest_reg]` | 顺序 | 结果为 `Value::Integer(rid.get())`，随后通常送入 `SeekRowid` 回表 |

### 4. 寄存器操作、类型亲和性与表达式求值（4 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `LoadConst { dest_reg, value }` | `r[dest_reg] = value` | 顺序 | 加载常量字面量（如查询边界、初始计数器 `0`） |
| `Copy { src_reg, dest_reg }` | `r[dest_reg] = r[src_reg].clone()` | 顺序 | 寄存器值拷贝 |
| `ApplyAffinity { reg, affinity }` | `r[reg] = comparison_key(&r[reg], affinity)` | 顺序 | 在 `IdxSeek` 或范围比较前应用列类型亲和性（解决 `v = '0'` 走索引漏行问题） |
| `EvalExpr { expr, scope_cursors, dest_reg }` | 捕获 `scope_cursors` 当前行快照，求值 `BoundExpr` 存入 `r[dest_reg]` | 顺序 | 支持算术、三值逻辑、`IS NULL`、`LIKE`、列引用（不支持 CASE） |

### 5. 条件分支与索引上界守卫（4 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `IfZero { reg, target }` | 读取 `r[reg]` 并按 `to_truth()` 转三值逻辑 | 若非 `TruthValue::True`（即 `False` 或 `Unknown`）则 `pc = target` | 用于 `WHERE` / `ON` 谓词过滤（不满足即跳过） |
| `IfNotZero { reg, target }` | 读取 `r[reg]` 并按 `to_truth()` 转三值逻辑 | 若为 `TruthValue::True` 则 `pc = target` | 用于短路判断与 `LEFT JOIN` 命中标志检测 |
| `IfKeyPastUpper { reg, upper, inclusive, target }` | 按 `compare_storage_values(r[reg], upper, Binary)` 比较 | `inclusive=true` 时 `>` 跳转；`false` 时 `>=` 跳转 | 索引范围扫描提前终止守卫（如 `v <= 100`） |
| `IfKeyNotEq { reg, key_reg, target }` | 按 `compare_storage_values(r[reg], r[key_reg], Binary)` 比较 | 若 `!= Ordering::Equal` 则 `pc = target` | 索引等值扫描与 `IndexNestedLoopJoin` 内层扫描终止守卫 |

### 6. 排序器、去重与分页截断（8 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `SorterOpen { sorter, orders }` | 初始化 `sorters[sorter] = EphemeralSorter::new(orders)` | 顺序 | 创建临时内存排序器，绑定多列 `ASC/DESC` 排序规则 |
| `SorterInsert { sorter, key_start, key_count, val_start, val_count }` | 读取排序键 `r[key_start..]` 与载荷 `r[val_start..]` 插入排序器 | 顺序 | 收集 `ORDER BY` 待排序行 |
| `SorterSort { sorter, jump_if_empty }` | 对排序器内全部行执行稳定全序排序并重置读游标 | 若排序器为空则 `pc = jump_if_empty` | 排序键遵循 `NULL < Numeric < Text < Blob` 全序 |
| `SorterData { sorter, val_start, val_count }` | 读取排序器当前行载荷并推进游标后写入 `r[val_start..val_start+val_count]` | 顺序 | 配合 `SorterNext` 逐行输出排序结果 |
| `SorterNext { sorter, jump_to }` | 检查 `s.has_more()` 是否仍有剩余行 | 若有剩余行则 `pc = jump_to` | 驱动排序输出循环 |
| `DistinctOpen { set_id }` | 清空/初始化 `distinct_sets[set_id]` | 顺序 | 用于 `SELECT DISTINCT` |
| `DistinctSkipIfSeen { set_id, start_reg, count, jump_if_dup }` | 将 `r[start_reg..+count]` 与已见行按存储全序比对 | 若已存在则 `pc = jump_if_dup`，否则登记 | 保证 `NULL` 与 `NULL` 在 `DISTINCT` 中视为同一去重项 |
| `LimitCheck { counter_reg, offset, limit, jump_skip, jump_halt }` | 读取 `cur = r[counter_reg]` 并用 `cur.saturating_add(1)` 更新计数器 | `cur < offset` 跳 `jump_skip`；否则已有输出额度耗尽跳 `jump_halt`，恰为最后允许结果则登记 `halt_after_result` | 无 DISTINCT 的流式查询在投影前执行检查；DISTINCT 先投影去重。最后一行返回后直接停机，零 LIMIT 编译期直接结束 |

### 7. 分组聚合与结果产出（5 条）

| 指令及操作数 | 寄存器 / 游标作用 | `PC` 行为 | 说明 |
| :--- | :--- | :--- | :--- |
| `AggBufOpen { buf_id }` | 初始化 `agg_buffers[buf_id]` | 顺序 | 创建 Sort-Based Grouping 聚合缓冲区 |
| `AggBufPush { buf_id, scope_cursors }` | 捕获当前 `scope_cursors` 行快照追加到 `captured` | 顺序 | 收集所有通过 `WHERE` 过滤的输入行 |
| `AggBufEval { buf_id, group_by, having, projection, order_by, orders }` | 在内存中收集行并按 `group_by` 排序分组，逐组先检查保守的分组键过滤条件，对其他组先终结所有绑定的聚合调用、再判断剩余 HAVING、后求值外围标量投影及排序（含聚合排序） | 顺序 | 空输入：无 `group_by` 形成 1 个默认聚合组，有 `group_by` 形成 0 组；最终是否输出仍受 HAVING/LIMIT 影响 |
| `AggBufNext { buf_id, out_start, count, jump_if_done }` | 取出下一组聚合结果写入 `r[out_start..+count]` | 若已耗尽则 `pc = jump_if_done` | 驱动聚合结果输出循环 |
| `ResultRow { start_reg, count }` | 切片读取 `r[start_reg..start_reg+count]` | 若 `halt_after_result` 有目标则清除它并改写 PC，随后暂停并返回 `StepResult::Row` | 向上层调用方产出一条完整结果行；最后允许的行返回后不再读取候选 |

### 8. 写侧指令集：18 条 `DmlOpcode`

SELECT 的 `Vm` 使用不可变 `PageReader` 引用；INSERT、UPDATE、DELETE 不会通过只读 VM 绕行到 Rust 的整条语句处理函数。这三种 SQL 由 `compile_dml` 构建 `DmlProgram`，随后由 `DmlVm` 逐指令执行。写侧行寄存器、两个队列以及保存点的所有权定义在 `src/vdbe/dml.rs`：

```rust
pub struct DmlVm<'tx> {
    program: DmlProgram,
    guard: Option<StatementGuard<'tx>>,
    pc: usize,
    current: CurrentRow,
    source: VecDeque<(RowId, Vec<Value>)>,
    staged: VecDeque<CurrentRow>,
    trace_pcs: Vec<usize>,
    halted: bool,
}
```

`DmlProgram::ops()` 提供程序的只读指令切片，`DmlProgram::explain()` 格式化相同程序；`DmlVm::step()` 每次执行一条指令并返回 Continue 或 Done，`trace_pcs()` 返回实际访问的 PC。相比读取 VM 的 step（内部执行多条指令，直到一行结果产出），写 VM 没有结果行，也无需等待 ResultRow，因此单步更细。两个 VM 的 step 契约不同，不能直接互换。

| 指令 | 操作对象 | 作用 | PC 行为 |
| :--- | :--- | :--- | :--- |
| `InitInsertRow` | current | 清除旧状态，构造全 NULL 新值数组 | 顺序 |
| `EvalInsertValue { column, expr }` | new_values | 求值绑定的 VALUES 表达式，写目标列 | 顺序 |
| `EvalInsertDiscard { expr }` | 无 | 求值但不改变列槽位；重复普通目标采用首次值，rowid 别名目标采用末次值 | 顺序 |
| `ApplyInsertAffinity { column }` | new_values、new_rowid | 类型亲和性、NOT NULL 检查；rowid 别名抽出整数并写 NULL 槽位 | 顺序 |
| `ResolveInsertRowid` | new_rowid | 未指定主键时调用 allocate_table_rowid；空表 1，普通 max+1，饱和时最多 100 次随机正整数探测 | 顺序 |
| `MaterializeSource` | source | 读出当前事务可见的物理 Record，按 TableMeta 验证并补齐 nullable 尾部 | 顺序 |
| `NextSource { jump_if_done }` | source、current | 取出下一个原始行，初始化旧/新行 | 队列空时跳转到写阶段 |
| `Filter { expr, jump_if_false }` | old | 用旧行求值 WHERE；仅 True 通过 | False/Unknown 时跳转 |
| `EvalAssignment { column, expr }` | old、new_values、new_rowid | 同列只发射最后一次 SET 指令，在旧行作用域求右值，对最终新槽位执行约束检查 | 顺序 |
| `StageMutation` | current、staged | 移动候选变更进入暂存队列 | 顺序 |
| `NextStaged { jump_if_done }` | staged、current | 取出下一项已计算的变更候选 | 队列空时跳转至 Halt |
| `MakeRecord` | record | 根据 new_values 生成符合 SQLite 格式的负载 | 顺序 |
| `TableInsert` | tx、new_rowid、record | 调用表 B+Tree 插入，执行即时 rowid 唯一性检查 | 顺序 |
| `TableDelete` | tx、old | 调用表 B+Tree 删除旧 rowid；缺失返回 Corrupt | 顺序 |
| `IndexInsert { index }` | tx、new_rowid、new_values | 还原 rowid 别名逻辑值，写入目标索引，检查唯一约束 | 顺序 |
| `IndexDelete { index }` | tx、old | 由旧行构造键，删除目标索引条目；缺失返回 Corrupt | 顺序 |
| `Goto { target }` | pc | 无条件跳转，连接读/写循环回边 | pc = target |
| `Halt` | guard、halted | 提交语句保存点（不是数据库事务），返回 Done | 终止 |

#### 写侧状态机中的三条核心不变量

1. INSERT 在 TableInsert 前已经准备好 rowid 与 Record。UPDATE、DELETE 的 TableDelete 和 IndexDelete 前已经选定一项旧行候选。
2. UPDATE 和 DELETE 的全部 StageMutation 指令先于第一次 IndexDelete 或 TableDelete；执行写循环时不再访问扫描源表的游标。
3. Halt 之前任何失败都丢弃 `StatementGuard` 并回滚该条 SQL；即使无错误而调用者主动 drop 尚未 Halt 的 VM，也必须恢复语句起始的写集合。

这些是执行层级的约束。写侧不自行获取数据库级写者租约，也不自行选择日志模式；Database/Connection 的上层事务负责这些操作。它既不是独立数据库对象，也不应对还未获得写者权利的真实会话暴露直接落盘的方法。测试中可构造单独的内存 `WriteTransaction` 以观察页变更，完成后仍要通过 Database 的提交路径测试真实持久化。

#### 常见错误如何定位

| 现象 | 优先检查指令与状态 | 应检查的实际后果 |
| :--- | :--- | :--- |
| 列位置反了 | EvalInsertValue 的 column、Catalog 列下标 | 指定反向列顺序后 SELECT 结果应正确 |
| 去掉未指定列导致 NOT NULL 漏检 | InitInsertRow、ApplyInsertAffinity | 缺省槽位必须存在且为 NULL |
| 自动主键重复 | ResolveInsertRowid、每组 InitInsertRow | 当前事务中此前的 VALUES 组也必须可见 |
| WHERE UNKNOWN 却修改了行 | Filter 跳转 | 只有 True 进入 StageMutation |
| 双变量赋值变成一个值 | EvalAssignment 使用的 old_scope | SET 的右值统一观察旧行 |
| 更新行被第二次访问 | NextSource / NextStaged 之间的阶段边界 | 所有候选收集之后才进行写操作 |
| 唯一索引冲突后留下半条语句 | IndexInsert、guard 是否在错误路径析构 | 事务中此前语句保留，本句全部撤销 |
| EXPLAIN 中显示指令而执行未触及 | program.explain() 与 trace_pcs() | 比较实际轨迹以及结果，不能只检查字符串 |
| 运行结束就直接宣称落盘 | Halt 与外层 commit_write_tx | Halt 只是提交保存点，持久化另行验证 |



## B.3 典型查询的 VDBE 字节码实战解剖

下面通过三个真实查询，展示 `src/vdbe/compiler.rs` 如何将物理执行计划线性编译为上述指令组合。

### 案例 1：带类型亲和性转换的二级索引等值查 + 回表

`t.v` 的亲和性是 INTEGER。对字面量 `'0'` 的转换在规划阶段就已经完成，所以执行时可以直接加载 `Integer(0)`。查找索引后仍然执行原来的过滤条件，避免仅从索引键推断出不正确的结果。

<!-- measured:26 -->

**本机实测**　Rust 编译器打印的实际执行计划及指令。

```sql
CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER);
CREATE INDEX ix ON t(v);
EXPLAIN SELECT v FROM t WHERE v='0';
```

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

<!-- end:26 -->

### 案例 2：`LEFT JOIN` 的索引嵌套循环连接（`IndexNestedLoopJoin`）

使用 `ch24` 的 CLI 创建干净数据库并编译查询：

```bash
join_lab=$(mktemp -d)
cargo run --offline --locked --quiet -- "$join_lab/join.db" \
  "CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);CREATE INDEX idx_orders_uid ON orders(user_id);EXPLAIN SELECT u.name,o.amount FROM users u LEFT JOIN orders o ON u.id=o.user_id ORDER BY u.id ASC,o.id ASC;"
```

实际输出如下。外层 `users` 为游标 2，右表索引为游标 0，右表为游标 1；寄存器 5 保存 matched 标志。地址 24 判断是否已有匹配，只有尚未命中才执行地址 25 的 `NullRow`。

```text
plan
-- Physical Plan --
Sort (keys=2)
  Project [name, amount]
    IndexNestedLoopJoin (Left) right=orders using index=idx_orders_uid
      TableScan table=users alias=u root=Page(2)

-- VDBE Bytecode --
addr  opcode
----  ------------------------------------------------------------
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  SorterOpen { sorter: 0, orders: [Asc, Asc] }
0003  OpenReadIndex { cursor: 0, root_page: PageId(4), orders: [Asc] }
0004  OpenReadTable { cursor: 1, root_page: PageId(3) }
0005  OpenReadTable { cursor: 2, root_page: PageId(2) }
0006  Rewind { cursor: 2, jump_if_empty: 32 }
0007  LoadConst { dest_reg: 5, value: Integer(0) }
0008  EvalExpr -> r[6]
0009  ApplyAffinity { reg: 6, affinity: Integer }
0010  IdxSeek { cursor: 0, key_reg: 6, inclusive: true, jump_if_missing: 24 }
0011  IdxKeyCol { cursor: 0, col_idx: 0, dest_reg: 7 }
0012  IfKeyNotEq { reg: 7, key_reg: 6, target: 24 }
0013  IdxRowid { cursor: 0, dest_reg: 8 }
0014  SeekRowid { cursor: 1, rowid_reg: 8, jump_if_missing: 23 }
0015  EvalExpr -> r[9]
0016  IfZero { reg: 9, target: 23 }
0017  LoadConst { dest_reg: 5, value: Integer(1) }
0018  EvalExpr -> r[1]
0019  EvalExpr -> r[2]
0020  EvalExpr -> r[3]
0021  EvalExpr -> r[4]
0022  SorterInsert { sorter: 0, key_start: 3, key_count: 2, val_start: 1, val_count: 2 }
0023  IdxNext { cursor: 0, jump_to: 11 }
0024  IfNotZero { reg: 5, target: 31 }
0025  NullRow { cursor: 1 }
0026  EvalExpr -> r[1]
0027  EvalExpr -> r[2]
0028  EvalExpr -> r[3]
0029  EvalExpr -> r[4]
0030  SorterInsert { sorter: 0, key_start: 3, key_count: 2, val_start: 1, val_count: 2 }
0031  Next { cursor: 2, jump_to: 7 }
0032  Close { cursor: 2 }
0033  Close { cursor: 0 }
0034  Close { cursor: 1 }
0035  SorterSort { sorter: 0, jump_if_empty: 39 }
0036  SorterData { sorter: 0, val_start: 1, val_count: 2 }
0037  ResultRow { start_reg: 1, count: 2 }
0038  SorterNext { sorter: 0, jump_to: 36 }
0039  Halt
```

### 案例 3：`GROUP BY ... ORDER BY count(*) DESC` 聚合排序

在 `tests/acceptance_review.rs` 的 `sort_by_aggregate` 中，`SELECT v, count(*) FROM t GROUP BY v ORDER BY count(*) DESC;` 会编译为三段式流水线：
1. **收集段**：`AggBufOpen { buf_id: 0 }` → 扫描表并用 `AggBufPush { buf_id: 0, scope_cursors }` 捕获通过 `WHERE` 的行；
2. **分组聚合与排序段**：单条 `AggBufEval` 在内部完成排序分组、累加 `count(*)`、同时求值投影列表 `[v, count(*)]` 与排序键 `[count(*)]`，随后直接调用 `EphemeralSorter::new([Desc])` 排出最终顺序；
3. **吐出段**：`AggBufNext { buf_id: 0, out_start, count: 2, jump_if_done }` → `ResultRow` → `Goto` 循环吐出结果。

## B.4 `Error` 枚举全量错误码与触发条件手册

`src/error.rs` 使用 `thiserror` 定义了整个引擎统一的结构化错误类型 `Error`，严格区分**数据损坏**、**不支持特性**、**锁/并发冲突**、**约束违背**与**瞬时 I/O 故障**：

```rust
#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt database file: {0}")]
    Corrupt(String),
    #[error("unsupported SQLite feature: {0}")]
    UnsupportedFeature(String),
    #[error("database is locked by another process or transaction")]
    DatabaseLocked,
    #[error("external SQLite journal/WAL file present ({0}); checkpoint or close in sqlite3 first")]
    ExternalJournalPresent(String),
    #[error("snapshot is stale and cannot be upgraded to a write transaction (SQLITE_BUSY_SNAPSHOT)")]
    BusySnapshot,
    #[error("payload too large: {actual} bytes exceeds limit {limit}")]
    PayloadTooLarge { actual: usize, limit: usize },
    #[error("SQL syntax error at line {line}, column {column}: {message}")]
    Syntax { line: usize, column: usize, message: String },
    #[error("schema error: {0}")]
    Schema(String),
    #[error("constraint violation: {0}")]
    Constraint(String),
    #[error("type/execution error: {0}")]
    Execution(String),
    #[error("transaction error: {0}")]
    Transaction(String),
}
```

全部 12 个变体的典型触发条件、可类比的 SQLite C API 错误码及调用方建议处理策略如下表所示。这里是语义类比，不代表本项目实现了 SQLite 的 C API 或返回其数值错误码：

| `Error` 变体 | 对应 SQLite 错误码 | 典型触发位置与场景 | 建议处理策略 |
| :--- | :--- | :--- | :--- |
| `Io(io::Error)` | `SQLITE_IOERR` | `FileStorage` / `FaultInjectionStorage` 读写、截断或 `fsync` 系统调用失败 | 恢复期间遇到 I/O 错误不得据此判定日志无效而清除；保留可用现场并报告错误 |
| `Corrupt(String)` | `SQLITE_CORRUPT` | 魔数错误、截断文件头/Varint、保留 Serial Type `10/11`、Freeblock/Overflow/B-Tree 成环、Journal CRC32 不匹配 | 停止访问该损坏库，检查备份或运行 `PRAGMA integrity_check` 诊断 |
| `UnsupportedFeature(String)` | `SQLITE_ERROR` / 拒绝 | 非 4096B 页、UTF-16、`auto_vacuum`、`WITHOUT ROWID`、`AUTOINCREMENT`、部分/表达式索引、`CHECK`、`UNIQUE`/`INT PK`、触发器/视图/外键 | 明确属于 Level 2 子集外特性；提示用户使用官方 `sqlite3` 处理 |
| `DatabaseLocked` | `SQLITE_BUSY` | 独占 flock 或 StorageLease 冲突、文件身份变化；已有写者持租约；活跃读快照阻断交接或切模式 | 释放快照/会话或等写者；文件身份变化、交接失败时先确保同一真实文件与私有日志安全重开恢复，失败 COMMIT 需重新 BEGIN |
| `ExternalJournalPresent(String)` | `SQLITE_BUSY` / 保护性拒绝 | 打开 `<db>` 时检测到同目录存在官方 `<db>-wal`、`<db>-shm` 或 `<db>-journal` | 先在官方 `sqlite3` 中执行 `PRAGMA wal_checkpoint(TRUNCATE);` 并正常关闭 |
| `BusySnapshot` | `SQLITE_BUSY_SNAPSHOT` | 底层 WAL 快照水位过时；SQL 会话首次 DML 检查快照内原子捕获的 base_version 过时。v9 修复 BEGIN 采样竞态（见第20章） | 回滚/释放旧快照，重新开启新事务再执行写入 |
| `PayloadTooLarge { actual, limit }` | `SQLITE_TOOBIG` | 单条 Record 或载荷超过引擎允许的安全上限 | 拆分数据或精简单行载荷体积 |
| `Syntax { line, column, message }` | `SQLITE_ERROR` | 词法扫描（未闭合字符串/非法字符）或 Pratt 语法分析失败 | 按 `line:column` 定位修正 SQL 语句 |
| `Schema(String)` | `SQLITE_ERROR` | 表/列/索引不存在、重复建表、歧义列名、类型绑定失败 | 检查 `sqlite_schema`（`.schema`）修正表名或列名 |
| `Constraint(String)` | `SQLITE_CONSTRAINT` | 违反 `INTEGER PRIMARY KEY` 主键唯一性、非空约束或两阶段 `UPDATE` 键冲突 | `StatementGuard` 已自动回滚本条语句；事务仍存活，可继续或 `ROLLBACK` |
| `Execution(String)` | `SQLITE_ERROR` | 运行期求值异常（如游标类型错配、长度算术溢出或非法参数；普通 SQL 除零返回 NULL） | 检查 SQL 表达式或游标编译逻辑 |
| `Transaction(String)` | `SQLITE_MISUSE` | 嵌套 `BEGIN`、无活跃事务时执行 `COMMIT`/`ROLLBACK`、非法事务状态迁移 | 修正应用层事务边界配对 |

## B.5 SQL 语义、三值逻辑与类型亲和性规范速查

源自 `docs/sql-compatibility.md`，`mini-sqlite` 绝不将 Rust 原生 `PartialEq`/`Ord` 直接用于 SQL 求值，而是严格区分 **Kleene 三值逻辑比较** 与 **全序存储比较**。

### 1. Kleene 三值逻辑真值表（`src/sql/truth.rs`）

| `A` | `B` | `A AND B` | `A OR B` | `NOT A` |
| :--- | :--- | :--- | :--- | :--- |
| `True` | `True` | `True` | `True` | `False` |
| `True` | `False` | `False` | `True` | `False` |
| `True` | `Unknown` | `Unknown` | **`True`** | `False` |
| `False` | `True` | `False` | `True` | `True` |
| `False` | `False` | `False` | `False` | `True` |
| `False` | `Unknown` | **`False`** | `Unknown` | `True` |
| `Unknown` | `Unknown` | `Unknown` | `Unknown` | `Unknown` |

- `WHERE`、`JOIN ON` 与 `HAVING` 仅保留求值为 `TruthValue::True` 的行（`False` 与 `Unknown` 一律过滤）；
- 除 `IS NULL` / `IS NOT NULL` 外，任何涉及 `NULL` 的 `=, !=, <, <=, >, >=` 均返回 `Unknown`（因此 `NULL = NULL` 返回 `NULL`）。

### 2. SQL 比较五项黄金对照基准（`review_case_3`）

| 表达式（设表 `t(v INTEGER)` 含行 `v = 1`） | 求值结果 | 背后语义规则 |
| :--- | :--- | :--- |
| `NULL = NULL` | `NULL` (`Unknown`) | 三值逻辑：`NULL` 不等于任何值（含自身） |
| `1 = 1.0` | `1` (`True`) | 同属数值类，精确数学值相等 |
| `1 = '1'` | `0` (`False`) | 两侧均为无亲和性字面量，不发生跨类隐式转换 |
| `v = '1'` | `1` (`True`) | 列 `v` 具有 `INTEGER` 亲和性，右操作数 `'1'` 无损转换为 `1` 后比对 |
| `9007199254740993 = 9007199254740992.0` | `0` (`False`) | 精确 `i64`/`f64` 指数尾数比对，绝不粗暴 `as f64` 丢失第 53 位精度！ |

### 3. 全序存储比较与关键语句边界语义

- **全序存储比较（`ORDER BY` / `GROUP BY` / `DISTINCT` / Index B-Tree）**：严格遵循 `NULL < Numeric (i64/f64 精确混合序) < Text (BINARY 字节序) < Blob`，`NULL` 与 `NULL` 等价且在 `ASC` 下排最前（`NULLS FIRST`）。
- **`INTEGER PRIMARY KEY` vs `INT PRIMARY KEY`**：前者是底层 `rowid` 的精确别名（磁盘 Record 该列存 `NULL`，插入 `NULL` 自动分配 rowid，正常 max+1（允许负数与零），i64::MAX 饱和时执行有预算的随机空位探测）；后者**不是** `rowid` 别名，按 Level 2 边界规范拒绝隐式 `autoindex` 创建以避免与官方 `sqlite3` 结构失配。
- **两阶段 `UPDATE` / `DELETE`**：先扫描收集所有目标 `rowid` 与新行快照，再脱离扫描游标执行 B-Tree 更新与二级索引维护，彻底免疫 `UPDATE t SET id = id + 10` 的万圣节问题；若中途发生键冲突，`StatementGuard` 整句 `ABORT`。
- **`LEFT OUTER JOIN` 两阶段过滤**：先仅按 `ON` 连接条件匹配右表，无匹配时补齐一行右表全 `NULL`，随后再交由外层 `WHERE` 过滤。
- **空表聚合不变量**：无 GROUP BY 时空输入产生一个全局聚合组（COUNT(*)=0，COUNT(col)=0，SUM/AVG/MIN/MAX=NULL）；HAVING 或 LIMIT 可以滤去该组。有 GROUP BY 时空输入无分组。

## B.6 Level 2 SQLite 3 文件格式与 DDL 兼容性矩阵

源自 `docs/file-compatibility.md`，下表给出 `mini-sqlite` 与官方 `sqlite3` 离线双向交替读写（Level 2）的精确能力边界：

| 特性维度 | 支持状态 | 遇到超出子集输入时的行为 |
| :--- | :--- | :--- |
| 页大小 `4096` Bytes / `reserved_space = 0` | **支持** | 非 `4096` 或 `reserved != 0` 返回 `Error::UnsupportedFeature` |
| 文本编码 UTF-8 (`1`) | **支持** | UTF-16LE (`2`) / UTF-16BE (`3`) 返回 `Error::UnsupportedFeature` |
| Schema Format `4`（或空库 `0`） | **支持** | Format `1/2/3` 返回 `Error::UnsupportedFeature` |
| 普通 Rowid 表与 `INTEGER PRIMARY KEY` | **支持** | `WITHOUT ROWID` 或 `AUTOINCREMENT` 返回 `Error::UnsupportedFeature` |
| 显式二级索引（`CREATE INDEX`，`0x0A`/`0x02`） | **支持** | 表达式索引、部分索引（`WHERE`）返回 `Error::UnsupportedFeature` |
| 表/索引命名空间、重复 PRIMARY KEY | **验证并拒绝冲突** | Schema 名称与解析后的 DDL 必须对应；不允许重复主键声明 |
| 隐式索引 DDL（包括 `INTEGER PRIMARY KEY UNIQUE`、`UNIQUE` 列、`INT PRIMARY KEY`） | **显式拒绝** | 返回 `Error::UnsupportedFeature`，且不在 `sqlite_schema` 留下脏元数据 |
| `CHECK(...)` 约束（含官方库已有表） | **保护性拒绝** | 检测到官方表含 `CHECK` 约束时禁止破坏性写入，返回 `Error::UnsupportedFeature` |
| Record 全量 Serial Types（`0..=9`, `>=12`） | **支持**（含 24/48-bit） | 保留类型 `10, 11` 返回 `Error::Corrupt` |
| Payload Overflow Pages 溢出页链表 | **支持**（4061B / 1002B） | 成环、指向 Page 1 或越界返回 `Error::Corrupt` |
| Freelist 空闲页（Trunk & Leaf） | **支持** | `auto_vacuum` / Pointer-Map 库返回 `Error::UnsupportedFeature` |
| 触发器 / 外键 / 视图 / 虚拟表 | **暂不支持** | 检测到相关 Schema 对象时拒绝写操作，返回 `Error::UnsupportedFeature` |
| mini-sqlite 文件锁与外部日志保护 | **Level 2 离线互斥** | mini-sqlite 间三文件 flock 与存储租约；检测官方侧车拒绝打开；成功 checked close（或准备成功后释放所有数据库、连接、快照、存储句柄且无后续写入）才授权离线交接 |

> **SQLite 内核揭秘：为什么 Level 2 强调“拒绝比静默忽略更安全”？**
> 当一个轻量引擎打开官方 `sqlite3` 生成的库文件时，最致命的错误不是报错拒绝，而是**静默忽略自己不认识的约束或特性**（如 `CHECK`、触发器或 `WITHOUT ROWID`）然后强行往表里写数据——这会瞬间破坏宿主应用的业务不变量。因此 `mini-sqlite` 始终坚持“遵循已明确的实现子集，超出可识别边界时拒绝而非静默修改；仍需依靠差分与回归测试查找未知缺陷”。

### 本版 SQL 兼容边界速查

- 带符号整数常量 LIMIT：负值代表无限制，OFFSET 负值为零，LIMIT 0 经过完整绑定后只保留输出列名与 Halt，不计算聚合或读取查询输入。并不支持所有 SQLite LIMIT 数值表达式。
- v9 已纠正旧 916eecf 的流式正 LIMIT/OFFSET 额外求值与分组被 HAVING 过滤后遗漏 SUM 溢出：无 DISTINCT 流式查询先检查 OFFSET 再投影，满 LIMIT 后直接停机；DISTINCT 先投影去重再计数。除被保守的精确分组键条件排除的组外，先终结实际聚合调用，后求值 HAVING 与外围标量投影。
- v9 已拒绝无 FROM 的 JOIN、没有 LIMIT 的 OFFSET；负 LIMIT 仍是合法的 LIMIT 子句。不承诺完整 SQLite LIMIT 表达式支持。
- TRUE/FALSE 为上下文值，真实列或可见结果别名可优先；JOIN ON 按完整 FROM 名字范围判歧义，绑定后拒绝右侧尚不可用的表。v9 对隐式行号同义名 rowid/_rowid_/oid 执行统一解析：实际声明列优先、再隐式行号、再正常别名回退；简单 ORDER BY 的结果别名仍优先。
- v9 INTEGER PRIMARY KEY 输入若是 TEXT，必须经亲和性成为 INTEGER；直接 REAL -0.0 或 -2^63 允许分配整数行号，文本 '-0.0'、'-1e-999'、'-9223372036854775808.0' 为约束错误。普通列保留原有负零/数值下界语义。
- 排序的正 LIMIT 及部分 ORDER BY/GROUP BY 聚合仍可能先物化输入或计算组；SQLite 特定优化器提前排除更多组/折叠常量以及聚合 DISTINCT 与未投影排序键的代表选取，仍不承诺全部一致（见第19章）。这些不等于第十轮已修反例仍未修复；专项实验见 `tests/v9_execution.rs` 与 `tests/v9_sql.rs`。

## B.7 动手速查练习

1. **用 `EXPLAIN` 观测优化器选路**：在 REPL 中建表 `CREATE TABLE p(id INTEGER PRIMARY KEY, x INTEGER); CREATE INDEX ix_x ON p(x);`，分别执行 `EXPLAIN SELECT * FROM p WHERE id = 5;`、`EXPLAIN SELECT * FROM p WHERE x = 5;` 与 `EXPLAIN SELECT * FROM p WHERE x + 1 = 6;`，对比三段字节码中 `SeekRowid`、`IdxSeek` 与 `Rewind`（全表扫描）的差异。
2. **单步追踪 `Vm::step()` 轨迹**：仿照 `tests/vdbe_execution.rs`，对一条含 `LIMIT 2 OFFSET 1` 的查询执行 `vm.step()`，打印 `vm.trace_pcs` 列表，观察非 DISTINCT 流式查询的 LimitCheck 在投影前执行、OFFSET 不计算被丢弃行的投影；LIMIT 2 的两行输出后，ResultRow 将 PC 设为停机目标，不读取下一候选。对比 LIMIT 0 的编译字节码（不打开输入游标）、DISTINCT 的投影去重后检查，以及排序正 LIMIT 一般仍先物化输入。
3. **验证 `Corrupt` vs `UnsupportedFeature` 边界**：编写一个 10 行测试，分别把一个合法 4096B 文件头的第 56..60 字节改为 `2`（UTF-16LE）与 `99`（非法编码），断言前者返回 `Error::UnsupportedFeature`，后者返回 `Error::Corrupt`。

4. **写侧程序与真实执行轨迹核对**：执行 `cargo test --offline --locked --test dml_bytecode`。其中 `mutation_vm_steps_real_operations_and_matches_explain` 比较 EXPLAIN 文本与独立编译得到的指令序列，按 PC 跟踪源循环、暂存与表/索引变更次数；`dropping_an_unfinished_dml_vm_rolls_back_partial_table_and_index_writes` 在尚未 Halt 时放弃 VM，验证保存点恢复。


### 第十一轮兼容性补充

支持十六进制整数、合法数字分隔符和 COUNT()。表列与索引键上限分别为 2000。行号的三种拼写也适用于 INSERT 和 UPDATE，普通同名列仍优先。显式事务内的完整性检查复用当前视图。第 24 章给出了本机复测结果。
