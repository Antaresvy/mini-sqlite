# 第 14 章：VDBE 寄存器字节码虚拟机与指令集设计

> **运行版本**　章末独立实验使用 `ch14`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **对应代码模块**：`src/vdbe/opcode.rs`、`src/vdbe/registers.rs`、`src/vdbe/compiler.rs`、`src/vdbe/vm.rs`、`tests/vdbe_execution.rs`  
> **对应教学标签**：`ch14`

---

## 14.1 本章目标与架构位置：为什么编译成字节码而不是直接解释 AST？

在前三部分中，我们已经打通了存储引擎（Pager、Slotted Page、Overflow Page、Table B+Tree、Freelist）和 SQL 前端（词法分析器、Pratt 语法分析器、Binder 名称解析与三值逻辑求值）。此时，一条 `SELECT` 语句在经过 `parse_statements` 与 `bind_select` 之后，已经变成了一棵类型明确、列引用全部解析为 `(scope_idx, col_idx)` 的 `BoundSelect`，再经由查询规划器转换为 `PhysicalPlan`。

摆在我们面前的核心架构决策是：**如何执行这棵 `PhysicalPlan`？**

许多教学型数据库会选择经典的 **Volcano 迭代器模型（Tree-walking Iterator）**：为每个物理算子实现一个 `next(&mut self) -> Option<Row>`，然后层层嵌套调用。这种模型写起来很快，但在真正逼近 SQLite 内核架构时，很快会暴露出三个难以回避的工程痛点：

1. **执行计划与实际执行容易脱节**：迭代器树在运行时通过 Rust 虚表或枚举递归隐式推进控制流，开发者很难把“数据库究竟打算按什么顺序开关游标、跳转循环、分配寄存器”完整打印给用户。
2. **挂起与恢复（Pull-based Streaming）成本高**：SQLite 的 C API（`sqlite3_step`）允许调用方一次拉取一行结果，在任意时刻暂停甚至提前 `sqlite3_reset` / `sqlite3_finalize`。如果使用递归函数解释 AST 或算子树，想要在产出某一行时精确挂起整个调用栈，要么引入复杂的协程/状态机，要么只能把全部结果一次性物化到 `Vec<Row>` 中，破坏流式内存边界。
3. **跨算子共享状态与调优困难**：排序器（`EphemeralSorter`）、去重集合（`distinct_sets`）、聚合缓冲区（`agg_buffers`）、多张表的 B-Tree 游标（`cursors`）如果散落在递归调用栈的局部变量里，不仅难以观测，也难以做指令级的轨迹追踪（Instruction Trace）。

SQLite 给出的经典答案是 **VDBE（Virtual Database Engine，虚拟数据库引擎）**——一台扁平化的**基于寄存器的字节码虚拟机**。在 `mini-sqlite` 中，我们采用与真实 SQLite 一脉相承的四段式查询执行流水线：

```text
SQL 文本
  ──▶ Parser (AST)
  ──▶ Binder (BoundSelect)
  ──▶ Planner / Optimizer (LogicalPlan -> PhysicalPlan)
  ──▶ VDBE Compiler (CompiledProgram { ops: Vec<Opcode>, num_registers })
  ──▶ VDBE VM (Vm::step() -> StepResult::Row(Vec<Value>) | StepResult::Done)
```

本章的目标是亲手构建这台真正可执行的寄存器字节码虚拟机：

- 设计正交、单一职责的 `enum Opcode` 指令集与人类可读的反汇编输出 `format_bytecode`；
- 实现自动扩容的寄存器组 `RegisterFile` 与状态显式化的 `Vm` 结构体；
- 实现基于**回调组合（Continuation-style）**和**跳转地址回填（Label Patching）**的字节码编译器 `compile_plan_to_bytecode`，并深度复盘我们在 Rust 中踩到的真实**泛型闭包无限单态化递归（E0275）**编译错误及其 `&dyn Fn(&mut Self)` 解法；
- 完整走查 `Vm::step()` 主分发循环，确保 `EXPLAIN` 展示的字节码与 `Vm::run()` 实际执行的 `CompiledProgram` 是**完全同一份程序**；
- 通过 `tests/vdbe_execution.rs` 验证逐行步进执行与 `trace_pcs` 指令轨迹。

---

## 14.2 VDBE 执行模型与核心数据流

与 JVM、Python 这类**基于栈（Stack-based）**的虚拟机不同，SQLite VDBE 是一台**基于寄存器（Register-based）**的虚拟机。下表对比了两种架构在数据库执行场景下的差异：

| 维度 | 栈式虚拟机（Stack-based） | 寄存器式虚拟机（Register-based，SQLite VDBE） |
| :--- | :--- | :--- |
| 数据传递方式 | 隐式压栈/弹栈（`PUSH`/`POP`） | 显式寄存器编号（`dest_reg`、`key_reg`、`start_reg`） |
| 指令数量 | 指令短但条数多，大量栈搬运开销 | 单条指令语义丰富，总指令数更少，分支分发次数更低 |
| 连续行输出 | 需要逐列压栈或额外打包指令 | 直接分配连续寄存器区间 `[start_reg .. start_reg + count]`，一条 `ResultRow` 切片产出 |
| 状态观测性 | 需还原栈深才能看懂中间值 | 反汇编里直接看到 `r[3]`、`cursor=0`，与物理算子一一对应 |

在 `mini-sqlite` 中，VDBE 虚拟机的运行期状态完全扁平化地收拢在 `Vm` 内部，执行循环如下图所示：

[[DIAGRAM:vdbe_execution_loop]]

整个执行过程由四个核心组件协同完成：

1. **指令流与程序计数器（`program.ops` + `pc`）**：`CompiledProgram` 保存线性数组 `Vec<Opcode>`。虚拟机在 `Vm::step()` 中进入 `loop`，每次取出 `ops[pc]`，记录 `trace_pcs.push(pc)`，将 `pc` 自增 1，然后按指令变体分派执行。跳转类指令（`Init`、`Goto`、`Rewind`、`Next`、`IfZero` 等）只需直接修改 `self.pc = target`。
2. **寄存器文件（`RegisterFile`）**：保存标量中间值（常量、表达式求值结果、JOIN 匹配标志 `matched_reg`、LIMIT 计数器 `counter_reg`、索引键 `key_reg`、行号 `rid_reg` 以及最终输出的投影列切片）。
3. **游标表（`cursors: Vec<VmCursor>`）**：每一张被打开的基表或索引都占用一个整数槽位（`cursor: usize`），内部持有对应的 `TableBtreeCursor` 或 `IndexBtreeCursor`，并缓存当前行 `current` 与外连接空行标记 `null_row`。
4. **物化辅助引擎（`sorters`、`distinct_sets`、`agg_buffers`）**：流式算子（扫描、过滤、嵌套循环连接）无需缓冲；而需要打破流水线的阻塞型算子（`ORDER BY`、`DISTINCT`、`GROUP BY`/聚合）则通过整数槽位 ID（`sorter`、`set_id`、`buf_id`）操作虚拟机内的物化容器。

