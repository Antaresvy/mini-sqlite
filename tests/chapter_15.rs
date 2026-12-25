use mini_sqlite::{
    storage::{
        InMemoryWriteTx, MemoryStorage, Pager,
        btree::{init_empty_table_root, scan_table_all},
    },
    types::{RowId, Value},
    vdbe::row_program::{Mutation, compile, execute},
};
use std::sync::Arc;
#[test]
fn compile_and_execute_mutations() {
    let mut p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    let root = init_empty_table_root(&mut tx).unwrap();
    let code = compile(&[
        Mutation::Insert {
            row: RowId(1),
            values: vec![Value::Integer(2)],
        },
        Mutation::Update {
            row: RowId(1),
            values: vec![Value::Integer(3)],
        },
        Mutation::Insert {
            row: RowId(2),
            values: vec![Value::Integer(4)],
        },
        Mutation::Delete { row: RowId(2) },
    ])
    .unwrap();
    execute(&mut tx, root, &code).unwrap();
    assert_eq!(
        scan_table_all(&tx, root).unwrap(),
        vec![(RowId(1), vec![Value::Integer(3)])]
    );
}

#[test]
fn project_last_assignment_before_not_null_and_update_short_row() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(Command::new("sqlite3").arg(f.path()).arg("CREATE TABLE t(a INTEGER NOT NULL); INSERT INTO t VALUES(1); ALTER TABLE t ADD COLUMN b TEXT").status().unwrap().success());
    let mut p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let raw = scan_table_all(&p, table.root_page).unwrap().remove(0);
    let writes = [
        (0, BoundExpr::Literal(Value::Null)),
        (0, BoundExpr::Literal(Value::Integer(3))),
        (1, BoundExpr::Literal(Value::Text("hello".into()))),
    ];
    assert!(project_update(table, raw.0, raw.1.clone(), &writes[..1]).is_err());
    let update = project_update(table, raw.0, raw.1, &writes).unwrap();
    let code = compile(&[update]).unwrap();
    let mut tx = InMemoryWriteTx::begin(&mut p);
    execute(&mut tx, table.root_page, &code).unwrap();
    assert_eq!(
        scan_table_all(&tx, table.root_page).unwrap()[0].1,
        vec![Value::Integer(3), Value::Text("hello".into())]
    );
}

#[test]
fn mutation_projection_keeps_negative_zero_numeric() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(v NUMERIC); INSERT INTO t VALUES(1)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let row = scan_table_all(&p, table.root_page).unwrap().remove(0);
    let update = project_update(
        table,
        row.0,
        row.1,
        &[(0, BoundExpr::Literal(Value::Real(-0.0)))],
    )
    .unwrap();
    match update {
        Mutation::Update { values, .. } => assert!(values[0].bit_identical(&Value::Real(-0.0))),
        _ => panic!(),
    };
}

#[test]
fn staged_dml_refuses_rowid_changing_update_before_the_full_dml_vm() {
    use mini_sqlite::{
        catalog::Catalog, sql::binder::BoundExpr, storage::FileStorage,
        vdbe::row_program::project_update,
    };
    use std::process::Command;
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg(
                "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'original')"
            )
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    let table = &cat.tables[0];
    let row = scan_table_all(&p, table.root_page).unwrap().remove(0);
    // This explicit row-value teaching adapter cannot yet change rowid;
    // the integrated ch24 DML VM enforces SQLite's stricter TEXT coercion.
    assert!(matches!(
        project_update(
            table,
            row.0,
            row.1,
            &[(0, BoundExpr::Literal(Value::Text("-0.0".into())))]
        ),
        Err(mini_sqlite::Error::UnsupportedFeature(_))
    ));
}
