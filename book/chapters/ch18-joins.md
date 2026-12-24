# 第 18 章：多表连接：从双层循环到参数化索引查找

> **本章源码入口**：`src/sql/parser.rs`、`src/sql/binder.rs`、`src/planner/logical.rs`、`src/planner/physical.rs`、`src/planner/optimizer.rs`、`src/vdbe/compiler.rs`、`src/vdbe/vm.rs`、`src/vdbe/expr_eval.rs`。  
> **教学代码锚点**：`ch18`。本章实现 Nested Loop Join 与 VDBE 连接指令；需要完整 SQL 入口和全部整库功能的综合实验请使用最终标签 `ch24`。

---

## 18.1 先确定什么叫做正确的连接

上一章完成了一条单表查询的完整编译路径。我们已经能够把表名绑定到根页，把列引用绑定到表和列的位置，把查询计划编译成递增的程序计数器和可跳转的字节码。现在把两张表放在同一个查询中，我们会遇到一个看似简单、实际上非常关键的新问题：投影表达式中的列不再来自唯一的一条物理记录。

假设我们正在为一个小型订单管理系统设计数据库。

一张用户表保存 ID 和姓名，另一张订单表保存订单 ID、所属用户和金额。我们不将姓名复制进订单表，这样用户改名时就不用同时更新所有订单。需要显示“谁购买了什么”时，则在查询中把用户与订单连接起来。

本章不会调用 Rust 的 `HashMap`，简单地以用户 ID 为键覆盖一条记录，然后称它为 JOIN。我们首先实现一个可以作为正确性基线的通用算法，再有条件地用第 16 章实现的索引 B-Tree 替换内层扫描。关注的几个性质是：

- 一个用户有三笔订单，连接可能产出三行。相同的投影值也不能被擅自合并。
- `NULL` 不是一个普通的等于自身的值。连接的条件必须通过 SQL 三值逻辑判断。
- 左外连接中的“未匹配”不是“没有通过 WHERE”，而是“没有任何右行使 ON 的值成为 True”。
- 建索引前后，查询返回的行和值不能改变。性能优化必须服从这一条约束。
- 同一个表可以在自连接中出现两次。存储身份相同不代表作用域身份相同。
- SELECT 真正运行的是上一章生成的 VDBE 程序，而不是绕开它再写一个只会显示漂亮 EXPLAIN 的执行器。

我们把本章的过程拆成四层：先定义关系语义，再理解绑定和逻辑规划，然后生成循环程序，最后替换内层访问路径并对照官方 SQLite 验证。每一层的错误都能用后面的实验单独定位。

### 18.1.1 建立一份不会偷偷变化的实验数据

在 `ch24` 仓库根目录打开终端。下面的命令只创建一个新的临时目录，不覆盖已有数据库。CLI 接受数据库路径及一条 SQL 参数；多条语句可以拼在同一个参数中。保留这个终端。后文的单条 SQL 可作为 `"$mini" "$db"` 的第二个参数运行。除非列出表头，结果块只展示数据行。

```bash
cargo build --offline --locked
lab=$(mktemp -d)
db="$lab/joins.db"
mini=target/debug/mini-sqlite

"$mini" "$db" "
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER);
INSERT INTO users VALUES
    (1, 'Ada'), (2, 'Bo'), (3, 'Cai'), (4, 'Dee'), (5, 'Eli');
INSERT INTO orders VALUES
    (10,1,60), (11,1,150),
    (12,2,NULL), (13,2,150), (14,2,150),
    (15,NULL,200), (16,99,200), (17,4,20);
CREATE TABLE delivery(id INTEGER PRIMARY KEY, order_id INTEGER, code TEXT);
INSERT INTO delivery VALUES (1,11,'X'), (2,13,'Y'), (3,13,'Z');
"
```

使用刻意不整齐的测试数据比随手插入几个刚好匹配的 ID 更有价值。我们需要如下反例：

| 输入行 | 它验证的边界 |
|---|---|
| 用户 1 的订单 10、11 | 一对多连接；有匹配但部分不满足金额条件 |
| 用户 2 的订单 12 | 订单真实存在、金额为 NULL |
| 用户 2 的订单 13、14 | 两行投影可能完全相同，不能丢掉重复计数 |
| 用户 3、5 | 完全没有订单，需要为 LEFT JOIN 补齐 |
| 用户 4 的订单 17 | 有等值键匹配，但是不满足较强的 ON |
| 订单 15 | NULL 连接键；普通等值比较不会匹配 |
| 订单 16 | 只存在于右表；左外连接不会凭空生成一个左行 |
| delivery 的两行 order_id=13 | 三表连接中的进一步一对多展开 |

由于没有声明外键约束，本章的数据允许出现“孤儿订单”。这不是数据库损坏，而是有意保留未匹配的右侧输入来检查语义。外键、自动索引等功能也不能由 JOIN 的正确性反推已经实现。

此时先不要创建索引。先跑通朴素执行器。以后创建 `orders(user_id)` 会改变物理计划，但禁止改变本章的预期结果。

### 18.1.2 INNER JOIN：不要把多重集合错当成集合

运行：

```bash
"$mini" "$db" "
SELECT u.id AS uid, o.id AS oid, o.amount
FROM users u INNER JOIN orders o ON u.id = o.user_id
ORDER BY u.id, o.id;
"
```

```text
uid|oid|amount
1|10|60
1|11|150
2|12|NULL
2|13|150
2|14|150
4|17|20
```

CLI 第一行是列名，下面六行是查询结果。表中的用户 3 和 5 没有出现在结果中，订单 15、16 也没有出现。注意第 3 个结果的金额是 NULL；虽然它的金额缺失，但 ON 并没有比较金额，所以这条结果应当保留。

我们用 L、R 分别表示参与连接的左右两个输入行序列，以 P(l,r) 表示 ON 谓词的值。内连接的结果可形式化为：

```text
INNER(L,R,P) =
    对每个 l ∈ L，
        对每个 r ∈ R，
            如果 P(l,r) = True，则输出 (l,r)
```

这个表示有意使用“每个”而不是数学集合并集，因为 SQL 查询默认需要保留重复行。将相同金额投影出来：

```sql
SELECT u.id, o.amount
FROM users u LEFT JOIN orders o ON u.id=o.user_id
WHERE u.id=2 AND o.amount=150
ORDER BY u.id,o.amount;
```

输出是：

```text
2|150
2|150
```

此时如果我们为了方便在 Rust 测试中用 `HashSet<Vec<Value>>` 收集查询结果，两行会被压成一行。即使被测引擎漏掉了一条记录，集合测试仍然可能通过。第 24 章会进一步说明如何验证多重集合。

笛卡尔积分支也可以表示为满足条件恒为真的内连接。虽然目前解析器不提供独立的 CROSS JOIN 关键字入口，但 `JOIN ... ON 1` 对本书支持的输入表达式可以表达同样的行对枚举。若左表 N 行、右表 M 行且每个行对都通过 ON，则输出 N×M 行，不是 N+M 行；这是后面讨论最坏时间及内存复杂度的依据。

### 18.1.3 LEFT JOIN：只延伸左行，不创建不存在的记录

将上面的 `INNER JOIN` 改成 `LEFT JOIN`：

```sql
SELECT u.id, o.id, o.amount
FROM users u LEFT JOIN orders o ON u.id = o.user_id
ORDER BY u.id,o.id;
```

不含列标题的结果体：

```text
1|10|60
1|11|150
2|12|NULL
2|13|150
2|14|150
3|NULL|NULL
4|17|20
5|NULL|NULL
```

为什么输出不是 6 行，也不是给所有用户额外添一行 NULL？因为左连接可以定义为内连接加上一条局部规则：

```text
对每个 l ∈ L:
    matched = false
    对每个 r ∈ R:
        如果 P(l,r) = True:
            matched = true
            输出 (l,r)
    如果 matched = false:
        输出 (l, NullRow)
```

注意 `matched` 每次处理新的左行都会重新归零。拥有两笔订单的用户 1 应当输出两行普通连接结果，不能再输出一行没有订单的补齐行。完全没有订单的用户 3 应当输出一行，不是遍历右表时为每个不匹配订单输出一行。

这份伪代码同时处理右表为空的情况：内层循环零次，标记仍为假，因此 LEFT JOIN 会为每个左行输出一条补齐行。左表为空则外层循环零次，任何连接类型都不会输出凭空产生的行。

有一种常见错误是把 `NullRow` 实现为一个插入数据库的伪记录，例如构造 `rowid=0`、右列向量全是 NULL。这样不仅错误地引入持久化状态，也会使访问右表 rowid 的表达式把 0 当作真实 ID。我们的补齐行只存在于查询的临时作用域中；它在磁盘上没有对应的记录。

---

## 18.2 SQL 有两个过滤时刻：ON 与 WHERE

这是本章最值得停下来推演的问题。看下面两条查询，它们的比较运算符、字段名甚至字面量都一样。

```sql
-- A：ON 同时要求订单属于用户且金额大于 100
SELECT u.id, o.id, o.amount
FROM users u LEFT JOIN orders o
ON u.id=o.user_id AND o.amount>100
ORDER BY u.id,o.id;

-- B：先按用户与订单 ID 进行连接，再过滤结果
SELECT u.id, o.id, o.amount
FROM users u LEFT JOIN orders o
ON u.id=o.user_id
WHERE o.amount>100
ORDER BY u.id,o.id;
```

查询 A 的结果：

