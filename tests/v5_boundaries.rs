//! Cross-check logical values and complete writes, including paths through indexes.
use mini_sqlite::{
    database::{Database, JournalMode},
    storage::io::FaultInjectionStorage,
};
use std::{process::Command, sync::Arc};
fn oracle(sql: &str) -> String {
    let out = Command::new("sqlite3")
        .args(["-batch", "-bail", "-init", "/dev/null", ":memory:", sql])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn compare(sql: &str) {
    let actual = Database::open_in_memory()
        .unwrap()
        .execute(sql)
        .unwrap()
        .to_sqlite_list();
    assert_eq!(actual, oracle(sql), "{sql}");
}
#[test]
fn comparison_matrix_preserves_distinct_integer_keys() {
    for index in ["", "CREATE INDEX ix ON t(a);"] {
        for op in ["<", "<=", ">", ">=", "=", "!="] {
            for (l, r) in [
                ("a", "9007199254740993"),
                ("9007199254740993", "a"),
                ("a", "'9007199254740993'"),
            ] {
                compare(&format!(
                    "CREATE TABLE t(a REAL);INSERT INTO t VALUES(9007199254740992.0),(9007199254740994.0);{index}SELECT rowid FROM t WHERE {l}{op}{r} ORDER BY rowid;"
                ));
            }
        }
    }
}
#[test]
fn real_text_round_trips_follow_sqlite() {
    compare(
        "CREATE TABLE t(a TEXT);INSERT INTO t VALUES(1e-5),(1e-4),(0.1),(1.0/3),(0.1+0.2),(49.47),(1e15),(1e16),(1e17),(-1e20),(1e23),(1e-308),(5e-324),(1.7976931348623157e308),(1e999),(-1e999),(-0.0),(3.141592653589793);SELECT a FROM t ORDER BY rowid",
    );
}
#[test]
fn generated_precedence_matrix_matches_sqlite() {
    let mut expressions = Vec::new();
    for left in [
        "=", "<>", "<", "<=", ">", ">=", "+", "-", "*", "/", "||", "AND", "OR",
    ] {
        for right in [
            "=", "<>", "<", "<=", ">", ">=", "+", "-", "*", "/", "||", "AND", "OR",
        ] {
            expressions.push(format!("2 {left} 2 {right} 2"));
        }
    }
    compare(&format!("SELECT {}", expressions.join(",")));
}
#[test]
fn pragma_parentheses_and_checkpoint_validation() {
    let db = Database::open_in_memory().unwrap();
    db.execute("PRAGMA journal_mode(WAL);CREATE TABLE t(a);PRAGMA wal_checkpoint(PASSIVE)")
        .unwrap();
    assert!(!db.wal_storage().is_empty().unwrap());
    assert!(db.execute("PRAGMA wal_checkpoint=bogus").is_err());
    db.execute("PRAGMA wal_checkpoint(TRUNCATE);PRAGMA journal_mode(DELETE)")
        .unwrap();
    assert!(db.wal_storage().is_empty().unwrap());
    assert_eq!(db.journal_mode(), JournalMode::RollbackJournal);
}
#[test]
fn hard_links_cannot_fork_journal_names() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("one");
    let q = tmp.path().join("two");
    Database::open(&p).unwrap().close_for_handoff().unwrap();
    std::fs::hard_link(&p, &q).unwrap();
    assert!(Database::open(&q).is_err());
    assert!(!tmp.path().join("two-mini-wal").exists());
}
#[test]
fn empty_wal_sync_error_blocks_reopen() {
    let devices: [Arc<FaultInjectionStorage>; 3] =
        std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
    let open = || {
        Database::open_with_storages(
            devices[0].clone(),
            devices[1].clone(),
            devices[2].clone(),
            JournalMode::RollbackJournal,
        )
    };
    let db = open().unwrap();
    db.execute("CREATE TABLE t(x); INSERT INTO t VALUES(1)")
        .unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("UPDATE t SET x=2").unwrap();
    devices[2].set_fail_on_sync(Some(1));
    assert!(db.close_for_handoff().is_err());
    devices[2].set_fail_on_sync(Some(1));
    assert!(open().is_err());
    assert_eq!(
        open()
            .unwrap()
            .execute("SELECT x FROM t")
            .unwrap()
            .to_sqlite_list(),
        "2"
    );
    assert!(devices[2].durable_bytes().is_empty());
}

