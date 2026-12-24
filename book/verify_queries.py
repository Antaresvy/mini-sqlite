#!/usr/bin/env python3
"""Replay chapters 15–20 and appendix B using temporary databases. Never execute book code."""
import ast
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
MINI = ROOT / "target/debug/mini-sqlite"
SQLITE = ["sqlite3", "-batch", "-bail", "-init", "/dev/null", "-nullvalue", "NULL"]


def command(*args):
    result = subprocess.run(args, cwd=ROOT, capture_output=True, text=True, timeout=30)
    if result.returncode or result.stderr:
        raise RuntimeError(f"{args}: {result.stderr}")
    return result.stdout.rstrip("\n")


def mini(path, sql):
    return command(MINI, path, sql)


def ref(path, sql):
    return command(*SQLITE, path, sql)


def equal(actual, expected, label):
    if actual != expected:
        raise ValueError(f"{label}: got {actual!r}, expected {expected!r}")


def chapter(n):
    path, = (ROOT / "book/chapters").glob(f"ch{n}-*.md")
    return path.read_text().partition("## 阶段源码实验")[0]


def printed(text, output):
    if f"```text\n{output}\n```" not in text:
        raise ValueError(f"{text.splitlines()[0]} missing output:\n{output}")


def dml(tmp):
    text = chapter(15)
    db = tmp / "duplicate.db"
    schema = "CREATE TABLE t(id INTEGER PRIMARY KEY,a INTEGER NOT NULL,b TEXT);"
    insert = "INSERT INTO t(A,a,ID,id,b,B) VALUES(2,NULL,NULL,99,'first','last')"
    printed(text, mini(db, schema + "EXPLAIN " + insert))
    query = "SELECT id,a,b FROM t ORDER BY id;"
    stmt = insert + ",(4,5,1,77,'x','y');"
    result = mini(db, stmt + query)
    equal(result.splitlines()[1:], ref(":memory:", schema + stmt + query).splitlines(), query)
    printed(text, result + "\n" + ref(db, "PRAGMA integrity_check;" + query))

    db = tmp / "write.db"
    mini(db, "CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT NOT NULL);"
         "CREATE UNIQUE INDEX ix ON t(v); INSERT INTO t VALUES(1,'a'),(2,'b');")
    insert = "INSERT INTO t(v,id) VALUES('c',NULL);"
    update = "UPDATE t SET v=v||'!' WHERE id>1;"
    delete = "DELETE FROM t WHERE id=1;"
    printed(text, mini(db, "EXPLAIN " + insert))
    query = "SELECT id,v FROM t ORDER BY id;"
    printed(text, mini(db, query))
    alter = tmp / "alter.db"
    ref(alter, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES(1);"
        "ALTER TABLE t ADD COLUMN b TEXT; CREATE INDEX ix ON t(b);")
    mini(alter, "UPDATE t SET b='hello';")
    equal(ref(alter, "PRAGMA integrity_check; SELECT * FROM t;"), "ok\n1|hello", "ALTER")
    for sql in (update, delete):
        ops = mini(db, "EXPLAIN " + sql).split("addr  opcode\n")[1]
        ops = re.sub(r"Filter \{ .*, jump_if_false", "Filter { ..., jump_if_false", ops)
        ops = re.sub(r"EvalAssignment \{ column: 1, .*", "EvalAssignment { column: 1, ... }", ops)
        printed(text, ops)
    result = mini(db, insert + update + delete + query)
    printed(text, result + "\n" + ref(db, "PRAGMA integrity_check;" + query))
    equal(ref(db, "SELECT id FROM t WHERE v='c!';"), "3", "index lookup")


def pages(tmp):
    db = tmp / "index.db"
    stats = ref(db, """
        PRAGMA page_size=4096;
        CREATE TABLE a(v TEXT);
        INSERT INTO a VALUES(printf('%01200d', 0));
        CREATE INDEX ix_a ON a(v);
        CREATE TABLE b(v INTEGER);
        WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<1000)
          INSERT INTO b SELECT i FROM seq;
        CREATE INDEX ix_b ON b(v);
        SELECT name, pagetype, count(*), sum(ncell) FROM dbstat
          WHERE name IN ('ix_a','ix_b') GROUP BY name, pagetype ORDER BY name, pagetype;
        PRAGMA integrity_check;
    """)
    printed(chapter(16), stats + "\n" + mini(db, "SELECT COUNT(*) AS n FROM b WHERE v>=1;"))
    rows = mini(db, "SELECT v FROM b WHERE v >= 1 ORDER BY v ASC;").splitlines()[1:]
    equal(rows, list(map(str, range(1, 1001))), "index traversal")