> **💡 SQLite 内核揭秘：为什么 `EXPLAIN` 必须与 `Vm::run()` 共享同一份 `CompiledProgram`？**  
> 在早期原型中，开发者很容易偷懒：写一套 `explain_plan()` 凭空拼出几行“伪字节码”给 `EXPLAIN` 看，而真正的查询走另一套递归求值器。这种“两张皮”架构是数据库工程的大忌——一旦优化器改动或某条路径漏掉了亲和性转换，`EXPLAIN` 展示的指令和实际执行路径就会彻底分叉，用户看到的执行计划变成谎言。  
> 在真实 SQLite 中，`EXPLAIN SELECT ...` 与 `SELECT ...` 走的是**完全相同的 `sqlite3Prepare()` 编译管线**，区别仅仅在于是否把生成的 `Vdbe` 指令数组直接作为结果行返回。在 `mini-sqlite` 中，`execute_explain` 与 `execute_physical_plan` 调用的是同一个 `compile_plan_to_bytecode(&plan, scope_count)`，从架构上杜绝了计划与执行不一致的可能。

---

## 14.3 核心数据结构设计：`Opcode`、`RegisterFile` 与 `CompiledProgram`

### 14.3.1 单一职责的 `enum Opcode`

在 `src/vdbe/opcode.rs` 中，我们没有为了炫技强行把指令数压缩到极小（那样只会把大量隐晦的标志位塞进单条指令的 `P1..P5` 参数里，降低 Rust 代码的可读性），也没有把整个 SQL 语句打包成一条巨型指令。每条 `Opcode` 都对应一个清晰、可验证的原子语义。

按职责划分，35 条指令可分为六大家族：

| 指令家族 | 代表指令 | 核心职责 |
| :--- | :--- | :--- |
| 生命周期与事务 | `Init`, `Transaction`, `Halt` | 程序入口跳转、事务边界声明、停机返回 `StepResult::Done` |
| 表游标操作 | `OpenReadTable`, `Rewind`, `Next`, `SeekRowid`, `NullRow`, `Close` | 打开 Table B+Tree、顺序扫描、$O(\log N)$ 主键定位、`LEFT JOIN` 空行填充 |
| 索引游标操作 | `OpenReadIndex`, `IdxRewind`, `IdxSeek`, `IdxNext`, `IdxKeyCol`, `IdxRowid` | 打开 Index B-Tree、前缀定位、中序遍历、提取索引列与回表 `rowid` |
| 寄存器与表达式 | `LoadConst`, `Copy`, `ApplyAffinity`, `EvalExpr` | 常量加载、寄存器拷贝、SQLite 类型亲和性转换、绑定表达式求值 |
| 控制流与边界 | `Goto`, `IfZero`, `IfNotZero`, `IfKeyPastUpper`, `IfKeyNotEq`, `LimitCheck` | 布尔分支跳转、索引范围扫描上界截断、等值连接键失配跳出、`LIMIT/OFFSET` 控制 |
| 物化与输出 | `SorterOpen/Insert/Sort/Next/Data`, `DistinctOpen/SkipIfSeen`, `AggBufOpen/Push/Eval/Next`, `ResultRow` | 排序、去重、分组聚合，以及将结果行挂起返回给调用方 |

以下是 `src/vdbe/opcode.rs` 中的完整指令定义与反汇编格式化代码：

```rust
// src/vdbe/opcode.rs
use std::fmt;

use crate::catalog::{SortOrder, TypeAffinity};
use crate::sql::binder::BoundExpr;
use crate::types::{PageId, Value};

#[derive(Debug, Clone)]
pub enum Opcode {
    Init { jump_to: usize },
    Halt,
    Transaction { write: bool },
    OpenReadTable { cursor: usize, root_page: PageId },
    OpenReadIndex { cursor: usize, root_page: PageId, orders: Vec<SortOrder> },
    Close { cursor: usize },
    Rewind { cursor: usize, jump_if_empty: usize },
    Next { cursor: usize, jump_to: usize },
    SeekRowid { cursor: usize, rowid_reg: usize, jump_if_missing: usize },
    IdxRewind { cursor: usize, jump_if_empty: usize },
    IdxSeek { cursor: usize, key_reg: usize, inclusive: bool, jump_if_missing: usize },
    IdxNext { cursor: usize, jump_to: usize },
    IdxKeyCol { cursor: usize, col_idx: usize, dest_reg: usize },
    IdxRowid { cursor: usize, dest_reg: usize },
    NullRow { cursor: usize },
    LoadConst { dest_reg: usize, value: Value },
    Copy { src_reg: usize, dest_reg: usize },
    ApplyAffinity { reg: usize, affinity: TypeAffinity },
    EvalExpr { expr: BoundExpr, scope_cursors: Vec<Option<usize>>, dest_reg: usize },
    IfZero { reg: usize, target: usize },
    IfNotZero { reg: usize, target: usize },
    IfKeyPastUpper { reg: usize, upper: Value, inclusive: bool, target: usize },
    IfKeyNotEq { reg: usize, key_reg: usize, target: usize },
    Goto { target: usize },
    SorterOpen { sorter: usize, orders: Vec<SortOrder> },
    SorterInsert { sorter: usize, key_start: usize, key_count: usize, val_start: usize, val_count: usize },
    SorterSort { sorter: usize, jump_if_empty: usize },
    SorterNext { sorter: usize, jump_to: usize },
    SorterData { sorter: usize, val_start: usize, val_count: usize },
    DistinctOpen { set_id: usize },
    DistinctSkipIfSeen { set_id: usize, start_reg: usize, count: usize, jump_if_dup: usize },
    LimitCheck { counter_reg: usize, offset: i64, limit: Option<i64>, jump_skip: usize, jump_halt: usize },
    AggBufOpen { buf_id: usize },
    AggBufPush { buf_id: usize, scope_cursors: Vec<Option<usize>> },
    AggBufEval {
        buf_id: usize,
        group_by: Vec<BoundExpr>,
        having: Option<BoundExpr>,
        projection: Vec<BoundExpr>,
        order_by: Vec<BoundExpr>,
        orders: Vec<SortOrder>,
    },
    AggBufNext { buf_id: usize, out_start: usize, count: usize, jump_if_done: usize },
    ResultRow { start_reg: usize, count: usize },
}
```

配套的 `Display` 与 `format_bytecode` 会把整段 `Vec<Opcode>` 渲染成带 4 位补零地址的清晰表格，直接服务于 `EXPLAIN` 命令和调试日志：

