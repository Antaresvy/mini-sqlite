//! LIMIT 0 must preserve binding and result metadata without running its input.
use std::cell::Cell;
use std::sync::Arc;

use mini_sqlite::Database;
use mini_sqlite::catalog::Catalog;
use mini_sqlite::format::header::DatabaseHeader;
use mini_sqlite::planner::build_physical_plan;
use mini_sqlite::sql::binder::bind_select;
use mini_sqlite::sql::{Statement, parse_one_statement};
use mini_sqlite::storage::PageReader;
use mini_sqlite::storage::io::PageBuf;
use mini_sqlite::types::PageId;
use mini_sqlite::vdbe::execute_physical_plan;

fn overflow_db() -> Database {
    let db = Database::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, bucket INTEGER, x INTEGER);
         INSERT INTO t VALUES (1, 7, 9223372036854775807), (2, 7, 1);
         CREATE INDEX tx ON t(x);",
    )
    .unwrap();
    db
}

#[test]
fn limit_zero_skips_integer_overflowing_aggregates() {
    let db = overflow_db();
    // A positive LIMIT still evaluates the sum and reports overflow.
    assert!(db.execute("SELECT SUM(x) AS total FROM t LIMIT 1").is_err());
    for sql in [
        "SELECT SUM(x) AS total FROM t LIMIT 0",
        "SELECT SUM(x) AS total FROM t ORDER BY total LIMIT 0",
        "SELECT DISTINCT SUM(x) AS total FROM t LIMIT 0 OFFSET 3",
        "SELECT SUM(x) AS total FROM t GROUP BY bucket LIMIT 0",
        "SELECT SUM(x) AS total FROM t GROUP BY bucket HAVING SUM(x) > 0 LIMIT 0",
        "SELECT DISTINCT SUM(x) AS total FROM t GROUP BY bucket ORDER BY total LIMIT 0 OFFSET 2",
    ] {
        let result = db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert_eq!(result.columns, ["total"], "{sql}");
        assert!(result.rows.is_empty(), "{sql}");
    }
}

// Observe real physical reads after binding. Schema loading precedes query
// execution and is deliberately not counted.
struct ObservedReader<'a, R> {
    inner: &'a R,
    reads: Cell<usize>,
}

impl<R: PageReader> PageReader for ObservedReader<'_, R> {
    fn read_page(&self, id: PageId) -> mini_sqlite::Result<Arc<PageBuf>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.read_page(id)
    }

    fn page_count(&self) -> u32 {
        self.inner.page_count()
    }

    fn header(&self) -> &DatabaseHeader {
        self.inner.header()
    }
}

#[test]
fn limit_zero_does_not_read_input_pages() {
    let db = overflow_db();
    let snap = db.begin_read_snapshot().unwrap();
    let catalog = Catalog::load(&snap).unwrap();

    for sql in [
        "SELECT COUNT(*) AS c FROM t LIMIT 0",
        "SELECT COUNT(*) AS c FROM t GROUP BY bucket LIMIT 0",
        "SELECT DISTINCT COUNT(*) AS c FROM t GROUP BY bucket ORDER BY c LIMIT 0",
        "SELECT COUNT(*) AS c FROM t WHERE x > 0 LIMIT 0",
        "SELECT COUNT(*) AS c FROM t WHERE id = 1 LIMIT 0",
        "SELECT COUNT(*) AS c FROM t l JOIN t r ON l.id = r.x LIMIT 0",
        "SELECT id AS c FROM t LIMIT 0",
        "SELECT DISTINCT id AS c FROM t ORDER BY c LIMIT 0 OFFSET 2",
    ] {
        let Statement::Select(stmt) = parse_one_statement(sql).unwrap() else {
            unreachable!();
        };
        let bound = bind_select(&catalog, &stmt).unwrap();
        let plan = build_physical_plan(&catalog, &bound);
        let reader = ObservedReader {
            inner: &snap,
            reads: Cell::new(0),
        };
        let result = execute_physical_plan(&reader, &plan, bound.tables.len()).unwrap();
        assert_eq!(result.columns, ["c"], "{sql}");
        assert!(result.rows.is_empty(), "{sql}");
        assert_eq!(reader.reads.get(), 0, "{sql}");
    }
}

#[test]
fn limit_zero_preserves_metadata_for_empty_inputs_and_scalar_selects() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE TABLE t(x INTEGER);").unwrap();
    for sql in [
        "SELECT COUNT(*) AS c, SUM(x) AS total FROM t LIMIT 0",
        "SELECT DISTINCT COUNT(*) AS c, SUM(x) AS total FROM t GROUP BY x LIMIT 0",
        "SELECT COUNT(*) AS c, SUM(2) AS total LIMIT 0",
        "SELECT 1 AS c, 2 AS total LIMIT 0",
    ] {
        let result = db.execute(sql).unwrap();
        assert_eq!(result.columns, ["c", "total"], "{sql}");
        assert!(result.rows.is_empty(), "{sql}");
    }
    assert_eq!(
        db.execute("SELECT COUNT(*) AS c, SUM(x) AS total FROM t LIMIT 1")
            .unwrap()
            .to_sqlite_list(),
        "0|NULL"
    );
}

#[test]
fn limit_zero_does_not_bypass_select_binding() {
    let db = overflow_db();
    for sql in [
        "SELECT SUM(missing) FROM t LIMIT 0",
        "SELECT SUM(x) FROM missing LIMIT 0",
        "SELECT SUM(x) FROM t WHERE SUM(x) > 0 LIMIT 0",
        "SELECT SUM(x) FROM t GROUP BY SUM(x) LIMIT 0",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
}