def planner(tmp):
    text = chapter(17)
    db = tmp / "plan.db"
    mini(db, "CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER); INSERT INTO t VALUES(1,0);")
    seek = mini(db, "EXPLAIN SELECT v FROM t WHERE id=1;")
    ops = re.findall(r"^\d{4}  .*", seek, re.M)
    equal(len(ops), 9, "RowidSeek program")
    equal(ops[4], "0004  SeekRowid { cursor: 0, rowid_reg: 2, jump_if_missing: 7 }", "rowid miss")
    boundary = tmp / "boundary.db"
    mini(boundary, "CREATE TABLE r(a REAL); INSERT INTO r VALUES(9007199254740992.0),(9007199254740994.0);")
    for indexed in (False, True):
        if indexed:
            mini(db, "CREATE INDEX ix ON t(v);")
            mini(boundary, "CREATE INDEX ir ON r(a);")
        query = "SELECT v FROM t WHERE v='0';"
        printed(text, mini(db, "EXPLAIN " + query))
        for path, sql in [(db, query), (boundary, "SELECT rowid FROM r WHERE a < 9007199254740993;")]:
            equal(mini(path, sql).splitlines()[1:], ref(path, sql).splitlines(), sql)


SETUP = """
CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);
CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);
INSERT INTO users VALUES(1,'Ada'),(2,'Bo'),(3,'Cai'),(4,'Dee'),(5,'Eli');
INSERT INTO orders VALUES(10,1,60),(11,1,150),(12,2,NULL),
    (13,2,150),(14,2,150),(15,NULL,200),(16,99,200),(17,4,20);
CREATE TABLE delivery(id INTEGER PRIMARY KEY,order_id INTEGER,code TEXT);
INSERT INTO delivery VALUES(1,11,'X'),(2,13,'Y'),(3,13,'Z');
"""
QUERIES = [
    "SELECT u.id,o.id,o.amount FROM users u JOIN orders o "
    "ON u.id=o.user_id ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id AND o.amount>100 ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.amount>100 ORDER BY u.id,o.id;",
    "SELECT u.id,o.id,o.amount FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.amount IS NULL ORDER BY u.id,o.id;",
    "SELECT u.id FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id WHERE o.id IS NULL ORDER BY u.id;",
    "SELECT u.id,o.id,d.code FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id "
    "LEFT JOIN delivery d ON o.id=d.order_id ORDER BY u.id,o.id,d.id;",
    "SELECT u.id,o.id,d.code FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id "
    "JOIN delivery d ON o.id=d.order_id ORDER BY u.id,o.id,d.id;",
    "SELECT u.id,COUNT(*),COUNT(o.id),COUNT(o.amount) FROM users u "
    "LEFT JOIN orders o ON u.id=o.user_id GROUP BY u.id ORDER BY u.id;",
    "SELECT a.id,b.id FROM users a JOIN users b "
    "ON a.id<b.id ORDER BY a.id,b.id;",
    "SELECT u.id,o.amount FROM users u LEFT JOIN orders o ON u.id=o.user_id "
    "WHERE u.id=2 AND o.amount=150 ORDER BY u.id,o.amount;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o ON 0 ORDER BY u.id;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o ON 1 "
    "WHERE o.id=10 ORDER BY u.id;",
    "SELECT u.id,o.id FROM users u LEFT JOIN orders o "
    "ON u.id=o.user_id OR o.id=15 ORDER BY u.id,o.id;",
]


