//! Test the file the reader receives, including the schema after rejected DDL.
use mini_sqlite::Database;
use std::process::Command;

#[test]
fn column_boundary_keeps_schema_readable() {
    for n in [1999, 2000, 2001] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundary.db");
        let db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t(x); INSERT INTO t VALUES(1)")
            .unwrap();
        let cols = (0..n)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let keys = vec!["x"; n].join(",");
        for sql in [
            format!("CREATE TABLE wide({cols})"),
            format!("CREATE INDEX ix ON t({keys})"),
        ] {
            assert_eq!(db.execute(&sql).is_ok(), n <= 2000);
        }
        db.close_for_handoff().unwrap();
        let oracle = Command::new("sqlite3")
            .args(["-init", "/dev/null", "-batch", "-bail"])
            .arg(path)
            .arg("PRAGMA integrity_check; SELECT count(*) FROM sqlite_schema; SELECT x FROM t")
            .output()
            .unwrap();
        assert!(
            oracle.status.success(),
            "{}",
            String::from_utf8_lossy(&oracle.stderr)
        );
        assert_eq!(
            String::from_utf8(oracle.stdout).unwrap(),
            if n <= 2000 {
                "ok\n3\n1\n"
            } else {
                "ok\n1\n1\n"
            }
        );
    }
}