#[test]
fn every_acknowledged_write_survives_reopen_schedule() {
    // Enumerate whether power is lost immediately after each failed handoff
    // or only after the next acknowledged rollback-journal update.
    for schedule in 0..8 {
        let d: [Arc<FaultInjectionStorage>; 3] =
            std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()));
        let open = || {
            Database::open_with_storages(
                d[0].clone(),
                d[1].clone(),
                d[2].clone(),
                JournalMode::RollbackJournal,
            )
            .unwrap()
        };
        let crash = || d.iter().for_each(|disk| disk.simulate_power_loss());
        let mut db = open();
        db.execute("CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(0)")
            .unwrap();
        for step in 0..3 {
            db.set_journal_mode(JournalMode::Wal).unwrap();
            db.execute("UPDATE t SET v=v+1").unwrap();
            d[2].set_fail_on_sync(Some(1));
            assert!(db.close_for_handoff().is_err());
            if schedule & (1 << step) != 0 {
                crash();
            }
            db = open();
            assert_eq!(
                db.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
                (step * 2 + 1).to_string()
            );
            db.set_journal_mode(JournalMode::RollbackJournal).unwrap();
            db.execute("UPDATE t SET v=v+1").unwrap();
            drop(db);
            crash();
            db = open();
            assert_eq!(
                db.execute("SELECT v FROM t").unwrap().to_sqlite_list(),
                (step * 2 + 2).to_string(),
                "schedule {schedule}, step {step}"
            );
        }
    }
}

#[test]
fn generated_writes_match_full_rows_and_integrity() {
    for mutator in ["DELETE FROM t", "UPDATE t SET v=v+1"] {
        for op in ["<", "<=", ">", ">="] {
            let sql = format!(
                "CREATE TABLE t(x INT, y INT, z INT, v INT);CREATE INDEX ix ON t(v);
            INSERT INTO t VALUES(0,1,1,0),(1,2,3,10),(2,2,2,20),(3,1,2,30);
            {mutator} WHERE x=y{op}z;SELECT rowid,x,y,z,v FROM t ORDER BY rowid;"
            );
            let db = Database::open_in_memory().unwrap();
            assert_eq!(
                db.execute(&sql).unwrap().to_sqlite_list(),
                oracle(&sql),
                "{sql}"
            );
            assert_eq!(
                db.execute("PRAGMA integrity_check")
                    .unwrap()
                    .to_sqlite_list(),
                "ok"
            );
        }
    }
}

#[test]
fn symlink_uses_real_file_and_preserves_legacy_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    let alias = tmp.path().join("alias");
    let log = tmp.path().join("alias-mini-wal");
    Database::open(&real).unwrap().close_for_handoff().unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    Database::open(&alias).unwrap().close_for_handoff().unwrap();
    assert!(!log.exists());
    std::fs::write(&log, b"legacy").unwrap();
    assert!(Database::open(&alias).is_err());
    assert_eq!(std::fs::read(log).unwrap(), b"legacy");
}

#[test]
fn join_key_and_where_filter_share_comparison_semantics() {
    for ix in ["", "CREATE INDEX ix ON r(k);"] {
        compare(&format!(
            "CREATE TABLE l(k INTEGER);CREATE TABLE r(k REAL);
          INSERT INTO l VALUES(9007199254740992),(9007199254740993);
          INSERT INTO r VALUES(9007199254740992.0);{ix}
          SELECT l.k FROM l JOIN r ON r.k=l.k ORDER BY l.k"
        ));
    }
}
