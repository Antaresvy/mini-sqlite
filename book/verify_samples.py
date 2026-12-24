#!/usr/bin/env python3
"""Replay the chapter 1 experiments and Appendix A. Never run shell from Markdown."""
import argparse
import difflib
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CHAPTER = ROOT / "book/chapters/ch01-hex-repl.md"
APPENDIX = ROOT / "book/chapters/ch25-appendix-a-format.md"
SQL = """PRAGMA page_size = 4096;
CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT);
INSERT INTO items VALUES (1, 'hello-rust');"""
BOOKS = ("CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT); "
         "INSERT INTO books VALUES (1, 'Mini-SQLite in Rust');")
SQLITE = ["sqlite3", "-init", "/dev/null"]
CARGO = ["cargo", "run", "--offline", "--locked", "-q"]
RUN = " ".join(CARGO) + ' -- "$db"'
HEADER = " ".join(CARGO) + " --example book_header | hexdump -Cv | sed '$d'"


def expect(label, actual, wanted):
    if actual != wanted:
        raise ValueError(f"{label}: got {actual!r}, expected {wanted!r}")


def run(*args, cwd=ROOT, stdin=b"", failure=False):
    result = subprocess.run(args, cwd=cwd, input=stdin, capture_output=True)
    if result.returncode != int(failure):
        raise ValueError(f"{args} exited {result.returncode}\n{result.stderr.decode()}")
    return result.stderr if failure else result.stdout


def leaf(page, start, pointer, payload, types, body):
    """These two tiny records have only single-byte varints, all below 128."""
    header = page[start:start + 10]
    expect("leaf type/freeblock/count", header[:5], bytes.fromhex("0d 00 00 00 01"))
    expect("fragmented", header[7], 0)
    expect("cell content", int.from_bytes(header[5:7], "big"), pointer)
    expect("cell pointer", int.from_bytes(header[8:10], "big"), pointer)
    cell = page[pointer:]
    varints = [payload, 1, len(types) + 1, *types]
    expect("one-byte varints", list(cell[:len(varints)]), varints)
    expect("payload bytes", len(cell) - 2, payload)
    expect("record body", cell[len(varints):], body)


def dump(data, offset=0):
    lines = []
    for i in range(0, len(data), 16):
        chunk = data[i:i + 16]
        ascii_view = "".join(chr(c) if 32 <= c < 127 else "." for c in chunk)
        lines.append(f'{offset + i:08x}  {chunk[:8].hex(" "):23}  '
                     f'{chunk[8:].hex(" "):23}  |{ascii_view}|')
    return "\n".join(lines)


def replay():
    expect("sqlite3 version", run("sqlite3", "-version").split()[0], b"3.55.0")
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        db = directory / "ch01.db"
        run(*SQLITE, db, stdin=SQL.encode() + b"\n")
        data = db.read_bytes()
        expect("database length", len(data), 8192)
        leaf(data[:4096], 100, 0x0fb1, 77, [23, 23, 23, 1, 123],
             b"tableitemsitems\x02" + SQL.splitlines()[1][:-1].encode())
        leaf(data[4096:], 0, 0x0ff1, 13, [0, 33], b"hello-rust")
        rust = run(*CARGO, "--example", "book_header")
        expected = bytearray(data[:100])
        for offset, initial, current in [(24, 1, 2), (28, 1, 2), (40, 0, 1), (92, 1, 2)]:
            expect(f"field {offset}", int.from_bytes(expected[offset:offset + 4], "big"), current)
            expected[offset:offset + 4] = initial.to_bytes(4, "big")
        expect("Rust header", rust, expected)
        expect("version", int.from_bytes(rust[96:], "big"), 3_055_000)

        # ch1 is a different crate. Isolate its artifacts even with CARGO_TARGET_DIR set.
        stage = directory / "ch1"
        (stage / "src").mkdir(parents=True)
        for path in ("Cargo.toml", "Cargo.lock", "src/main.rs", "src/lib.rs", "src/hex.rs"):
            (stage / path).write_bytes(run("git", "show", f"refs/tags/ch1:{path}"))
        early = [*CARGO, "--target-dir", ROOT / "target/book-ch1", "--", db]
        ch1 = run(*early, cwd=stage, stdin=b".help\n.hex 2 16\n.quit\n")
        bad = run(*early, ".hex 0 16", cwd=stage, failure=True)
        expect("ch1 error", bad, b"Error: 1-based page and at most 4096 bytes\n")

        full = [*CARGO, "--", db]
        for page, size in [(1, 128), (1, 4096), (2, 32), (2, 4096)]:
            offset = (page - 1) * 4096
            actual = run(*full, f".hex {page} {size}").decode()
            expect(f".hex {page} {size}", actual, dump(data[offset:offset + size], offset) + "\n")
        repl = run(*full, stdin=b".dbinfo\n.tables\nSELECT * FROM items;\n.quit\n")
        expect("SELECT", repl.splitlines()[-2], b"1|hello-rust")
        broken = directory / "broken.db"
        broken.write_bytes(data[:16] + b"\x00\x10" + data[18:])
        error = run(*SQLITE, broken, "SELECT * FROM items;", failure=True)
        books = directory / "books.db"
        run(*CARGO, "--", books, BOOKS)
        query = "PRAGMA integrity_check; SELECT * FROM books;"
        readback = run(*SQLITE, "-list", books, query)
        expect("handoff", readback, b"ok\n1|Mini-SQLite in Rust\n")

        return {
            CHAPTER: {
                """lab=$(mktemp -d)
db="$lab/ch01.db"
sqlite3 -init /dev/null "$db" <<'SQL'
""" + SQL + """
SQL
wc -c < "$db" """.rstrip(): str(len(data)),
                RUN + ' ".hex 1 128"': dump(data[:128]),
                RUN + ' ".hex 1 4096" | tail -n 5': dump(data[4016:4096], 4016),
                RUN + ' ".hex 2 32"': dump(data[4096:4128], 4096),
                RUN + ' ".hex 2 4096" | tail -n 1': dump(data[-16:], 8176),
                r"""cp "$db" "$lab/broken.db"
printf '\000\020' | dd of="$lab/broken.db" bs=1 seek=16 conv=notrunc 2>/dev/null
sqlite3 -init /dev/null "$lab/broken.db" "SELECT * FROM items;" """.rstrip(): error.decode().rstrip(),
                "printf '%s\\n' .help '.hex 2 16' .quit | " + RUN: ch1.decode().rstrip(),
                RUN + ' ".hex 0 16"': bad.decode().rstrip(),
                "printf '%s\\n' .dbinfo .tables 'SELECT * FROM items;' .quit | " + RUN: repl.decode().rstrip(),
                f'cargo run --offline --locked -q -- "$lab/books.db" "{BOOKS}"\n'
                f'sqlite3 -init /dev/null -list "$lab/books.db" "{query}"': readback.decode().rstrip(),
            },
            APPENDIX: {HEADER: dump(rust)},
        }