```rust
// src/vdbe/opcode.rs
impl fmt::Display for Opcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EvalExpr { dest_reg, .. } => write!(f, "EvalExpr -> r[{dest_reg}]"),
            Self::AggBufEval { buf_id, group_by, projection, order_by, .. } => write!(
                f,
                "AggBufEval buf={buf_id} groups={} proj={} order_keys={}",
                group_by.len(),
                projection.len(),
                order_by.len()
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

pub fn format_bytecode(program: &[Opcode]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(&mut out, "addr  opcode");
    let _ = writeln!(&mut out, "----  ------------------------------------------------------------");
    for (addr, op) in program.iter().enumerate() {
        let _ = writeln!(&mut out, "{addr:04}  {op}");
    }
    out
}
```

### 14.3.2 寄存器文件 `RegisterFile` 与 `CompiledProgram`

`RegisterFile`（`src/vdbe/registers.rs`）是虚拟机的高速工作区。编译器在编译期通过递增 `next_reg` 为每个中间变量和输出列分配固定寄存器编号，最终把总数记录在 `CompiledProgram::num_registers` 中，让 `Vm::new` 一次性预分配好容量，避免热循环中反复扩容：

```rust
// src/vdbe/registers.rs
use crate::types::Value;

#[derive(Debug, Clone)]
pub struct RegisterFile {
    regs: Vec<Value>,
}

impl RegisterFile {
    pub fn new(count: usize) -> Self {
        Self {
            regs: vec![Value::Null; count.max(8)],
        }
    }

    #[inline]
    pub fn get(&self, idx: usize) -> &Value {
        &self.regs[idx]
    }

    #[inline]
    pub fn set(&mut self, idx: usize, val: Value) {
        if idx >= self.regs.len() {
            self.regs.resize(idx + 1, Value::Null);
        }
        self.regs[idx] = val;
    }

    pub fn slice(&self, start: usize, len: usize) -> Vec<Value> {
        self.regs[start..start + len].to_vec()
    }
}
```

而 `CompiledProgram`（`src/vdbe/compiler.rs`）则是编译器向虚拟机交付的唯一产物，它同时携带输出列名 `columns`、线性指令数组 `ops` 、寄存器数量 `num_registers` 以及快照表 schema 映射 `table_schemas`：

```rust
/// Compiled VDBE program ready for `Vm::step()` / `Vm::run()` AND `EXPLAIN`.
#[derive(Debug, Clone)]
pub struct CompiledProgram {
    pub columns: Vec<String>,
    pub ops: Vec<Opcode>,
    pub num_registers: usize,
    /// Snapshot schema for each table root opened by this program, so physical
    /// short records can be interpreted safely without consulting another epoch.
    pub table_schemas: BTreeMap<PageId, TableMeta>,
}
```

---

## 14.4 字节码编译器：回调组合与跳转地址回填

将一棵递归的 `PhysicalPlan` 树“拍平”成线性的 `Vec<Opcode>` 数组，最优雅的模式之一是 **Continuation-passing（回调组合）代码生成**。

### 14.4.1 为什么“生产者 + `on_row` 回调”能完美生成嵌套循环？

思考一条带过滤条件的单表扫描：`Filter(TableScan(t), pred)`。在字节码层面，它应该长什么样？

```text
0002  OpenReadTable { cursor: 0, root_page: Page(2) }
0003  Rewind { cursor: 0, jump_if_empty: 0009 }
0004  EvalExpr -> r[1]                    // 计算 WHERE 谓词
0005  IfZero { reg: 1, target: 0008 }     // 不满足则跳过本次产出，直接去 Next
0006  EvalExpr -> r[2]                    // 计算 SELECT 投影列
0007  ResultRow { start_reg: 2, count: 1 }// 产出结果行
0008  Next { cursor: 0, jump_to: 0004 }   // 推进游标并跳回循环体起点
0009  Close { cursor: 0 }
```

注意这里的控制流结构：**内层算子（`TableScan`）负责“打开游标 -> 循环头 `Rewind` -> [循环体] -> 循环尾 `Next` -> `Close`”，而外层算子（`Filter`、`Project`、`SorterInsert`、`AggBufPush`）只需要把自己要做的事情塞进那个 `[循环体]` 里！**

因此，在 `src/vdbe/compiler.rs` 中，我们为 `Compiler` 定义了核心代码生成方法 `compile_row_producer(&mut self, plan: &PhysicalPlan, on_row: &dyn Fn(&mut Self))`。来看 `TableScan` 与 `Filter` 是如何像俄罗斯套娃一样组合的：

```rust
// src/vdbe/compiler.rs (节选)
PhysicalPlan::TableScan {
    scope_idx, table, ..
} => {
    let cur = self.alloc_cursor();
    self.scope_cursors[*scope_idx] = Some(cur);
    self.emit_open_read_table(cur, table);
    let rewind_addr = self.emit(Opcode::Rewind {
        cursor: cur,
        jump_if_empty: 0, // 占位：尚不知道 Close 的地址
    });
    let body_start = self.ops.len();
    on_row(self);         // 把上游算子的字节码直接发射在循环体内部！
    self.emit(Opcode::Next {
        cursor: cur,
        jump_to: body_start,
    });
    let close_addr = self.emit(Opcode::Close { cursor: cur });
    // 回填 Label Patching：空表时直接跳到 Close
    self.ops[rewind_addr] = Opcode::Rewind {
        cursor: cur,
        jump_if_empty: close_addr,
    };
}
PhysicalPlan::Filter { input, predicate } => {
    let pred_reg = self.alloc_reg();
    self.compile_row_producer(input, &|this| {
        let snap = this.scope_cursors.clone();
        this.emit(Opcode::EvalExpr {
            expr: predicate.clone(),
            scope_cursors: snap,
            dest_reg: pred_reg,
        });
        let skip_addr = this.emit(Opcode::IfZero {
            reg: pred_reg,
            target: 0, // 占位
        });
        on_row(this);
        let after = this.ops.len();
        // 回填：谓词为假或 NULL 时跳过 on_row，直接落到输入循环的 Next
        this.ops[skip_addr] = Opcode::IfZero {
            reg: pred_reg,
            target: after,
        };
    });
}
```

### 14.4.2 跳转标签回填（Label Patching）的两种场景

在单遍（Single-pass）代码生成中，**向后跳转**（如 `Next { jump_to: body_start }`）的目标地址已经确定，可以直接写入；而**向前跳转**（如空表跳过循环的 `Rewind.jump_if_empty`、过滤失败跳过的 `IfZero.target`、达到 `LIMIT` 上限提前停机的 `LimitCheck.jump_halt`）在发射指令时尚未生成目标代码。