def joins(tmp):
    text = chapter(18)
    # Parse literals only to detect drift. All executed SQL comes from this file.
    example = text.split("```python\n")[1].split("```")[0]
    assignments = {a.targets[0].id: a.value for a in ast.parse(example).body
                   if isinstance(a, ast.Assign) and isinstance(a.targets[0], ast.Name)}
    equal(ast.literal_eval(assignments["setup"]), SETUP, "18.10 fixture")
    equal(ast.literal_eval(assignments["queries"]), QUERIES, "18.10 queries")
    db, official = tmp / "joins.db", tmp / "ref.db"
    mini(db, SETUP)
    ref(official, SETUP)
    summary = []
    for indexed in (False, True):
        if indexed:
            idx = ("CREATE INDEX ix_orders_uid ON orders(user_id);"
                   "CREATE INDEX ix_delivery_order ON delivery(order_id);")
            mini(db, idx)
            ref(official, idx)
        for i, sql in enumerate(QUERIES):
            body = mini(db, sql).splitlines()[1:]
            equal(body, ref(official, sql).splitlines(), sql)
            if i in (1, 2, 3, 4, 5, 6, 8, 10):
                printed(text, "\n".join(body))
            if i == 9:
                equal(len(body), 10, "self join")
            if i == 13:
                equal(len(body), 11, "OR")
                equal(sum(row.endswith("|15") for row in body), 5, "order 15")
                if "  NestedLoopJoin (Left)" not in mini(db, "EXPLAIN " + sql):
                    raise ValueError("OR join must not use an equality seek")
        summary.append(f"indexed = {indexed} passed = {len(QUERIES)}")
    summary += [f"total: {2 * len(QUERIES)}", ref(db, "PRAGMA integrity_check;")]
    printed(text, "\n".join(summary))

    printed(text, mini(db, QUERIES[0].replace("u.id,o.id,", "u.id AS uid,o.id AS oid,")))
    wildcard = "SELECT a.*, USERS.* FROM users AS a JOIN users ON a.id=1 AND users.id=2;"
    printed(text, mini(db, wildcard))
    equal(mini(db, wildcard).splitlines()[1:], ref(official, wildcard).splitlines(), wildcard)
    for col, reason in [("id", "no such column: users.id"), ("*", "no such table/alias: users")]:
        sql = f"SELECT users.{col} FROM users u;"
        result = subprocess.run([MINI, db, sql], text=True, capture_output=True, timeout=30)
        equal(result.stderr.strip(), "Error: schema error: " + reason, sql)

    small = tmp / "small.db"
    mini(small, "CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);"
         "CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);"
         "INSERT INTO users VALUES (1,'Ada'),(2,'Bo'); INSERT INTO orders VALUES (1,1,80),(2,1,150);")
    explain = "EXPLAIN SELECT u.id,o.id FROM users u LEFT JOIN orders o ON u.id=o.user_id AND o.amount>100;"
    printed(text, mini(small, explain))
    mini(small, "CREATE INDEX ix_orders_uid ON orders(user_id);")
    plan, ops = mini(small, explain).split("\n\n-- VDBE Bytecode --\n")
    printed(text, "\n".join(plan.splitlines()[2:]))
    printed(text, "\n".join(ops.splitlines()[2:]))


def join_edges(tmp):
    for i, (columns, left, right) in enumerate([
        ("y ASC,z DESC", True, True), ("y DESC", True, True),
        ("y ASC", True, False), ("y ASC", False, True),
    ]):
        db = tmp / f"edge{i}.db"
        mini(db, "CREATE TABLE a(x INTEGER); CREATE TABLE b(y INTEGER,z INTEGER);")
        if left:
            mini(db, "INSERT INTO a VALUES(1),(2);")
        if right:
            mini(db, "INSERT INTO b VALUES(1,7),(1,7),(1,8),(3,4);")
        sql = "SELECT a.x,b.z FROM a LEFT JOIN b ON a.x=b.y ORDER BY a.x,b.z;"
        for indexed in (False, True):
            if indexed:
                mini(db, f"CREATE INDEX ix2 ON b({columns});")
            rows = mini(db, sql).splitlines()[1:]
            equal(rows, ref(db, sql).splitlines(), sql)
            plan = mini(db, "EXPLAIN " + sql)
            equal("IndexNestedLoopJoin" in plan, indexed and columns != "y DESC", columns)


def affinity(tmp):
    text = chapter(18)
    cases = [
        ("INTEGER", "TEXT", "(1)", "('01'),('1'),('1.0'),('x')", "b.y", "b.y", False),
        ("TEXT", "INTEGER", "('01'),('1'),('x'),(NULL)", "(1),(2),(NULL)", "b.y", "a.x,b.y", True),
        ("INTEGER", "INTEGER", "(1),(NULL)", "(1),(NULL)", "b.rowid,b.y", "a.x,b.rowid", True),
        ("INTEGER", "REAL", "(9007199254740993),(9007199254740992)", "(9007199254740992.0)",
         "b.rowid", "a.x,b.rowid", True),
    ]
    for i, (left, right, xs, ys, cols, order, use_index) in enumerate(cases):
        db = tmp / f"affinity{i}.db"
        mini(db, f"CREATE TABLE a(x {left}); CREATE TABLE b(y {right});"
             f"INSERT INTO a VALUES{xs}; INSERT INTO b VALUES{ys};")
        sql = f"SELECT a.x,{cols} FROM a LEFT JOIN b ON a.x=b.y ORDER BY {order};"
        for indexed in (False, True):
            if indexed:
                mini(db, "CREATE INDEX ix ON b(y);")
            rows = mini(db, sql).splitlines()[1:]
            equal(rows, ref(db, sql).splitlines(), sql)
            printed(text, "\n".join(rows))
            plan = mini(db, "EXPLAIN " + sql).split("\n\n")[0]
            equal("IndexNestedLoopJoin" in plan, indexed and use_index, sql)
            if indexed and not use_index:
                printed(text, "\n".join(plan.splitlines()[2:]))


