//! 在仓库副本中放入 tests/acceptance_review.rs 后执行
//! cargo test --offline --locked --test acceptance_review
//! 需要 PATH 中的 sqlite3。每个测试只操作自己的临时文件或内存。
//! 全部断言描述修复后应满足的行为。拒绝不支持的 DDL 也是合法处理。
use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::error::Error;
use mini_sqlite::storage::io::{FaultInjectionStorage, MemoryStorage, Storage};
use std::{path::Path, process::Command, sync::Arc};

fn official(path: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3")
        .args(["-batch", "-bail", "-init", "/dev/null"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{} {}",
        String::from_utf8_lossy(&o.stderr),
        String::from_utf8_lossy(&o.stdout)
    );
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}
const INIT: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES(1,0);";
fn file_db() -> (tempfile::TempDir, std::path::PathBuf, Database) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let db = Database::open(&path).unwrap();
    db.execute(INIT).unwrap();
    (dir, path, db)
}
#[test]
fn reopened_wal_must_not_overwrite_next_commit() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    // 不显式做 checkpoint，考察磁盘上仍有已提交 WAL 时的重新打开路径。
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "1");
    db.execute("UPDATE t SET v=2;").unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "2");
}
#[test]
fn handoff_must_report_blocked_checkpoint() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let old = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    // 仍有读者阻止回写时，成功的交接信号会误导调用方。
    let res = db.prepare_for_sqlite3();
    if res.is_ok() {
        // 只读此时的主库副本，避免外部 SQLite 与运行中的引擎并发访问。
        let published = _dir.path().join("published.db");
        std::fs::copy(&path, &published).unwrap();
        assert_eq!(
            official(&published, "SELECT v FROM t;"),
            "1",
            "交接报告成功，但主库副本仍是旧值"
        );
    }
    drop(old);
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "1");
}
#[test]
fn switch_mode_must_not_lose_commits() {
    let (_dir, path, db) = file_db();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    let old = db.begin_read_snapshot().unwrap();
    db.execute("UPDATE t SET v=1;").unwrap();
    let switch = db.set_journal_mode(JournalMode::RollbackJournal);
    drop(old);
    if switch.is_err() {
        db.set_journal_mode(JournalMode::RollbackJournal).unwrap();
    }
    db.execute("UPDATE t SET v=2;").unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "SELECT v FROM t;"), "2");
}
#[test]
fn drop_reclaims_table_and_index_pages() {
    let (_dir, path, db) = file_db();
    db.execute("CREATE INDEX ix ON t(v);DROP TABLE t;").unwrap();
    let reported = db
        .execute("PRAGMA integrity_check")
        .unwrap()
        .to_sqlite_list();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        official(&path, "PRAGMA integrity_check;"),
        "ok",
        "mini-sqlite reported {reported}"
    );
}
fn implicit_index(ddl: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let db = Database::open(&path).unwrap();
    let accepted = match db.execute(ddl) {
        Err(Error::UnsupportedFeature(_)) | Err(Error::Syntax { .. }) => false,
        res => {
            res.unwrap();
            true
        }
    };
    if accepted {
        db.execute("INSERT INTO t VALUES (1);").unwrap();
    }
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(official(&path, "PRAGMA integrity_check;"), "ok");
    if accepted {
        assert_eq!(official(&path, "SELECT v FROM t;"), "1");
    } else {
        assert_eq!(
            official(&path, "SELECT count(*) FROM sqlite_schema WHERE name='t';"),
            "0"
        );
    }
}
#[test]
fn unique_ddl_must_create_autoindex_or_reject() {
    implicit_index("CREATE TABLE t(v TEXT UNIQUE);");
}
#[test]
fn int_pk_must_create_autoindex_or_reject() {
    implicit_index("CREATE TABLE t(v INT PRIMARY KEY);");
}
#[test]
fn protect_official_check_constraint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    official(
        &path,
        "CREATE TABLE t(v INTEGER CHECK(v>0)); INSERT INTO t VALUES(3);",
    );
    match Database::open(&path) {
        Err(Error::UnsupportedFeature(_)) => {}
        Ok(db) => {
            let result = db.execute("INSERT INTO t VALUES(-1);");
            db.prepare_for_sqlite3().unwrap();
            drop(db);
            assert_eq!(
                official(&path, "PRAGMA integrity_check;"),
                "ok",
                "write: {result:?}"
            );
            assert!(result.is_err());
        }
        Err(e) => panic!("{e:?}"),
    }
    assert_eq!(official(&path, "SELECT v FROM t;"), "3");
}
#[test]
fn index_must_preserve_affinity() {
    let db = Database::open_in_memory().unwrap();
    db.execute(INIT).unwrap();
    let sql = "SELECT v FROM t WHERE v='0'";
    let before = db.execute(sql).unwrap().to_sqlite_list();
    assert_eq!(before, "0");
    db.execute("CREATE INDEX ix ON t(v);").unwrap();
    assert_eq!(db.execute(sql).unwrap().to_sqlite_list(), before);
}
#[test]
fn sort_by_aggregate() {
    let db = Database::open_in_memory().unwrap();
    let sql = "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(1),(2),(2);SELECT v,count(*) FROM t GROUP BY v ORDER BY count(*) DESC;";
    assert_eq!(
        db.execute(sql).unwrap().to_sqlite_list(),
        official(Path::new(":memory:"), sql)
    );
}
#[test]
fn update_collision_must_abort() {
    let db = Database::open_in_memory().unwrap();
    db.execute(INIT).unwrap();
    db.execute("INSERT INTO t VALUES(2,0);").unwrap();
    assert!(db.execute("UPDATE t SET id=id+1;").is_err());
    assert_eq!(
        db.execute("SELECT id FROM t ORDER BY id")
            .unwrap()
            .to_sqlite_list(),
        "1\n2"
    );
}

