# SQL 语法与执行语义规范

## 1. 动态类型、类型亲和性（Affinity）与比较语义

`mini-sqlite` 严格区分以下两类比较规则，绝不将 Rust 原生 `PartialEq`/`Ord` 直接用于 SQL 求值：

1. **表达式与 `WHERE / ON / HAVING` 过滤（三值逻辑 `TruthValue`）**
   - 任何操作数为 `NULL` 时，`=`, `!=`, `<`, `<=`, `>`, `>=` 均产出 `TruthValue::Unknown`（`IS NULL` / `IS NOT NULL` 除外）。
   - `WHERE`、`JOIN ON` 与 `HAVING` 仅当谓词求值为 `TruthValue::True` 时保留行。
   - **列亲和性转换**：当列具有 `INTEGER` / `NUMERIC` / `REAL` / `TEXT` 亲和性且与字面量或表达式比较时，按 SQLite 规则先向目标亲和性尝试无损转换（例如 `INTEGER` 列 `v = '1'` 将 `'1'` 转为 `1` 后比较得 `True`，而无亲和性的字面量 `1 = '1'` 不跨类转换得 `False`）。
   - **精确 `i64` 与 `f64` 混合比较**：采用 IEEE-754 指数/尾数精确比对，绝不将 `i64` 粗暴强转为 `f64`，确保 `9007199254740993 = 9007199254740992.0` 返回 `False`，而 `1 = 1.0` 返回 `True`。
2. **`ORDER BY`、B-Tree 索引键与 `GROUP BY` 分组等价（全序存储比较）**
   - 比较等价类遵循全序：`NULL < Numeric (i64/f64 精确混合序) < Text (BINARY Collation) < Blob`。
   - 在 `ORDER BY`、`GROUP BY` 与唯一索引/普通索引键排序中，`NULL` 与 `NULL` 位于同一等价位置（默认 `ASC` 下 `NULLS FIRST`）。

## 2. 关键语句边界语义

- **`INTEGER PRIMARY KEY`**：作为底层 B-Tree `rowid` 的精确别名；在磁盘 Record 载荷中该列位置存储为 `NULL`（Serial Type `0`）以节省空间并与官方 `sqlite3` 一致。插入 `NULL` 时通常自动分配 `max_rowid + 1`（空表为 `1`）；最大值达到 i64::MAX 时最多探测 100 个随机正行号，失败返回错误，不回绕覆盖；允许显式插入负数和零行号。`INT PRIMARY KEY` 不作为 `rowid` 别名，由于尚未支持对应的隐式索引，本子集拒绝该表定义。
- **两阶段 `UPDATE` 与 `DELETE`**：统一先扫描收集满足 `WHERE` 的目标 `rowid` 列表（及新行值），再脱离扫描游标执行 B-Tree 更新与二级索引同步维护，彻底避免 `UPDATE users SET id = id + 1` 的游标重复访问（万圣节问题）。
- **`LEFT OUTER JOIN`**：严格保持 `ON` 连接条件与外层 `WHERE` 过滤条件的两阶段顺序——仅当右表无任何满足 `ON` 的行时生成一行右表全 `NULL` 的补齐行，随后再交由外层 `WHERE` 过滤。
- **`GROUP BY` 与聚合函数**：先按分组键排序（Sort-Based Grouping），再对相邻等价组执行聚合累加器（`COUNT(*)`, `COUNT(expr)`, `SUM`, `AVG`, `MIN`, `MAX`）；无 GROUP BY 时空输入生成一个全局聚合组（如 COUNT(*)=0，SUM=NULL），但最终是否返回该行还受 HAVING 与 LIMIT 影响；有 GROUP BY 时空输入不生成组。执行器目前收集输入行并排序、复制组数据，所需内存随输入规模增长，不是流式或磁盘外部排序。
- **语句冲突处理（`ABORT`）**：单条语句执行多行修改中途违反唯一性/主键约束时，回滚该语句已产生的所有修改，保持当前显式事务仍处于活跃可继续或可回滚状态。

## 3. v3 数值、约束及语法边界

- 列亲和性和算术数值转换是不同规则，例如文本 `'5.0'` 的算术除法保留浮点类型，而 INTEGER 列存储可转换成整数。算术采用检查溢出的整数路径，必要时提升 REAL；除零产生 NULL；`i64::MIN % -1` 为 0，`i64::MIN / -1` 提升浮点。取模按 SQLite 先转换为整数的规则求余，其输出存储类型取决于操作数类型。
- 对实际计算的纯整数非 NULL 输入，SUM 溢出返回执行错误，而 AVG 不依赖 SUM 的报错结果；出现 REAL 时允许近似累加。使用实际 SQLite 3.55 对类型和值验证，不能把近似浮点结果宣称为精确值。
- `GROUP BY 1` 和 `ORDER BY 1` 表示第一个结果列，不是常量。解析整数位置检查范围；分组解析输入列与别名，ORDER BY 的简单别名优先于同名输入列。聚合不能出现在 GROUP BY/WHERE/ON 或另一个聚合参数中；暂不支持的聚合参数 DISTINCT 明确拒绝。
- 普通重复 INSERT 目标列按照 SQLite 的首次匹配决定存储值；`INTEGER PRIMARY KEY` RowId 别名使用最后一次匹配的特殊规则；被覆盖的表达式仍须绑定和求值。
- UNIQUE 索引的重复检查以索引列前缀为依据，不包含最终 RowId；含任意 NULL 的前缀允许重复。数值比较中的负零与正零等价。
- 表与索引名称统一检查；重复主键声明在解析和元数据校验处拒绝；普通索引不因名称含 UNIQUE 就变成唯一索引。


