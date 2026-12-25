//! 在 7799ed0 的副本下保存为 tests/new_review.rs，运行 cargo test --offline --locked --test new_review
//! 每个用例独立使用临时目录或内存。预期行为用断言表示。
use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::storage::io::{FaultInjectionStorage, MemoryStorage};
use std::{path::Path, process::Command, sync::Arc};
fn db(mode: JournalMode) -> Database {
    let d = Database::open_in_memory().unwrap();
    d.execute("CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER); INSERT INTO t VALUES(1,0),(2,0);")
        .unwrap();
    d.set_journal_mode(mode).unwrap();
    d
}
#[test]
fn rollback_two_writers() {
    let d = db(JournalMode::RollbackJournal);
    let a = d.connect();
    let b = d.connect();
    a.execute("BEGIN; UPDATE t SET v=1 WHERE id=1;").unwrap();
    // 若引擎明确拒绝第二个写者，则不会发生两个事务都成功却丢更新的情况。
    let other = b.execute("UPDATE t SET v=2 WHERE id=2");
    let first = a.execute("COMMIT");
    if other.is_ok() && first.is_ok() {
        assert_eq!(
            d.execute("SELECT v FROM t ORDER BY id")
                .unwrap()
                .to_sqlite_list(),
            "1\n2"
        );
    }
}
#[test]
fn mixed_sessions_must_not_dirty_read() {
    let d = db(JournalMode::Wal);
    let c = d.connect();
    d.execute("BEGIN; UPDATE t SET v=42;").unwrap();
    assert_eq!(
        c.execute("SELECT v FROM t WHERE id=1")
            .unwrap()
            .to_sqlite_list(),
        "0"
    );
}
#[test]
fn wal_reader_commit() {
    let d = db(JournalMode::Wal);
    let a = d.connect();
    let b = d.connect();
    a.execute("BEGIN;SELECT * FROM t;").unwrap();
    b.execute("UPDATE t SET v=1").unwrap();
    a.execute("COMMIT")
        .expect("纯读事务应当可以结束，无需升级为写者");
}
#[test]
fn wal_read_only_no_append() {
    let d = db(JournalMode::Wal);
    let before = d.wal_storage().len().unwrap();
    d.connect()
        .execute("BEGIN;SELECT * FROM t;COMMIT;")
        .unwrap();
    assert_eq!(d.wal_storage().len().unwrap(), before);
}
#[test]
fn no_handoff_while_recovery_required() {
    let main = Arc::new(FaultInjectionStorage::new());
    let j = Arc::new(FaultInjectionStorage::new());
    let d = Database::open_with_storages(
        main.clone(),
        j,
        Arc::new(MemoryStorage::new()),
        JournalMode::RollbackJournal,
    )
    .unwrap();
    d.execute("CREATE TABLE a(v INTEGER);CREATE TABLE b(v INTEGER);INSERT INTO a VALUES(0);INSERT INTO b VALUES(0);").unwrap();
    d.execute("BEGIN;UPDATE a SET v=1;UPDATE b SET v=1;")
        .unwrap();
    // 主库写入第三页失败，回滚恢复时的首次 sync 也失败。
    main.set_fail_on_write(Some(3));
    main.set_fail_on_sync(Some(1));
    assert!(d.execute("COMMIT").is_err());
    assert!(d.execute("INSERT INTO a VALUES(9)").is_err());
    assert!(
        d.prepare_for_sqlite3().is_err(),
        "恢复未确认成功时不应允许交接"
    );
}
fn official(path: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3")
        .args(["-init", "/dev/null", "-bail", "-batch"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{} {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap().trim_end().to_string()
}
fn ddl(sql: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("case.db");
    let d = Database::open(&path).unwrap();
    let res = d.execute(sql);
    d.prepare_for_sqlite3().unwrap();
    drop(d);
    assert_eq!(official(&path, "PRAGMA integrity_check;"), "ok", "{res:?}");
}
#[test]
fn no_duplicate_columns() {
    ddl("CREATE TABLE t(a INTEGER,a INTEGER)");
}
#[test]
fn unique_on_rowid_alias() {
    ddl("CREATE TABLE t(a INTEGER PRIMARY KEY UNIQUE);INSERT INTO t VALUES(1);");
}
fn diff(sql: &str) {
    let d = Database::open_in_memory().unwrap();
    assert_eq!(
        d.execute(sql).unwrap().to_sqlite_list(),
        official(Path::new(":memory:"), sql)
    );
}
#[test]
fn mixed_join() {
    diff(
        "CREATE TABLE a(x INTEGER);CREATE TABLE b(y TEXT);INSERT INTO a VALUES(1);INSERT INTO b VALUES('01');CREATE INDEX ix ON b(y);SELECT a.x,b.y FROM a LEFT JOIN b ON a.x=b.y;",
    );
}
#[test]
fn having_without_group_by() {
    diff(
        "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(1);SELECT count(*) FROM t HAVING count(*)>2;",
    );
}
#[test]
fn order_by_output_position() {
    diff("CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(2),(1);SELECT v FROM t ORDER BY 1;");
}
#[test]
fn wrong_index_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrong.db");
    official(
        &path,
        "PRAGMA page_size=4096;CREATE TABLE t(v TEXT);INSERT INTO t VALUES('original');CREATE INDEX ix ON t(v);",
    );
    // 仅改临时库索引键的一个字节。索引项总数与页面归属都不改变。
    let root: usize = official(&path, "SELECT rootpage FROM sqlite_schema WHERE name='ix'")
        .parse()
        .unwrap();
    let mut data = std::fs::read(&path).unwrap();
    let page = &mut data[4096 * (root - 1)..4096 * root];
    let pos = page.windows(8).position(|x| x == b"original").unwrap();
    page[pos] = b'x';
    std::fs::write(&path, data).unwrap();
    let oracle = official(&path, "PRAGMA integrity_check;");
    assert!(oracle.contains("missing from index"));
    if let Ok(d) = Database::open(&path)
        && let Ok(r) = d.execute("PRAGMA integrity_check;")
    {
        assert_ne!(r.to_sqlite_list(), "ok", "SQLite: {oracle}");
    }
}
