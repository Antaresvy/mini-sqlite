//! SQLite CLI is the oracle, including storage classes and execution failures.
use std::cmp::Ordering;
use std::process::{Command, Output};

use mini_sqlite::database::Database;
use mini_sqlite::sql::collation::Collation;
use mini_sqlite::sql::comparison::{CmpOp, compare_storage_values, eval_sql_comparison};
use mini_sqlite::sql::truth::TruthValue;
use mini_sqlite::types::Value;

fn sqlite(sql: &str) -> Output {
    Command::new("sqlite3")
        .args([
            "-init",
            "/dev/null",
            "-bail",
            "-batch",
            "-nullvalue",
            "NULL",
            ":memory:",
            sql,
        ])
        .output()
        .expect("SQLite CLI required for differential test")
}

fn scalar(setup: &str, expr: &str, from: &str) {
    let db = Database::open_in_memory().unwrap();
    if !setup.is_empty() {
        db.execute(setup).unwrap();
    }
    let sql = format!("select {expr} {from}");
    let oracle = sqlite(&format!("{setup} select typeof({expr}), {expr} {from};"));
    let result = db.execute(&sql);
    if !oracle.status.success() {
        assert!(
            result.is_err(),
            "{sql}: engine accepted SQL rejected by SQLite: {result:?}"
        );
        return;
    }
    let stdout = String::from_utf8(oracle.stdout).unwrap();
    let expected = stdout.trim_end_matches('\n');
    let (kind, repr) = expected.split_once('|').unwrap();
    let actual = &result.unwrap().rows[0][0];
    match (kind, actual) {
        ("null", Value::Null) => {}
        ("integer", Value::Integer(i)) => assert_eq!(*i, repr.parse::<i64>().unwrap(), "{sql}"),
        ("real", Value::Real(f)) => {
            let target = repr.parse::<f64>().unwrap();
            assert!(
                *f == target
                    || (target.is_finite()
                        && f.is_finite()
                        && (*f - target).abs() <= target.abs().max(1.0) * f64::EPSILON * 2.0),
                "{sql}, SQLite={target}, engine={f}"
            );
        }
        _ => panic!("{sql}: SQLite={expected}, engine={actual:?}"),
    }
}

#[test]
fn arithmetic_uses_checked_i64_and_sqlite_result_types() {
    for expression in [
        "-9223372036854775808",
        "(-9223372036854775807 - 1) / -1",
        "-9223372036854775808 / -1",
        "-9223372036854775808.0 / -1",
        "(-9223372036854775807 - 1) % -1",
        "-'-9223372036854775808'",
        "9223372036854775807 + 1",
        "-9223372036854775808 - 1",
        "9223372036854775807 * 2",
        "7 / -2",
        "5 / 0",
        "5.0 / 0",
        "NULL / 2",
        "NULL + 1",
        "+'2'",
    ] {
        // unary + on text is tested separately below via result value
        if expression == "+'2'" {
            let db = Database::open_in_memory().unwrap();
            assert!(
                matches!(&db.execute("select +'2'").unwrap().rows[0][0], Value::Text(t) if t == "2")
            );
            continue;
        }
        scalar("", expression, "");
    }
}

#[test]
fn arithmetic_prefix_and_affinity_are_distinct() {
    for expression in [
        "'5.0' / 2",
        "'5e0' / 2",
        "'5e1x' + 1",
        "'5.0abc' + 1",
        "'1e+' + 1",
        "'-3e-1suffix' + 1",
        "' inf ' + 1",
        "'9223372036854775806x' + 1",
        "x'32ff' + 1",
        "x'20' + 1",
        "'1e999' + 1",
    ] {
        scalar("", expression, "");
    }
    scalar(
        "create table n(x numeric);insert into n values('5.0');",
        "x / 2",
        "from n",
    );
    scalar(
        "create table n(x numeric);insert into n values(' 1e999 ');",
        "x + 0",
        "from n",
    );
}

#[test]
fn remainder_truncates_integer_values_before_calculation() {
    for expression in [
        "5.5 % 2",
        "5 % 2.0",
        "-5.5 % 2",
        "5.5 % -2",
        "5.5 % 0.5",
        "5 % -0.5",
        "'6e1' % 7",
        "6e1 % 7",
        "'9223372036854775806.0' % 2",
        "'9223372036854775808' % 3",
        "'-9223372036854775809' % 3",
        "x'352e35' % 2",
        "1e100 % 3",
        "-1e100 % 3",
        "1e999 % 3",
        "NULL % 2",
    ] {
        scalar("", expression, "");
    }
}

