use mini_sqlite::{Database, JournalMode, repl::execute_repl_command, vdbe::QueryResult};
use std::io::Write;
use std::process::{Command, Stdio};

fn assert_batch_contract(run: impl Fn(&str) -> mini_sqlite::Result<QueryResult>) {
    run("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(42)").unwrap();
    let got = run("BEGIN; SELECT v FROM t; COMMIT").unwrap();
    assert_eq!(got.columns, ["v"]);
    assert_eq!(got.to_sqlite_list(), "42");

    let got = run("SELECT v FROM t; SELECT v AS none FROM t WHERE v=0; UPDATE t SET v=43").unwrap();
    assert_eq!(got.columns, ["none"], "a zero-row SELECT is still a result");
    assert!(got.rows.is_empty());
    assert_eq!(run("SELECT v FROM t").unwrap().to_sqlite_list(), "43");

    let got = run("SELECT v FROM t; SELECT v+1 AS newer FROM t; BEGIN; ROLLBACK").unwrap();
    assert_eq!(got.columns, ["newer"]);
    assert_eq!(got.to_sqlite_list(), "44");

    let got = run("INSERT INTO t VALUES(50); DELETE FROM t WHERE v=50").unwrap();
    assert!(got.columns.is_empty());
    assert!(got.rows.is_empty());
    assert!(run("SELECT v FROM t; SELECT missing FROM t; SELECT v FROM t").is_err());
}

#[test]
fn database_batch_returns_last_result_table_not_last_control_statement() {
    let db = Database::open_in_memory().unwrap();
    assert_batch_contract(|sql| db.execute(sql));
}

#[test]
fn connection_batch_returns_last_result_table_not_last_control_statement() {
    let db = Database::open_in_memory().unwrap();
    let c = db.connect();
    assert_batch_contract(|sql| c.execute(sql));
}

#[test]
fn repl_tables_and_schema_follow_create_drop_commit_and_rollback() {
    let commands = [
        "CREATE TABLE committed(v INTEGER);",
        "BEGIN;",
        "CREATE TABLE pending(v TEXT);",
        ".tables",
        ".schema",
        "DROP TABLE committed;",
        ".tables",
        ".schema",
        "ROLLBACK;",
        ".tables",
        ".schema",
        "BEGIN;",
        "CREATE TABLE saved(v INTEGER);",
        "COMMIT;",
        ".tables",
        ".schema",
        ".quit",
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_mini-sqlite"))
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", commands.join("\n")).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let results = stdout.split("mini-sqlite> ").skip(1).collect::<Vec<_>>();
    assert_eq!(results.len(), commands.len(), "{stdout}");
    assert_eq!(results[3], "committed  pending\n");
    assert_eq!(
        results[4],
        "CREATE TABLE committed(v INTEGER);\nCREATE TABLE pending(v TEXT);\n"
    );
    assert_eq!(results[6], "pending\n");
    assert_eq!(results[7], "CREATE TABLE pending(v TEXT);\n");
    assert_eq!(results[9], "committed\n");
    assert_eq!(results[10], "CREATE TABLE committed(v INTEGER);\n");
    assert_eq!(results[14], "committed  saved\n");
    assert_eq!(
        results[15],
        "CREATE TABLE committed(v INTEGER);\nCREATE TABLE saved(v INTEGER);\n"
    );
}

#[test]
fn repl_catalog_observes_default_session_snapshot_not_an_independent_connection() {
    // execute_repl_command writes directly to stdout. Run this one test in a
    // subprocess under --nocapture to inspect its real command output without
    // changing the production API just for tests.
    const CAPTURE: &str = "MINI_SQLITE_V8_CAPTURE_REPL_CATALOG";
    if std::env::var_os(CAPTURE).is_some() {
        let db = Database::open_in_memory().unwrap();
        db.set_journal_mode(JournalMode::Wal).unwrap();
        db.execute("CREATE TABLE committed(v INTEGER); BEGIN")
            .unwrap();
        let other = db.connect();
        other.execute("BEGIN; CREATE TABLE other(v TEXT)").unwrap();
        println!("[catalog pending]");
        execute_repl_command(&db, None, ".tables").unwrap();
        execute_repl_command(&db, None, ".schema").unwrap();
        other.execute("COMMIT").unwrap();
        println!("[catalog committed but old snapshot]");
        execute_repl_command(&db, None, ".tables").unwrap();
        execute_repl_command(&db, None, ".schema").unwrap();
        db.execute("ROLLBACK").unwrap();
        println!("[catalog fresh]");
        execute_repl_command(&db, None, ".tables").unwrap();
        execute_repl_command(&db, None, ".schema").unwrap();
        println!("[catalog end]");
    } else {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repl_catalog_observes_default_session_snapshot_not_an_independent_connection",
                "--nocapture",
            ])
            .env(CAPTURE, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let expected = "[catalog pending]\ncommitted\nCREATE TABLE committed(v INTEGER);\n[catalog committed but old snapshot]\ncommitted\nCREATE TABLE committed(v INTEGER);\n[catalog fresh]\ncommitted  other\nCREATE TABLE committed(v INTEGER);\nCREATE TABLE other(v TEXT);\n[catalog end]";
        assert!(stdout.contains(expected), "{stdout}");
    }
}