```text
1|11|150
2|13|150
2|14|150
3|NULL|NULL
4|NULL|NULL
5|NULL|NULL
```

查询 B 的结果：

```text
1|11|150
2|13|150
2|14|150
```

两条查询恰好差三行。不要记忆“WHERE 令 LEFT JOIN 退化成 INNER JOIN”这样的口号；有些 WHERE 确实会去掉补齐行，有些则刻意保留补齐行。我们需要理解发生的先后顺序。

### 18.2.1 一个用户的逐行推导

以用户 4 为例：

- 对 A：唯一可能匹配的订单 17 金额为 20。等值条件为 True，但金额条件为 False。整条 ON 为 False。遍历完右表后 `matched=false`，产生 `(4,NULL,NULL)`。查询没有外层 WHERE，此行保留。
- 对 B：ON 只比较用户 ID。订单 17 满足条件，所以先产生 `(4,17,20)` 并置 `matched=true`。接着 WHERE 的金额条件为 False，丢弃该结果。由于确实有一条右行通过了 ON，此后不能再生成补齐行。

如果将 B 的 WHERE 附加到 ON，程序就会把 B 执行成 A，制造三条原查询绝不应该产生的记录。即使执行时间明显变短，这种优化也是错误的。

现在检查用户 3。其补齐行的金额是 NULL。`NULL>100` 根据第 13 章的语义不是 False，而是 Unknown。WHERE 保留条件为 True 的行，所以 False 和 Unknown 都会过滤掉。这两个状态在“是否保留”上结果一致，但在一般表达式运算中不能简单合并为 Rust 的 `false`。

以用户 2 的订单为例，下面是 ON 的计算表：

| 右行 ID | u.id=o.user_id | o.amount>100 | AND 结果 | 是否标记 matched |
|---:|---|---|---|---|
| 12 | True | Unknown | Unknown | 否 |
| 13 | True | True | True | 是 |
| 14 | True | True | True | 是 |
| 15 | Unknown | True | Unknown | 否 |
| 17 | False | False | False | 否 |

在 `False AND Unknown` 时结果为 False；在 `True AND Unknown` 时才是 Unknown。必须让表达式求值模块处理逻辑组合，连接算法只需要询问最终值是否为 True。不要在循环内部用“任意一列 NULL 就跳过”替代 SQL 谓词。

### 18.2.2 IS NULL 不是未匹配检测的万能办法

考虑下面的查询：

```sql
SELECT u.id,o.id,o.amount
FROM users u LEFT JOIN orders o ON u.id=o.user_id
WHERE o.amount IS NULL
ORDER BY u.id,o.id;
```

```text
2|12|NULL
3|NULL|NULL
5|NULL|NULL
```

用户 2 的订单是真实存在的，只是金额尚未填写。用户 3、5 则没有匹配订单，两类结果恰好都显示了金额 NULL。如果为了寻找从未下单的用户而直接测试金额字段，就会把用户 2 错算进去。

在这份模式定义中可以改为判断右行的主键：

```sql
SELECT u.id
FROM users u LEFT JOIN orders o ON u.id=o.user_id
WHERE o.id IS NULL
ORDER BY u.id;
```

```text
3
5
```

`orders.id` 是 INTEGER PRIMARY KEY，与真实行的 rowid 同一身份，真实记录不会拥有 NULL 的 rowid。因此这个实验可以区分补齐行和右表真实行。对随便一个可空字段则不能作相同推断。这也是检查补齐实现是否错误生成 rowid=0 的好办法。

> **Rust 惯用法**  
> 避免用“某个字段值等于 NULL”代表“记录不存在”。将整条记录包装在 `Option` 中，可以在类型层面区分“没有记录”与“记录存在但列缺失”。NULL 是数据；None 是查询执行环境中没有绑定这一侧真实行的状态。

### 18.2.3 能否把左表条件提前执行？

即使过滤只引用左表，也要区分它置于哪个位置。下面这条查询：

```sql
SELECT u.id,o.id
FROM users u LEFT JOIN orders o
ON u.id=o.user_id AND u.id=1
ORDER BY u.id,o.id;
```

它不能简单变成先执行 `users WHERE id=1` 再连接。因为 ON 中的 `u.id=1` 只使其他用户无法产生匹配订单，但 LEFT JOIN 仍然需要让用户 2、3、4、5 各产生一个补齐行。把整个左输入过滤掉会丢失这些结果。

对外层 WHERE 中仅引用左表的谓词，理论上存在可证明安全的局部优化，但本书实现没有构建广义谓词下推系统。先保守地维持 Filter 在 Join 之上，等待有足够反例和明确的等价性证明再增加规则。这里要克服的不是某个语法困难，而是开发者会下意识把“提前执行看起来结果一样”当成证明。

---

## 18.3 从用户写的列名到各自独立的作用域

查询表达式中有 `u.id`、`o.user_id` 等限定列名。在解释器中当然可以对每一行都搜索字符串，但这种做法昂贵且容易引入歧义。我们希望绑定工作只在编译前进行一次。

### 18.3.1 解析器允许的连接形式

在 `src/sql/ast.rs` 中，连接类型以枚举表达。本书实现的基本形式只有 Inner 和 Left。解析器在读完 FROM 的第一个表引用后进入一个循环，识别以下语法：

```text
JOIN       table_ref ON expr
INNER JOIN table_ref ON expr
LEFT JOIN  table_ref ON expr
LEFT OUTER JOIN table_ref ON expr
```

普通 JOIN 被视为 INNER JOIN；每一段连接都由右侧表引用和 ON 表达式组成。随后才解析 WHERE、GROUP BY、HAVING、ORDER BY 等部分。这里的 ON 不是投影表达式或全局过滤器的一部分，而是每个 JoinClause 自己的数据。

有一点必须说明：SQLite 官方支持的完整语法比这个教学子集更丰富，包括 USING、NATURAL、RIGHT、FULL、子查询及其他组合形式。本实现不应通过吞掉未知关键字来假装支持它们；本章的全部公开实验只使用上述已实现的显式 ON 形式。使用 `EXPLAIN` 来检查支持的查询计划，不要试图以本章未涉及的语法断言所有 SQLite 的 SELECT 语义都已兼容。第十轮审查亦发现 v8 对畸形输入 `SELECT 1 JOIN missing_table ON 0`（缺少 FROM）误返回 1。V9 在 Parser 中修复子句依赖：这条语句和无 FROM 的 LEFT JOIN 均与 SQLite 一样在语法阶段拒绝。完整引擎回归见 `cargo test --offline --locked --test v9_sql joins_require_a_from_clause_even_for_constant_projection`。

### 18.3.2 表实例和表本身不是一个概念

请阅读 `src/sql/binder.rs` 的三个结构：

```rust
#[derive(Debug, Clone)]
pub struct BoundTable {
    pub scope_idx: usize,
    pub meta: TableMeta,
    /// The only visible qualifier. Defaults to the table name when unaliased.
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundColumnRef {
    pub scope_idx: usize,
    pub col_idx: usize,
    pub is_rowid_alias: bool,
    pub affinity: TypeAffinity,
    pub display_name: String,
}

#[derive(Debug, Clone)]
pub struct BoundJoin {
    pub kind: JoinKind,
    pub right_scope: usize,
    pub on: BoundExpr,
}
```

三个结构摘录来自实际源码。为了让阅读保持连贯，我们将在需要的时候省略模块导入，但这些定义都可以直接在书籍仓库找到。

`meta` 保存来自 Catalog 的结构信息，包括根页、列定义等；`scope_idx` 是当前 SELECT 内的表实例位置。两者不能混用。考虑自连接：

```sql
SELECT a.id,b.id
FROM users a JOIN users b ON a.id<b.id
ORDER BY a.id,b.id;
```

此时 a 和 b 都对应同一个根页，但是 a.current 和 b.current 必须是独立的游标状态。给 a 和 b 同时使用唯一一个以表名为键的当前行缓存，会让 b 的内层扫描覆盖 a 的当前行，最终比较的两个 ID 变成自己的值。

正确的作用域结构为：

| scope_idx | 逻辑名称 | 表元数据 | 当前行由谁控制 |
|---:|---|---|---|
| 0 | a | users | 外层游标 |
| 1 | b | users | 内层游标 |

`BoundColumnRef` 中的两个下标直接指出从哪个作用域取列。对于 id，`is_rowid_alias=true` 还允许读取 Table B-Tree 记录头中独立的 rowid，而不是把 Record 中用于占位的 NULL 直接返回给客户端。

自连接实验的结果共有 10 行：1 的 ID 小于 2、3、4、5；2 的 ID 小于 3、4、5；3 的 ID 小于 4、5；4 的 ID 小于 5。这与五个元素中任选两个不同元素的计数一致。算法不需要专门为自连接添加不同的存储逻辑，只需要确保作用域与游标分离。

### 18.3.3 先绑定完整名称作用域，再验证连接执行作用域

在 v6 中，`bind_select` 在每加入一个右表时立即绑定该段 ON。第九轮审查发现这样做无法正确识别 JOIN ON 的投影别名，也可能漏掉后续表中的同名列，甚至把名为 TRUE/FALSE 的列或别名提前降为布尔常量。V8 改为两步：先收集 FROM 链上的全部表元数据，再绑定投影和 ON。

第一步是收集所有表实例（下面两个代码段节选自 `src/sql/binder.rs`，省略 FROM 首表与投影绑定细节）：

