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