def aggregate(tmp):
    text = chapter(19)
    db = tmp / "aggregate.db"
    setup = "CREATE TABLE t(v INTEGER);INSERT INTO t VALUES(1),(2),(2);"
    sql = "SELECT v,count(*) FROM t GROUP BY v ORDER BY count(*) DESC;"
    printed(text, mini(db, setup + "EXPLAIN " + sql))
    output = mini(db, sql)
    printed(text, output)
    equal(output.splitlines()[1:], ref(":memory:", setup + sql).splitlines(), sql)
    extra = ("CREATE TABLE e(x INT);CREATE TABLE n(x INT);"
             "INSERT INTO n VALUES(1),(NULL),(2);")
    mini(db, extra)
    oracle = tmp / "aggregate-oracle.db"
    ref(oracle, setup + extra)
    cases = [
        ("SELECT COUNT(*), SUM(x), AVG(x), MIN(x), MAX(x) FROM e;", ["0|NULL|NULL|NULL|NULL"]),
        ("SELECT x, COUNT(*) FROM e GROUP BY x;", []),
        ("SELECT COUNT(*), COUNT(x), SUM(x), AVG(x) FROM n;", ["3|2|3|1.5"]),
        ("SELECT v FROM t GROUP BY v ORDER BY COUNT(*) DESC, v ASC;", ["2", "1"]),
        ("SELECT DISTINCT v FROM t ORDER BY v DESC LIMIT 1 OFFSET 1;", ["1"]),
    ]
    for query, rows in cases:
        equal(mini(db, query).splitlines()[1:], rows, query)
        equal(ref(oracle, query).splitlines(), rows, query)


def transaction_abort(tmp):
    script = """CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
BEGIN;
INSERT INTO users VALUES(1,'Alice');
INSERT INTO users VALUES(2,'Bob'),(3,'Charlie'),(1,'Duplicate');
COMMIT;
SELECT id,name FROM users ORDER BY id;
"""
    path = tmp / "abort.db"
    actual = subprocess.run([MINI, path], cwd=ROOT, input=script,
                            capture_output=True, text=True, timeout=30)
    expected = subprocess.run([arg for arg in SQLITE if arg != "-bail"] + [":memory:"],
                              cwd=ROOT, input=script, capture_output=True, text=True, timeout=30)
    equal(expected.returncode, 1, "sqlite3 script includes one failed statement")
    equal(actual.returncode, 0, "mini REPL continues after a failed statement")
    for result in (actual, expected):
        if "UNIQUE constraint failed" not in result.stderr:
            raise ValueError(f"Expected duplicate key failure: {result.stderr}")
        if "1|Alice" not in result.stdout.splitlines():
            raise ValueError(f"Expected committed Alice: {result.stdout}")
    printed(chapter(20), expected.stdout.rstrip("\n"))
    equal(ref(path, "PRAGMA integrity_check;SELECT id,name FROM users ORDER BY id;"),
          "ok\n1|Alice", "statement rollback persisted exactly one row")


def appendix(tmp):
    setup = ("CREATE TABLE users(id INTEGER PRIMARY KEY,name TEXT);"
             "CREATE TABLE orders(id INTEGER PRIMARY KEY,user_id INTEGER,amount INTEGER);"
             "CREATE INDEX idx_orders_uid ON orders(user_id);")
    query = ("EXPLAIN SELECT u.name,o.amount FROM users u LEFT JOIN orders o "
             "ON u.id=o.user_id ORDER BY u.id ASC,o.id ASC;")
    printed(chapter(26), mini(tmp / "appendix-join.db", setup + query))


def main():
    subprocess.run(["cargo", "build", "--offline", "--locked", "--bin", "mini-sqlite"],
                   cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as directory:
        for check in (dml, pages, planner, joins, join_edges, affinity, aggregate, transaction_abort, appendix):
            check(Path(directory))
    print("Chapters 15–20 and appendix B passed: DML, dbstat, EXPLAIN, 28 join comparisons, aliases, affinity, aggregation, statement rollback and index-join bytecode.")


if __name__ == "__main__":
    main()