```rust
for jc in &stmt.joins {
    let meta = catalog
        .find_table(&jc.right.name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", jc.right.name)))?
        .clone();
    let scope_idx = tables.len();
    let alias = jc.right.alias.clone().unwrap_or_else(|| meta.name.clone());
    tables.push(BoundTable {
        scope_idx,
        meta,
        alias,
    });
}
```

第二步在投影别名已经收集后执行：使用完整的 `tables` 来解析名字、检查歧义、优先匹配真实列；若需要回退到投影别名，则使用已经绑定的表达式。

```rust
// Result aliases are visible in SQLite JOIN ON (after input
// columns), and contextual TRUE/FALSE must not fall back to a literal
// just because the result aliases have not yet been collected.
//
// Resolve against the complete FROM scope for ambiguity/precedence, then
// check that the bound expression only uses rows available at this join.
// This executor evaluates joins left-to-right rather than reordering them;
// even INNER JOIN forward references must be rejected rather than read as
// NULL or be mistaken for a TRUE/FALSE constant.
for (idx, jc) in stmt.joins.iter().enumerate() {
    let right_scope = idx + 1;
    let on = bind_expr_with_aliases(&tables, &jc.on, &aliases)?;
    reject_aggregate(&on, "JOIN ON")?;
    if references_later_scope(&on, right_scope) {
        return Err(Error::UnsupportedFeature(
            "JOIN ON references a table to its right".into(),
        ));
    }
    joins.push(BoundJoin {
        kind: jc.kind,
        right_scope,
        on,
    });
}
```

这里的 `references_later_scope` 递归检查表达式是否依赖仍未参加连接的表实例：

```rust
fn references_later_scope(expr: &BoundExpr, available: usize) -> bool {
    match expr {
        BoundExpr::Column(c) => c.scope_idx > available,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } => {
            references_later_scope(expr, available)
        }
        BoundExpr::Binary { left, right, .. } => {
            references_later_scope(left, available) || references_later_scope(right, available)
        }
        BoundExpr::AggCall { arg: Some(arg), .. } => references_later_scope(arg, available),
        _ => false,
    }
}
```

**完整名称作用域与运行期可用作用域不同**。在三张表的左深 FROM 链中，名称解析需要看完整的 0、1、2；第一段连接实际运行时只有 scope 0、1 可用，第二段才可以读取 0、1、2。因此先解析、再拒绝将来作用域的引用，不能先在不完整的名字集合里误绑定。对于完整 SQLite，某些 INNER JOIN 可通过重排支持向其右侧表的引用；本版执行器不做重排，连 INNER JOIN 也显式拒绝该情况，而不是把未准备好的游标当成 NULL。

有无结果别名会切实改变谓词：

```sql
CREATE TABLE a(x);
CREATE TABLE b(y);
INSERT INTO a VALUES(7);
INSERT INTO b VALUES(2);
SELECT a.x AS true,b.y FROM a JOIN b ON true=7;
```

本版与 SQLite 3.55.0 都返回 `7|2`。本版优先解析实际输入列；两个输入均没有同名 true 列，才解析输出别名，未命中才回退裸布尔字面量。如果再引入第三表 c 并执行第一段 `ON c.z=1`、第二段 `JOIN c ON 1`，SQLite 可重排 INNER JOIN 正常求值，而本版报告 `JOIN ON references a table to its right`。这属于明示不支持的优化能力。相关回归见完整引擎 `tests/v8_sql.rs`。

对于限定名，绑定器只匹配 `BoundTable.alias`；没有显式别名才使用原表名。对于未限定列名，真实的重复匹配仍是歧义错误；一旦绑定成功，VM 求值不再反复查表名。V9 还让 `rowid`、`_rowid_`、`oid` 三种隐式行号名称遵循相同的输入列优先规则。在两个都没有实际 oid 列的表上执行 `SELECT 1 AS oid FROM a JOIN b ON oid=1`，SQLite 与 V9 均报告歧义，而不是回退到输出常量 1。若限定为 `a.oid`，即可选定左表真实行号。见完整引擎 `tests/v9_sql.rs` 中的 `ambiguous_hidden_rowids_do_not_fall_back_to_result_alias` 与 `hidden_rowid_spellings_participate_in_join_and_delete_filter`。

用我们的数据运行：

```sql
SELECT id FROM users u JOIN orders o ON u.id=o.user_id;
```

由于两张表都有 id 列，读者应看到歧义错误。下面的写法明确表示选择哪一列：

```sql
SELECT u.id AS user_id,o.id AS order_id
FROM users u JOIN orders o ON u.id=o.user_id;
```

用 18.1.1 的数据做一次自连接。左侧取别名 `a`，右侧保留原名。这样能看出通配符究竟展开了哪一次表引用。

```sql
SELECT a.*, USERS.* FROM users AS a JOIN users ON a.id=1 AND users.id=2;
```

```text
id|name|id|name
1|Ada|2|Bo
```

如果允许用左侧的原表名匹配 `USERS.*`，就会重复输出 Ada。单独执行 `SELECT users.id FROM users u;` 时，原名已被隐藏，得到 `no such column: users.id`。改用 `SELECT users.* FROM users u;` 则报 `no such table/alias: users`。

如果两个表分别只有列 `x` 和 `y`，且共用限定名 `a`，通配符 `a.*` 会按 FROM 顺序展开这两列。引用单列时若同时命中多个实例，绑定器会报告列名歧义。给每个实例分配独立的别名，能明确指定要读取哪一行。

### 18.3.4 为什么绑定后还需要 affinity？

第 13 章的表达式比较并非只看内存中的 Value。一个表达式携带的列亲和性往往决定了比较前是否发生无损转换。这个信息必须伴随 `BoundColumnRef` 一起进入 `BoundExpr`，不能等生成 CPU 指令时只剩两个通用寄存器编号。

在普通连接算法中，每个行对都会执行完整的 `eval_expr`。在索引连接中，我们还需要知道用什么存储格式去定位右侧候选键。两者的比较不是同一个问题：前者决定 SQL 的 True/False/Unknown，后者决定 B-Tree 应当扫描哪些物理键。

如果绑定层丢掉列亲和性，优化器就无法判断这个等值条件是否适合使用右表索引。后面将用 `1` 和 `'01'` 的反例证明，这不是小问题，而是会让创建索引改变结果集的第一类错误。

---

## 18.4 关系算子树：在结构中保留过滤顺序

现在已经获得带作用域信息的 BoundSelect，我们可以构造逻辑计划。先选一条没有聚合的查询：

```sql
SELECT u.id,o.id
FROM users u LEFT JOIN orders o ON u.id=o.user_id
WHERE o.amount>100
ORDER BY u.id,o.id;
```

其逻辑执行顺序自底向上是：

```text
                    Sort (ORDER BY)
                           |
                        Project
                           |
                    Filter (WHERE)
                           |
                     Join (Left)
               ON u.id=o.user_id
                    /         \
             Scan(users)   Scan(orders)
                scope 0       scope 1
```

Sort 也是关系算子，不是在存储页中偷偷改变记录顺序。此处只关注 Join 与外层 Filter 的边界，下一章将实现排序与聚合的状态管理。

读取 `src/planner/logical.rs` 可以看到 Join 节点保存左右两个子计划及其 ON；Filter 保存一个输入和独立谓词：

```rust
Join {
    kind: JoinKind,
    left: Box<LogicalPlan>,
    right: Box<LogicalPlan>,
    on: BoundExpr,
},
Filter {
    input: Box<LogicalPlan>,
    predicate: BoundExpr,
},
```

`Box` 令可变深度算子树具有静态可知的尺寸：枚举本身存放两个堆指针而不是无穷递归的 LogicalPlan 值。计划对象拥有其子树，Rust 的所有权使优化器可以在降低阶段移动并消耗树，而不是长期持有大量跨层引用。

构造器先把第一张表变成 Scan，再逐个构造 Join：

```rust
cur = Self::Join {
    kind: j.kind,
    left: Box::new(cur),
    right: Box::new(right),
    on: j.on.clone(),
};
```

直到全部 JOIN 构造完成，才追加 WHERE：

```rust
if let Some(pred) = &bound.filter {
    plan = Self::Filter {
        input: Box::new(plan),
        predicate: pred.clone(),
    };
}
```

这段顺序正是 18.2 节语义推导的具体实现。请不要将其重写成“发现一个过滤条件就直接追加到最接近的 Scan”，也不要把 ON 与 WHERE 合并成一个布尔表达式丢给整个连接。

### 18.4.1 三张及更多表构成左深树

从实验数据中，用户的订单还可以关联快递信息：

```sql
SELECT u.id,o.id,d.code
FROM users u
LEFT JOIN orders o ON u.id=o.user_id
LEFT JOIN delivery d ON o.id=d.order_id
ORDER BY u.id,o.id,d.id;
```

Binder 为 delivery 分配 scope 2。逻辑计划按从左到右顺序形成：

```text
             LeftJoin (scope 1.id = scope 2.order_id)
              /              \
         LeftJoin          Scan(delivery)
          /    \
  Scan(users)   Scan(orders)
```

这是一棵左深树。最内侧的用户与订单连接是外层 delivery 连接的左输入；每次产生一行完整的前两表作用域之后，才继续扫描第三表。第一个连接是否匹配和第二个连接是否匹配是两个不同的状态，编译器必须为它们分配不同寄存器。

实际结果是：

```text
1|10|NULL
1|11|X
2|12|NULL
2|13|Y
2|13|Z
2|14|NULL
3|NULL|NULL
4|17|NULL
5|NULL|NULL
```

