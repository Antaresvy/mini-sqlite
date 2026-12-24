use mini_sqlite::Database;
use std::process::{Command, Output};

fn official(sql: &str) -> Output {
    Command::new("sqlite3")
        .args([
            "-batch",
            "-bail",
            "-init",
            "/dev/null",
            "-list",
            "-nullvalue",
            "NULL",
            ":memory:",
            sql,
        ])
        .output()
        .unwrap()
}

fn compare(sql: &str) {
    let expected = official(sql);
    assert!(
        expected.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let db = Database::open_in_memory().unwrap();
    let result = db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(
        result.to_sqlite_list(),
        String::from_utf8(expected.stdout)
            .unwrap()
            .trim_end_matches('\n'),
        "{sql}"
    );
}

fn both_overflow(sql: &str) {
    let expected = official(sql);
    assert!(!expected.status.success(), "{sql}");
    assert!(
        String::from_utf8_lossy(&expected.stderr).contains("integer overflow"),
        "{sql}"
    );
    let db = Database::open_in_memory().unwrap();
    let err = db.execute(sql).expect_err(sql);
    assert!(err.to_string().contains("integer overflow"), "{sql}: {err}");
}

#[test]
fn streaming_limit_does_not_evaluate_next_candidate_projection_or_filter() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'FF'); SELECT x||'' AS text FROM t LIMIT 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'FF'); SELECT x||'' AS text FROM t WHERE x||''='A' LIMIT 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'FF'); SELECT x||'' AS text FROM t LIMIT 1 OFFSET -9223372036854775808",
    );
}

#[test]
fn streaming_offset_skips_projection_including_unlimited_queries() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'FF'),(X'41'); SELECT x||'' AS text FROM t LIMIT 1 OFFSET 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'FF'),(X'41'); SELECT x||'' AS text FROM t LIMIT -9223372036854775808 OFFSET 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'FF'),(X'41'); SELECT x||'' AS text FROM t LIMIT -1 OFFSET 9223372036854775807",
    );
}

#[test]
fn distinct_counts_unique_rows_before_offset_and_stops_at_limit() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(X'41'),(X'41'),(X'42'),(X'FF'); SELECT DISTINCT x||'' AS text FROM t LIMIT 1 OFFSET 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(3),(3),(2),(1); SELECT DISTINCT x FROM t ORDER BY x DESC LIMIT 1 OFFSET 1",
    );
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(3),(3),(2),(1); SELECT x FROM t ORDER BY x ASC LIMIT 1 OFFSET 1",
    );
}

#[test]
fn streaming_left_join_limit_halts_all_producer_branches() {
    compare(
        "CREATE TABLE l(id INTEGER PRIMARY KEY); CREATE TABLE r(id INTEGER PRIMARY KEY,x); INSERT INTO l VALUES(1),(2),(3); INSERT INTO r VALUES(1,X'41'),(3,X'FF'); SELECT r.x||'' AS text FROM l LEFT JOIN r ON l.id=r.id LIMIT 1",
    );
    compare(
        "CREATE TABLE l(id INTEGER PRIMARY KEY); CREATE TABLE r(id INTEGER PRIMARY KEY,x); INSERT INTO l VALUES(1),(2),(3); INSERT INTO r VALUES(2,X'41'),(3,X'FF'); SELECT r.x||'' AS text FROM l LEFT JOIN r ON l.id=r.id LIMIT 1 OFFSET 1",
    );
}

#[test]
fn rejected_groups_still_finalize_all_needed_aggregates() {
    both_overflow(
        "CREATE TABLE t(x); INSERT INTO t VALUES(9223372036854775807),(1); SELECT SUM(x) FROM t HAVING COUNT(*)=0",
    );
    both_overflow(
        "CREATE TABLE t(x); INSERT INTO t VALUES(9223372036854775807),(1); SELECT SUM(x)+1 FROM t HAVING 0",
    );
    both_overflow(
        "CREATE TABLE t(x); INSERT INTO t VALUES(9223372036854775807),(1); SELECT COUNT(*) FROM t HAVING COUNT(*)=0 ORDER BY SUM(x)",
    );
    both_overflow(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g HAVING COUNT(*)=1",
    );
    both_overflow(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g HAVING g=2 OR COUNT(*)=0",
    );
}

#[test]
fn group_key_filters_do_not_finalize_excluded_groups() {
    compare(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g HAVING g=2",
    );
    compare(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g HAVING g>1 AND COUNT(*)=1",
    );
    compare(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g HAVING g=2 OR g=3",
    );
    compare(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g+0,SUM(x) FROM t GROUP BY g+0 HAVING g+0=2",
    );
    both_overflow(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,9223372036854775807),(1,1),(2,3); SELECT g,SUM(x) FROM t GROUP BY g+0 HAVING g=2",
    );
}

#[test]
fn zero_limit_still_skips_aggregate_and_empty_group_behavior() {
    compare(
        "CREATE TABLE t(x); INSERT INTO t VALUES(9223372036854775807),(1); SELECT SUM(x) AS total FROM t HAVING COUNT(*)=0 LIMIT 0",
    );
    compare("CREATE TABLE t(x); SELECT COUNT(*), SUM(x) FROM t HAVING COUNT(*)=0");
    compare("CREATE TABLE t(x); SELECT COUNT(*), SUM(x) FROM t HAVING COUNT(*)=1");
    compare(
        "CREATE TABLE t(g,x); INSERT INTO t VALUES(1,4),(1,5),(2,10); SELECT DISTINCT SUM(x) FROM t GROUP BY g HAVING COUNT(*)=1 ORDER BY SUM(x)",
    );
}
