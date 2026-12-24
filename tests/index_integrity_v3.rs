//! Adversarial index tests: compare with SQLite, not just our own cursor.
use mini_sqlite::Database;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn sqlite(path: &Path, sql: &str) -> String {
    let mut child = Command::new("sqlite3")
        .arg("-bail")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{sql}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}: {}",
        sql,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

fn handoff(db: Database) {
    db.prepare_for_sqlite3().unwrap();
    drop(db);
}

#[test]
fn unique_prefix_across_levels_with_desc_and_nullable_composite_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unique.db");
    sqlite(
        &path,
        "PRAGMA page_size=4096;
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, x INTEGER);
        CREATE UNIQUE INDEX uq ON t(k DESC,x ASC);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
        INSERT INTO t SELECT i,i,i%7 FROM n;",
    );
    let db = Database::open(&path).unwrap();
    // Every existing non-null prefix must be rejected, independent of which
    // leaf or interior pivot currently stores it and rowid tie breaker.
    for id in [1, 40, 167, 333, 500, 666, 999, 1000] {
        for new_rid in [-1_i64, 2001] {
            assert!(
                db.execute(&format!("INSERT INTO t VALUES({new_rid},{id},{})", id % 7))
                    .is_err()
            );
        }
    }
    // A different complete indexed-column prefix is not a uniqueness conflict.
    db.execute("INSERT INTO t VALUES(2001,333,100)").unwrap();
    db.execute("INSERT INTO t VALUES(2002,NULL,9),(2003,NULL,9),(2004,8,NULL),(2005,8,NULL)")
        .unwrap();
    assert_eq!(
        db.execute("SELECT COUNT(*) FROM t")
            .unwrap()
            .to_sqlite_list(),
        "1005"
    );
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    handoff(db);
    assert_eq!(sqlite(&path, "PRAGMA integrity_check"), "ok");
}

#[test]
fn integrity_check_rejects_corresponding_duplicate_unique_keys_even_if_counts_match() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt_unique.db");
    // Build a well-formed NONunique tree, then independently simulate an
    // incorrect unique metadata claim. All rowids/counts/physical page
    // links are otherwise valid, so old integrity checking said 'ok'.
    sqlite(
        &path,
        "CREATE TABLE t(id INTEGER PRIMARY KEY,k INTEGER);
        CREATE INDEX ix ON t(k);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
        INSERT INTO t SELECT i,99 FROM n;
        \n.dbconfig defensive off\nPRAGMA writable_schema=ON;
        UPDATE sqlite_schema SET sql='CREATE UNIQUE INDEX ix ON t(k)' WHERE name='ix';",
    );
    let oracle = sqlite(&path, "PRAGMA integrity_check");
    assert!(oracle.contains("non-unique entry in index ix"), "{oracle}");
    let db = Database::open(&path).unwrap();
    let ours = db
        .execute("PRAGMA integrity_check")
        .unwrap()
        .to_sqlite_list();
    assert!(ours.contains("non-unique entry in index ix"), "{ours}");
    assert!(
        ours.contains("duplicate table keys violate UNIQUE index ix"),
        "{ours}"
    );
}

fn long_key(serial: u64, len: usize) -> String {
    let mut s = format!("{serial:012}");
    s.push_str(&"x".repeat(len));
    s
}

#[test]
fn multilevel_variable_length_index_mutations_and_root_shrink_match_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let actual = dir.path().join("actual.db");
    let expected = dir.path().join("expected.db");
    let mut init = String::from(
        "PRAGMA page_size=4096;
         CREATE TABLE t(id INTEGER PRIMARY KEY,k TEXT,n INTEGER);
         CREATE UNIQUE INDEX uq ON t(k DESC,n ASC);
         CREATE INDEX ix ON t(n,k DESC);
         BEGIN;",
    );
    // Vary local payload sizes across the index overflow threshold.
    // 180 rows with wide keys force internal pivots at multiple levels.
    let widths = [20, 700, 970, 1000, 1400, 5000];
    for id in 1..=180_u64 {
        let k = long_key(id, widths[id as usize % widths.len()]);
        init.push_str(&format!("INSERT INTO t VALUES({id},'{k}',{});", id % 9));
    }
    init.push_str("COMMIT;");
    for path in [&actual, &expected] {
        sqlite(path, &init);
        assert_eq!(sqlite(path, "PRAGMA integrity_check"), "ok");
        let depth = sqlite(path, "SELECT max(length(path)) FROM dbstat WHERE name='uq'")
            .parse::<usize>()
            .unwrap();
        assert!(
            depth >= 9,
            "fixture failed to produce deep index tree: {depth}"
        );
    }

    let mut rng = 0x5653_f8ce_u64;
    let mut serial = 1000u64;
    let mut next_id = 181u64;
    for _round in 0..8 {
        let db = Database::open(&actual).unwrap();
        for i in 0..12 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let id = 1 + ((rng >> 32) % (next_id - 1));
            serial += 1;
            let k = long_key(serial, widths[(rng % widths.len() as u64) as usize]);
            let command = match i % 3 {
                0 => format!("DELETE FROM t WHERE id={id}"),
                1 => format!("UPDATE t SET k='{k}', n={} WHERE id={id}", rng % 13),
                _ => {
                    let sql = format!("INSERT INTO t VALUES({next_id},'{k}',{})", rng % 13);
                    next_id += 1;
                    sql
                }
            };
            db.execute(&command).unwrap();
            sqlite(&expected, &command);
        }
        assert_eq!(
            db.execute("PRAGMA integrity_check")
                .unwrap()
                .to_sqlite_list(),
            "ok"
        );
        let query = "SELECT id,k,n FROM t ORDER BY k DESC,n ASC,id";
        let ours = db.execute(query).unwrap().to_sqlite_list();
        assert!(
            ours == sqlite(&expected, query),
            "ordered row data mismatched"
        );
        let query = "SELECT id,n FROM t WHERE n=5 ORDER BY id";
        assert_eq!(
            db.execute(query).unwrap().to_sqlite_list(),
            sqlite(&expected, query)
        );
        handoff(db);
        assert_eq!(sqlite(&actual, "PRAGMA integrity_check"), "ok");
        assert!(
            sqlite(&actual, "SELECT id,k,n FROM t ORDER BY k DESC,n ASC,id")
                == sqlite(&expected, "SELECT id,k,n FROM t ORDER BY k DESC,n ASC,id"),
            "SQLite sees different row data in mutated file"
        );
    }

    let db = Database::open(&actual).unwrap();
    db.execute("DELETE FROM t").unwrap();
    assert_eq!(
        db.execute("PRAGMA integrity_check")
            .unwrap()
            .to_sqlite_list(),
        "ok"
    );
    handoff(db);
    assert_eq!(sqlite(&actual, "PRAGMA integrity_check"), "ok");
    assert_eq!(sqlite(&actual, "SELECT COUNT(*) FROM t"), "0");
    assert_eq!(
        sqlite(
            &actual,
            "SELECT count(*) FROM dbstat WHERE name='uq' OR name='ix'"
        ),
        "2",
        "both index roots must shrink to empty leaves with no orphan pages"
    );
}
