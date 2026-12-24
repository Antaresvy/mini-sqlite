//! Cross-subsystem acceptance tests: data/index integrity, DML statement
//! atomicity, both persistence protocols, and offline SQLite handoff.
use std::{path::Path, process::Command};

use mini_sqlite::database::{Database, JournalMode};
use rand::{Rng, SeedableRng, rngs::StdRng};

fn oracle(path: &Path, sql: &str) -> std::process::Output {
    Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-list",
            "-nullvalue",
            "NULL",
        ])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap()
}
fn sqlite(path: &Path, sql: &str) -> String {
    let output = oracle(path, sql);
    assert!(
        output.status.success(),
        "sqlite3 {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

fn mixed_workload(mode: JournalMode) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("mini.db");
    let reference = tmp.path().join("reference.db");
    let schema = "PRAGMA page_size=4096;        CREATE TABLE t(id INTEGER PRIMARY KEY,k INTEGER,tag TEXT,amount INTEGER);        CREATE UNIQUE INDEX uq ON t(k,tag);        CREATE INDEX ik ON t(amount DESC,id ASC);        WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<700)        INSERT INTO t SELECT x,x,printf('%0120d',x),x%23 FROM n;";
    // Start from a genuine SQLite-created multi-page Index B-Tree, not one
    // built by the engine whose correctness is under test.
    sqlite(&p, schema);
    std::fs::copy(&p, &reference).unwrap();
    assert_eq!(sqlite(&p, "PRAGMA integrity_check;"), "ok");
    assert!(
        sqlite(
            &p,
            "SELECT count(*) FROM dbstat WHERE name='uq' AND pagetype='internal';"
        )
        .parse::<usize>()
        .unwrap()
            > 0
    );

    let mut rng = StdRng::seed_from_u64(0x0056_4433_2026);
    let mut next_id = 701;
    for round in 0..12 {
        let db = Database::open(&p).unwrap();
        db.set_journal_mode(mode).unwrap();
        let mut writes = String::from("BEGIN;");
        for _ in 0..8 {
            let id = rng.gen_range(1..next_id);
            match rng.gen_range(0..3) {
                0 => {
                    let key = if rng.gen_bool(0.2) {
                        "NULL".to_owned()
                    } else {
                        (next_id + 20_000).to_string()
                    };
                    writes.push_str(&format!(
                        "INSERT INTO t VALUES({next_id},{key},'new-{round}',{});",
                        rng.gen_range(-50..50)
                    ));
                    next_id += 1;
                }
                1 => writes.push_str(&format!("UPDATE t SET amount=amount+1 WHERE id={id};")),
                _ => writes.push_str(&format!("DELETE FROM t WHERE id={id};")),
            }
        }
        writes.push_str("COMMIT;");
        db.execute(&writes)
            .unwrap_or_else(|e| panic!("mode={mode:?} round={round}: {e}"));
        sqlite(&reference, &writes);

        // Constraint failure after a valid first row must roll back the whole
        // statement, including all secondary index modifications.
        let key = 80_000 + round;
        let bad = format!(
            "INSERT INTO t VALUES({next_id},{key},'collision',1),({}, {key},'collision',2);",
            next_id + 1
        );
        assert!(db.execute(&bad).is_err(), "accepted duplicate: {bad}");
        assert!(!oracle(&reference, &bad).status.success());
        assert_eq!(
            db.execute(&format!("SELECT count(*) FROM t WHERE k={key};"))
                .unwrap()
                .to_sqlite_list(),
            "0"
        );

        for q in [
            "SELECT id,k,tag,amount FROM t ORDER BY id;",
            "SELECT id,amount FROM t WHERE amount>=5 AND amount<=12 ORDER BY amount DESC,id;",
            "SELECT amount,count(*) FROM t GROUP BY 1 ORDER BY amount;",
            "SELECT id,k FROM t WHERE k IS NULL ORDER BY id;",
        ] {
            assert_eq!(
                db.execute(q).unwrap().to_sqlite_list(),
                sqlite(&reference, q),
                "mode={mode:?} round={round}, {q}"
            );
        }
        assert_eq!(
            db.execute("PRAGMA integrity_check;")
                .unwrap()
                .to_sqlite_list(),
            "ok"
        );
        db.prepare_for_sqlite3().unwrap();
        drop(db);
        // Official SQLite is a genuinely independent on-disk checker.
        assert_eq!(
            sqlite(&p, "PRAGMA integrity_check;"),
            "ok",
            "mode={mode:?}, round={round}"
        );
        assert_eq!(
            sqlite(&p, "SELECT id,k,tag,amount FROM t ORDER BY id;"),
            sqlite(&reference, "SELECT id,k,tag,amount FROM t ORDER BY id;"),
            "interop mode={mode:?}, round={round}"
        );
    }
}

#[test]
fn mixed_indexed_transactions_with_rollback_journal() {
    mixed_workload(JournalMode::RollbackJournal)
}
#[test]
fn mixed_indexed_transactions_with_wal_and_handoff() {
    mixed_workload(JournalMode::Wal)
}

#[test]
fn explicit_cli_memory_operand_does_not_create_files() {
    let tmp = tempfile::tempdir().unwrap();
    let process = Command::new(env!("CARGO_BIN_EXE_mini-sqlite"))
        .current_dir(tmp.path())
        .args([":memory:", "SELECT 1;"])
        .output()
        .unwrap();
    assert!(process.status.success());
    assert!(String::from_utf8_lossy(&process.stdout).contains("\n1\n"));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}