我们采用经典的**占位 + 回填（Backpatching）**机制：
1. 局部向前跳转：先以 `0` 作为占位地址发射指令并记录指令索引 `addr`，等循环体或分支体生成完毕后拿到 `let after = self.ops.len();`，再把 `self.ops[addr]` 覆盖为真实目标地址。
2. 跨层提前终止（`LIMIT`）：流式查询中，`LimitCheck` 位于 `on_row` 回调最内层，它检查当前候选是否跳过或超额，并为最后有效结果登记 query 级 Halt 地址（而不是只跳出当前一次循环）。为此，`Compiler` 维护了一个 `limit_halt_patches: Vec<(usize, usize, i64, Option<i64>, usize)>` 列表，待 `compile_row_producer` 全部返回、确定了 `done_addr` 后，再统一批量回填所有 `LimitCheck` 的 `jump_halt`！

```rust
// src/vdbe/compiler.rs (流式 LIMIT 回填节选)
let done_addr = self.ops.len();
let patches = std::mem::take(&mut self.limit_halt_patches);
for (laddr, creg, off, lim, skip_to) in patches {
    self.ops[laddr] = Opcode::LimitCheck {
        counter_reg: creg,
        offset: off,
        limit: lim,
        jump_skip: skip_to,
        jump_halt: done_addr,
    };
}
```

---

## 14.5 真实执行引擎：`Vm` 结构体与 `Vm::step()` 主分发循环

编译完成后，我们得到一份不可变的 `CompiledProgram`。现在来看 `src/vdbe/vm.rs` 如何将它真正跑起来。

### 14.5.1 `Vm` 运行期状态与 `StepResult`

```rust
// src/vdbe/vm.rs
/// Incremental execution step returned by `Vm::step()`.
#[derive(Debug, Clone)]
pub enum StepResult {
    Row(Vec<Value>),
    Done,
}

enum VmCursor {
    Closed,
    Table {
        root_page: PageId,
        cursor: TableBtreeCursor,
        current: Option<(RowId, Vec<Value>)>,
        null_row: bool,
    },
    Index {
        cursor: IndexBtreeCursor,
        current: Option<(Vec<Value>, RowId)>,
    },
}

#[derive(Default)]
struct AggBuffer {
    captured: Vec<ScopeRows>,
    results: Vec<Vec<Value>>,
    cursor: usize,
}

pub struct Vm<'r, R: PageReader> {
    program: CompiledProgram,
    reader: &'r R,
    pc: usize,
    registers: RegisterFile,
    cursors: Vec<VmCursor>,
    sorters: Vec<Option<EphemeralSorter>>,
    distinct_sets: Vec<Vec<Vec<Value>>>,
    agg_buffers: Vec<AggBuffer>,
    /// LimitCheck can identify the final result before it is emitted.
    halt_after_result: Option<usize>,
    /// Execution trace of visited PCs (for bytecode trajectory verification & debugging).
    pub trace_pcs: Vec<usize>,
}
```

注意 `Vm<'r, R: PageReader>` 的生命周期参数 `'r` 与泛型约束 `R: PageReader`：
- 无论是只读的 MVCC 快照 `WalReadSnapshot`（独立 `SELECT`），还是包含未提交脏页叠加层的 `WriteTransaction`（显式事务内的 `SELECT`），只要实现了 `PageReader` trait，就能直接喂给 `Vm::new(program, reader)` 执行。
- `trace_pcs: Vec<usize>` 公开暴露给测试与诊断工具，记录每一次取指的真实 PC 轨迹。如果虚拟机在偷懒绕过字节码，`trace_pcs` 会立刻暴露破绽。

#### V4：快照 schema 与短 Record 的读取边界

在官方 SQLite 文件中，ADD COLUMN 不必重写已有 Record；因此同样一张表的物理字段数可能不同。编译器 `emit_open_read_table` 同时发射 OpenReadTable 与保存该快照的 TableMeta。VM 在 Rewind、Next、SeekRowid 成功时使用同一 `materialize_cursor_row`：nullable 尾部缺失字段补成 NULL，列数超界、required 字段缺失和错误 rowid 占位则返回 Corrupt。不能简单以 Vec.get 缺失即 NULL 作为完整性规则。

```rust
fn emit_open_read_table(&mut self, cursor: usize, table: &TableMeta) {
    self.table_schemas.insert(table.root_page, table.clone());
    self.emit(Opcode::OpenReadTable {
        cursor,
        root_page: table.root_page,
    });
}

fn materialize_cursor_row(
    program: &CompiledProgram,
    root_page: PageId,
    values: Vec<Value>,
) -> Result<Vec<Value>> {
    program
        .table_schemas
        .get(&root_page)
        .ok_or_else(|| Error::Execution(format!("missing schema for table root {root_page}")))?
        .materialize_row(values)
}
```

索引扫描和参数化索引 JOIN 最终都使用 SeekRowid 回表，因此无需引入另一个解释规则。WalReadSnapshot 保留旧表视图，程序携带来自同一个快照的 schema，不应在执行中读取另一个连接的新 schema。实际 ALTER 后的读取、回表、更新与快照隔离交叉验证见第 15 章。

### 14.5.2 逐段走查 `Vm::step()` 分发循环

`Vm::step()` 的设计哲学与 `sqlite3_step()` 完全一致：**在一个无限 `loop` 中持续取指执行，直到遇到 `Opcode::ResultRow`（立即挂起并返回 `Ok(StepResult::Row(...))`，通常 self.pc 已指向下一条指令；若本行达到 LIMIT 上限，则已被改为 Halt 的 PC，下次 step 不再遍历输入）或遇到 `Opcode::Halt`（返回 `Ok(StepResult::Done)`）**。

来看核心分发逻辑（`src/vdbe/vm.rs`）：