def check(chapters, generated, write=False):
    pending = {}
    for source, blocks in generated.items():
        path = chapters / source.name
        text = path.read_text()
        for command, output in blocks.items():
            # Only refresh the fenced output immediately after the exact approved command.
            prefix = f"```bash\n{command}\n```\n\n```text\n"
            expect(f"{path.name} command {command}", text.count(prefix), 1)
            start = text.index(prefix) + len(prefix)
            end = text.index("\n```", start)
            if not write and text[start:end] != output:
                diff = difflib.unified_diff(text[start:end].splitlines(), output.splitlines(),
                                            fromfile=path.name, tofile="replay", lineterm="")
                raise ValueError("\n".join(diff))
            text = text[:start] + output + text[end:]
        for field in FIELDS[source]:
            if field not in text:
                raise ValueError(f"{path.name} missing or incorrect field {field}")
        if text != path.read_text():
            pending[path] = text
    for path, text in pending.items():
        path.write_text(text)


# These are the worked examples' claims, independent of what SQLite prints.
# Check prose separately from generated output so --write cannot bless an error.
FIELDS = {
    CHAPTER: (
        "`0x0000..0x0010` | `SQLite format 3\\0`",
        "`0x0012..0x0018` | `01 01 00 40 20 20`",
        "`0x0018..0x0020` | `00 00 00 02 00 00 00 02`",
        "`change_counter = 2`，`db_size_pages = 2`",
        "`0x0028..0x0030` | `00 00 00 01 00 00 00 04`",
        "`schema_cookie = 1`，`schema_format = 4`",
        "`0x0038..0x003c` | `00 00 00 01` | UTF-8",
        "`0x005c..0x0060` | `00 00 00 02` | `version_valid_for = 2`",
        "`0x0010..0x0012` | `10 00`", "`0x1000 = 4096`",
        "`0x0060..0x0064` | `00 2e 9d 98` | `0x002e9d98 = 3_055_000`",
        "`0x0064..0x006c` | `0d 00 00 00 01 0f b1 00`", "内容区从 `0x0fb1` 开始",
        "`0x006c..0x006e` | `0f b1`", "`0x0fb1 = 4017`", "`4096 - 4017 = 79`",
        "`0x0fb1` 往后读，`4d 01` 给出 77 字节载荷和 `rowid = 1`",
        "`06` 说明记录头共 6 字节", "`17 17 17 01 7b`",
        "`0x0fb9..0x0fbe` | `17` | `type` 为 `table`，5 字节",
        "`0x0fbe..0x0fc3` | `17` | `name` 为 `items`，5 字节",
        "`0x0fc3..0x0fc8` | `17` | `tbl_name` 也为 `items`，5 字节",
        "`0x0fc8` | `01` | `02` 是 1 字节整数，给出 `rootpage = 2`",
        "`0x0fc9..0x1000` | `7b` | `sql` 是 55 字节", "`6 + 5 + 5 + 5 + 1 + 55 = 77`",
        "`8..10` 处的 `0f f1` 指向页内 `0x0ff1 = 4081`",
        "`0x1000 + 0x0ff1 = 0x1ff1`", "`0x1ff1..0x2000`，恰好 15 字节",
        "`0x0ff1` | `0d` | 载荷长度 Varint 为 13 字节",
        "`0x0ff2` | `01` | `rowid = 1`", "`0x0ff3` | `03` | 记录头长 3 字节",
        "`0x0ff4` | `00` | `id` 的 Serial Type 为 0",
        "`0x0ff5` | `21` | `title` 的 Serial Type 为 `0x21 = 33`",
        "`(33 - 13) / 2 = 10`", "`0x0ff6..0x1000` | `68 65 6c 6c 6f 2d 72 75 73 74`",
        "`3 + 10 = 13`", "`1 + 1 + 13 = 15`",
    ),
    APPENDIX: (
        "`96..100` | 4 B | `u32 BE` | `sqlite_version_number` | `3_055_000`",
        "`00 2e 9d 98` 按大端序解读为 `0x002e9d98 = 3_055_000`",
        "`1、1、0、1`",
    ),
}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="refresh only the output blocks")
    try:
        options = parser.parse_args()
        check(CHAPTER.parent, replay(), write=options.write)
    except (OSError, ValueError) as exc:
        parser.exit(1, f"{exc}\n")
    print("SQLite 3.55.0 • ch1 • final CLI • 2 table leaves • 100-byte Rust header OK")
