use mini_sqlite::database::Database;
use mini_sqlite::storage::pager::PageReader;
use std::{fs, process::Command};
fn sqlite(p: &std::path::Path, s: &str) -> String {
    let o = Command::new("sqlite3")
        .arg("-batch")
        .arg(p)
        .arg(s)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().into()
}
#[test]
fn legacy_stale_header_size_must_not_truncate_valid_overflow_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("db");
    sqlite(
        &p,
        "PRAGMA page_size=4096; CREATE TABLE ordinary(v); CREATE TABLE payload(v); INSERT INTO payload VALUES(zeroblob(20000));",
    );
    let before = fs::read(&p).unwrap();
    let mut altered = before.clone();
    let page_count = before.len() / 4096;
    assert!(page_count > 3);
    let change = u32::from_be_bytes(before[24..28].try_into().unwrap());
    // Per SQLite format, when the version-valid-for != change counter, the
    // db-size-in-pages header field is ignored and physical file size is used.
    altered[28..32].copy_from_slice(&3u32.to_be_bytes());
    altered[92..96].copy_from_slice(&change.wrapping_add(1).to_be_bytes());
    fs::write(&p, &altered).unwrap();
    let oracle = sqlite(&p, "PRAGMA integrity_check; SELECT length(v) FROM payload;");
    eprintln!("oracle before mini write: {oracle:?}; pages={page_count}");
    assert_eq!(oracle, "ok\n20000");
    let db = Database::open(&p).unwrap();
    db.execute("INSERT INTO ordinary VALUES(1)").unwrap();
    db.close_for_handoff().unwrap();
    let len = fs::metadata(&p).unwrap().len() / 4096;
    let check = sqlite(&p, "PRAGMA integrity_check;");
    eprintln!(
        "after successful mini SQL and checked close: pages={len}, SQLite integrity={check:?}"
    );
    assert_eq!(check, "ok");
    assert_eq!(sqlite(&p, "SELECT length(v) FROM payload"), "20000");
}

#[test]
fn invalid_header_counts_use_physical_size_for_rollback_and_wal() {
    use mini_sqlite::JournalMode;
    for mode in [JournalMode::RollbackJournal, JournalMode::Wal] {
        for advertised in [0u32, 3, 99] {
            let tmp = tempfile::tempdir().unwrap();
            let p = tmp.path().join("db");
            sqlite(
                &p,
                "PRAGMA page_size=4096;CREATE TABLE ordinary(v);CREATE TABLE payload(v);INSERT INTO payload VALUES(zeroblob(20000));",
            );
            let mut bytes = fs::read(&p).unwrap();
            let page_count = u32::try_from(bytes.len() / 4096).unwrap();
            let change = u32::from_be_bytes(bytes[24..28].try_into().unwrap());
            bytes[28..32].copy_from_slice(&advertised.to_be_bytes());
            bytes[92..96].copy_from_slice(&change.wrapping_add(1).to_be_bytes());
            fs::write(&p, &bytes).unwrap();
            assert_eq!(
                sqlite(&p, "PRAGMA integrity_check"),
                "ok",
                "{mode:?} {advertised}"
            );
            let db = Database::open(&p).unwrap();
            assert_eq!(
                db.begin_read_snapshot().unwrap().header().db_size_pages,
                page_count
            );
            db.set_journal_mode(mode).unwrap();
            db.execute("INSERT INTO ordinary VALUES(1)").unwrap();
            db.close_for_handoff().unwrap();
            assert_eq!(
                sqlite(
                    &p,
                    "PRAGMA integrity_check;SELECT length(v) FROM payload;SELECT v FROM ordinary"
                ),
                "ok\n20000\n1",
                "{mode:?} {advertised}"
            );
        }
    }
}
