# 第 8 章：`sqlite_schema` 系统目录与数据库自举

## 8.1 鸡生蛋的问题：如何找到表所在的根页？

打开一个陌生 `.db` 文件时，我们只知道一个固定页号——**Page 1（`PageId::ROOT`）**。SQLite 的优雅之处在于：Page 1 的字节 `100..4096` 本身就是一张普通 Table B+Tree，表名叫 `sqlite_schema`，固定包含 5 列：

| 列序号 | 列名 | 含义 |
| ---: | :--- | :--- |
| `0` | `type` | `'table'` / `'index'` / `'view'` / `'trigger'` |
| `1` | `name` | 对象名 |
| `2` | `tbl_name` | 所属表名 |
| `3` | `rootpage` | 对象 B-Tree 根页号（`INTEGER`） |
| `4` | `sql` | 创建该对象的原始 `CREATE ...` DDL 文本 |

所以，只要把第 7 章写好的 `scan_table_all(reader, PageId::ROOT)` 跑一遍，数据库就完成了**自举（Bootstrap）**！

## 8.2 Fail-Safe：精准拒绝未支持特性

在 `src/catalog/schema.rs` 的 `Catalog::load()` 中，我们不只是解析建表语句，还要充当“安全守门员”：

- 遇到 `WITHOUT ROWID` 表、`AUTOINCREMENT`（`sqlite_sequence`）、`TRIGGER`、`VIEW`、`FOREIGN KEY`、`CHECK`、非 `BINARY` Collation、隐式 `autoindex`（`sql IS NULL`）、表达式索引或部分索引（带 `WHERE`）时，**全部明确返回 `Error::UnsupportedFeature`**。
- 严格实现 SQLite 著名的 `INTEGER PRIMARY KEY` 规则：**唯有精确写成 `INTEGER PRIMARY KEY`（且非 `DESC`）才成为 `rowid` 别名**；`INT PRIMARY KEY` 不是 `rowid` 别名。

> **💡 SQLite 内核揭秘：为什么 `INTEGER PRIMARY KEY` 的磁盘槽位是 `NULL`？**
> 因为真正的整数值已经作为 Table B+Tree Leaf Cell 头的 `rowid` varint 存储过了。为了不重复存储两次，SQLite 规定 Record Body 中 `rowid` 别名列固定写入 Serial Type `0`（`NULL`，0 字节），读取时再把 `rowid` 填回去！

本章打通了 REPL 的 `.tables` 与 `.schema` 元命令。对应 Git Tag：`ch08-sqlite-schema`。