订单 13 有两个 delivery 行，所以进一步展开为两个查询结果。用户 3 的订单作用域已经是 NullRow。第二段 ON 在比较 NULL 与 order_id 时不会得到 True，因此 delivery 侧也补 NULL。两个连接各自履行左输入保留的规则。

如果将第二段 JOIN 改写为 INNER JOIN，整个关系的第二阶段就可以丢弃前一阶段补齐的订单行。该查询只返回 `1|11|X`、`2|13|Y`、`2|13|Z`。因此 INNER JOIN 与 LEFT JOIN 的结合顺序不能随意变化。任意优化器若计划重新排列连接树，先要处理外连接引入的 NULL 及其非交换性质。本书暂时保留 SQL 中声明的左深顺序，避免无依据的重排。

> **SQLite 内核揭秘**  
> 真实 SQL 优化器可以搜索多种连接次序，选择驱动表，决定某些等价谓词能否下推，并利用统计信息减少循环次数。本书实现的是一个易于逐步验证的局部规则规划器，而不是完整复刻 SQLite NGQP。保守地不改变连接次序是重要的正确性边界，不应把它伪装成全功能成本模型。

---

## 18.5 行上下文：把多个游标的当前位置提供给表达式

现在到了运行时数据表示。两个表分别在 Table B-Tree 的叶页中存储 Record，本书不会为了连接而重新编码一份临时的 SQLite Record，将所有用户字段和订单字段拼在一个不断复制增长的磁盘页面中。相反，我们把各表当前行表达为一个作用域向量。

`src/vdbe/expr_eval.rs` 定义：

```rust
pub type ScopeRows = Vec<Option<(RowId, Vec<Value>)>>;
```

这个类型看起来有些复杂，我们逐层拆开：

- Vec 的索引就是绑定期的 scope_idx，连接两张表时长度为 2，三张表时长度为 3。
- Some 中是一对 RowId 与已经解码的列值，代表此作用域当前指向真实物理记录。
- None 代表没有真实绑定行。典型情况是 LEFT JOIN 为右侧生成的 NULL 补齐行。
- 即使某个记录中的全部非主键列都为 Value::Null，也不应该因此把它切换成 None。它仍是一个存在的真实记录。

例如用户 2 与订单 12 匹配时，可以抽象地写成：

```text
scope 0: Some((rowid:2,  [NULL, "Bo"]))
scope 1: Some((rowid:12, [NULL, 2, NULL]))
```

这里 NULL 占位对应 INTEGER PRIMARY KEY 按磁盘格式存储在独立 rowid 中的情形，具体 Vec 内容以 Table B-Tree 的读取代码为准。对于补齐的用户 3：

```text
scope 0: Some((rowid:3, [NULL, "Cai"]))
scope 1: None
```

如果投影表达式访问 `o.id`，真实订单 12 会返回整数 12；而用户 3 的 None 会在检查 rowid 别名之前提前返回 NULL。

看看它在实际表达式代码中的处理：

```rust
BoundExpr::Column(col) => {
    let Some(Some((rowid, values))) = scopes.get(col.scope_idx) else {
        return Ok(Value::Null);
    };
    if col.is_rowid_alias {
        return Ok(Value::Integer(rowid.get()));
    }
    Ok(values.get(col.col_idx).cloned().unwrap_or(Value::Null))
}
```

这里的双层 Some 并不只是风格。有两种失败：向量下标不存在，或指定作用域存在但没有绑定真实行。正常的已绑定计划保证前者不发生；后者是外连接所需的表示。为了避免越界异常，表达式模块把二者均作为 NULL 返回。若调试发现绑定索引越界，这仍应被视为编译器不变量失效，不能因为查询没有 panic 就忽略。

### 18.5.1 将物理游标转换成逻辑作用域

VDBE 使用独立的游标数组，其中可能同时存在 Table、Index、Closed 等游标类型。它们不必按作用域的编号排列。如索引连接先打开右表索引和右表数据页，再打开外层表时，右表 scope 1 可能对应 cursor 1，而左表 scope 0 则对应 cursor 2。不能拿 scope 0 直接访问物理 cursor 0，因为该游标很可能是 Index 而不是用户表。

编译器持有：

```rust
scope_cursors: Vec<Option<usize>>
```

这里的下标仍是逻辑作用域，其元素是可选的物理游标编号。发射表达式指令时保存这个映射的快照；VM 运行 `EvalExpr` 时再通过它查找当前的游标内容。

`src/vdbe/vm.rs` 中实际的转换函数：

```rust
fn snapshot_scope_rows(
    &self,
    scope_cursors: &[Option<usize>],
) -> ScopeRows {
    scope_cursors
        .iter()
        .map(|opt_cur| {
            let cidx = (*opt_cur)?;
            match self.cursors.get(cidx)? {
                VmCursor::Table {
                    current: Some(pair),
                    null_row: false,
                    ..
                } => Some(pair.clone()),
                _ => None,
            }
        })
        .collect()
}
```

我们刻意要求 Table 类型、current 有值以及 null_row=false 三项同时成立。索引条目的当前键不能直接成为一个右表作用域；它通常只包括索引列和 rowid。只有真正取到右表完整记录时，所有投影列与 ON 条件才能读取它们。

表达式计算依次使用这个快照，无需依赖外界在处理下一行时的可变状态。这种方式易于理解也便于验证，但有成本：`pair.clone()` 会克隆当前行值，包含较长 TEXT/BLOB 时可能发生额外分配。高性能实现可以将一部分数据借用为只读视图或缓存在寄存器中；本书的当前教学实现用所有权清晰的快照简化生命周期管理。

### 18.5.2 NULLRow 是由游标状态产生的，不是 join 专用 Value

VM 处理 NullRow 指令时，如果指定游标仍为 Table，会把 current 设置为 None、null_row 设置为 true。随后投影或 WHERE 在拍摄作用域快照时读取 None。

需考虑一个实际细节：普通 NestedLoopJoin 的右侧 TableScan 在枚举结束后会先发射 Close，然后外连接分支再发射 NullRow。此时 VM 中游标已经标为 Closed，NullRow 的类型匹配不会改变它。这并不意味着补齐失败，因为作用域快照读取 Closed 同样得到 None。在索引连接中，右表游标跨外层循环保持打开，这时 NullRow 会真正清除右表 current。两条实现路径都必须产生相同的逻辑结果。

然而，这个安排有维护风险：如果以后修改了 `snapshot_scope_rows` 对 Closed 的解释，或让 `NullRow` 在非 Table 游标上直接抛错，就必须同时调整普通连接的 Close 顺序。这里建议读者将“补齐后的右作用域应当为 None”作为跨模块不变量写入测试，而不是只断言某个 opcode 被调用。

当进入下一次内层扫描时，Rewind 会清除 null_row 并读取新记录；SeekRowid 也会清除此标志。若忘记重置，用户 3 的补齐行就可能“污染”用户 4 的真实订单访问。用相邻的未匹配与匹配左行来测试此状态转换比只测试最后一个没有订单的用户更有价值。

---

## 18.6 编译 Nested Loop Join：让程序计数器替我们循环

前面已验证关系语义，现在要把算法写入 PhysicalPlan 与 VDBE。朴素连接只要求左右两个子计划能够逐行产生结果。相应的物理节点是：

```rust
NestedLoopJoin {
    kind: JoinKind,
    left: Box<PhysicalPlan>,
    right: Box<PhysicalPlan>,
    on: BoundExpr,
},
```

这不是一个存放所有输入行的结果集合。它保存如何生产左行、如何生产右行，以及如何判断当前行对。真正的循环程序由编译器生成。上一章的 `TableScan` 生成 OpenReadTable、Rewind 与 Next，现在只需将右侧的生成过程嵌入左侧的行处理回调。

### 18.6.1 静态生成过程与运行时执行过程

`compile_row_producer` 的签名值得细看：

```rust
fn compile_row_producer(
    &mut self,
    plan: &PhysicalPlan,
    on_row: &dyn Fn(&mut Self),
)
```

on_row 并不是在实际数据库行读取后由 Rust 直接调用的运行时函数。它是编译期的代码发射回调。调用它表示“请在这里发射每次产生行时所需的后续指令”。例如 TableScan 先产生 Rewind，再记录循环体入口，调用 on_row 发射循环体，然后产生 Next 跳回入口。这段 Rust 代码只执行一次，生成的 VM 指令在运行时执行多次。

同样地，在编译 NestedLoopJoin 时使用两层回调，就能生成嵌套的程序计数器循环。不会因为有 N 条用户记录就在编译时展开 N 次右侧输入计划。这一区别直接关系到查询计划的大小及其是否依赖数据量。

```text
编译时（一次）                         运行时（数据决定次数）
compile_row_producer(left)            外层循环
    生成 matched = 0                   当前左行 matched = 0
    compile_row_producer(right)        打开右游标并开始内层循环
        生成 EvalExpr(ON)                  读取当前右行并判断 ON
        生成 IfZero(skip)                    False / Unknown? 下一右行
        生成 matched = 1                     True: 标记
        on_row(...)                          执行后续算子
    若 kind == Left                    内层循环结束
        生成补齐分支                    只在没有 ON 匹配时补齐
```

注意，参与 Left 分支的 on_row 可能在代码发射时被调用两次，第一次为真实匹配路径生成后续程序，第二次为补齐路径生成后续程序。这不表示每条左行会产生两份结果：两个路径的运行时分支互斥，且补齐分支最多执行一次。

