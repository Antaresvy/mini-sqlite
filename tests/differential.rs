use std::collections::BTreeMap;
use std::process::Command;

use mini_sqlite::database::Database;
use tempfile::TempDir;

fn run_sqlite3(path: &std::path::Path, sql: &str) -> Vec<String> {
    let out = Command::new("sqlite3")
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
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect()
}

fn to_multiset(rows: &[String]) -> BTreeMap<&str, usize> {
    let mut m = BTreeMap::new();
    for r in rows {
        *m.entry(r.as_str()).or_insert(0) += 1;
    }
    m
}

#[test]
fn differential_sql_suite_ordered_and_multiset_matches_official_sqlite3() {
    let dir = TempDir::new().unwrap();
    let mini_path = dir.path().join("mini.db");
    let ref_path = dir.path().join("ref.db");

    let setup_sql = "
        CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, dept TEXT, salary REAL);
        CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER, amount REAL, status TEXT);
        INSERT INTO users VALUES (1, 'Alice', 'eng', 100.0), (2, 'Bob', 'sales', 80.5), (3, 'Carol', 'eng', 120.0), (4, 'Dave', 'ops', NULL), (5, 'Eve', 'sales', 80.5);
        INSERT INTO orders VALUES (10, 1, 50.0, 'paid'), (11, 1, 150.0, 'paid'), (12, 2, 200.0, 'open'), (13, 3, 30.0, 'paid'), (14, 99, 10.0, 'orphan');
        CREATE INDEX idx_users_dept ON users(dept);
        CREATE INDEX idx_orders_uid ON orders(user_id);
        UPDATE users SET salary = 95.0 WHERE id = 2;
        DELETE FROM orders WHERE id = 14;
    ";

    let db = Database::open(&mini_path).unwrap();
    db.execute(setup_sql).unwrap();
    run_sqlite3(&ref_path, setup_sql);

    // 1. Ordered queries (exact sequence equality)
    let ordered_queries = [
        "SELECT id, name, salary FROM users ORDER BY id ASC;",
        "SELECT dept, COUNT(*), COUNT(salary), SUM(salary), AVG(salary), MIN(salary), MAX(salary) FROM users GROUP BY dept ORDER BY dept ASC;",
        "SELECT dept, COUNT(*) FROM users GROUP BY dept HAVING COUNT(*) >= 2 ORDER BY dept ASC;",
        "SELECT id, name FROM users WHERE dept = 'eng' ORDER BY id ASC;",
        "SELECT id, name FROM users ORDER BY salary DESC, id ASC LIMIT 3 OFFSET 1;",
        "SELECT COUNT(*), COUNT(salary), SUM(salary) FROM users WHERE id > 999;",
        "SELECT dept, COUNT(*) FROM users WHERE id > 999 GROUP BY dept;",
    ];
    for q in ordered_queries {
        let mini_rows: Vec<String> = db
            .execute(q)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.format_sqlite_text())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        let ref_rows = run_sqlite3(&ref_path, q);
        assert_eq!(mini_rows, ref_rows, "ordered query mismatch for: {q}");
    }

    // 2. Unordered / JOIN queries (count-preserving Multiset equality!)
    let unordered_queries = [
        "SELECT u.name, o.amount FROM users u INNER JOIN orders o ON u.id = o.user_id;",
        "SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id;",
        // Critical LEFT JOIN trap: outer WHERE MUST filter NULL-padded rows!
        "SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE o.amount > 100.0;",
        "SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE o.amount IS NULL;",
        "SELECT DISTINCT dept FROM users;",
    ];
    for q in unordered_queries {
        let mini_rows: Vec<String> = db
            .execute(q)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.format_sqlite_text())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        let ref_rows = run_sqlite3(&ref_path, q);
        assert_eq!(
            to_multiset(&mini_rows),
            to_multiset(&ref_rows),
            "multiset mismatch for: {q}\nmini={mini_rows:?}\nref={ref_rows:?}"
        );
    }

    // 3. Offline bidirectional handoff: official sqlite3 reads mini.db and checks integrity!
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        run_sqlite3(&mini_path, "PRAGMA integrity_check;"),
        vec!["ok"]
    );

    // 4. Two-phase UPDATE avoiding Halloween problem (`id = id + 10`)!
    let db2 = Database::open(&mini_path).unwrap();
    db2.execute("UPDATE users SET id = id + 10;").unwrap();
    db2.prepare_for_sqlite3().unwrap();
    drop(db2);
    assert_eq!(
        run_sqlite3(&mini_path, "PRAGMA integrity_check;"),
        vec!["ok"]
    );
    assert_eq!(
        run_sqlite3(&mini_path, "SELECT id FROM users ORDER BY id ASC;"),
        vec!["11", "12", "13", "14", "15"]
    );
}
