//! Copy into tests/v3_review.rs and run cargo test --offline --locked --test v3_review.
//! External oracle: sqlite3 CLI with dbstat. All disk fixtures use a private tempdir.
use mini_sqlite::{
    database::{Database, JournalMode},
    storage::io::{FaultInjectionStorage, Storage},
    transaction::CheckpointMode,
};
use std::{path::Path, process::Command, sync::Arc};
type Disk = Arc<FaultInjectionStorage>;
fn disks() -> [Disk; 3] {
    std::array::from_fn(|_| Arc::new(FaultInjectionStorage::new()))
}
fn open(d: &[Disk; 3], mode: JournalMode) -> mini_sqlite::error::Result<Database> {
    Database::open_with_storages(d[0].clone(), d[1].clone(), d[2].clone(), mode)
}
#[test]
fn wal_reopen_after_first_page_only_checkpoint() {
    let d = disks();
    let db = open(&d, JournalMode::Wal).unwrap();
    db.execute("CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(9);")
        .unwrap();
    d[0].set_fail_on_write(Some(2));
    assert!(db.wal_checkpoint(CheckpointMode::Truncate).is_err());
    drop(db);
    d[0].simulate_torn_write_and_power_loss(0, 4096);
    d[1].simulate_power_loss();
    d[2].simulate_power_loss();
    let db = open(&d, JournalMode::Wal).unwrap();
    assert_eq!(db.execute("select v from t").unwrap().to_sqlite_list(), "9");
}
#[test]
fn wal_interior_damage_must_not_silently_discard_commits() {
    let d = disks();
    open(&d, JournalMode::RollbackJournal)
        .unwrap()
        .execute("create table t(v integer);insert into t values(0);")
        .unwrap();
    let db = open(&d, JournalMode::Wal).unwrap();
    db.execute("update t set v=1;update t set v=2;").unwrap();
    assert_eq!(db.execute("select v from t").unwrap().to_sqlite_list(), "2");
    drop(db);
    let w = &d[2];
    let len = w.len().unwrap();
    assert!(len >= 32 + 2 * 4120);
    let mut b = [0u8; 1];
    let off = 32 + 24 + 100;
    w.read_at(off, &mut b).unwrap();
    b[0] ^= 1;
    w.write_at(off, &b).unwrap();
    w.sync().unwrap();
    let result = open(&d, JournalMode::Wal);
    let after = w.len().unwrap();
    if let Ok(db) = result {
        let value = db.execute("select v from t").unwrap().to_sqlite_list();
        assert_eq!(
            value, "2",
            "WAL length {len} -> {after}, opened stale state"
        );
    } else {
        assert_eq!(after, len, "preserve WAL for diagnosis");
    }
}
fn sqlite(p: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3").arg(p).arg(sql).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}
fn fixture(p: &Path, kind: &str) -> i64 {
    sqlite(
        p,
        &format!(
            "PRAGMA page_size=4096; CREATE TABLE t(id INTEGER PRIMARY KEY,k INTEGER); CREATE {kind} INDEX ix ON t(k); WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<1000) INSERT INTO t SELECT x,x FROM cnt;"
        ),
    );
    assert_eq!(sqlite(p, "pragma integrity_check"), "ok");
    sqlite(
        p,
        "select ncell+1 from dbstat where name='ix' and pagetype='leaf' order by path limit 1",
    )
    .parse()
    .unwrap()
}
#[test]
fn index_delete_all_including_pivots() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("t.db");
    fixture(&p, "");
    Database::open(&p)
        .unwrap()
        .execute("delete from t")
        .unwrap();
    assert_eq!(sqlite(&p, "select count(*) from t not indexed"), "0");
    let ids = sqlite(
        &p,
        "select coalesce(sum(ncell),0) from dbstat where name='ix'",
    );
    assert_eq!(
        sqlite(&p, "pragma integrity_check"),
        "ok",
        "remaining index cells {ids}"
    );
}
#[test]
fn unique_index_interior_key() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("t.db");
    let k = fixture(&p, "UNIQUE");
    let db = Database::open(&p).unwrap();
    let rejected = db
        .execute(&format!("insert into t values(1001,{k})"))
        .is_err();
    let check = db
        .execute("pragma integrity_check")
        .unwrap()
        .to_sqlite_list();
    drop(db);
    let oracle = sqlite(&p, "pragma integrity_check");
    assert!(
        rejected && oracle == "ok",
        "k={k}, rejected={rejected}, mini={check}, sqlite3={oracle}"
    );
}
fn mem() -> Database {
    Database::open_in_memory().unwrap()
}
#[test]
fn table_must_not_shadow_index() {
    let db = mem();
    db.execute("create table t(a int);create index ix on t(a);")
        .unwrap();
    assert!(db.execute("create table ix(b int)").is_err());
}
#[test]
fn repeated_primary_key() {
    assert!(
        mem()
            .execute("create table t(a integer primary key primary key)")
            .is_err()
    );
}
#[test]
fn index_name_cannot_change_constraint() {
    let db = mem();
    db.execute("create table t(a int);create index nonunique_idx on t(a)")
        .unwrap();
    db.execute("insert into t values(1),(1)").unwrap();
}
#[test]
fn min_div_neg_one() {
    let v = mem()
        .execute("select (-9223372036854775807 - 1) / -1")
        .unwrap()
        .to_sqlite_list();
    assert_eq!(v.parse::<f64>().unwrap(), 9223372036854775808.0);
}
#[test]
fn min_mod_neg_one() {
    assert_eq!(
        mem()
            .execute("select (-9223372036854775807 - 1) % -1")
            .unwrap()
            .to_sqlite_list(),
        "0"
    );
}
#[test]
fn real_remainder() {
    assert_eq!(
        mem()
            .execute("select 5.5 % 2")
            .unwrap()
            .to_sqlite_list()
            .parse::<f64>()
            .unwrap(),
        1.0
    );
}
#[test]
fn sum_integer_overflow() {
    let db = mem();
    db.execute("create table t(v integer);insert into t values(9223372036854775807),(1)")
        .unwrap();
    assert!(db.execute("select sum(v) from t").is_err());
}
#[test]
fn group_by_result_column() {
    let db = mem();
    db.execute("create table t(a int);insert into t values(1),(2),(1)")
        .unwrap();
    assert_eq!(
        db.execute("select a,count(*) from t group by 1 order by a")
            .unwrap()
            .to_sqlite_list(),
        "1|2\n2|1"
    );
}
#[test]
fn duplicate_insert_columns() {
    let db = mem();
    db.execute("create table t(a int);insert into t(a,a) values(2,3)")
        .unwrap();
    assert_eq!(db.execute("select a from t").unwrap().to_sqlite_list(), "2");
}
