# Mini-SQLite：用 Rust 实现 SQLite（从字节到并发事务）

`mini-sqlite` 是《用 Rust 实现 SQLite：从字节到并发事务》配套的教学型关系数据库内核实现，行文与工程组织致敬 Tokio 官方教程 `mini-redis`。

> **版本：第十一轮整改版（引擎提交 `0d681cc`），配套教材同步修订。** 主线 296 项、ch24 共 376 项测试通过，包含文档测试。依然是教学工程，不是完整 SQLite 实现或生产安全保证。

**在线阅读：[用 Rust 实现 SQLite](https://antaresvy.github.io/mini-sqlite/)** · 24 章、序言与两篇附录，使用 Rust 官方 mdBook 原生主题，支持全书搜索、代码复制及 PDF 下载。

## 核心特性

1. **真实 SQLite 3 文件格式离线双向互操作（Level 2）**
   - 兼容 100 字节文件头、4096 字节 Slotted Page、SQLite 1–9 字节大端 Varint、完整 Serial Type Record（含 24/48-bit 整数与常量 0/1）、Payload Overflow Page 溢出页链表与 Freelist 空闲页链表。
   - 严格区分 **Table B+Tree（`0x0D`/`0x05`）** 与 **Index B-Tree（`0x0A`/`0x02` 中序遍历与内部键存储）**，Table 树支持 N-Way 字节感知变长记录分裂；Index 树采用字节容量验证的提升分裂。
   - 显式 `close_for_handoff()` 成功（完成校验、Checkpoint 与同步，并释放所有句柄）后生成的 `.db` 文件可直接用系统官方 `sqlite3` 打开并执行 `PRAGMA integrity_check;` 及双向 CRUD。
2. **SQL 子集编译与 VDBE 虚拟机**
   - `SELECT`: `Lexer → Pratt/递归下降 Parser → Binder → LogicalPlan → PhysicalPlan → BytecodeCompiler → VDBE`。
   - `INSERT / UPDATE / DELETE`：经独立的 `DmlProgram` 编译和 `DmlVm::step()` 字节码循环执行，覆盖值求值、亲和性转换、旧行筛选与暂存、表和索引逐项变更；`EXPLAIN` 使用同一程序。DDL 仍使用事务内的直接实现。
   - 独立 SQL 三值逻辑（`TruthValue`）、列类型亲和性（Type Affinity）与零精度损失 `i64`/`f64` 混合比较器。
   - 支持单表/多表 `CRUD`、二级索引自动选路（`EXPLAIN`）、`INNER JOIN` / `LEFT JOIN`、`ORDER BY`、`GROUP BY` / `HAVING` 与基于内存排序的分组聚合。执行器目前先收集输入行，再排序及计算各组，内存占用随输入规模增长，不是外存或有界内存流式聚合。
3. **ACID 事务、断电崩溃恢复与单进程 MVCC 并发**
   - 自存储层起建立统一事务读写边界（`ReadTransaction` / `WriteTransaction`）与语句级 `StatementGuard` Savepoint（`ABORT` 原子性）。
   - 支持 11 步持久化 **Rollback Journal** 与基于 `FaultInjectionStorage` 的断电恢复验证。
   - 支持 **WAL 预写日志**、三层版本安全缓存与基于 **活跃读者注册表（Snapshot Registry）** 保护的安全 Checkpoint，实现单进程内多读者与单写者快照隔离并发。

## 快速上手

```bash
# 运行全部单元测试、属性测试、差分测试、故障注入与并发测试
cargo test --offline --locked
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings

# 启动交互式 REPL 打开或创建数据库
cargo run -- demo.db

# 生成精排中文 PDF 电子书 (输出至 dist/mini-sqlite-book.pdf)
python3 book/build_pdf.py
```

## 逐章代码版本导航

公开仓库仅保留最新版 `main` 与 `chapters`；后者重建第 1–24 章不同的可编译代码增量，每个阶段含真实实验。使用 `ch1` 至 `ch24` 标签检出对应章节。历次整改的报告保留用于审查追溯。

```bash
git tag -l "ch[0-9]*" --sort=version:refname
git diff ch8..ch9
git show ch9:tests/chapter_09.rs
python3 book/verify_chapter_versions.py

# 独立检出第 9 章实验
git checkout ch9
cargo test --locked --test chapter_09
git switch main
```

详细架构与兼容性边界请参阅 [`docs/`](./docs/)；逐章提交和真实测试统计见 [当前章节验收清单](docs/chapter-versions-v10.md)；历史 [v6 记录](docs/chapter-versions-v6.md)、 [v5 记录](docs/chapter-versions-v5.md)、[v4 记录](docs/chapter-versions-v4.md)；[v3 记录](docs/chapter-versions-v3.md) 与 [v2 记录](docs/chapter-versions.md) 保留供历史对照。

## 交接前检查

请在目录结构稳定时打开主库。符号链接使用主库真实路径旁的日志。若旧版本曾在其他别名旁保存私有日志，请保留原件，先确认待恢复的路径。主库与两种私有日志分别持有非阻塞独占锁；侧车拒绝符号链接，三个文件都要求普通文件且不能有多个硬链接。打开与写入、检查点、交接的关键边界复核文件身份。`close_for_handoff()` 返回错误时，先由本引擎重新打开并恢复，切勿单独拷贝主库交接。

## 阅读与验证边界

- 本项目是兼容真实 SQLite 3 文件格式的**教学子集**，不是官方 SQLite 的 Rust 移植。只在支持的 Schema、页大小、编码和日志交接条件下进行离线双向互操作。请检查 `db.close_for_handoff()?` 成功，普通 Drop 无法报告 I/O 失败；禁止同时让官方 SQLite 与本项目写同一个文件。
- 书中代码片段用于讲解某个实现步骤；以仓库中的完整模块、对应测试和可运行实验为准。历史 v1 里程碑曾有若干章共用提交，最新版公开的 `ch1` 到 `ch24` 标签均各自对应实际章号的独立教学阶段。
- 在线书籍使用 [Rust 官方 mdBook](https://github.com/rust-lang/mdBook)（0.5.4）与原章节 Markdown、SVG 插图生成：`python3 book/build_site.py`；`python3 book/test_build_site.py` 验证章节、目录、搜索索引、章节源码链接与 PDF。GitHub Actions 在教材更新时自动部署。
- PDF 使用 Chrome 生成，目录页码读取 PDF 的实际命名跳转目标；`python3 book/verify_book.py --run` 会验证 PDF 页数和目录目标，检查书中的 Cargo 测试命令与章节标签，重放十六进制、SQL 和实验输出（本机 SQLite 3.55.0）。
- 生成 PDF 依赖 Python Markdown、Chrome/Chromium（可通过 `CHROME_BIN` 指定）、Poppler 的 `pdfinfo`、`pdftotext` 与中文字体。完整实现不依赖 Python 或 Chrome。

本次整改记录与交付验收见 [第十一轮整改及验收](docs/v10-review-remediation.md)。上版见 [第十轮记录](docs/v9-review-remediation.md)。历史版本见 [第九轮整改记录](docs/v8-review-remediation.md)、 [v6 审核整改记录](docs/v6-review-remediation.md)、 [v5 审核整改记录](docs/v5-review-remediation.md)、 [v4 审核整改记录](docs/v4-review-remediation.md)；[v3 审核整改记录](docs/v3-review-remediation.md) 保留。上一轮记录 [v2 验收报告](docs/takeover-verification.md) 仅用于历史对比。
