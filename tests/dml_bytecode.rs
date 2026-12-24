use mini_sqlite::database::Database;

#[test]
fn explain_dml_has_real_mutation_operations_and_is_read_only() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); CREATE UNIQUE INDEX t_v ON t(v); INSERT INTO t VALUES(1,'a');").unwrap();
    for (sql, required) in [
        (
            "INSERT INTO t VALUES(2,'b')",
            vec!["EvalInsertValue", "TableInsert", "IndexInsert"],
        ),
        (
            "UPDATE t SET v='z' WHERE id=1",
            vec![
                "NextSource",
                "EvalAssignment",
                "NextStaged",
                "TableDelete",
                "TableInsert",
                "IndexDelete",
                "IndexInsert",
            ],
        ),
        (
            "DELETE FROM t WHERE id=1",
            vec!["NextSource", "NextStaged", "IndexDelete", "TableDelete"],
        ),
    ] {
        let explain = db
            .execute(&format!("EXPLAIN {sql}"))
            .unwrap()
            .to_sqlite_list();
        for opcode in required {
            assert!(explain.contains(opcode), "{opcode} missing in {explain}");
        }
    }
    assert_eq!(
        db.execute("SELECT * FROM t").unwrap().to_sqlite_list(),
        "1|a"
    );
}

#[test]
fn mutation_errors_abort_only_statement_in_both_journal_modes() {
    use mini_sqlite::database::JournalMode;
    for mode in [JournalMode::Wal, JournalMode::RollbackJournal] {
        let db = Database::open_in_memory().unwrap();
        db.set_journal_mode(mode).unwrap();
        db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,'a'),(2,'b'); BEGIN; INSERT INTO t VALUES(3,'c')").unwrap();
        assert!(db.execute("INSERT INTO t VALUES(4,'d'),(5,'a')").is_err());
        assert!(db.execute("UPDATE t SET v='q' WHERE id>1").is_err());
        assert!(db.execute("UPDATE t SET id=id+1 WHERE id<3").is_err());
        assert_eq!(
            db.execute("SELECT * FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "1|a\n2|b\n3|c"
        );
        db.execute("DELETE FROM t WHERE id=2; COMMIT").unwrap();
        assert_eq!(
            db.execute("SELECT * FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "1|a\n3|c"
        );
        assert_eq!(
            db.execute("PRAGMA integrity_check")
                .unwrap()
                .to_sqlite_list(),
            "ok"
        );
    }
}

#[test]
fn explain_uses_the_active_session_catalog() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.connect();
    conn.execute("BEGIN; CREATE TABLE t(v INTEGER)").unwrap();
    assert!(
        conn.execute("EXPLAIN INSERT INTO t VALUES(1)")
            .unwrap()
            .to_sqlite_list()
            .contains("TableInsert")
    );
    assert!(db.execute("EXPLAIN INSERT INTO t VALUES(1)").is_err());
    conn.execute("ROLLBACK").unwrap();
}

#[test]
fn mutation_vm_steps_real_operations_and_matches_explain() {
    use mini_sqlite::catalog::Catalog;
    use mini_sqlite::sql::parse_one_statement;
    use mini_sqlite::storage::btree::table::scan_table_all;
    use mini_sqlite::transaction::statement::WriteTransaction;
    use mini_sqlite::vdbe::{DmlOpcode, DmlStep, DmlVm, compile_dml};
    use std::sync::Arc;

    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER); CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,10),(2,20),(3,30);").unwrap();
    let snap = db.begin_read_snapshot().unwrap();
    let catalog = Catalog::load(&snap).unwrap();
    let root = catalog.find_table("t").unwrap().root_page;
    let mut tx = WriteTransaction::new(Arc::new(snap), catalog.clone());

    let sql = "UPDATE t SET v=v+1 WHERE id>1";
    let program = compile_dml(&catalog, &parse_one_statement(sql).unwrap()).unwrap();
    let ops = program.ops().to_vec();
    let explain = db
        .execute(&format!("EXPLAIN {sql}"))
        .unwrap()
        .to_sqlite_list();
    assert_eq!(
        explain,
        format!("-- DML Bytecode --\n{}", program.explain().trim_end())
    );
    let mut vm = DmlVm::new(program, &mut tx).unwrap();

    // One call advances exactly one instruction, and the source loop runs before writes.
    assert_eq!(vm.step().unwrap(), DmlStep::Continue);
    assert_eq!(vm.trace_pcs(), &[0]);
    while vm.step().unwrap() != DmlStep::Done {}
    let visited: Vec<_> = vm.trace_pcs().iter().map(|&pc| &ops[pc]).collect();
    let count = |pred: fn(&DmlOpcode) -> bool| visited.iter().filter(|op| pred(op)).count();
    assert_eq!(count(|op| matches!(op, DmlOpcode::NextSource { .. })), 4);
    assert_eq!(
        count(|op| matches!(op, DmlOpcode::EvalAssignment { .. })),
        2
    );
    assert_eq!(count(|op| matches!(op, DmlOpcode::TableDelete)), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::TableInsert)), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::IndexDelete { .. })), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::IndexInsert { .. })), 2);
    assert_eq!(count(|op| matches!(op, DmlOpcode::Halt)), 1);
    let first_write = visited
        .iter()
        .position(|op| matches!(op, DmlOpcode::IndexDelete { .. }))
        .unwrap();
    let last_stage = visited
        .iter()
        .rposition(|op| matches!(op, DmlOpcode::StageMutation))
        .unwrap();
    assert!(first_write > last_stage);
    drop(vm);
    let vals: Vec<_> = scan_table_all(&tx, root)
        .unwrap()
        .iter()
        .map(|(_, values)| values[1].format_sqlite_text())
        .collect();
    assert_eq!(vals, ["10", "21", "31"]);
    assert_eq!(
        db.execute("SELECT v FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "10\n20\n30"
    );
    drop(tx); // release the standalone rollback-journal snapshot before committing
    db.execute(sql).unwrap();
    assert_eq!(
        db.execute("SELECT v FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "10\n21\n31"
    );
}

#[test]
fn dropping_an_unfinished_dml_vm_rolls_back_partial_table_and_index_writes() {
    use mini_sqlite::catalog::Catalog;
    use mini_sqlite::sql::parse_one_statement;
    use mini_sqlite::storage::btree::table::scan_table_all;
    use mini_sqlite::transaction::statement::WriteTransaction;
    use mini_sqlite::vdbe::{DmlOpcode, DmlVm, compile_dml};
    use std::sync::Arc;

    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,'a');").unwrap();
    let snap = db.begin_read_snapshot().unwrap();
    let catalog = Catalog::load(&snap).unwrap();
    let root = catalog.find_table("t").unwrap().root_page;
    let mut tx = WriteTransaction::new(Arc::new(snap), catalog.clone());
    let before = tx.dirty_pages.clone();
    let program = compile_dml(
        &catalog,
        &parse_one_statement("INSERT INTO t VALUES(2,'b'),(3,'c')").unwrap(),
    )
    .unwrap();
    let first_index_insert = program
        .ops()
        .iter()
        .position(|op| matches!(op, DmlOpcode::IndexInsert { .. }))
        .unwrap();
    let mut vm = DmlVm::new(program, &mut tx).unwrap();
    for _ in 0..=first_index_insert {
        vm.step().unwrap();
    }
    assert_eq!(vm.trace_pcs().last(), Some(&first_index_insert));
    drop(vm);
    assert_eq!(tx.dirty_pages, before);
    assert_eq!(scan_table_all(&tx, root).unwrap().len(), 1);
}