需要进一步优化程序尺寸时，可以将相同的生产后续代码共享于一个返回地址或公共块；当前实现以直接展开控制流使教学过程更容易跟踪。对于多层 LEFT JOIN，复制后续代码可能使程序体积增长，这是当前架构的真实代价之一。

### 18.6.2 固定数据，跟踪真实的 EXPLAIN 字节码

我们用一个独立的极小数据集查看完整的程序。前面的大型实验数据库仍然保留，不要在主实验库上删除表。

```bash
small="$lab/small.db"
"$mini" "$small" "
CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);
CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);
INSERT INTO users VALUES (1,'Ada'),(2,'Bo');
INSERT INTO orders VALUES (1,1,80),(2,1,150);
"
"$mini" "$small" "
EXPLAIN SELECT u.id,o.id FROM users u
LEFT JOIN orders o ON u.id=o.user_id AND o.amount>100;
"
```

这是没有 ORDER BY、没有索引时配套当前修订版显示的实际程序。为了便于复核，保留了真实的地址、寄存器编号和跳转目标。源码以后改变寄存器分配时，数字可能不同，控制流含义不会因此变化。

```text
plan
-- Physical Plan --
Project [id, id]
  NestedLoopJoin (Left)
    TableScan table=users alias=u root=Page(2)
    TableScan table=orders alias=o root=Page(3)

-- VDBE Bytecode --
addr  opcode
----  ------------------------------------------------------------
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  OpenReadTable { cursor: 0, root_page: PageId(2) }
0003  Rewind { cursor: 0, jump_if_empty: 21 }
0004  LoadConst { dest_reg: 3, value: Integer(0) }
0005  OpenReadTable { cursor: 1, root_page: PageId(3) }
0006  Rewind { cursor: 1, jump_if_empty: 14 }
0007  EvalExpr -> r[4]
0008  IfZero { reg: 4, target: 13 }
0009  LoadConst { dest_reg: 3, value: Integer(1) }
0010  EvalExpr -> r[1]
0011  EvalExpr -> r[2]
0012  ResultRow { start_reg: 1, count: 2 }
0013  Next { cursor: 1, jump_to: 7 }
0014  Close { cursor: 1 }
0015  IfNotZero { reg: 3, target: 20 }
0016  NullRow { cursor: 1 }
0017  EvalExpr -> r[1]
0018  EvalExpr -> r[2]
0019  ResultRow { start_reg: 1, count: 2 }
0020  Next { cursor: 0, jump_to: 4 }
0021  Close { cursor: 0 }
0022  Halt
```

此程序包含 23 个静态指令，在两条用户记录和两条订单记录上会反复运行其中一部分。地址 4 把寄存器 3 置 0，是匹配标记的初始化。地址 7 计算完整 ON 谓词，将结果写于 r[4]。随后地址 8 的 IfZero 对值进行 TruthValue 判断；不是 True 就跳到地址 13 的 Next。不要把 IfZero 的名字误认为只处理整数 0，它同时拒绝 SQL Unknown。

跟踪用户 1 时：

| 内层当前订单 | ON 值 | 重要控制流 |
|---|---|---|
| 1（80） | False | PC 7→8→13，读下一订单 |
| 2（150） | True | PC 7→8→9，matched=1；10–12 输出 1、2 |
| 内层耗尽 | 无 | PC 13→14→15，matched=1，因此跳过补齐分支到 20 |

跟踪用户 2 时，地址 4 重新令 matched=0。两条订单都不满足用户 ID 的条件，于是地址 9 从未执行。到达地址 15 时，IfNotZero 不跳转，顺序执行 NullRow 与两条投影指令。这时输出 `2|NULL`。随后外层 Next 发现 users 已读完，Close 并 Halt。

这种控制流可用如下简化图理解：

```text
outer_rewind
    |
    v
outer_row ---> matched=0 ---> inner_rewind
 ^                              |
 |                           inner_row <----------+
 |                              |                 |
 |                           eval ON              |
 |                   +----------+----------+      |
 |                   |                     |      |
 |                Not True               True     |
 |                   |                     |      |
 |                   |              matched=1     |
 |                   |                 emit       |
 |                   +----------+----------+      |
 |                              v                 |
 |                          inner_next ----------+
 |                              |
 |                            exhausted
 |                              |
 |               LEFT && matched=0 ?--yes-->null+emit
 |                              |                       |
 |                              +-----------------------+
 +-------------------------- outer_next
```

图中的 emit 代表继续把行交给后续关系算子。如果选择了 ORDER BY，它可能将行插入 Sorter；如果选择了 GROUP BY，则可能缓冲聚合输入；如果只选择投影，它会最终生成 ResultRow。Join 不必知道客户请求的所有后续功能。

### 18.6.3 回填地址与借用关系

在真正发射时，我们通常还不知道 skip_addr 应该跳到哪个 PC。这是编译器中很常见的问题：向前跳转的目标必须等后续代码全部产生后才能确定。

实际代码使用：

```rust
let skip_addr = inner.emit(Opcode::IfZero {
    reg: on_reg, target: 0,
});
inner.emit(Opcode::LoadConst {
    dest_reg: matched_reg,
    value: Value::Integer(1),
});
on_row(inner);
let after = inner.ops.len();
inner.ops[skip_addr] = Opcode::IfZero {
    reg: on_reg, target: after,
};
```

这种回填方式不依赖持有 `&mut inner.ops[skip_addr]` 跨越 on_row。若跨回调长期持有可变引用，而回调又可能向 Vec push 新元素，Vec 可能重新分配，旧引用就不再有效。Rust 的借用检查会阻止这样的写法。保存稳定的整数地址既是编译器中常见的实践，也是适合 Rust 所有权模型的解法。

注意 matched 必须在调用消费者之前被设置。不应该根据消费者是否实际产生了 ResultRow 决定是否标记；例如外层 WHERE 在 on_row 中丢弃全部符合 ON 的行时，当前左行仍有真实 ON 匹配。后续无论发生排序、LIMIT 或聚合，都不能改变其“在连接阶段曾经匹配”的事实。

### 18.6.4 SELECT 的 step 接口

第 14 章中的 `Vm::step()` 在执行到 ResultRow 时返回一行，并保留 PC、寄存器与游标状态。下一次调用 step 通常从 ResultRow 后继续，例如执行内层 Next；若该行已满足正 LIMIT 的最后一个额度，pc 已被设置为停机目标，下一次直接结束。没有必要每次请求下一行都从外层第一条记录重新开始。

`run()` 在 step 返回 StepResult::Row 时依次收集到 Vec，直到 Done。对于大规模查询，当前 run 接口会将结果全部保存，不能据此声称整个引擎是常数内存流式查询系统。不过基本连接控制流本身已经按行产生中间结果，后续可以构建真正的流式客户端接口。

我们同时维护两条观察路径：`EXPLAIN SELECT` 返回编译的字节码文本，正常 SELECT 则实际执行同类程序。检查 `tests/vdbe_execution.rs` 中针对真实 VM 执行的回归用例，可以避免“计划显示已经优化，但运行路径根本没有执行它”的假进步。

---

## 18.7 从 N×M 次比较到参数化索引查找

我们终于能够引入第 16 章的索引 B-Tree。目标不是改变 JOIN 的逻辑，而是在能够证明等价的情况下少看不可能匹配的右行。

继续使用小实验库，在索引出现前，前一条查询执行 NestedLoopJoin。添加索引：

```bash
"$mini" "$small" "CREATE INDEX ix_orders_uid ON orders(user_id);"
"$mini" "$small" "
EXPLAIN SELECT u.id,o.id FROM users u
LEFT JOIN orders o ON u.id=o.user_id AND o.amount>100;
"
```

```text
Project [id, id]
  IndexNestedLoopJoin (Left) right=orders using index=ix_orders_uid
    TableScan table=users alias=u root=Page(2)
```

此处并不是将右侧简化成完全独立的 IndexScan。每次用户的 ID 变化时，需要使用不同的查找键。这个键直到运行时读到左行后才能确定，所以称为参数化（parameterized）索引访问。

物理计划的具体变体保存以下数据：

```rust
IndexNestedLoopJoin {
    kind: JoinKind,
    left: Box<PhysicalPlan>,
    right_scope: usize,
    right_table: TableMeta,
    right_index: IndexMeta,
    left_key_expr: BoundExpr,
    on: BoundExpr,
},
```

其中 left_key_expr 可能是外层某列或更复杂的可求值表达式；on 保留原完整谓词。两者不能互相替代。

### 18.7.1 何时使用索引，何时拒绝

打开 `src/planner/optimizer.rs`，当前的规则选择器只在右计划是一张基础表扫描时尝试 IndexNestedLoopJoin。它枚举该表的索引，检查：

1. 索引是否至少有一列。
2. 首列排序是否为 ASC；首列 DESC 暂时不走该规则。
3. ON 的顶层 AND 合取项中，是否存在一个可匹配的等值条件。
4. 等值条件一边是否正好指向右侧 scope 的索引首列，另一边是否不引用该右 scope。
5. 左右表达式的亲和性是否存在当前规则明确不允许的危险组合。

其核心匹配位于 `match_equijoin_right_col`。它允许 `u.id=o.user_id` 与 `o.user_id=u.id` 两种写法，并通过 `expr_refs_scope` 递归判断用作查找键的表达式是否依赖右表。因为右表尚未读取，`o.user_id=o.amount` 不能作为由当前左行产生的动态查找键。