```rust
// src/vdbe/vm.rs (核心主循环节选)
pub fn step(&mut self) -> Result<StepResult> {
    loop {
        if self.pc >= self.program.ops.len() {
            return Ok(StepResult::Done);
        }
        self.trace_pcs.push(self.pc);
        let op = self.program.ops[self.pc].clone();
        self.pc += 1;

        match op {
            Opcode::Init { jump_to } => self.pc = jump_to,
            Opcode::Halt => return Ok(StepResult::Done),
            Opcode::Transaction { .. } => {}
            Opcode::OpenReadTable { cursor, root_page } => {
                self.ensure_cursor_slot(cursor);
                self.cursors[cursor] = VmCursor::Table {
                    root_page,
                    cursor: TableBtreeCursor::new(root_page),
                    current: None,
                    null_row: false,
                };
            }
            Opcode::Rewind {
                cursor,
                jump_if_empty,
            } => {
                let VmCursor::Table {
                    cursor: cur,
                    root_page,
                    current,
                    null_row,
                } = &mut self.cursors[cursor]
                else {
                    return Err(Error::Execution("Rewind on non-table cursor".into()));
                };
                *null_row = false;
                if cur.rewind(self.reader)? {
                    let (rid, vals) = cur.current_row(self.reader)?;
                    *current = Some((
                        rid,
                        materialize_cursor_row(&self.program, *root_page, vals)?,
                    ));
                } else {
                    *current = None;
                    self.pc = jump_if_empty;
                }
            }
            Opcode::Next { cursor, jump_to } => {
                let VmCursor::Table {
                    cursor: cur,
                    root_page,
                    current,
                    null_row,
                } = &mut self.cursors[cursor]
                else {
                    return Err(Error::Execution("Next on non-table cursor".into()));
                };
                *null_row = false;
                if cur.advance(self.reader)? {
                    let (rid, vals) = cur.current_row(self.reader)?;
                    *current = Some((
                        rid,
                        materialize_cursor_row(&self.program, *root_page, vals)?,
                    ));
                    self.pc = jump_to;
                } else {
                    *current = None;
                }
            }
            Opcode::SeekRowid {
                cursor,
                rowid_reg,
                jump_if_missing,
            } => {
                let key_val = self.registers.get(rowid_reg).clone();
                let VmCursor::Table {
                    root_page,
                    current,
                    null_row,
                    ..
                } = &mut self.cursors[cursor]
                else {
                    return Err(Error::Execution("SeekRowid on non-table cursor".into()));
                };
                *null_row = false;
                if let Value::Integer(raw_id) = key_val {
                    let rid = RowId(raw_id);
                    if let Some(vals) = seek_table_rowid(self.reader, *root_page, rid)? {
                        *current = Some((
                            rid,
                            materialize_cursor_row(&self.program, *root_page, vals)?,
                        ));
                    } else {
                        *current = None;
                        self.pc = jump_if_missing;
                    }
                } else {
                    *current = None;
                    self.pc = jump_if_missing;
                }
            }
            Opcode::EvalExpr { expr, scope_cursors, dest_reg } => {
                let sr = self.snapshot_scope_rows(&scope_cursors);
                let v = eval_expr(&expr, &sr)?;
                self.registers.set(dest_reg, v);
            }
            Opcode::IfZero { reg, target } => {
                if !to_truth(self.registers.get(reg)).is_true() {
                    self.pc = target;
                }
            }
            Opcode::ResultRow { start_reg, count } => {
                if let Some(target) = self.halt_after_result.take() {
                    self.pc = target;
                }
                return Ok(StepResult::Row(self.registers.slice(start_reg, count)));
            }
            // ... 其余索引、排序、去重、聚合指令见完整源码
        }
    }
}
```

这里有三个值得细品的工程细节：

1. **先递增 `pc`，再执行指令**：`self.pc += 1;` 发生在 `match op` 之前。这样做有两个好处：一是非跳转指令无需各自维护 `pc`；二是当 `ResultRow` 触发早退 `return Ok(StepResult::Row(...))` 时，`self.pc` 已经稳妥地指向了 `ResultRow` 之后的指令（通常是 `Next` 或 `Goto`）；如果该行恰好满足正 LIMIT 的最后一个输出额度，`halt_after_result` 会把 pc 改到停机目标。下一次调用 `vm.step()` 不会重复输出同一行，也无需继续读取候选。
2. **三值逻辑与 `IfZero`**：在 SQLite 中，条件判断需要正确处理 `NULL`（`TruthValue::Unknown`）。`IfZero` 并不是简单判断 `val == 0`，而是调用 `!to_truth(val).is_true()`——无论是 `False` 还是 `Unknown (NULL)`，都会触发跳转跳过该行，从而精确遵守 `WHERE NULL` 不返回行的 SQL 语义。
3. **`snapshot_scope_rows` 与 `null_row` 标志**：当 `EvalExpr` 需要读取当前各张表的列值时，`Vm` 会根据 `scope_cursors` 从游标表中提取 `(RowId, Vec<Value>)` 快照。一旦某个表游标被执行了 `Opcode::NullRow`（第 18 章 `LEFT JOIN` 未匹配时），`null_row: true` 会让 `snapshot_scope_rows` 为该表返回 `None`，表达式求值器随即将该表的所有列解析为 `Value::Null`。

最后，面向常规批量调用的 `Vm::run()` 与入口函数 `execute_physical_plan` 极其简洁：

```rust
// src/vdbe/vm.rs
pub fn run(&mut self) -> Result<QueryResult> {
    let mut rows = Vec::new();
    while let StepResult::Row(row) = self.step()? {
        rows.push(row);
    }
    Ok(QueryResult {
        columns: self.program.columns.clone(),
        rows,
    })
}

pub fn execute_physical_plan(
    reader: &impl PageReader,
    plan: &PhysicalPlan,
    scope_count: usize,
) -> Result<QueryResult> {
    let program = compile_plan_to_bytecode(plan, scope_count);
    let mut vm = Vm::new(program, reader);
    vm.run()
}
```

---

## 14.6 工程避坑与真实踩坑复盘：Rust 泛型闭包无限单态化递归

在编写 `src/vdbe/compiler.rs` 时，我们遭遇了一个非常典型、在 Rust 编译器设计领域高频出现的坑。如果你照着直觉写 `compile_row_producer`，几乎一定会撞上它。

### 14.6.1 错误示范：静态分发 `<F: Fn(&mut Self)>`

一开始，为了追求“零成本抽象”，我们顺手把 `compile_row_producer` 写成了泛型方法：

```rust
// ❌ 反例：会导致 rustc 触发无限单态化递归（E0275 / reached the recursion limit）
fn compile_row_producer<F: Fn(&mut Self)>(&mut self, plan: &PhysicalPlan, on_row: F) {
    match plan {
        PhysicalPlan::Filter { input, predicate } => {
            let pred_reg = self.alloc_reg();
            // 这里创建了一个捕获了 `on_row: F` 的新闭包类型 `Closure1<F>`！
            self.compile_row_producer(input, |this| {
                // ...
                on_row(this);
                // ...
            });
        }
        PhysicalPlan::NestedLoopJoin { left, right, on, .. } => {
            // 更糟糕：外层闭包捕获 `on_row: F`，内层闭包又捕获外层闭包，形成两层嵌套！
            self.compile_row_producer(left, |this| {
                this.compile_row_producer(right, |inner| {
                    on_row(inner);
                });
            });
        }
        // ...
    }
}
```

当你运行 `cargo check` 时，编译器会直接报错终止：

