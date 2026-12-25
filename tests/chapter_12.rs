use mini_sqlite::sql::{Statement, parse_one_statement};
#[test]
fn parse_pratt() {
    let s = parse_one_statement("SELECT 1+2*3").unwrap();
    assert!(matches!(s, Statement::Select(_)));
    assert!(parse_one_statement("SELECT (1 +").is_err());
}

#[test]
fn duplicate_primary_key_clause_rejected() {
    assert!(parse_one_statement("CREATE TABLE t(a INTEGER PRIMARY KEY PRIMARY KEY);").is_err());
}

#[test]
fn ddl_accepts_quoted_but_rejects_bare_reserved_identifiers() {
    assert!(parse_one_statement("CREATE TABLE t(default TEXT)").is_err());
    assert!(parse_one_statement("CREATE INDEX between ON t(a)").is_err());
    assert!(matches!(
        parse_one_statement(r#"CREATE TABLE "select"("default" TEXT)"#).unwrap(),
        Statement::CreateTable(_)
    ));
    assert!(matches!(
        parse_one_statement(r#"CREATE INDEX "between" ON "select"("default")"#).unwrap(),
        Statement::CreateIndex(_)
    ));
}

#[test]
fn comparison_before_equality() {
    use mini_sqlite::sql::{BinaryOp, Expr};
    let Statement::Delete(delete) = parse_one_statement("DELETE FROM t WHERE x=y<z").unwrap()
    else {
        panic!("expected DELETE")
    };
    let Some(Expr::Binary {
        op: BinaryOp::Eq,
        right,
        ..
    }) = delete.filter
    else {
        panic!("expected equality at the root")
    };
    assert!(matches!(
        *right,
        Expr::Binary {
            op: BinaryOp::Lt,
            ..
        }
    ));
}

#[test]
fn declared_type_retains_sql_span_and_rejects_unsound_quoted_forms() {
    let Statement::CreateTable(table) =
        parse_one_statement("CREATE TABLE t(x FOO /* TEXT */ BAR)").unwrap()
    else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(table.columns[0].declared_type, "FOO /* TEXT */ BAR");
    assert!(parse_one_statement(r#"CREATE TABLE t(x "FOO" "TEXT")"#).is_err());
    assert!(parse_one_statement(r#"CREATE TABLE t(x "")"#).is_err());
}

#[test]
fn exact_minimum_and_contextual_boolean_parse() {
    use mini_sqlite::{
        sql::{Expr, ast::SelectItem},
        types::Value,
    };
    let Statement::Select(q) =
        parse_one_statement("SELECT -(+9223372036854775808), true, t.false FROM t").unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        &q.projection[0],
        SelectItem::Expr {
            expr: Expr::Literal(Value::Integer(i64::MIN)),
            ..
        }
    ));
    assert!(matches!(
        &q.projection[1],
        SelectItem::Expr {
            expr: Expr::Boolean(true),
            ..
        }
    ));
    assert!(
        matches!(&q.projection[2],SelectItem::Expr{expr:Expr::Column{table:Some(t),name},..} if t=="t"&&name=="false")
    );
    assert!(parse_one_statement("CREATE TABLE t(true INTEGER,false TEXT)").is_ok());
}

#[test]
fn join_and_offset_require_their_own_leading_clauses() {
    for sql in [
        "SELECT 1 JOIN missing_table ON 0",
        "SELECT 1 LEFT JOIN missing_table ON 1",
        "SELECT 1 OFFSET 1",
    ] {
        assert!(parse_one_statement(sql).is_err(), "{sql}");
    }
    assert!(parse_one_statement("SELECT 1 LIMIT -1 OFFSET 1").is_ok());
    assert!(parse_one_statement("SELECT a.x FROM a JOIN b ON a.x=b.y").is_ok());
}
