use std::process::Command;

use mini_sqlite::database::{Database, JournalMode};
use mini_sqlite::storage::btree::count_index_cells_by_level;
use mini_sqlite::transaction::CheckpointMode;
use mini_sqlite::types::Value;
use tempfile::TempDir;

#[test]
fn review_case_1_1200b_text_index_overflow_and_official_integrity_check() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("overflow_idx.db");
    let big_text = "0".repeat(1200);

    {
        let db = Database::open(&db_path).unwrap();
        db.execute("CREATE TABLE a(v TEXT);").unwrap();
        db.execute(&format!("INSERT INTO a VALUES('{big_text}');"))
            .unwrap();
        db.execute("CREATE INDEX ix_a ON a(v);").unwrap();
        let res = db
            .execute(&format!("SELECT v FROM a WHERE v = '{big_text}';"))
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Text(big_text.clone()));
        db.prepare_for_sqlite3().unwrap();
    }

    let out = Command::new("sqlite3")
        .arg(&db_path)
        .arg("PRAGMA integrity_check;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");

    let dbstat = Command::new("sqlite3")
        .arg(&db_path)
        .arg("SELECT pagetype FROM dbstat WHERE name='ix_a' AND pagetype='overflow';")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&dbstat.stdout).trim(), "overflow");
}

#[test]
fn review_case_2_1000_row_index_covers_interior_keys_without_missing_rows() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("index_interior.db");

    {
        let db = Database::open(&db_path).unwrap();
        db.execute("CREATE TABLE b(v INTEGER);").unwrap();
        let vals: Vec<String> = (1..=1000).map(|i| format!("({i})")).collect();
        db.execute(&format!("INSERT INTO b VALUES {};", vals.join(",")))
            .unwrap();
        db.execute("CREATE INDEX ix_b ON b(v);").unwrap();

        let snap = db.begin_read_snapshot().unwrap();
        let cat = mini_sqlite::catalog::Catalog::load(&snap).unwrap();
        let ix = cat.indexes.iter().find(|i| i.name == "ix_b").unwrap();
        let (leaf, interior) = count_index_cells_by_level(&snap, ix.root_page).unwrap();
        assert!(
            interior > 0,
            "expected interior keys, got leaf={leaf} interior={interior}"
        );
        assert_eq!(leaf + interior, 1000);
        drop(snap);

        // Range scan via Index B-Tree MUST return all 1000 rows without dropping interior keys!
        let res = db
            .execute("SELECT v FROM b WHERE v >= 1 ORDER BY v ASC;")
            .unwrap();
        assert_eq!(res.rows.len(), 1000);
        db.prepare_for_sqlite3().unwrap();
    }

    let out = Command::new("sqlite3")
        .arg(&db_path)
        .arg("PRAGMA integrity_check;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}

#[test]
fn review_case_3_sql_comparison_semantics_match_sqlite3() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(1);")
        .unwrap();
    let res = db
        .execute(
            "SELECT NULL = NULL, 1 = 1.0, 1 = '1', v = '1', 9007199254740993 = 9007199254740992.0 FROM t;",
        )
        .unwrap();
    assert_eq!(res.to_sqlite_list(), "NULL|1|0|1|0");
}

#[test]
fn review_case_4_wal_active_reader_blocks_checkpoint_until_commit() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("wal_snapshot.db");
    let db = Database::open(&db_path).unwrap();
    db.set_journal_mode(JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE target(x INTEGER); INSERT INTO target VALUES(1);")
        .unwrap();
    let init_cp = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    assert_eq!(init_cp.checkpointed_frames, 0);

    // 1. Old reader acquires snapshot at mark = 0 BEFORE reading `target`.
    let old_snap = db.begin_read_snapshot().unwrap();
    assert_eq!(old_snap.read_mark(), 0);

    // 2. Writer updates target from 1 -> 2 and commits to WAL.
    db.execute("UPDATE target SET x = 2;").unwrap();

    // 3. PASSIVE Checkpoint MUST NOT overwrite main DB pages needed by `old_snap`!
    let cp_during = db.wal_checkpoint(CheckpointMode::Passive).unwrap();
    assert!(cp_during.busy);
    assert!(cp_during.log_frames > cp_during.checkpointed_frames);

    // 4. Old reader reads `target` for the VERY FIRST TIME and MUST still see `1`!
    let cat_old = mini_sqlite::catalog::Catalog::load(&old_snap).unwrap();
    let stmt = match mini_sqlite::sql::parse_one_statement("SELECT x FROM target").unwrap() {
        mini_sqlite::sql::Statement::Select(s) => s,
        _ => unreachable!(),
    };
    let bound = mini_sqlite::sql::binder::bind_select(&cat_old, &stmt).unwrap();
    let plan = mini_sqlite::planner::build_physical_plan(&cat_old, &bound);
    let old_val =
        mini_sqlite::vdbe::execute_physical_plan(&old_snap, &plan, bound.tables.len()).unwrap();
    assert_eq!(old_val.to_sqlite_list(), "1");

    // 5. New reader sees `2`!
    assert_eq!(
        db.execute("SELECT x FROM target;")
            .unwrap()
            .to_sqlite_list(),
        "2"
    );

    // 6. Drop old reader -> TRUNCATE Checkpoint completes cleanly to (0, 0, 0)!
    drop(old_snap);
    let cp_done = db.wal_checkpoint(CheckpointMode::Truncate).unwrap();
    assert!(!cp_done.busy);
    assert_eq!(cp_done.log_frames, 0);
    assert_eq!(cp_done.checkpointed_frames, 0);

    // 7. Re-read sees `2` and official sqlite3 confirms integrity ok!
    assert_eq!(
        db.execute("SELECT x FROM target;")
            .unwrap()
            .to_sqlite_list(),
        "2"
    );
    db.prepare_for_sqlite3().unwrap();
    drop(db);

    let out = Command::new("sqlite3")
        .arg(&db_path)
        .arg("PRAGMA integrity_check;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}
