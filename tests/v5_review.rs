//! Run in the candidate repository using cargo test --offline --locked --test v5_review.
//! Needs sqlite3 on PATH. Uses temporary databases and simulated disks only.
use mini_sqlite::{
    database::{Database, JournalMode},
    storage::io::FaultInjectionStorage,
};
use std::{path::Path, process::Command, sync::Arc};
type Disk = Arc<FaultInjectionStorage>;
fn disks() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}
fn open(d: &[Disk; 3], mode: JournalMode) -> mini_sqlite::error::Result<Database> {
    Database::open_with_storages(d[0].clone(), d[1].clone(), d[2].clone(), mode)
}
fn crash(d: &[Disk; 3]) {
    for s in d {
        s.simulate_power_loss();
    }
}
fn query(db: &Database, sql: &str) -> String {
    db.execute(sql).unwrap().to_sqlite_list()
}
fn sqlite(p: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3").arg(p).arg(sql).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}
const BASE: &str = "CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(0);";
#[test]
fn failed_wal_truncate_reopen_then_rollback_commit_then_power_loss() {
    let d = disks();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute(BASE).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=1").unwrap();
    d[2].set_fail_on_sync(Some(1));
    assert!(db.close_for_handoff().is_err());
    // Reopen immediately, BEFORE the next power loss. The volatile truncate is visible.
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "1");
    db.execute("UPDATE t SET v=2").unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "2");
    let stale = d[2].durable_bytes().len();
    drop(db);
    crash(&d);
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(
        query(&db, "SELECT v FROM t"),
        "2",
        "old durable WAL bytes after acknowledged rollback commit: {stale}"
    );
}
#[test]
fn header_only_wal_then_interrupted_rollback_must_reopen() {
    let d = disks();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    db.execute(BASE).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    d[2].set_fail_on_write(Some(2));
    assert!(db.execute("UPDATE t SET v=1").is_err());
    drop(db);
    d[2].simulate_torn_write_and_power_loss(0, 32);
    d[0].simulate_power_loss();
    d[1].simulate_power_loss();
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "0");
    // Hold on to a genuine durable HOT image by failing invalidation's sync.
    d[1].set_fail_on_sync(Some(3));
    assert!(db.execute("UPDATE t SET v=2").is_err());
    drop(db);
    crash(&d);
    let db = open(&d, JournalMode::RollbackJournal).unwrap();
    assert_eq!(query(&db, "SELECT v FROM t"), "0");
}
#[test]
fn real_from_external_record_survives_update() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("real.db");
    sqlite(&p, "CREATE TABLE t(a REAL);INSERT INTO t VALUES(5.0);");
    assert_eq!(sqlite(&p, "SELECT typeof(a),a/2 FROM t"), "real|2.5");
    let db = Database::open(&p).unwrap();
    db.execute("UPDATE t SET a=a/2").unwrap();
    db.close_for_handoff().unwrap();
    assert_eq!(sqlite(&p, "SELECT a FROM t"), "2.5");
}
#[test]
fn indexed_real_from_external_record_uses_real_division() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("index.db");
    sqlite(
        &p,
        "CREATE TABLE t(a REAL);INSERT INTO t VALUES(5.0);CREATE INDEX ix ON t(a);",
    );
    let sql = "SELECT a/2 FROM t WHERE a=5";
    let expected = sqlite(&p, sql);
    let db = Database::open(&p).unwrap();
    assert_eq!(query(&db, sql), expected);
}
#[test]
fn equality_and_relational_precedence_in_delete() {
    let sql = "CREATE TABLE t(x INT,y INT,z INT); INSERT INTO t VALUES(2,2,2);DELETE FROM t WHERE x=y<z; SELECT count(*) FROM t;";
    let expected = sqlite(Path::new(":memory:"), sql);
    assert_eq!(query(&Database::open_in_memory().unwrap(), sql), expected);
}
#[test]
fn unquoted_delete_mode_switch() {
    let db = Database::open_in_memory().unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    assert_eq!(query(&db, "PRAGMA journal_mode=DELETE"), "delete");
    assert_eq!(db.journal_mode(), JournalMode::RollbackJournal);
}
#[cfg(unix)]
#[test]
fn same_file_symlink_after_process_exit() {
    const KEY: &str = "MINI_SQLITE_V5_TEST_CHILD_PATH";
    if let Some(path) = std::env::var_os(KEY) {
        let db = Database::open(path).unwrap();
        db.set_journal_mode(JournalMode::Wal).unwrap();
        db.execute("UPDATE t SET v=17").unwrap();
        std::process::exit(0);
    }
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("real.db");
    let alias = tmp.path().join("alias.db");
    sqlite(&p, BASE);
    std::os::unix::fs::symlink(&p, &alias).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "same_file_symlink_after_process_exit"])
        .env(KEY, &p)
        .status()
        .unwrap();
    assert!(status.success());
    // A policy rejecting a symlink is also safe.
    let Ok(db) = Database::open(&alias) else {
        return;
    };
    let seen = query(&db, "SELECT v FROM t");
    db.execute("UPDATE t SET v=18").unwrap();
    db.close_for_handoff().unwrap();
    let db = Database::open(&p).unwrap();
    assert_eq!(
        (seen, query(&db, "SELECT v FROM t")),
        ("17".to_owned(), "18".to_owned())
    );
}
#[test]
fn real_comparison_does_not_round_integer_predicate_before_delete() {
    let sql = "CREATE TABLE t(a REAL);INSERT INTO t VALUES(9007199254740992.0);CREATE INDEX ix ON t(a);DELETE FROM t WHERE a=9007199254740993;SELECT count(*) FROM t;";
    let expected = sqlite(Path::new(":memory:"), sql);
    assert_eq!(expected, "1");
    assert_eq!(query(&Database::open_in_memory().unwrap(), sql), expected);
}
#[test]
fn concat_binds_before_arithmetic() {
    let sql = "SELECT 1+2||3";
    let expected = sqlite(Path::new(":memory:"), sql);
    assert_eq!(query(&Database::open_in_memory().unwrap(), sql), expected);
}
#[test]
fn real_to_text_conversion_preserves_unique_semantics() {
    let init =
        "CREATE TABLE t(a TEXT);CREATE UNIQUE INDEX ux ON t(a);INSERT INTO t VALUES('1.0e+20');";
    let reference = sqlite(
        Path::new(":memory:"),
        "CREATE TABLE t(a TEXT);INSERT INTO t VALUES(1e20);SELECT a FROM t;",
    );
    assert_eq!(reference, "1.0e+20");
    let db = Database::open_in_memory().unwrap();
    db.execute(init).unwrap();
    let result = db.execute("INSERT INTO t VALUES(1e20)");
    assert!(
        matches!(result, Err(mini_sqlite::error::Error::Constraint(_))),
        "rows: {}",
        query(&db, "SELECT a FROM t ORDER BY a")
    );
}
