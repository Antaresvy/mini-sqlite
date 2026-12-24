# 第 12 章：递归下降 + Pratt 算符优先语法分析器（AST）

## 12.1 语句用递归下降，表达式用 Pratt 绑定强度

SQL 语句本身是规整的 LL(1) 结构（看到 `SELECT` / `INSERT` / `UPDATE` / `DELETE` / `CREATE` 就知道走哪个分支），非常适合递归下降；但表达式里的运算符优先级（`OR < AND < 比较/IS NULL < || < + - < * / % < 一元 - / NOT`）如果写成 8 层嵌套函数会非常冗长。**Pratt Parser** 用一张极简的绑定强度表（`infix_binding_power`）把所有二元运算符压进一个 30 行循环：

```rust
fn infix_binding_power(tok: &Token) -> Option<(BinaryOp, u8, u8)> {
    match tok {
        Token::Or    => Some((BinaryOp::Or,  10, 11)), // 左结合: r_bp = l_bp + 1
        Token::And   => Some((BinaryOp::And, 20, 21)),
        Token::Eq    => Some((BinaryOp::Eq,  30, 31)),
        Token::Plus  => Some((BinaryOp::Add, 50, 51)),
        Token::Star  => Some((BinaryOp::Mul, 60, 61)),
        _ => None,
    }
}
```

> **🦀 Rust 惯用法与避坑：为什么 `Expr` 递归枚举必须用 `Box<Expr>`？**
> Rust 需要在编译期确定每个类型的字节大小。如果 `Binary { left: Expr, right: Expr }` 直接内嵌自己，类型大小会无限膨胀（`E0072: recursive type has infinite size`）。用 `Box<Expr>` 把子表达式放到堆上，枚举大小瞬间固定为几十字节。

## 12.2 保存 DDL 原文 `raw_sql`

执行 `CREATE TABLE` 或 `CREATE INDEX` 时，我们在 `Token::Create` 起始处记下 `start_byte`，在闭合括号 `)` 处记下 `end_tok.span.end`，直接截取 `self.src[start_byte..end_tok.span.end]` 作为 `raw_sql` 写入 Page 1 的 `sqlite_schema`！这样官方 `sqlite3` 的 `.schema` 看到的永远是原汁原味的 DDL 语句。本章对应 Git Tag：`ch12-pratt-parser`。