还要注意，`split_conjuncts` 只把 AND 拆开，不会把 OR 拆成几个独立的必需条件。例如：

```sql
SELECT u.id,o.id FROM users u LEFT JOIN orders o
ON u.id=o.user_id OR o.id=15
ORDER BY u.id,o.id;
```

即使有 orders(user_id) 索引，也不能根据 u.id 的等值前缀只返回 user_id 相同的订单，因为第二个分支使订单 15 对所有用户都成立；这条记录的 user_id 恰好还是 NULL。实测该查询在建索引后依然采用 NestedLoopJoin，结果有 11 行，其中订单 15 出现在所有五个用户的结果中。

相反，AND 条件允许寻找一个必要约束作为候选范围。对于 `P AND Q=True`，P 必然是 True。但由 P 找到的候选行不一定满足 Q，因此实际 VM 仍计算完整 ON。优化器首先追求候选集合不漏行；误入的候选可以由残余谓词排除，缺失的候选却无法凭空恢复。

### 18.7.2 动态键的运行时生命期

建索引后的真实 bytecode 如下。请在终端中将你的 EXPLAIN 与它对比，注意 cursor 编号发生了改变，scope 则没有改变。

```text
0000  Init { jump_to: 1 }
0001  Transaction { write: false }
0002  OpenReadIndex { cursor: 0, root_page: PageId(4), orders: [Asc] }
0003  OpenReadTable { cursor: 1, root_page: PageId(3) }
0004  OpenReadTable { cursor: 2, root_page: PageId(2) }
0005  Rewind { cursor: 2, jump_if_empty: 27 }
0006  LoadConst { dest_reg: 3, value: Integer(0) }
0007  EvalExpr -> r[4]
0008  ApplyAffinity { reg: 4, affinity: Integer }
0009  IdxSeek { cursor: 0, key_reg: 4, inclusive: true, jump_if_missing: 21 }
0010  IdxKeyCol { cursor: 0, col_idx: 0, dest_reg: 5 }
0011  IfKeyNotEq { reg: 5, key_reg: 4, target: 21 }
0012  IdxRowid { cursor: 0, dest_reg: 6 }
0013  SeekRowid { cursor: 1, rowid_reg: 6, jump_if_missing: 20 }
0014  EvalExpr -> r[7]
0015  IfZero { reg: 7, target: 20 }
0016  LoadConst { dest_reg: 3, value: Integer(1) }
0017  EvalExpr -> r[1]
0018  EvalExpr -> r[2]
0019  ResultRow { start_reg: 1, count: 2 }
0020  IdxNext { cursor: 0, jump_to: 10 }
0021  IfNotZero { reg: 3, target: 26 }
0022  NullRow { cursor: 1 }
0023  EvalExpr -> r[1]
0024  EvalExpr -> r[2]
0025  ResultRow { start_reg: 1, count: 2 }
0026  Next { cursor: 2, jump_to: 6 }
0027  Close { cursor: 2 }
0028  Close { cursor: 0 }
0029  Close { cursor: 1 }
0030  Halt
```

现在外层 users 使用 cursor 2，右表 orders 使用 cursor 1，索引使用 cursor 0。地址 7 评价 left_key_expr 得到本次用户 ID；地址 8 的 `ApplyAffinity` 调用 `comparison_key` 准备比较键。右列为数值亲和性时，已有整数保留原精度。地址 9 以 inclusive=true 定位第一个大于或等于该前缀的索引位置。

为什么随后还需要地址 11 的 `IfKeyNotEq`？因为 seek_prefix 的含义不是“精确找到全部等于 key 的结果”，而是 lower_bound。若找不到相等键却存在较大的键，IdxSeek 仍可以成功。当扫描到第一个前缀大于该键的条目，就必须离开当前内层循环。

索引条目只提供 rowid 及索引键，因此地址 12、13 从索引表提取 rowid 并真正回表。取得真实数据后地址 14、15 执行完整 ON，包括没有被索引覆盖的 o.amount>100。这一步保证金额不足的订单不会被标记为匹配。

将查找定位失败、不相等的扫描结束、找到一条记录却 ON 为 False 三种情况分开：

| 情况 | 跳转 | 结果 |
|---|---|---|
| NULL 键或不存在后续候选 | 9→21 | 处理当前左行的未匹配分支 |
| 找到的首键或推进后的键不再相等 | 11→21 | 停止此键的候选扫描 |
| 回表未找到当前 rowid | 13→20 | 当前实现跳过候选；完整性检查仍需识别索引损坏 |
| 完整 ON 结果非 True | 15→20 | 继续下一个索引条目，matched 不变 |
| 完整 ON 为 True | 16–19 | 标记已匹配并运行消费者，随后继续同键扫描 |

由此得到与普通双层循环同样的状态机。索引仅把需要尝试的右行范围缩小，LEFT JOIN 的 matched 寄存器和补齐规则没有任何变化。

### 18.7.3 重复键与内部节点都是候选的一部分

对于非唯一索引 `orders(user_id)`，两条 user_id=1 的记录分别具有自身 rowid。内部键的表示可在概念上写为 `(user_id,rowid)`。从 lower_bound 开始沿游标遍历，可以遇到所有首列相等的记录，再由 IfKeyNotEq 退出。只要遇到第一条记录就停止会漏掉一对多结果，而只取叶子页的做法则违反第 16 章的 SQLite 索引 B-Tree 布局规则，因为索引内部节点同样保存真实索引键。

`IndexBtreeCursor::seek_prefix` 在每次搜索前清除旧路径栈及访问状态。之后按当前页的 cell_count 二分查找，根据 key prefix 选择子页或叶子页条目。当前页若为 IndexInterior，会沿左孩子或最右孩子下降；后续 advance 能在中序遍历中经过内部条目。因此同键组可以跨越页边界或包含内部节点。

当前优化规则也允许复合索引首列 ASC 的前缀查找。在新的内存库中做一次对照。先跳过建索引语句执行查询，随后建索引并重复查询。

```sql
CREATE TABLE a(x INTEGER);
CREATE TABLE b(y INTEGER,z INTEGER);
INSERT INTO a VALUES(1),(2);
INSERT INTO b VALUES(1,7),(1,7),(1,8),(3,4);
CREATE INDEX ix2 ON b(y ASC,z DESC);
SELECT a.x,b.z FROM a LEFT JOIN b ON a.x=b.y ORDER BY a.x,b.z;
```

对等值条件 a.x=b.y 而言，首列 y 相等的条目是有界连续区间，z 可以具有不同排序方向，不影响按 y 的前缀匹配。建索引前后都得到 `1|7`、`1|7`、`1|8`、`2|NULL` 四行。但这并不意味着任意复合条件都被转化为多列 seek，本实现只提取首列访问路径。

---

## 18.8 明确区分 SQL 相等与存储键相等

如果只有两个表的 ID 都声明为 INTEGER，索引连接似乎总可以这样实现：求出左值，转换成右索引列的类型，然后搜索相等的键。然而 SQLite 的动态类型系统使这条经验并不总是成立。

### 18.8.1 一个足够小的反例

在新数据库执行：

```bash
aff="$lab/affinity.db"
"$mini" "$aff" "
CREATE TABLE a(x INTEGER);
CREATE TABLE b(y TEXT);
INSERT INTO a VALUES(1);
INSERT INTO b VALUES('01'),('1'),('1.0'),('x');
"
"$mini" "$aff" "
SELECT a.x,b.y FROM a LEFT JOIN b ON a.x=b.y
ORDER BY b.y;
"
```

结果体：

```text
1|01
1|1
1|1.0
```

原因是比较表达式的一边为数值亲和性的列，另一边为 TEXT 亲和性的列；在 SQL 比较时，能够按数值解释的文本会参与数值比较。这里 '01'、'1'、'1.0' 都能表示 1。

但索引的 TEXT 键存储的是文本，而不是所有可被解释为数字 1 的字符串的等价类。尝试使用文本键 '1'，在按 BINARY 排序的索引中查找一个前缀，就会跳过 '01' 和 '1.0'。残余 ON 谓词最多能验证被读到的 '1'，不能恢复其他两条遗漏记录。

因此我们不做这种优化。现在创建索引并查看计划：

```bash
"$mini" "$aff" "CREATE INDEX ix ON b(y);"
"$mini" "$aff" "
EXPLAIN SELECT a.x,b.y FROM a
LEFT JOIN b ON a.x=b.y ORDER BY b.y;
"
```

实际计划仍为：

```text
Sort (keys=1)
  Project [x, y]
    NestedLoopJoin (Left)
      TableScan table=a alias=a root=Page(2)
      TableScan table=b alias=b root=Page(3)
```

继续运行同一个 SELECT，会得到与建索引前相同的三行。这就是本书新版 `tests/new_review.rs` 的 `mixed_join` 回归用例试图保护的情形。

> **动手与 sqlite3 互测**  
> 观察在没有数据库索引时，SQL 结果往往正确；如果就此停止测试，便发现不了问题。之后分别用建前、建后的数据库执行完全相同的查询，与官方 SQLite 的输出三方比较。不要只断言某个优化节点名称出现；在不应该优化的情形，节点名称不出现才是正确的结果。

### 18.8.2 另一种方向为何有机会优化

以下三个实验分别用新的 `:memory:` 库，避免重复建表。先让 a.x 为 TEXT，b.y 为 INTEGER。