```text
error: reached the recursion limit while instantiating `Compiler::compile_row_producer::<{closure@src/vdbe/compiler.rs:591:46}>`
  --> src/vdbe/compiler.rs:591:17
   |
591| self.compile_row_producer(input, |this| {
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `compile_row_producer` defined here
   = note: the full type name has been written to '...long-type.txt'
```

### 14.6.2 根因剖析：为什么运行时有穷，编译期却无穷？

在运行时，`plan` 是一棵有限深度的树（比如 `Filter` 下面挂着 `TableScan`），递归最多展开两三层就会终止。但 **Rust 的泛型单态化（Monomorphization）发生在编译期**，它看不到运行时 `plan` 的具体深度！

每当 `compile_row_producer::<F>` 内部递归调用 `self.compile_row_producer(input, |this| { on_row(this); })` 时，这个新闭包捕获了类型为 `F` 的 `on_row`，因此它的具体匿名类型是 `Closure_Filter<F>`。rustc 为了生成机器码，必须为 `compile_row_producer::<Closure_Filter<F>>` 再实例化一份函数体；而在这个新函数体里，又会遇到 `Filter` 分支，于是又要实例化 `compile_row_producer::<Closure_Filter<Closure_Filter<F>>>`……

类型体积按指数级无限膨胀，直到撞穿 rustc 默认的 `recursion_limit = 128` 熔断！

### 14.6.3 正确解法：用 `&dyn Fn(&mut Self)` 切断类型递归

解决这个问题的钥匙只有一行签名改动——把泛型参数 `F` 替换为 trait object 引用 `&dyn Fn(&mut Self)`：

```rust
// ✅ 正解：src/vdbe/compiler.rs 第 410 行
fn compile_row_producer(&mut self, plan: &PhysicalPlan, on_row: &dyn Fn(&mut Self)) {
    match plan {
        PhysicalPlan::Filter { input, predicate } => {
            let pred_reg = self.alloc_reg();
            self.compile_row_producer(input, &|this| {
                // ...
                on_row(this);
                // ...
            });
        }
        // ...
    }
}
```

> **🦀 Rust 惯用法与避坑：何时该主动放弃单态化、拥抱 `&dyn Fn`？**  
> 当一个递归函数需要在递归调用中**构造包装了原闭包的新闭包**（常见于 CPS 编译器、中间件组合器、解析器组合子）时，静态泛型 `<F: Fn(...)>` 必然引发无限类型递归。此时应立即改用 `&dyn Fn(...)`：
> 1. 所有递归层共享**同一份单态化代码**，彻底消除编译期递归爆炸，显著减小二进制体积；
> 2. 注意这里用的是栈上借用 `&|this| { ... }` 配合 `&dyn Fn`，**完全不需要 `Box::new` 堆分配**！
> 3. 动态分发只发生在**编译期生成字节码**的那几十微秒里，绝对不会进入 `Vm::step()` 的数据行热循环，对查询执行性能的影响为零。

另一个值得警惕的避坑点是 `Opcode::SorterSort` 中的状态重置与 `Opcode::SorterNext` 的配合。在 `src/vdbe/vm.rs` 中，排序器执行 `SorterSort` 后如果非空，不能直接把第一行消费掉导致后续 `SorterData` 漏读第一行；而是必须通过 `has_more()` 检测剩余行数、由 `SorterData` 顺序弹出，确保排序后的第一行与最后一行都能精确送达 `ResultRow`。

---

## 14.7 与系统其余模块的集成：`EXPLAIN` 与事务执行路径

在 `src/database.rs` 中，执行查询与 EXPLAIN 都采用调用者会话对应的 Catalog：

1. 活动事务中的 SELECT 以 `&handle.tx` 作为 PageReader，使用该事务的 Catalog，未提交的修改对本会话可见；活动事务的 EXPLAIN 也使用同一 Catalog。
2. 自动提交 SELECT 和 EXPLAIN 则先经 `begin_read_snapshot()` 取得只读快照，并从该快照加载 Catalog。这不是无条件为活动事务另开 WAL 快照。
3. SELECT 经 Planner 与查询字节码编译器。INSERT/UPDATE/DELETE 的 EXPLAIN 经独立的 DML 编译器，只显示程序而不执行写操作。

下面是完整引擎的实际自动提交 EXPLAIN 入口及公共编译函数（省略模块导入）：

```rust
// Database impl 内的方法
fn execute_explain(&self, inner: &Statement) -> Result<QueryResult> {
    let snap = self.begin_read_snapshot()?;
    let catalog = Catalog::load(&snap)?;
    explain_with_catalog(&catalog, inner)
}

// 模块中的公共编译入口
fn explain_with_catalog(catalog: &Catalog, inner: &Statement) -> Result<QueryResult> {
    let combined = match inner {
        Statement::Select(sel) => {
            let bound = bind_select(catalog, sel)?;
            let plan = build_physical_plan(catalog, &bound);
            let plan_text = explain_plan(&plan, 0);
            let compiled = compile_plan_to_bytecode(&plan, bound.tables.len());
            format!(
                "-- Physical Plan --\n{plan_text}\n-- VDBE Bytecode --\n{}",
                format_bytecode(&compiled.ops)
            )
        }
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            format!(
                "-- DML Bytecode --\n{}",
                compile_dml(catalog, inner)?.explain()
            )
        }
        _ => {
            return Err(Error::Execution(
                "EXPLAIN supports SELECT, INSERT, UPDATE, DELETE".into(),
            ));
        }
    };
    Ok(QueryResult {
        columns: vec!["plan".into()],
        rows: combined
            .lines()
            .map(|line| vec![Value::Text(line.to_string())])
            .collect(),
    })
}
```

这两条路径都编译同样的 SELECT 字节码；活动会话分支直接调用 `explain_with_catalog(&handle.tx.catalog, inner)`。可在完整 CLI 观察未提交的表：

```sql
BEGIN;
CREATE TABLE t(x);
EXPLAIN SELECT x FROM t;
ROLLBACK;
```

本版会返回 TableScan 计划及真实字节码；换作 `EXPLAIN INSERT INTO t VALUES(1)` 则返回 DML 指令。这里返回 EXPLAIN 的结果而不是 ROLLBACK 的空结果，来自 v8 对 `Database::execute` / `Connection::execute` 的修订：多语句调用返回最后一个带列元数据的结果表（即使零行），其后无结果的 COMMIT/ROLLBACK 不覆盖它。第 15 章再观察写侧流程。

---

## 14.8 测试验证与 sqlite3 互测

为了证明我们的 VDBE 不是“纸面反汇编”，而是真正驱动每条查询的字节码引擎，我们在 `tests/vdbe_execution.rs` 中编写了端到端测试：先检查 `EXPLAIN` 输出的计划与字节码，再手动实例化 `Vm::new(program, &snap)`，用 `while let StepResult::Row(r) = vm.step()?` 逐行拉取结果，并断言 `vm.trace_pcs` 的真实执行轨迹。

