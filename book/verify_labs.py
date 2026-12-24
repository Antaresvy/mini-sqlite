#!/usr/bin/env python3
"""Generate and verify the local CLI observations. No shell or SQL is taken from Markdown."""
from pathlib import Path
import argparse
import subprocess
import tempfile
import difflib
import re

ROOT = Path(__file__).resolve().parents[1]
BOOK = ROOT / "book/chapters"
SQLITE = ["sqlite3", "-batch", "-bail", "-init", "/dev/null", "-nullvalue", "NULL"]


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).rstrip("\n")


def sqlite(file, sql):
    return run(*SQLITE, file, sql)


def path(n):
    return next(BOOK.glob(f"ch{n:02}-*.md"))


def fence(language, value):
    return f"```{language}\n{value}\n```"


def dual(mini, db, sql):
    # A fresh database for each engine. Only the Rust CLI includes column headers.
    result = run(mini, db, sql)
    expected = sqlite(":memory:", sql)
    if result.partition("\n")[2] != expected:
        raise ValueError(f"{sql}\nRust {result!r} / SQLite {expected!r}")
    if sqlite(db, "PRAGMA integrity_check") != "ok":
        raise ValueError(f"SQLite rejected {db.name}")
    return result


def measure(tmp, mini):
    db = tmp / "header.db"
    result = sqlite(db, "PRAGMA page_size=4096; CREATE TABLE t(x INTEGER);"
                         "PRAGMA page_size; PRAGMA page_count; PRAGMA encoding;")
    yield 2, "上面三个 PRAGMA 的输出，以及 Rust 从文件头解出的字段", result + "\n" + run(mini, db, ".dbinfo")
    db = tmp / "fresh.db"
    run(mini, db, ".dbinfo")
    yield 3, "Rust 初始化空库后，用 SQLite 依次检查完整性和总页数", sqlite(db, "PRAGMA integrity_check; PRAGMA page_count;")
    db = tmp / "record.db"
    sqlite(db, "PRAGMA page_size=4096; CREATE TABLE t(a,b,c,d,e,f);"
               "INSERT INTO t VALUES(NULL,0,1,-500000,'你好',X'CAFE');")
    leaf = db.read_bytes()[4096:8192]
    offset = int.from_bytes(leaf[8:10], "big")
    row = run(mini, db, "SELECT a,b,c,d,e FROM t;")
    if row.partition("\n")[2] != sqlite(db, "SELECT a,b,c,d,e FROM t;"):
        raise ValueError("record projection mismatch")
    yield 4, "Page 2 第一个 Cell 的页内偏移和完整字节，最后两行来自 Rust 查询", f"{offset:#06x}  {leaf[offset:].hex(' ')}\n{row}"

    db = tmp / "slots.db"
    sqlite(db, "PRAGMA page_size=4096; CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT);" +
           "".join(f"INSERT INTO t VALUES({i},printf('%0200d',{i}));" for i in range(1,6)))
    before = db.read_bytes()[4096:4128]
    sqlite(db, "DELETE FROM t WHERE id IN (2,4)")
    after = db.read_bytes()[4096:4128]
    if after[1:3] != before[14:16] or before[5:7] != after[5:7]:
        raise ValueError("unexpected first freeblock or content offset")
    yield 5, "Page 2 的前 32 字节。先读删除前的两行，再读删除后的两行", "\n".join(
        part[i:i+16].hex(" ") for part in [before,after] for i in (0,16))

    db = tmp / "overflow.db"
    result = sqlite(db, "PRAGMA page_size=4096; CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT);"
                         "CREATE INDEX idx_body ON docs(body); INSERT INTO docs VALUES (1, printf('%01200d', 42));"
                         "SELECT name,pagetype,pageno,payload FROM dbstat WHERE name IN ('docs','idx_body') ORDER BY pageno;")
    tail = db.read_bytes()[3*4096+4:3*4096+4+715]
    if len(tail) != 715 or not tail.endswith(b"42"):
        raise ValueError("unexpected overflow bytes")
    yield 6, "dbstat 给出的对象、页类型、页号、载荷字节数，以及溢出数据末尾的 16 字节", result + "\n" + tail[-16:].decode()

    db = tmp / "table.db"
    result = sqlite(db, """PRAGMA page_size=4096;
CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT, blob_data BLOB);
INSERT INTO items VALUES(-9999999999, 'negative-rowid', X'CAFEBABE');
INSERT INTO items VALUES(0, 'zero-rowid', X'');
WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<300)
 INSERT INTO items SELECT i,printf('item-%04d-%0800d',i,i),zeroblob(600) FROM seq;
INSERT INTO items VALUES(5000,printf('%06000d',7),zeroblob(10));
SELECT pagetype,count(*),sum(ncell) FROM dbstat WHERE name='items' GROUP BY pagetype ORDER BY pagetype;""")
    yield 7, "上面 items 样本的页类型、页数和 Cell 总数。最后两行是 Rust 读取的行数及键范围", result+"\n"+run(mini,db,"SELECT COUNT(*),MIN(id),MAX(id) FROM items;")
    result = sqlite(":memory:", """CREATE TABLE t_integer(id INTEGER PRIMARY KEY, v TEXT);
CREATE TABLE t_int(id INT PRIMARY KEY, v TEXT);
SELECT type,name,rootpage FROM sqlite_schema ORDER BY rootpage;""")
    yield 8, "将目录表投影为类型、名称和根页号，按根页号排序", result

    db = tmp / "split.db"
    run(mini, db, "CREATE TABLE items(id INTEGER PRIMARY KEY,body TEXT);")
    for rows in [[(1,1800),(3,1800),(2,3000)]] + [
            [(i,6000) for i in range(n,n+10)] for n in range(4,504,10)]:
        run(mini, db, "INSERT INTO items VALUES " + ",".join(f"({i},'{('a'*size)}')" for i,size in rows))
        if rows[0][0] == 1:
            split = sqlite(db, "SELECT pagetype,count(*) FROM dbstat WHERE name='items' GROUP BY pagetype ORDER BY pagetype;")
    final = sqlite(db,"PRAGMA integrity_check;SELECT count(*),min(id),max(id) FROM items;")
    if split != "internal|1\nleaf|3" or final != "ok\n503|1|503":
        raise ValueError((split, final))
    yield 9, "前三行触发分裂后的页分布，以及追加 500 行后 SQLite 的完整性检查、行数、最小键和最大键", split+"\n"+final

    db = tmp / "delete.db"
    result = sqlite(db, """CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT);
WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<30)
INSERT INTO items SELECT x,printf('%.*c',2200,'A') FROM cnt;
PRAGMA page_count; PRAGMA freelist_count; DELETE FROM items WHERE id<=25;
PRAGMA page_count; PRAGMA freelist_count; PRAGMA integrity_check;""")
    yield 10, "第 10.1 节的删除实验。依次为删除前后的总页数、空闲页数和最终完整性检查", result
    db = tmp / "lexer.db"
    run(mini,db,"CREATE TABLE s(id INTEGER PRIMARY KEY, txt TEXT, raw BLOB); INSERT INTO s VALUES (1, 'It''s 你好', X'DEADBEEF');")
    yield 11, "Rust 完成写入后，SQLite 读出的 id、文本和 BLOB 十六进制值", sqlite(db, "SELECT id,txt,hex(raw) FROM s;")
    result = sqlite(":memory:", """CREATE TABLE t_rowid(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE t_intpk(id INT PRIMARY KEY, name TEXT);
CREATE TABLE t_uniq(id INTEGER PRIMARY KEY, email TEXT UNIQUE);
SELECT type,name,tbl_name,rootpage,coalesce(sql,'') FROM sqlite_schema ORDER BY rowid;""")
    yield 12, "第 12.1 节实验 2 的 SQLite 目录记录", result
    result = sqlite(":memory:", """SELECT NULL=NULL,NULL!=NULL,NOT(NULL=NULL);
SELECT (0 AND NULL),(1 AND NULL),(1 OR NULL),(0 OR NULL);
CREATE TABLE t(v INTEGER); INSERT INTO t VALUES(1); SELECT 1='1',v='1' FROM t;
SELECT 9007199254740993=9007199254740992.0; SELECT 9223372036854775807<9223372036854775808.0;
SELECT quote(v) FROM (SELECT NULL AS v UNION ALL SELECT 1 UNION ALL SELECT 'a' UNION ALL SELECT X'01') ORDER BY v;""")
    yield 13, "第 13.1 节的 SQLite 输出，最后四行用 quote 显示不同存储类型", result
    for n, sql in [
        (14, "SELECT '%abc' LIKE '%' AS matched, X'4142'||'c' AS value;"),
        (19, "CREATE TABLE t(x TEXT,y INTEGER);\nINSERT INTO t VALUES('a',2),('b',5);\nSELECT x,MAX(y) AS peak FROM t;"),
        (20, "CREATE TABLE t(x INTEGER);\nINSERT INTO t VALUES(7);\nBEGIN; UPDATE t SET x=9; ROLLBACK;\nSELECT x FROM t;"),
        (21, "PRAGMA journal_mode=DELETE;\nCREATE TABLE t(v); BEGIN; INSERT INTO t VALUES(5); COMMIT;\nSELECT v FROM t;"),
        (22, "PRAGMA journal_mode=WAL;\nCREATE TABLE t(x); INSERT INTO t VALUES(1),(2);\nSELECT SUM(x) AS total FROM t;"),
        (23, "PRAGMA journal_mode=WAL; CREATE TABLE t(v);\nINSERT INTO t VALUES(1); UPDATE t SET v=v+1;\nSELECT v FROM t;"),
        (24, "CREATE TABLE t(x TEXT); INSERT INTO t VALUES('%abc'),('x');\nDELETE FROM t WHERE NOT x LIKE '%';\nSELECT COUNT(*) AS remaining FROM t;"),
    ]:
        db = tmp / f"lab{n}.db"
        output = run(mini,db,sql)
        # PRAGMA journal_mode emits a separate row in the reference CLI.
        expected = sqlite(":memory:",sql.partition(";\n")[2] if n in (21,22) else sql)
        if n==23:
            expected = sqlite(":memory:",sql.partition(";")[2])
        if output.partition("\n")[2] != expected or sqlite(db, "PRAGMA integrity_check;") != "ok":
            raise ValueError((n, output, expected))
        yield n, "两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题", (sql,output)
    sql = "CREATE TABLE t(id INTEGER PRIMARY KEY,v INTEGER);\nCREATE INDEX ix ON t(v);\nEXPLAIN SELECT v FROM t WHERE v='0';"
    yield 26, "Rust 编译器打印的实际执行计划及指令", (sql,run(mini,":memory:",sql))


