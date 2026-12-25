use mini_sqlite::catalog::Catalog;
use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::planner::build_physical_plan;
use mini_sqlite::sql::binder::bind_select;
use mini_sqlite::sql::{Statement, parse_one_statement};
use mini_sqlite::vdbe::{StepResult, Vm, compile_plan_to_bytecode};

#[test]
fn vdbe_vm_step_executes_real_bytecode_and_matches_explain() {
    let db = Database::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER);
         INSERT INTO users VALUES(1, 'Alice'), (2, 'Bob'), (3, 'Carol');
         INSERT INTO orders VALUES(10, 1, 50), (11, 1, 70), (12, 2, 120);
         CREATE INDEX idx_orders_uid ON orders(user_id);",
    )
    .unwrap();

    // 1. Verify EXPLAIN chooses IndexNestedLoopJoin and emits real IdxSeek + SeekRowid bytecode!
    let join_sql = "SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id ORDER BY u.id ASC, o.id ASC;";
    let explain = db
        .execute(&format!("EXPLAIN {join_sql}"))
        .unwrap()
        .to_sqlite_list();
    assert!(
        explain.contains("IndexNestedLoopJoin"),
        "expected IndexNestedLoopJoin in EXPLAIN:\n{explain}"
    );
    assert!(
        explain.contains("IdxSeek"),
        "expected IdxSeek opcode in EXPLAIN:\n{explain}"
    );

    // 2. Drive `Vm::step()` incrementally row-by-row and inspect `trace_pcs`!
    let snap = db.begin_read_snapshot().unwrap();
    let cat = Catalog::load(&snap).unwrap();
    let Statement::Select(sel) = parse_one_statement(join_sql).unwrap() else {
        unreachable!();
    };
    let bound = bind_select(&cat, &sel).unwrap();
    let plan = build_physical_plan(&cat, &bound);
    let program = compile_plan_to_bytecode(&plan, bound.tables.len());
    let mut vm = Vm::new(program, &snap);

    let mut rows = Vec::new();
    while let StepResult::Row(r) = vm.step().unwrap() {
        rows.push(
            r.iter()
                .map(|v| v.format_sqlite_text())
                .collect::<Vec<_>>()
                .join("|"),
        );
    }
    assert_eq!(rows, vec!["Alice|50", "Alice|70", "Bob|120", "Carol|NULL"]);
    assert!(
        vm.trace_pcs.len() > 20,
        "expected real bytecode instruction trajectory, got {} steps",
        vm.trace_pcs.len()
    );
    assert_eq!(vm.trace_pcs[0], 0, "VM must start at Init (pc = 0)");
}

#[test]
fn independent_connections_isolate_explicit_transactions() {
    let db = Database::open_in_memory().unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE kv(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO kv VALUES(1, 10);")
        .unwrap();

    let conn_a = db.connect();
    let conn_b = db.connect();

    conn_a.execute("BEGIN;").unwrap();
    conn_a
        .execute("UPDATE kv SET v = 99 WHERE id = 1;")
        .unwrap();

    // Connection A sees its own uncommitted write (99); Connection B still sees committed 10!
    assert_eq!(
        conn_a
            .execute("SELECT v FROM kv WHERE id = 1;")
            .unwrap()
            .to_sqlite_list(),
        "99"
    );
    assert_eq!(
        conn_b
            .execute("SELECT v FROM kv WHERE id = 1;")
            .unwrap()
            .to_sqlite_list(),
        "10"
    );

    conn_a.execute("ROLLBACK;").unwrap();
    assert_eq!(
        conn_a
            .execute("SELECT v FROM kv WHERE id = 1;")
            .unwrap()
            .to_sqlite_list(),
        "10"
    );
}
