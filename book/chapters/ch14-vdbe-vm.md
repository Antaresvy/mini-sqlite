# 第 14 章：VDBE 寄存器字节码虚拟机与指令集设计

## 14.1 为什么编译成字节码而不是直接解释 AST？

SQLite 的真正心脏是它的 **Virtual Database Engine (VDBE)**——一台基于寄存器的字节码虚拟机。相比直接递归解释 AST：
- **可挂起、易观测**：每一条 `Opcode` 扁平排列在数组中，`EXPLAIN SELECT ...` 能让开发者一眼看清数据库究竟打算打开哪棵树、走索引还是全表扫描、是否启动临时排序器。
- **职责解耦**：存储游标、寄存器组、排序器（`EphemeralSorter`）与聚合累加器（`Accumulator`）各自正交演进。

## 14.2 单一职责的 `enum Opcode`

我们不人为强行限制“只有 35 条指令”（那只会把大量复杂语义藏进单条晦涩指令里）。在 `src/vdbe/opcode.rs` 中，每条指令都表达清晰原子操作：`Init`, `Transaction`, `OpenRead`, `OpenWrite`, `Rewind`, `Next`, `SeekRowid`, `SeekGE`, `IdxSeek`, `IdxRowid`, `NullRow`, `Rowid`, `Column`, `LoadConst`, `Copy`, `MakeRecord`, `Insert`, `Delete`, `ResultRow`, `Goto`, `IfZero`, `IfNull`, `SorterOpen`, `SorterInsert`, `SorterSort`, `SorterNext`, `AggStep`, `AggFinal`, `Halt`。

```rust
pub fn format_bytecode(program: &[Opcode]) -> String {
    // 产出类似 SQLite EXPLAIN 的地址 + 指令表格
    // 0000  Init { jump_to: 9 }
    // 0001  Transaction { write: false }
    // 0002  OpenRead { cursor: 0, root_page: Page(2) }
    // ...
}
```

本章还实现了 `RegisterFile` 与跳转标签回填（Label Patching）——先发射 `Init { jump_to: 0 }`，等整段程序生成完毕再回填 `Halt` 地址。对应 Git Tag：`ch14-vdbe-vm`。
