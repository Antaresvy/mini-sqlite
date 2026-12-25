use mini_sqlite::{
    catalog::Catalog,
    planner::build_physical_plan,
    sql::{Statement, binder::bind_select, parse_one_statement},
    storage::{MemoryStorage, Pager},
    vdbe::{Vm, compile_plan_to_bytecode},
};
use std::sync::Arc;
#[test]
fn plan_to_real_vm() {
    let Statement::Select(q) = parse_one_statement("SELECT 1+2*3").unwrap() else {
        panic!()
    };
    let cat = Catalog::default();
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let p = compile_plan_to_bytecode(&plan, bound.tables.len());
    let reader = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut vm = Vm::new(p, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "7");
}

#[test]
fn real_vm_materializes_old_short_records_with_snapshot_schema() {
    use mini_sqlite::storage::FileStorage;
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER PRIMARY KEY); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT; INSERT INTO t VALUES(2,'present')").status().unwrap().success());
    let reader = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&reader).unwrap();
    let Statement::Select(q) = parse_one_statement("SELECT a,b FROM t").unwrap() else {
        panic!()
    };
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(program, &reader);
    assert_eq!(vm.run().unwrap().to_sqlite_list(), "1|NULL\n2|present");
}

#[test]
fn limit_zero_compiles_metadata_only_for_streaming_projection() {
    let Statement::Select(q) = parse_one_statement("SELECT 1 AS v LIMIT 0").unwrap() else {
        panic!()
    };
    let cat = Catalog::default();
    let bound = bind_select(&cat, &q).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    assert_eq!(program.columns, ["v"]);
    assert!(!program.ops.iter().any(|op| matches!(
        op,
        mini_sqlite::vdbe::Opcode::EvalExpr { .. }
            | mini_sqlite::vdbe::Opcode::OpenReadTable { .. }
    )));
    let reader = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let result = Vm::new(program, &reader).run().unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(result.columns, ["v"]);
}

#[test]
fn stream_limit_does_not_read_or_project_a_later_candidate() {
    use mini_sqlite::storage::FileStorage;
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'FF'); CREATE TABLE s(x); INSERT INTO s VALUES(X'FF'),(X'41')").status().unwrap().success());
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    for sql in [
        "SELECT x||'' FROM t LIMIT 1",
        "SELECT x||'' FROM t WHERE x||''='A' LIMIT 1",
        "SELECT x||'' FROM s LIMIT 1 OFFSET 1",
    ] {
        let Statement::Select(q) = parse_one_statement(sql).unwrap() else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        let plan = build_physical_plan(&cat, &b);
        let result = Vm::new(compile_plan_to_bytecode(&plan, b.tables.len()), &p)
            .run()
            .unwrap();
        assert_eq!(result.to_sqlite_list(), "A", "{sql}");
    }
}