// 只模拟瞬时读错误，磁盘上的所有字节都保持完好。恢复器必须保留再次尝试的机会。
struct ReadFault(Arc<MemoryStorage>);
impl Storage for ReadFault {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> mini_sqlite::error::Result<()> {
        if off == 32 {
            return Err(Error::Io(std::io::Error::other(
                "first WAL frame read failed",
            )));
        }
        self.0.read_at(off, buf)
    }
    fn write_at(&self, off: u64, b: &[u8]) -> mini_sqlite::error::Result<()> {
        self.0.write_at(off, b)
    }
    fn set_len(&self, n: u64) -> mini_sqlite::error::Result<()> {
        self.0.set_len(n)
    }
    fn sync(&self) -> mini_sqlite::error::Result<()> {
        self.0.sync()
    }
    fn len(&self) -> mini_sqlite::error::Result<u64> {
        self.0.len()
    }
}
#[test]
fn wal_read_error_must_not_truncate_committed_frames() {
    let main = Arc::new(MemoryStorage::new());
    let j = Arc::new(MemoryStorage::new());
    let w = Arc::new(MemoryStorage::new());
    let db =
        Database::open_with_storages(main.clone(), j.clone(), w.clone(), JournalMode::Wal).unwrap();
    db.execute(INIT).unwrap();
    drop(db);
    let len = w.len().unwrap();
    let failed = Database::open_with_storages(
        main.clone(),
        j.clone(),
        Arc::new(ReadFault(w.clone())),
        JournalMode::Wal,
    )
    .is_err();
    assert_eq!(w.len().unwrap(), len, "open returned an error: {failed}");
    assert!(failed);
    let db = Database::open_with_storages(main, j, w, JournalMode::Wal).unwrap();
    assert_eq!(db.execute("SELECT v FROM t").unwrap().to_sqlite_list(), "0");
}
#[test]
fn aborted_multi_page_commit_must_not_leak_into_next_transaction() {
    let main = Arc::new(FaultInjectionStorage::new());
    let j = Arc::new(FaultInjectionStorage::new());
    let w = Arc::new(MemoryStorage::new());
    let open = || {
        Database::open_with_storages(
            main.clone(),
            j.clone(),
            w.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    let db = open();
    db.execute("CREATE TABLE a(v INTEGER);CREATE TABLE b(v INTEGER);INSERT INTO a VALUES(0);INSERT INTO b VALUES(0);").unwrap();
    db.execute("BEGIN;UPDATE a SET v=1;UPDATE b SET v=1;")
        .unwrap();
    // 页 1 和表 a 写出，表 b 写入失败。连接必须先恢复或拒绝后续写入。
    main.set_fail_on_write(Some(3));
    assert!(db.execute("COMMIT;").is_err());
    main.set_fail_on_write(None);
    let next = db.execute("CREATE TABLE c(x INTEGER);");
    drop(db);
    let db = open();
    let a = db.execute("SELECT v FROM a").unwrap().to_sqlite_list();
    let b = db.execute("SELECT v FROM b").unwrap().to_sqlite_list();
    assert_eq!(
        (a, b),
        ("0".to_string(), "0".to_string()),
        "next write: {next:?}"
    );
}