```sql
CREATE TABLE a(x TEXT);
CREATE TABLE b(y INTEGER);
INSERT INTO a VALUES('01'),('1'),('x'),(NULL);
INSERT INTO b VALUES(1),(2),(NULL);
CREATE INDEX ix ON b(y);

SELECT a.x,b.y FROM a LEFT JOIN b ON a.x=b.y
ORDER BY a.x,b.y;
```

在独立的新数据库测试，结果为：

```text
NULL|NULL
01|1
1|1
x|NULL
```

此时右侧索引存放数值键，左值 '01' 与 '1' 都可变为数值查找键 1，不需要枚举右侧不同字符串表示。实际计划选择 IndexNestedLoopJoin，残余比较继续参与执行。对于不构成合法数值的 'x'，不能无条件当作数值 0；转换逻辑应保留不能无损转换的值，避免把它配到数值 0 的记录上。

`src/planner/optimizer.rs` 的规则对方向进行判断：右索引列为 Text 或 Blob，左表达式为 Integer、Real 或 Numeric affinity，则继续寻找其他索引或回落普通循环。应将此视为当前实现中的保守防线，而非已经证明覆盖任意表达式、任意自定义排序规则的完备类型系统。

### 18.8.3 NULL 键如何避免错误匹配

索引排序中的 NULL 是可排序的存储类别，两个 NULL 键可以处于同一等价位置。但 ON 使用普通等号时，`NULL=NULL` 应当为 Unknown。若把索引内部的存储相等直接用作是否匹配的条件，就会把 NULL 连接键当作正常相等键。

当前 VM 的 IdxSeek 遇到 Value::Null 会直接跳向 jump_if_missing。其完整 ON 求值也遵循 SQL 三值逻辑。以下是独立可复核实验：

```sql
CREATE TABLE a(x INTEGER);
CREATE TABLE b(y INTEGER);
INSERT INTO a VALUES(1),(NULL);
INSERT INTO b VALUES(1),(NULL);
CREATE INDEX ix ON b(y);

SELECT a.x,b.rowid,b.y
FROM a LEFT JOIN b ON a.x=b.y
ORDER BY a.x,b.rowid;
```

```text
NULL|NULL|NULL
1|1|1
```

第一行的右 rowid 必须为 NULL，不是 b 中 NULL 值记录的真实 rowid=2。用 rowid 多投影一列才能看出来。如果测试只查两个连接键，会得到同样显示为 NULL|NULL 的假阳性结果，从而漏掉错误。这说明构造能观察算法状态的测试数据，比单纯增加用例数量更重要。

### 18.8.4 大整数比较不能先舍入再决定匹配

第 13 章已经讨论过 2^53 边界。连接优化继续必须保护这一边界，因为 `9007199254740992` 和 `9007199254740993` 都可能在转换到 f64 后出现相同浮点表示。

以左表 INTEGER、右表 REAL 建立数据：

```sql
CREATE TABLE a(x INTEGER);
CREATE TABLE b(y REAL);
INSERT INTO a VALUES(9007199254740993),(9007199254740992);
INSERT INTO b VALUES(9007199254740992.0);
CREATE INDEX ix ON b(y);

SELECT a.x,b.rowid FROM a LEFT JOIN b ON a.x=b.y
ORDER BY a.x,b.rowid;
```

在本章的验证运行中，有无索引时都与官方 SQLite 一致：

```text
9007199254740992|1
9007199254740993|NULL
```

这里的 `comparison_key` 保留两个不同的整数键，完整 ON 再比较原始表达式中的值。旧实现若先把所有数字强转 f64，再判断候选是否匹配，就会把第二条左行错误连接到 rowid 1。

这也说明“命中索引”不等于“查询条件成立”。将物理键排序器用于候选选择，将三值表达式求值器用于真实匹配，职责才不会互相覆盖。

---

## 18.9 复杂度、资源与尚未实现的优化

设左输入产生 N 行，右输入有 M 行。一条普通 NestedLoopJoin 最坏需要执行 N×M 次 ON 求值。不考虑输出物化和其他算子时，外层仅需保持一条外行，内层以游标遍历，在树高及当前记录大小上的运转空间远小于预先将笛卡尔积全部物化。但当前 `snapshot_scope_rows` 会克隆值，表游标在普通连接的每次内层扫描都要重新定位，实际运行时间还包括页面访问、解析与分配。

索引连接以左行作为参数进行 B-Tree 定位。若第 i 个左行的等值候选数为 kᵢ，而右表的索引高度和表树高度分别记为 hᵢₓ 与 hₜ，则主要访问成本可粗略写作：

```text
N 次索引定位
+ Σ kᵢ 次候选访问
+ Σ kᵢ 次按 rowid 回表
≈ O(N h_ix + Σ k_i * (1+h_t))
```

这是理想化的访问成本模型，并不是测得的设备耗时。索引存在溢出页、重复键跨度与缓存命中率等影响，编译器的回表及 Row 克隆也有实在开销。如果大量左行和右行都共享相同的键，Σ kᵢ 仍可能接近 N×M，索引不会消灭实际需要输出的结果行。

对于本章的实验数据，右表有 8 行、左表有 5 行，朴素循环最多执行 40 次 ON。以等值索引连接时，user_id=1 有 2 个候选、2 有 3 个、4 有 1 个，3、5 没有相等候选，因此完整 ON 的候选数为 6。这里没有把索引边界探测和回表页读算作 ON 比较次数，不应把“6 与 40 的比值”宣称为真实运行速度提升。

什么时候应该进一步实现 Hash Join？当等值连接规模较大、内存允许，而且查找键能证明与 SQL 等价语义一致时，可以考虑建立构建侧哈希表，用探测侧逐行查找所有相等记录。可是动态类型、NULL 及重复键仍需妥善处理，LEFT JOIN 也必须保护逻辑上的左输入，即使成本模型想选择另一侧作为哈希构建侧。

什么时候考虑 Merge Join？两路输入保证在兼容的比较规则下有序时可以同步推进，避免每个外行都重新定位索引；遇到重复键组时需要保留组内多个记录并产生所有组合。真实引擎还需要处理非等值、溢出与自定义 collation。当前项目没有实现这两个算子，不能把它们写进已经支持的特性列表。

更重要的是，我们已经有能够对照的朴素执行基线。以后每增加一种物理访问路径，应先与朴素算法和官方 SQLite 对照，再讨论性能。保留可解释的正确性基线，往往比过早拆掉朴素版本更有价值。

---

## 18.10 动手验收：同时检查 SQL 结果、访问路径与持久化

完成所有源码阅读后，我们将本章的实验整理成一个可重复的小型对照矩阵。它不修改项目中的测试文件，也不使用用户原有数据库；在 `ch24` 仓库根目录运行，先按 18.1.1 构建 CLI。

下面是 Python 3 驱动脚本。依赖系统 sqlite3 和之前已经构建的 mini-sqlite CLI。脚本中每条查询都有足够的 ORDER BY，使本次输出顺序有可比性；两条完全相同的投影行即使交换位置也不改变比较结果。更复杂的数据（含文本中的竖线或换行）应采用类型明确的 API 级结果比较，不能把 CLI 字符串分隔协议当成通用序列化格式。

```python
import pathlib
import subprocess
import tempfile

mini = str(pathlib.Path("target/debug/mini-sqlite").resolve())

setup = """
CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);
CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);
INSERT INTO users VALUES(1,'Ada'),(2,'Bo'),(3,'Cai'),(4,'Dee'),(5,'Eli');
INSERT INTO orders VALUES(10,1,60),(11,1,150),(12,2,NULL),
    (13,2,150),(14,2,150),(15,NULL,200),(16,99,200),(17,4,20);
CREATE TABLE delivery(id INTEGER PRIMARY KEY,order_id INTEGER,code TEXT);
INSERT INTO delivery VALUES(1,11,'X'),(2,13,'Y'),(3,13,'Z');
"""

queries = [
    "SELECT u.id,o.id,o.amount FROM users u JOIN orders o "
    "ON u.id=o.user_id ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id AND o.amount>100 ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.amount>100 ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.amount IS NULL ORDER BY u.id,o.id;",
    "SELECT u.id FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.id IS NULL ORDER BY u.id;",
    "SELECT u.id,o.id,d.code FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id "
    "LEFT JOIN delivery d ON o.id=d.order_id ORDER BY u.id,o.id,d.id;",
    "SELECT u.id,o.id,d.code FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id "
    "JOIN delivery d ON o.id=d.order_id ORDER BY u.id,o.id,d.id;",
    "SELECT u.id,COUNT(*),COUNT(o.id),COUNT(o.amount) FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id GROUP BY u.id ORDER BY u.id;",
    "SELECT a.id,b.id FROM users a JOIN users b "
    "ON a.id<b.id ORDER BY a.id,b.id;",
    "SELECT u.id,o.amount FROM users u LEFT JOIN orders o ON u.id=o.user_id "
    "WHERE u.id=2 AND o.amount=150 ORDER BY u.id,o.amount;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o ON 0 ORDER BY u.id;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o ON 1 "
    "WHERE o.id=10 ORDER BY u.id;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id OR o.id=15 ORDER BY u.id,o.id;",
]

def run(args):
    res = subprocess.run(args, capture_output=True, text=True, check=True)
    # CLI 的 REPL 可能将 SQL 错误写入 stderr，不可忽略。
    if res.stderr.strip():
        raise RuntimeError(res.stderr)
    return res.stdout

with tempfile.TemporaryDirectory() as d:
    a = str(pathlib.Path(d) / "mini.db")
    b = str(pathlib.Path(d) / "ref.db")

    def run_mini(sql):
        return run([mini, a, sql])

    def run_ref(sql):
        return run([
            "sqlite3", "-batch", "-bail", "-init", "/dev/null",
            "-nullvalue", "NULL", b, sql
        ])

    run_mini(setup)
    run_ref(setup)
    n = 0
    for has_index in [False, True]:
        if has_index:
            idx = ("CREATE INDEX ix_orders_uid ON orders(user_id);"
                   "CREATE INDEX ix_delivery_order ON delivery(order_id);")
            run_mini(idx)
            run_ref(idx)
        for q in queries:
            # Mini-SQLite CLI 输出表头，而 sqlite3 默认无表头。
            body = run_mini(q).splitlines()[1:]
            expected = run_ref(q).splitlines()
            if body != expected:
                raise AssertionError((q, body, expected))
            n += 1
        print("indexed =", has_index, "passed =", len(queries))
    print("total:", n)
    # 每次 CLI 成功返回前都会调用 close_for_handoff，
    # 所以官方 sqlite3 可在离线交接边界执行文件完整性检查。
    print(run(["sqlite3", "-batch", "-bail", "-init", "/dev/null",
               a, "PRAGMA integrity_check;"]).strip())
```

