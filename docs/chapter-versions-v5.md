# v5 逐章验收清单

运行 `python3 book/verify_chapter_versions.py --edition v5`。脚本使用独立临时克隆，依次检出 24 个不同提交，检查提交的祖先关系与源码增量。每个阶段都执行本章测试、格式检查、严格 Clippy 和全量离线锁定测试。下表没有重复计入本章单独运行的用例。

| 章节标签 | 提交 | 全量通过 |
|---|---|---:|
| `v5-ch01-hex-repl` | `7120dd158475` | 1 |
| `v5-ch02-header-types` | `0520b5a554e6` | 4 |
| `v5-ch03-pager-storage` | `6113d856bcbf` | 7 |
| `v5-ch04-varint-record` | `6b9e79bc464d` | 10 |
| `v5-ch05-slotted-page` | `c24c62a9061c` | 12 |
| `v5-ch06-overflow-page` | `a9a5d1e32ee1` | 13 |
| `v5-ch07-table-btree-read` | `cd8b62729bbb` | 17 |
| `v5-ch08-sqlite-schema` | `6479e5520cc0` | 21 |
| `v5-ch09-btree-insert` | `b2da4a48f0c5` | 23 |
| `v5-ch10-btree-delete-freelist` | `912139cb4133` | 26 |
| `v5-ch11-lexer` | `08d4544d212c` | 28 |
| `v5-ch12-pratt-parser` | `7bdd7eed1bac` | 32 |
| `v5-ch13-binder-3vl` | `7f09d4ef465a` | 34 |
| `v5-ch14-vdbe-vm` | `04d0fc5a3871` | 36 |
| `v5-ch15-crud-compiler` | `1d90ea9a80ba` | 38 |
| `v5-ch16-index-btree` | `c50e1d54b618` | 41 |
| `v5-ch17-planner-explain` | `e3a2b4d8f60c` | 43 |
| `v5-ch18-joins` | `b3359c262b64` | 44 |
| `v5-ch19-sort-aggregate` | `fa200f43223d` | 46 |
| `v5-ch20-statement-tx` | `3b6679aaba69` | 47 |
| `v5-ch21-rollback-journal` | `ac92e8999827` | 49 |
| `v5-ch22-wal-format` | `1043eed5b17c` | 50 |
| `v5-ch23-mvcc-snapshot` | `1c4d286a0356` | 54 |
| `v5-ch24-final` | `269d9ec99a38` | 205 |

第 24 章含主线 164 项及 41 项阶段实验。第 2、12、23 章分别加入浮点文本边界、比较语法树和空 WAL 同步失败实验。仅供后续章节调用的方法推迟到实际调用时引入。旧的 v1 至 v4 标签保留。