def render(n, title, value):
    blocks = [f"<!-- measured:{n} -->", f"**本机实测**　{title}。"]
    if isinstance(value, tuple):
        sql, value = value
        blocks.append(fence("sql",sql))
    blocks.extend([fence("text",value),f"<!-- end:{n} -->"])
    return "\n\n".join(blocks)


def refresh(write):
    subprocess.run(["cargo","build","--offline","--locked","--bin","mini-sqlite"],cwd=ROOT,check=True)
    mini = ROOT / "target/debug/mini-sqlite"
    with tempfile.TemporaryDirectory() as directory:
        for n,title,value in measure(Path(directory),mini):
            expected = render(n,title,value)
            doc = path(n)
            text = doc.read_text()
            matches = list(re.finditer(fr"<!-- measured:{n} -->.*?<!-- end:{n} -->",text,re.S))
            if len(matches)!=1:
                raise ValueError(f"{doc.name}: expected a single measurement block")
            a,b=matches[0].span()
            if text[a:b] != expected:
                if not write:
                    raise ValueError("\n".join(difflib.unified_diff(text[a:b].splitlines(),expected.splitlines(),fromfile=doc.name,tofile="local CLI")))
                doc.write_text(text[:a]+expected+text[b:])
            print(doc.name, "OK")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true")
    refresh(parser.parse_args().write)
