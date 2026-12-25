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
fn group_sort_count() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE a(x); INSERT INTO a VALUES(2),(1),(2)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT x,count(*) FROM a GROUP BY x ORDER BY x").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "1|1\n2|2");
}

#[test]
fn group_by_ordinal_and_sum_overflow() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE a(x); INSERT INTO a VALUES(2),(1),(2); CREATE TABLE b(v); INSERT INTO b VALUES(9223372036854775807),(1);").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let query = |sql: &str| {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let bound = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &bound);
        Vm::new(compile_plan_to_bytecode(&plan, bound.tables.len()), &reader).run()
    };
    assert_eq!(
        query("SELECT x,count(*) FROM a GROUP BY 1 ORDER BY x")
            .unwrap()
            .to_sqlite_list(),
        "1|1\n2|2"
    );
    assert!(query("SELECT sum(v) FROM b").is_err());
}

#[test]
fn maximum_and_its_source_row() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE a(x,y); INSERT INTO a VALUES('a',2),('b',5)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) = parse_one_statement("SELECT x,max(y) FROM a").unwrap() else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "b|5");
}

#[test]
fn empty_limit_skips_overflowing_aggregate_but_keeps_column() {
    let f = NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v);INSERT INTO t VALUES(9223372036854775807),(1)")
            .status()
            .unwrap()
            .success()
    );
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) =
        parse_one_statement("SELECT SUM(v) AS total FROM t LIMIT 0").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let result = Vm::new(compile_plan_to_bytecode(&plan, bound.tables.len()), &reader)
        .run()
        .unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(result.columns, ["total"]);
}

#[test]
fn group_aggregate_errors_and_distinct_limit_follow_execution_boundary() {
    let f = NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(g,x);INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); CREATE TABLE s(x); INSERT INTO s VALUES(X'41'),(X'41'),(X'42'),(X'FF')").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let run = |sql: &str| {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &b);
        Vm::new(compile_plan_to_bytecode(&plan, b.tables.len()), &p).run()
    };
    assert!(
        run("SELECT SUM(x) FROM t HAVING COUNT(*)=0")
            .unwrap_err()
            .to_string()
            .contains("integer overflow")
    );
    assert!(
        run("SELECT g,SUM(x) FROM t GROUP BY g HAVING COUNT(*)=1")
            .unwrap_err()
            .to_string()
            .contains("integer overflow")
    );
    assert_eq!(
        run("SELECT g,SUM(x) FROM t GROUP BY g HAVING g=2")
            .unwrap()
            .to_sqlite_list(),
        "2|3"
    );
    assert_eq!(
        run("SELECT DISTINCT x||'' FROM s LIMIT 1 OFFSET 1")
            .unwrap()
            .to_sqlite_list(),
        "B"
    );
}