#[test]
fn sum_overflow_is_not_silently_changed_to_real() {
    for values in [
        "(9223372036854775807),(1)",
        "(-9223372036854775808),(-1)",
        "(9223372036854775807),(1),(-1)",
        "(9223372036854775807),(-1),(1)",
        "(0.0),(9223372036854775807),(1)",
        "(9223372036854775807),(1),(0.0)",
        "(9223372036854775807),(1),(0.0),(-9223372036854775807)",
        "(NULL),(NULL)",
    ] {
        let setup = format!("create table t(v); insert into t values{values};");
        scalar(&setup, "sum(v)", "from t");
        // AVG is a distinct contract and never returns integer overflow.
        scalar(&setup, "avg(v)", "from t");
    }
    scalar("create table t(v);", "sum(v)", "from t");
    scalar("create table t(v);", "avg(v)", "from t");
}

#[test]
fn aggregate_text_blob_and_compensated_real_inputs() {
    for values in [
        "('2'),('3')",
        "('2.0'),('3e0')",
        "('2x'),('3')",
        "('foo'),('3')",
        "(x'32'),(x'33')",
        "(x'32ff'),(1)",
        "(1e16),(1),(-1e16)",
        "(9223372036854775807),(1),(-9223372036854775807)",
        "(1e999),(1)",
        "(1e999),(-1e999)",
    ] {
        let setup = format!("create table t(v); insert into t values{values};");
        scalar(&setup, "avg(v)", "from t");
        scalar(&setup, "sum(v)", "from t");
    }
}

#[test]
fn group_by_result_positions_and_aliases_follow_sqlite() {
    let setup = "create table t(a integer,b integer);insert into t values(1,2),(2,2),(1,3);";
    let db = Database::open_in_memory().unwrap();
    db.execute(setup).unwrap();
    for query in [
        "select a,count(*) from t group by 1 order by a",
        "select a,count(*) from t group by +1 order by a",
        "select a,count(*) from t group by (1) order by a",
        "select a,count(*) from t group by true",
        "select a,count(*) from t group by 1.0",
        "select a,count(*) from t group by (1+0)",
        "select a as x,count(*) c from t group by x+0 having c>1 order by x",
        "select a as x,count(*) c from t group by x order by c desc",
        "select a as b,count(*) from t group by b order by count(*)",
        "select *,count(*) from t group by 1,2 order by a,b",
        "select a,count(*) from t group by a having a='1'",
        "select a,count(*) from t group by a having a=count(*)",
        "select a,count(*) from t group by 0",
        "select a,count(*) from t group by -1",
        "select a,count(*) from t group by 3",
        "select a,count(*) from t group by 2",
        "select sum(a) as s from t group by s",
        "select a from t having a>0",
        "select sum(a) from t where count(*)>0",
        "select sum(avg(a)) from t",
        "select a from t order by sum(a)",
    ] {
        let oracle = sqlite(&format!("{setup}{query};"));
        let result = db.execute(query);
        if oracle.status.success() {
            assert_eq!(
                result.unwrap().to_sqlite_list(),
                String::from_utf8(oracle.stdout).unwrap().trim_end(),
                "{query}"
            );
        } else {
            assert!(result.is_err(), "{query}: SQLite rejected query");
        }
    }
}

#[test]
fn signed_zero_and_raw_nan_do_not_break_ordering() {
    let comparables = [Value::Integer(0), Value::Real(-0.0), Value::Real(0.0)];
    for lhs in &comparables {
        for rhs in &comparables {
            assert_eq!(
                compare_storage_values(lhs, rhs, Collation::Binary),
                Ordering::Equal
            );
            assert_eq!(
                eval_sql_comparison(CmpOp::Eq, lhs, None, rhs, None, Collation::Binary),
                TruthValue::True
            );
        }
    }
    let nan = Value::Real(f64::NAN);
    assert_eq!(
        compare_storage_values(&nan, &Value::Null, Collation::Binary),
        Ordering::Equal
    );
    assert_eq!(
        compare_storage_values(&nan, &Value::Real(f64::NEG_INFINITY), Collation::Binary),
        Ordering::Less
    );
    assert_eq!(
        eval_sql_comparison(CmpOp::Eq, &nan, None, &nan, None, Collation::Binary),
        TruthValue::Unknown
    );
}
