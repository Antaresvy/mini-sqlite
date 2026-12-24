//! Compare the supported SQL subset with the local sqlite3 CLI.
use mini_sqlite::{
    Database, Error,
    catalog::schema::parse_create_table_ddl,
    types::{PageId, RowId},
};
use std::process::Command;

fn compare(sql: &str) {
    let reference = Command::new("sqlite3")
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
        .unwrap();
    assert!(
        reference.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let db = Database::open_in_memory().unwrap();
    let got = db.execute(sql).unwrap().to_sqlite_list();
    assert_eq!(
        got,
        String::from_utf8(reference.stdout)
            .unwrap()
            .trim_end_matches('\n'),
        "{sql}"
    );
}

#[test]
fn quoted_type_whitespace_requires_an_autoindex_in_both_ddl_paths() {
    for sql in [
        r#"CREATE TABLE t(x " INTEGER" PRIMARY KEY)"#,
        r#"CREATE TABLE t(x "INTEGER ", PRIMARY KEY(x))"#,
    ] {
        let db = Database::open_in_memory().unwrap();
        assert!(matches!(db.execute(sql), Err(Error::UnsupportedFeature(_))));
        assert!(matches!(
            parse_create_table_ddl("t", PageId::new(2).unwrap(), sql, RowId::FIRST),
            Err(Error::UnsupportedFeature(_))
        ));
    }
    compare(
        r#"CREATE TABLE t(x "inTEGer" PRIMARY KEY); INSERT INTO t VALUES(9); SELECT x,rowid FROM t"#,
    );
}

#[test]
fn like_can_backtrack_from_a_percent_character_in_the_input() {
    compare(
        "SELECT '%xyz' LIKE '%Z', 'a%中b' LIKE 'a%_b', '%%xyz' LIKE '%%x%', 'ab' LIKE '%_c', NULL LIKE '%'",
    );
}

#[test]
fn self_join_wildcards_expand_only_the_visible_instance() {
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x); INSERT INTO t VALUES(1,9),(2,8);
        SELECT a.*, T.* FROM t AS a JOIN t ON a.id=1 AND t.id=2",
    );
}

#[test]
fn hidden_table_name_cannot_qualify_a_column_or_wildcard() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(x)").unwrap();
    for sql in ["SELECT t.x FROM t a", "SELECT t.* FROM t a"] {
        assert!(matches!(db.execute(sql), Err(Error::Schema(_))), "{sql}");
    }
}

const SCORES: &str = "CREATE TABLE t(g, label, score);
    INSERT INTO t VALUES(1,'z',NULL),(1,'c',3),(1,'d',3),(1,'y',NULL),
                        (2,'a',7),(2,'x',1),(3,'m',NULL),(3,'n',NULL);";

#[test]
fn global_min_uses_the_winning_row_even_with_other_aggregates() {
    for clause in ["", "WHERE g=3", "WHERE g=9"] {
        compare(&format!(
            "{SCORES} SELECT rowid, label, min(score)+1, count(*) FROM t {clause}"
        ));
    }
}

#[test]
fn grouped_max_uses_the_same_row_in_select_having_and_order_by() {
    compare(&format!(
        "{SCORES} SELECT g, label, max(score) AS best FROM t
        GROUP BY g HAVING label <> 'z' AND (best > 0 OR best IS NULL) ORDER BY label, best"
    ));
}

#[test]
fn extremum_in_having_or_order_by_also_selects_the_row() {
    compare(&format!(
        "{SCORES} SELECT g, label FROM t GROUP BY g HAVING min(score)>0 ORDER BY g"
    ));
    compare(&format!(
        "{SCORES} SELECT g, label FROM t GROUP BY g ORDER BY max(score)"
    ));
}

#[test]
fn blob_concat_validates_the_combined_bytes() {
    compare("SELECT X'E4'||X'B8AD', 'A'||X'62', X''||7, X'FF'||NULL, (X'610062'||'')='a'");
}

#[test]
fn blob_like_uses_utf8_up_to_the_first_nul() {
    compare("SELECT X'6162' LIKE 'A%', '中' LIKE X'5F', X'410042' LIKE 'a', 'ab' LIKE X'6142007A'");
}

#[test]
fn invalid_utf8_in_text_operations_fails_explicitly() {
    let db = Database::open_in_memory().unwrap();
    for sql in [
        "SELECT X'FF'||'a'",
        "SELECT X'FF' LIKE '%'",
        "SELECT 'a' LIKE X'FF'",
    ] {
        assert!(
            matches!(db.execute(sql), Err(Error::UnsupportedFeature(_))),
            "{sql}"
        );
    }
}

#[test]
fn one_extremum_with_two_rowid_spellings() {
    for query in [
        "SELECT v,max(id) FROM t HAVING max(rowid)>0",
        "SELECT v,max(rowid) FROM t ORDER BY max(id)",
    ] {
        compare(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v); INSERT INTO t VALUES(1,'a'),(2,'b'); {query}"
        ));
    }
}

#[test]
fn repeated_qualifier_requires_unique_column() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(db.execute("SELECT a.id FROM t a JOIN t a ON 1").is_err());
}

#[test]
fn repeated_qualifier_resolves_disjoint_columns() {
    for list in ["a.*", "a.y", "a.y,a.x"] {
        compare(&format!(
            "CREATE TABLE t(x);INSERT INTO t VALUES(7);CREATE TABLE s(y);INSERT INTO s VALUES(8);SELECT {list} FROM t a JOIN s a ON 1"
        ));
    }
}
#[test]
fn star_must_not_silently_duplicate_an_ambiguous_binding() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY);INSERT INTO t VALUES(1)")
        .unwrap();
    for list in ["u.*", "*"] {
        assert!(
            db.execute(&format!("SELECT {list} FROM t u JOIN t u ON 1"))
                .is_err()
        );
    }
}

#[test]
fn like_exhaustive_small_strings() {
    let mut inputs = vec![String::new()];
    for n in 1..=3 {
        for mut key in 0..4usize.pow(n) {
            let mut word = String::new();
            for _ in 0..n {
                word.push(['a', 'A', '%', '_'][key % 4]);
                key /= 4;
            }
            inputs.push(word);
        }
    }
    assert_eq!(inputs.len(), 85);
    let values = inputs
        .iter()
        .map(|s| format!("('{s}')"))
        .collect::<Vec<_>>()
        .join(",");
    compare(&format!(
        "CREATE TABLE words(v TEXT); INSERT INTO words VALUES {values};
        SELECT t.v LIKE p.v FROM words t JOIN words p ON 1 ORDER BY t.rowid,p.rowid"
    ));
}