本机以 SQLite 3.55.0 为参照，建索引前后各运行同一组 14 条查询，实测输出如下。

```text
indexed = False passed = 14
indexed = True passed = 14
total: 28
ok
```

如果失败了，优先切换是否创建索引来判断问题属于连接算法本身还是索引优化。若两种访问路径都错误，首先检查 Binder、ON 求值和作用域传播。若只有带索引查询错误，优先检查动态键亲和性、范围跳转、重复键扫描、回表或索引内部节点枚举。若输出只在存在 ORDER BY 时出错，继续检查 Sorter 与投影寄存器边界，而不要在 JOIN 循环中临时添加一段排序逻辑。

### 18.10.1 CI 中的实际 Rust 回归测试

仓库包含已有的差分测试，执行：

```bash
cargo test --offline --locked --test differential
cargo test --offline --locked --test new_review mixed_join
cargo test --offline --locked --test vdbe_execution
```

这组整库回归测试在 `ch24` 运行。

`tests/differential.rs` 对无序 JOIN 查询使用了保留重复计数的多重集合比较，核心方法：

```rust
fn to_multiset(rows: &[String]) -> BTreeMap<&str, usize> {
    let mut m = BTreeMap::new();
    for r in rows {
        *m.entry(r.as_str()).or_insert(0) += 1;
    }
    m
}
```

注意，它没有使用集合去重，没有要求没有 ORDER BY 的 SQL 必须按某个物理顺序返回。其他测试中包含主键、索引维护、SQLite 文件完整性和 VDBE 执行的检查，将 JOIN 与存储和字节码串在一起。

可补充以下边界测试（本章以独立临时库进行对照实验）：

| 试验 | 访问路径或语义预期 |
|---|---|
| 首列 ASC、后列 DESC 的复合索引 | 可用首列前缀的 IndexNestedLoopJoin |
| 首列 DESC 的索引 | 当前规则回退 NestedLoopJoin |
| 空右表 + 非空左表 | 每条左行产生一条补齐行 |
| 空左表 + 非空右表 | 无结果 |
| 两边连接列都含 NULL | NULL 不在普通等值连接中匹配 |
| INTEGER 左、TEXT 右、右侧有索引 | 回退普通循环，不漏 '01' |
| TEXT 左、INTEGER 右、右侧有索引 | 可按数值候选定位，完整 ON 重检 |
| 2^53 邻近整型/浮点边界 | 保证相邻大整数没有错误匹配 |

这些用例说明的是具体数据、具体条件与当前运行路径的证据，不代表任意 SQL 都已验证。

---

## 18.11 连接之后的聚合与下一章的衔接

现在把 JOIN 输出看成下一条关系算子的输入。最后检查一个业务统计：

```sql
SELECT u.id,COUNT(*),COUNT(o.id),COUNT(o.amount)
FROM users u LEFT JOIN orders o ON u.id=o.user_id
GROUP BY u.id ORDER BY u.id;
```

```text
1|2|2|2
2|3|3|2
3|1|0|0
4|1|1|1
5|1|0|0
```

COUNT(*) 统计左连接后的输入行数；用户没有订单也有一条补齐行，所以是 1。COUNT(o.id) 忽略 NULL，可表示匹配的订单数量。COUNT(o.amount) 忽略空的金额值，因此用户 2 有 3 笔订单但只有 2 笔存在金额。这三种计数的差异来自本章建立的行语义，而不是聚合器另外识别了 LEFT JOIN。

下一章实现 Sort、Distinct 和 SortGroupAggregate。JOIN 不需要为每个新消费者改变内部算法：其唯一输出协议是当前行的作用域向量。在编译期给 Join 连接不同 on_row 回调，就可以把同一正确的行产生过程用于投影、过滤或聚合。

回顾本章的一条核心原则：先经过真实 ON 判断，再决定是否生成 NULL 补齐行，最后交给其他算子；索引只能替换右侧候选访问路径而不能改变这一原则。读者应能从下面这条链路说明一个查询为何得到某个特定结果：

```text
Parser: JoinClause(kind, right, on)
  → Binder: scope_idx + col_idx + affinity
  → LogicalPlan: Join 处于 Filter 下方
  → PhysicalPlan: NestedLoopJoin 或 IndexNestedLoopJoin
  → Compiler: 循环、跳转回填、matched 寄存器
  → Vm: 按当前游标拍摄作用域快照、执行完整 ON、补齐 None
  → Project / Filter / SortGroupAggregate
```

如果在以后修改查询优化器时发现一个更聪明的算法，先从这条链路明确说明它只改变哪一层。使用性能基准之前，先用本章的反例验证连接的行数、NULL 状态、重复计数与官方 SQLite 结果。一个数据库最重要的承诺不是它使用了哪一种高级算法，而是无论访问路径如何改变，用户得到的仍然是同一条 SQL 所描述的结果。

### 思考练习

1. 删掉普通循环中每个左行开始时的 `matched=0`。若第一个用户恰好有订单，而第二个用户没有，请手工推导遗漏的结果行。恢复代码后写出能观察该错误的最小数据集。
2. 在 IndexNestedLoopJoin 中，把 matched 置 1 的位置移到 SeekRowid 之前。用户 4 的低金额订单通过了键检查但是不通过完整 ON，此时外连接结果将如何损坏？
3. 将 `o.amount IS NULL` 当作未匹配检测语句用于订单系统，给出一个会误报的真实订单例子。为什么使用右表 rowid 检查更合适？
4. 为一个 1000 行重复连接键的右表建立索引，用相同 SELECT 分别执行建索引前后的差分检查。结果记录数应如何变化？索引游标遗漏内部节点会导致什么可观察错误？
5. 实现一个安全的谓词下推规则前，先区分 ON 内部条件和外层 WHERE 条件，再尝试构造一个 LEFT JOIN 反例。把你无法证明的规则保留在未实现列表中。

这些练习的目标不是扩大功能清单，而是让关系代数、文件格式和虚拟机三部分真正成为一套可以互相验证的工程实现。

## 阶段源码实验

在干净的学习副本内切换到 `ch18`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch18
cargo test --offline --locked --test chapter_18
cargo test --offline --locked
```

下面是 `ch18` 中的 `tests/chapter_18.rs` 全文。

```rust
use mini_sqlite::{
    catalog::Catalog,
    planner::build_physical_plan,
    sql::{Statement, binder::bind_select, parse_one_statement},
    storage::{FileStorage, Pager},
    vdbe::{Vm, compile_plan_to_bytecode},
};
use std::{process::Command, sync::Arc};
use tempfile::NamedTempFile;
#[test]
fn left_join_unmatched() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE a(x); CREATE TABLE b(y); INSERT INTO a VALUES(1),(2); INSERT INTO b VALUES(2)").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT a.x,b.y FROM a LEFT JOIN b ON a.x=b.y").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(p, &reader);
    let r = vm.run().unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][1], mini_sqlite::types::Value::Null);
}

#[test]
fn left_join_boolean_result_alias_is_not_constant() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE a(x); CREATE TABLE b(y); INSERT INTO a VALUES(0),(1); INSERT INTO b VALUES(8)").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT a.x AS true,b.y FROM a LEFT JOIN b ON true").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let result = Vm::new(compile_plan_to_bytecode(&plan, bound.tables.len()), &reader)
        .run()
        .unwrap();
    assert_eq!(result.to_sqlite_list(), "0|NULL\n1|8");
}

#[test]
fn left_join_limit_halts_all_streaming_branches() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE l(id INTEGER PRIMARY KEY); CREATE TABLE r(id INTEGER PRIMARY KEY,x); INSERT INTO l VALUES(1),(2),(3); INSERT INTO r VALUES(2,X'41'),(3,X'FF')").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT r.x||'' FROM l LEFT JOIN r ON l.id=r.id LIMIT 1 OFFSET 1")
            .unwrap()
    else {
        panic!()
    };
    let b = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &b);
    let r = Vm::new(compile_plan_to_bytecode(&plan, b.tables.len()), &p)
        .run()
        .unwrap();
    assert_eq!(r.to_sqlite_list(), "A");
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
