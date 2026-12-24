# V4 逐章重建：源码与测试验收清单

每个版本从独立临时克隆检出；确保工作区干净，运行 `cargo fmt --all -- --check` 和 `cargo test --offline --locked`。
按阶段增量构建，并保留原先的标签与历史；这些是重建的新教程版本，而非对原开发历史的更名。

| 章节版本 | 提交 | 相邻版本 Rust 源码差异 (+/-行；文件数) | 阶段全部测试数 | 结果 |
|---|---|---:|---:|---|
| `v4-ch01-hex-repl` | `77fbe9a2c1e0` | +87/−0；4 | 1 | 通过 |
| `v4-ch02-header-types` | `29bbee5c49f1` | +677/−28；10 | 3 | 通过 |
| `v4-ch03-pager-storage` | `5f1a2a764b09` | +832/−0；7 | 6 | 通过 |
| `v4-ch04-varint-record` | `075ea98bcb3a` | +534/−0；5 | 9 | 通过 |
| `v4-ch05-slotted-page` | `8dcbb1b68aaf` | +374/−0；3 | 11 | 通过 |
| `v4-ch06-overflow-page` | `59edf262cf22` | +158/−0；3 | 12 | 通过 |
| `v4-ch07-table-btree-read` | `cd4029adf6ab` | +830/−0；7 | 16 | 通过 |
| `v4-ch08-sqlite-schema` | `4d14d759ad0e` | +864/−0；7 | 20 | 通过 |
| `v4-ch09-btree-insert` | `fab63b9b0269` | +729/−4；7 | 22 | 通过 |
| `v4-ch10-btree-delete-freelist` | `12121a089eb4` | +690/−1；4 | 25 | 通过 |
| `v4-ch11-lexer` | `a65330931bb1` | +711/−0；4 | 27 | 通过 |
| `v4-ch12-pratt-parser` | `657a23f82219` | +1134/−336；5 | 30 | 通过 |
| `v4-ch13-binder-3vl` | `8c99e4d239b2` | +1045/−2；7 | 32 | 通过 |
| `v4-ch14-vdbe-vm` | `b9ff6b7f7e49` | +611/−0；7 | 34 | 通过 |
| `v4-ch15-crud-compiler` | `7f82cc77f4ed` | +172/−0；3 | 36 | 通过 |
| `v4-ch16-index-btree` | `13a11a04e906` | +1270/−0；3 | 39 | 通过 |
| `v4-ch17-planner-explain` | `3f08458913dd` | +1559/−0；10 | 41 | 通过 |
| `v4-ch18-joins` | `13731eb59bf1` | +221/−2；2 | 42 | 通过 |
| `v4-ch19-sort-aggregate` | `a49801637b26` | +897/−70；7 | 44 | 通过 |
| `v4-ch20-statement-tx` | `09615597bb99` | +213/−0；4 | 45 | 通过 |
| `v4-ch21-rollback-journal` | `2f7b8b98045f` | +321/−0；3 | 47 | 通过 |
| `v4-ch22-wal-format` | `b4037cb13308` | +145/−0；4 | 48 | 通过 |
| `v4-ch23-mvcc-snapshot` | `8b19d8bb495a` | +1079/−3；9 | 51 | 通过 |
| `v4-ch24-final` | `37ad154259fd` | +6883/−125；33 | 182 | 通过 |

## 使用方式与边界

- 每个版本可在干净的 Git 检出目录运行 cargo test --offline --locked --test chapter_NN（NN 带前导零）。累计完整测试与格式检查亦全部通过。第24章累计182项：主线144项，24章独立章节实验共38个测试函数。
- Ch1 为独立的原始页十六进制工具；Ch2 接入正式头部与 PageId；Ch3 加入故障存储实验；Ch6/7 先实现只读溢出链与 B-Tree 读取，Ch7 已验证最大 rowid 时的随机正数探测不碰撞（另有确定性碰撞、耗尽预算单测）；Ch9 引入写入、分裂和分配，Ch10 接入删除、收缩与回收。
- Ch8 保留受限 Catalog 引导语法并纠正按名字猜 UNIQUE，同时使用新 TableMeta 完整化短 Record：官方 SQLite 添加 nullable 列且未重写旧行时，物理字段少于逻辑列数，以合法 NULL 补齐，拒绝非法额外字段。Ch11 真实 Lexer 区分 quoted identifier、reserved keyword 与普通 identifier；Ch12 引入正式 AST/Parser 并替换引导语法为共用 DDL 解析，验证重复主键与裸关键字拒绝、正确引用关键字接受。
- Ch14 延续真实 Opcode/RegisterFile 的受控子集解释器；Ch15 的表树写入微程序新增实际的 project_update 实现：物理短行先完整化、重复目标只应用最后一次 RHS、所有有效 RHS 读取原始行并检查亲和性和非空约束，再执行真实表树写入。它是无索引/事务的教学子集，完整 SQL DML VM 在 Ch24 集成。
- Ch16 验证真实索引内部提升键；Ch17 接入真实计划与查询编译器，CompiledProgram 携带快照 schema，真实 VM 验证老短行的 NULL 补全；未来排序/聚合操作码在此阶段明确不支持；Ch18 加入实际 JOIN 编译逻辑；Ch19 加入实际 sorter.rs、aggregate.rs、VM 分组及编译实现，验证 GROUP BY 1 和 SUM 溢出。
- Ch20–21 加入语句级事务、回滚日志及不完整 HOT Journal 破坏测试：恢复必须报错而不修改主库与日志。Ch22 展示本项目内部 WAL 字节编码（不是 SQLite 官方 WAL 格式）；Ch23 接入 WAL 引擎，验证完整损坏帧不得静默截断、恢复扫描后冷读位损坏亦不得写回或截断。Ch24 集成最终 V4 Database、Connection、完整 DML VM、事务和 REPL，真实 WAL 读者隔离实验以 close_for_handoff() 成功结果交接给官方 SQLite，核对完整性与行值。
- 早期版本只承诺对应教学实验和已学功能；书中明确属于最终整库的实验使用 Ch24，不声称全部 SQL 能在更早章节运行。
- Ch24 正式引擎文件与144项主线测试均与冻结主线一致；仅新增3份教学源码、两个教学模块导出列表以及24章累计实验。所有旧 V1/V2/V3 标签逐条核对 hash 无变化。