```rust
// tests/vdbe_execution.rs (节选)
#[test]
fn vdbe_vm_step_executes_real_bytecode_and_matches_explain() {
    let db = Database::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER);
         INSERT INTO users VALUES(1, 'Alice'), (2, 'Bob'), (3, 'Carol');
         INSERT INTO orders VALUES(10, 1, 50), (11, 1, 70), (12, 2, 120);
         CREATE INDEX idx_orders_uid ON orders(user_id);",
    )
    .unwrap();

    // 1. 验证 EXPLAIN 选择了 IndexNestedLoopJoin 并生成真实的 IdxSeek + SeekRowid 字节码
    let join_sql =
        "SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id ORDER BY u.id ASC, o.id ASC;";
    let explain = db
        .execute(&format!("EXPLAIN {join_sql}"))
        .unwrap()
        .to_sqlite_list();
    assert!(explain.contains("IndexNestedLoopJoin"));
    assert!(explain.contains("IdxSeek"));

    // 2. 逐行驱动 Vm::step() 并检查真实 PC 执行轨迹 trace_pcs！
    let snap = db.begin_read_snapshot().unwrap();
    let cat = Catalog::load(&snap).unwrap();
    let Statement::Select(sel) = parse_one_statement(join_sql).unwrap() else {
        unreachable!();
    };
    let bound = bind_select(&cat, &sel).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(program, &snap);

    let mut rows = Vec::new();
    while let StepResult::Row(r) = vm.step().unwrap() {
        rows.push(
            r.iter()
                .map(|v| v.format_sqlite_text())
                .collect::<Vec<_>>()
                .join("|"),
        );
    }
    assert_eq!(rows, vec!["Alice|50", "Alice|70", "Bob|120", "Carol|NULL"]);
    assert!(vm.trace_pcs.len() > 20);
    assert_eq!(vm.trace_pcs[0], 0, "VM must start at Init (pc = 0)");
}
```

> **🔬 动手与 sqlite3 互测：对比官方 `EXPLAIN` 与 `mini-sqlite` 的字节码**  
> 在终端运行以下命令，观察官方 `sqlite3` 为同一条 `LEFT JOIN` 查询生成的 VDBE 字节码：
> ```bash
> sqlite3 :memory: "
>   CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
>   CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER);
>   CREATE INDEX idx_orders_uid ON orders(user_id);
>   EXPLAIN SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id ORDER BY u.id, o.id;
> "
> ```
>
> 在 `ch24` 的学习副本或 main 中运行对应的真实 `EXPLAIN`，而不是期待 Rust 测试自己打印指令：
>
> ```bash
> lab=$(mktemp -d)
> db="$lab/join.db"
> cargo run --offline --locked -q -- "$db" "
>   CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
>   CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER);
>   CREATE INDEX idx_orders_uid ON orders(user_id);
>   EXPLAIN SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id ORDER BY u.id, o.id;
> "
> cargo test --offline --locked --test vdbe_execution -- --nocapture
> ```
>
> 本机实际计划为 IndexNestedLoopJoin (Left) right=orders using index=idx_orders_uid。Rust 代码的指令含 Init、Rewind、IdxSeek、SeekRowid、NullRow、SorterInsert、SorterSort、ResultRow 和 Halt。SQLite 的 opcode 粒度和优化路径不同；两者不应逐条对应。测试独立验证真实 VM 轨迹与 JOIN 结果，而 `EXPLAIN` 命令用于直接观察编译结果。

### V8/V9：LIMIT 0 的特殊编译与正 LIMIT 的输出边界

LIMIT/OFFSET 中支持有符号整数直接量；负 LIMIT 表示不限额，负 OFFSET 按 0 处理。零 LIMIT 必须经过 Binder 完成名称和表达式验证，但不应打开游标、读取记录或求值聚合，仅保留列元数据。完整引擎编译器在正式生成输入程序前增加了这一短路：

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

以含有若干行的表 t 为例，`EXPLAIN SELECT x FROM t LIMIT 0` 实际 VDBE 指令只有：

```text
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  Halt
```

正 LIMIT 的流式执行也在 V9 改进。对三行的数据表，`EXPLAIN SELECT x FROM t LIMIT 2` 的主循环实际为：

```text
0005  LimitCheck { counter_reg: 2, offset: 0, limit: Some(2), jump_skip: 8, jump_halt: 10 }
0006  EvalExpr -> r[1]
0007  ResultRow { start_reg: 1, count: 1 }
0008  Next { cursor: 0, jump_to: 5 }
0010  Halt
```

非 DISTINCT 流式查询中，LimitCheck 先于投影，OFFSET 可跳过已满足 WHERE 但落在偏移范围内的候选行的投影计算。DISTINCT 需要先得到投影并去重，之后才能计入 OFFSET/LIMIT；ORDER BY 和聚合仍一般在输入物化之后分页。新的 VM 实际通过以下两个分支在最后一个有效结果处更新 PC：