## 标识符与 SQL 文本（v4）

- 按[SQLite 官方关键字清单](https://www.sqlite.org/lang_keywords.html)区分普通 Ident、语法关键字/ReservedKeyword 和 QuotedIdent。名称位置要求所有关键字必须被引用，即使官方 SQLite 的完整上下文语法可能接受某些裸关键字；这些外部 Schema 明确拒绝写入，不做猜测性解释。
- 双引号、反引号和方括号引用名称；双引号和反引号内部以双写闭符号表示一个实际字符，方括号在第一次右方括号结束。单引号仅用于字符串。引用名称中的 Unicode 通过 UTF-8 字符解码，原始 SQL Span 保留合法引用与转义。
- DDL 与 Catalog 共用同一 token parser，使用解码后的对象名验证目录身份；拒绝 NUL 字节和未完整解析的 SQL，防止生成官方 SQLite 无法重开的 Schema。
- 本子集不宣称完整 SQLite 上下文关键字回退或所有标识符、类型与约束语法均受支持；回归测试使用官方 sqlite3 验证可接受与拒绝路径后的真实完整性。

## v5 比较、转换和语法

- `TableMeta::materialize_row` 根据 REAL 列定义还原物理整数，确保 `5.0 / 2` 仍得 2.5。`comparison_key` 对数字文本使用数值规则，保留已有整数和浮点数。`apply_affinity` 负责目标列写入。
- 以本机 SQLite 3.55.0 为 REAL 转 TEXT 的差分基准。科学计数法和舍入会改变 TEXT 唯一索引的键。格式化实现参考 [SQLite 浮点转换](https://github.com/sqlite/sqlite/blob/master/src/util.c) 和 [SQLite 格式输出](https://github.com/sqlite/sqlite/blob/master/src/printf.c)。引擎本身无需链接 SQLite。
- 从低到高依次为 OR、AND、NOT、相等与 LIKE/IS NULL、大小比较、加减、乘除和取模、拼接、一元正负号。
- `PRAGMA journal_mode=DELETE` 与 `PRAGMA journal_mode(WAL)` 均可执行。`wal_checkpoint` 支持 PASSIVE 与 TRUNCATE，省略参数采用 PASSIVE，其他模式显式报错。

## v6 类型、表作用域与表达式语义

- RowId 别名需要真实、完整的 INTEGER 声明，不能去掉被引用类型内部的空白来猜测类型；需要未实现的隐式索引时拒绝建表及加载。未引用类型按 SQL 原始跨度（含中间注释/空白及参数）推导亲和性，不能把 Lexer 的词元重新拼成新类型。单个非空引用类型保留解码后的实际内容；复杂或空白引用类型暂不支持，拒绝比错误写入更安全。
- 显式表别名隐藏原表名；同名限定符必须按列判定唯一性，不能只绑定第一个表。重复限定符的通配展开若包含歧义绑定则拒绝。
- `LIKE` 优先解释模式中的 `%` 通配符；输入文本包含 `%` 也不能改变模式语义。当前实现按 SQLite 对有效 UTF-8 文本和首个 NUL 边界处理。
- 单个不同的 MIN/MAX 聚合根据极值对应输入行供普通列求值；同一 RowId 的别名与隐式 rowid 在表达式比较时归一化。多个不同极值、全 NULL 或极值并列时不得依赖 SQLite 未保证的普通列选值。
- 拼接 BLOB 时合并实际字节，不使用 CLI 格式化的十六进制表示。不能表示成合法 UTF-8 的中间结果明确拒绝；这属于与完整 SQLite 的兼容范围差异。

## v7/v8（第九版教材）同步的执行边界

- 上下文 TRUE/FALSE 可被真实可见列或结果别名解析优先覆盖；JOIN ON 允许结果别名，在完整 FROM 范围判定真实列优先级及歧义，随后拒绝引用尚不能访问的右侧 scope。简单 ORDER BY 输出别名优先。精确 i64::MIN 字面量及符号零的转换/比较见 v7_sql、v8_sql。
- LIMIT/OFFSET 只接纳此子集内可绑定的带符号整数常量，负 LIMIT 为不限制，负 OFFSET 归零；LIMIT 0 须完成语义绑定与输出列确认，但不读取输入页、求值普通投影或聚合（v8_limit_zero）。v8 原版的正 LIMIT 并非在已产生最后一个结果后立刻停机；v9 在下文修正流式路径。
- 批次 API（Database/Connection）返回最后一个有输出列的结果表，包括零行查询，不被之后的事务控制或普通 DML 替代；默认 REPL 的 .tables/.schema 使用当前会话 Catalog（v8_api）。官方 CLI 逐结果表打印，不与这一 API 返回协议等同。
## v9（第十轮审查）关键兼容性修订

历史基线 916eecf 在第十轮审查中复现了下列五类 SQL 缺陷，提交 `0d47298` 的 v9 实际修复并增加官方 SQLite 3.55.0 差分回归。第六类为事务 BEGIN/COMMIT 竞态，见 `docs/invariants.md` 第31条与 `tests/v9_snapshot.rs`。

- **INTEGER PRIMARY KEY 类型边界**：直接 REAL -0.0 与精确最小 i64 REAL 合法；TEXT 必须经亲和性转成 INTEGER 才能作为行号。文本 '-0.0'、'-1e-999'、'-9223372036854775808.0' 等转成 REAL 而非 INTEGER，须返回约束错误，不允许从浮点外观再次强制转行号。文本 '0.0'、'1.0'、'-9223372036854775808' 等能正常转整数者仍可用。普通 INTEGER/NUMERIC 列的 v7/v8 存储和负零语义保持；多行 INSERT/UPDATE 行号类型错误执行 ABORT 并维持索引和旧表行。实际交接差分见 `tests/v9_sql.rs`。
- **隐式行号及别名**：rowid、_rowid_、oid 三种拼写同义，实际声明列可遮蔽其同名隐式列；作用域内无实际列匹配时先检查隐式列及歧义，后回退结果别名。“SELECT 7 AS oid,x FROM t WHERE oid=7” 不把输出别名错当实际行号。简单 ORDER BY 输出别名优先，FROM 缺失时不存在隐式列，仍允许已声明的输出别名。
- **语法依赖**：JOIN 必须依赖 FROM；OFFSET 必须依赖 LIMIT。LIMIT -1 是合法子句，即使 Binder 归一化为不限行；不把没有 LIMIT 的 OFFSET 当作不限行查询。
- **分页求值**：无 DISTINCT 的流式路径把 LimitCheck 放在投影求值前，OFFSET 跳过的候选不需要计算投影；DISTINCT 必须先投影和去重，后计数 OFFSET/LIMIT。最后一条允许的结果在返回前设置 PC 为停机目标，不能读取或筛选下一候选来决定是否已经达到上限。LIMIT 0 仍完成绑定但不读取查询输入。历史反例 X'41'、X'FF' 的 BLOB 拼接 LIMIT 1 现在只返回 A；确需计算非 UTF-8 文本仍不支持。见 `tests/v9_execution.rs`。
- **HAVING 聚合终结**：对没有被保守精确分组键过滤提前排除的组，收集并终结投影、HAVING、ORDER BY 中全部实际聚合调用，随后检查 HAVING、再求值外层标量投影。MAX i64 与 1 的纯整数 SUM，HAVING COUNT(*)=0 也须报溢出；GROUP BY g 的 HAVING g=2 则可安全提前排除非 2 的组（含必要的 AND 合取、受支持的比较/NULL/逻辑组合）。不能把任意表达式（如 g+0 分组中的裸 g）当作等价分组键。
- **剩余执行顺序边界**：正 ORDER BY/GROUP BY 与某些 LIMIT 仍可能先物化或计算更多分组；不承诺和 SQLite 额外常量折叠、索引排序/组提前终止等优化下的错误发生时机完全一致。聚合 DISTINCT 目前仍在 AggBufEval 排序后去重；重复投影而不同隐藏排序键的代表选取、次序也不保证一致。详见第14、19、24章。对不受支持的具体 SQL 或错误行为必须独立验证，不能把有限回归通过宣称为完整 SQLite 兼容。

## v10 · 第十一轮

- 十进制与十六进制数字允许同段内相邻数字间使用单个下划线。十六进制按 64 位补码解释。数字后紧贴标识符的错误记号整体拒绝，避免把错误后缀当成别名。
- ORDER BY 的名称按投影顺序查找星号展开名和显式别名。只有去除一元符号后原始整数在 0 至 2147483647 的表达式才进入位置检查，位置必须从 1 开始。LIMIT/OFFSET 独立处理。COUNT() 与 COUNT(*) 都计入 NULL 所在行。
- INSERT 和 UPDATE 目标复用读侧行号名称解析。隐藏目标只占用编译时的跟踪位置，不增加普通 VALUES 列数和物理记录长度。
- 本机 SQLite 3.55.0 的 MAX_COLUMN 为 2000。表列和索引键各自遵循这个固定上限。支持和拒绝两侧均要通过文件交接检查。
