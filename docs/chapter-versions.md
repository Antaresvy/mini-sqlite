# V2 逐章重建：源码与测试验收清单

每个版本从独立临时克隆检出；确保工作区干净，运行 `cargo fmt --all -- --check` 和 `cargo test --offline --locked`。
按阶段增量构建，并保留原先的标签与历史；这些是重建的新教程版本，而非对原开发历史的更名。

| 章节版本 | 提交 | 相邻版本 Rust 源码及实验增量 (+/-行；文件数) | 阶段全部测试数 | 结果 |
|---|---|---:|---:|---|
| `v2-ch01-hex-repl` | `95867a17f31d` | +87/−0；4 | 1 | 通过 |
| `v2-ch02-header-types` | `8b612805b3cf` | +677/−28；10 | 3 | 通过 |
| `v2-ch03-pager-storage` | `6c2e9c1d999e` | +800/−0；6 | 5 | 通过 |
| `v2-ch04-varint-record` | `feedca793d4e` | +534/−0；5 | 8 | 通过 |
| `v2-ch05-slotted-page` | `773383db45df` | +374/−0；3 | 10 | 通过 |
| `v2-ch06-overflow-page` | `2539ffee3554` | +158/−0；3 | 11 | 通过 |
| `v2-ch07-table-btree-read` | `f146a88046cd` | +750/−0；7 | 13 | 通过 |
| `v2-ch08-sqlite-schema` | `480454dc12d0` | +800/−0；7 | 15 | 通过 |
| `v2-ch09-btree-insert` | `65a1bc5f3c0a` | +729/−4；7 | 17 | 通过 |
| `v2-ch10-btree-delete-freelist` | `8164a74b028a` | +690/−1；4 | 20 | 通过 |
| `v2-ch11-lexer` | `94ac768e2792` | +498/−0；4 | 21 | 通过 |
| `v2-ch12-pratt-parser` | `0dc1a7a7b59f` | +842/−0；4 | 22 | 通过 |
| `v2-ch13-binder-3vl` | `5038a1e2c613` | +849/−2；7 | 24 | 通过 |
| `v2-ch14-vdbe-vm` | `4f725d7a87f6` | +564/−0；7 | 25 | 通过 |
| `v2-ch15-crud-compiler` | `afbfe66a3b67` | +98/−0；3 | 26 | 通过 |
| `v2-ch16-index-btree` | `f9d60de0e8a5` | +1061/−0；3 | 28 | 通过 |
| `v2-ch17-planner-explain` | `c3550c9bcef9` | +2289/−0；12 | 29 | 通过 |
| `v2-ch18-joins` | `8e376ea6b601` | +224/−2；2 | 30 | 通过 |
| `v2-ch19-sort-aggregate` | `a58920c412cb` | +33/−20；4 | 31 | 通过 |
| `v2-ch20-statement-tx` | `04edede7defb` | +213/−0；4 | 32 | 通过 |
| `v2-ch21-rollback-journal` | `860d2cd5e91c` | +189/−0；3 | 33 | 通过 |
| `v2-ch22-wal-format` | `d8cd93ad1405` | +145/−0；4 | 34 | 通过 |
| `v2-ch23-mvcc-snapshot` | `88ae98e044cf` | +762/−3；9 | 35 | 通过 |
| `v2-ch24-final` | `c4e1a39de48d` | +3658/−124；22 | 89 | 通过 |

## 使用方式与边界

- 每个版本的独立实验：`git switch --detach v2-chNN-名称`，运行 `cargo test --offline --locked --test chapter_NN`（NN 带前导零）。
- Ch1 为独立的原始页十六进制工具；Ch2 接入正式头部与 PageId；Ch6/7 为实际只读溢出链和 B-Tree 读取，Ch9 引入写入分配与分裂，Ch10 接入删除、收缩、回收。
- Ch14 是同一 Opcode/RegisterFile 的受控子集解释器；Ch15 用显式行值构造表树写入微程序，暂不承诺 SQL 字符串编译、索引维护、事务回滚。Ch17 接入真实编译器和执行器，JOIN 的编译实现留到 Ch18；排序、去重、聚合执行代码是 Ch17 所需的共享基础设施，但 Ch19 才启用这些计划。
- Ch24 完整集成经整改的 Database、Connection、DML VM、事务和 REPL。此前旧历史与最终主线均未重写。早期独立章节只承诺本章实验及当章已有功能，不支持书中标为最终版的其他整库实验。
- 第24章除正式引擎文件外，保留 Ch1、Ch14、Ch15 教学实现作为额外模块，以及24个累计章节实验和 storage_walkthrough 独立实验；现有正式 Rust 源码除两个模块导出列表外均与接手后主线一致。