```rust
// src/vdbe/vm.rs （match 的实际分支节选）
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

旧版本第 N 行产出后仍可能 Next 到另一个候选，并求值其投影或过滤谓词。V9 的 halt_after_result 记录查询末尾地址；最后一个合法 ResultRow 读出连续结果寄存器的同时把 PC 改为 Halt，下次调用 step 不再触碰额外候选。此处没有新增 opcode。

第十轮审查曾复现：

```sql
CREATE TABLE t(x);
INSERT INTO t VALUES(X'41'),(X'FF');
SELECT x||'' AS text FROM t LIMIT 1;
```

SQLite 3.55.0 返回 A，旧版因计算第二行的非 UTF-8 拼接错误退出。V9 已与官方结果一致，换成先插入 X'FF' 再插入 X'41' 并加 LIMIT 1 OFFSET 1 也返回 A。非法 UTF-8 本身仍属于执行表达式的拒绝边界，不应把修复说成支持任意 TEXT 字节。新增 `tests/v9_execution.rs` 还覆盖极端带符号限制、独立 LEFT JOIN 分支、DISTINCT 计数与排序分页；`tests/v8_limit_zero.rs` 保留零限制回归。

HAVING 聚合的原反例也获得了执行修复：组内真实聚合调用在 HAVING 前完成；对可从明确分组键判定的谓词先拒绝无关组（见第 19 章）。不声称与 SQLite 的所有优化器求值顺序完全一样；例如正排序聚合仍可能先计算最终不输出的组。


---

## 14.9 本章小结

本章完成了数据库执行层的核心抽象——VDBE 寄存器字节码虚拟机：

1. **统一编译产物**：`CompiledProgram` 将 `EXPLAIN` 反汇编展示与 `Vm::run()` 实际执行彻底绑定为同一份指令流，消除了“计划与执行两张皮”的隐患。
2. **可挂起的逐行执行**：`Vm::step()` 借助显式 `pc`、`RegisterFile` 和 `Vec<VmCursor>` 实现了与 `sqlite3_step()` 相似的拉取式（Pull-based）增量产出；零 LIMIT 在编译期结束；正 LIMIT 流式路径在最后有效 ResultRow 后直接指向 Halt，并可在无 DISTINCT 时先处理 OFFSET；排序和聚合仍可能先物化输入。
3. **CPS 编译器与 Rust 类型工程**：通过 `compile_row_producer(&mut self, plan, &dyn Fn(&mut Self))` 配合跳转地址回填，将任意深度的物理算子树平铺为紧凑的线性字节码，同时以零堆分配的方式规避了 Rust 泛型闭包无限单态化递归。

有了可执行查询引擎的骨架之后，下一章我们将把目光转向**数据变更（DDL/DML）**：看 `CREATE TABLE`、`DROP TABLE`、`INSERT`、`UPDATE`、`DELETE` 如何在 B-Tree 与事务守卫之上安全落地，以及如何彻底驯服数据库历史上著名的“万圣节问题（Halloween Problem）”。

---

## 14.10 动手练习与思考题

1. **指令细化练习**：当前 `Opcode::EvalExpr` 在单条指令内递归求值整棵 `BoundExpr`。尝试为简单的列读取与算术加法新增 `Opcode::Column { cursor, col_idx, dest_reg }` 和 `Opcode::Add { lhs_reg, rhs_reg, dest_reg }`，观察 `EXPLAIN` 输出的变化，并思考粒度过粗与过细各自的权衡。
2. **调试器扩展**：利用 `Vm::trace_pcs`，为 `Vm` 实现一个 `debug_trace(&self) -> String` 方法，将每次执行的 `(step_no, pc, opcode)` 打印出来。对三行表执行 LIMIT 2 并追踪 PC，验证输出第 2 行后下次 step 直接取 Halt，而非 Next 或 EvalExpr；对比旧版，并用非法 UTF-8 尾行、OFFSET、DISTINCT、有过滤的查询验证新控制流。
3. **思考题（寄存器生命周期复用）**：目前 `Compiler::alloc_reg()` 只增不减（类似 SSA 虚拟寄存器分配）。如果一个复杂查询包含 20 层嵌套 `Filter`，会分配 20 个 `pred_reg`。请思考：在什么情况下可以安全复用同一个临时寄存器？为什么 `matched_reg`（JOIN 匹配标志）和 `counter_reg`（LIMIT 计数器）在循环内绝对不能被其他表达式覆盖？
4. **思考题（错误中断与资源清理）**：如果 `Vm::step()` 在执行到第 50 行时，因为某条记录底层磁盘页损坏而返回 `Err(Error::Corrupt(...))`，此时 `Vm` 中已经打开的 `cursors` 和 `sorters` 会发生资源泄漏吗？请结合 Rust 的所有权与 `Drop` 机制给出分析。

### 模式字符与实际数据

在 `ch14` 中，`sql_like_match` 先判断模式中的 `%`。即使数据恰好也以百分号开头，这一步也要留下可回溯的位置，否则 `'%abc' LIKE '%'` 会错误返回假。把这个表达式放进带 NOT 的 DELETE 就会误删记录。

`sql_text_bytes` 会直接使用 BLOB 字节。把 `X'4142'` 与 `'c'` 拼接时先得到字节 `41 42 63`，再把它们解释成 UTF-8。CLI 显示的引号和十六进制前缀不会进入列值。拼接结果或 LIKE 需要的字节前缀不能解码为 UTF-8 时，本子集会明确拒绝。

<!-- measured:14 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
SELECT '%abc' LIKE '%' AS matched, X'4142'||'c' AS value;
```

```text
matched|value
1|ABc
```

<!-- end:14 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch14`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch14
cargo test --offline --locked --test chapter_14
cargo test --offline --locked
```

下面是 `ch14` 中的 `tests/chapter_14.rs` 全文。

```rust
use mini_sqlite::{
    types::Value,
    vdbe::{Opcode, register_vm::run_register_program},
};
#[test]
fn execute_bytecode() {
    let code = [
        Opcode::LoadConst {
            dest_reg: 0,
            value: Value::Integer(42),
        },
        Opcode::Copy {
            src_reg: 0,
            dest_reg: 1,
        },
        Opcode::ResultRow {
            start_reg: 1,
            count: 1,
        },
        Opcode::Halt,
    ];
    let (rows, trace) = run_register_program(&code, 2).unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(42)]]);
    assert_eq!(trace, vec![0, 1, 2, 3]);
}

#[test]
fn arithmetic_extremes_match_sqlite() {
    use mini_sqlite::sql::{ast::BinaryOp, binder::BoundExpr};
    use mini_sqlite::vdbe::expr_eval::eval_expr;
    let eval = |op, left, right| {
        eval_expr(
            &BoundExpr::Binary {
                left: Box::new(BoundExpr::Literal(left)),
                op,
                right: Box::new(BoundExpr::Literal(right)),
            },
            &vec![],
        )
        .unwrap()
    };
    let n = Value::Integer(i64::MIN);
    let m = Value::Integer(-1);
    assert!(
        matches!(eval(BinaryOp::Div,n.clone(),m.clone()),Value::Real(x) if x==9223372036854775808.0)
    );
    assert_eq!(eval(BinaryOp::Mod, n, m), Value::Integer(0));
    assert!(
        matches!(eval(BinaryOp::Mod,Value::Real(5.5),Value::Integer(2)),Value::Real(x) if x==1.0)
    );
}

#[test]
fn wildcard_is_still_a_wildcard_when_data_starts_with_percent() {
    use mini_sqlite::sql::{ast::BinaryOp, binder::BoundExpr};
    use mini_sqlite::vdbe::expr_eval::eval_expr;
    let expression = BoundExpr::Binary {
        left: Box::new(BoundExpr::Literal(Value::Text("%abc".into()))),
        op: BinaryOp::Like,
        right: Box::new(BoundExpr::Literal(Value::Text("%".into()))),
    };
    assert_eq!(eval_expr(&expression, &vec![]).unwrap(), Value::Integer(1));
}

#[test]
fn numeric_literal_evaluation_preserves_real_sign_bit() {
    use mini_sqlite::{sql::binder::BoundExpr, vdbe::expr_eval::eval_expr};
    let v = eval_expr(&BoundExpr::Literal(Value::from_f64(-0.0)), &vec![]).unwrap();
    assert!(v.bit_identical(&Value::Real(-0.0)));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
