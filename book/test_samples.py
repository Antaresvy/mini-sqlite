"""Regression tests for the SQLite / Rust replay in the book."""
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class SampleTests(unittest.TestCase):
    def test_rust_encoder_returns_one_page_header(self):
        result = subprocess.run(
            ["cargo", "run", "--offline", "--locked", "-q", "--example", "book_header"],
            cwd=ROOT, capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(result.stdout), 100)
        self.assertEqual(result.stdout[96:], bytes.fromhex("00 2e 9d 98"))
        self.assertEqual(int.from_bytes(result.stdout[28:32], "big"), 1)

    def test_book_replay_rejects_changed_bytes_sql_and_explanations(self):
        import sys
        sys.path.insert(0, str(ROOT / "book"))
        import verify_samples as samples

        with tempfile.TemporaryDirectory() as directory:
            chapters = Path(directory)
            for path in (samples.CHAPTER, samples.APPENDIX):
                (chapters / path.name).write_bytes(path.read_bytes())
            generated = samples.replay()
            samples.check(chapters, generated)
            for source, old, new in [
                (samples.CHAPTER, "00 2e 9d 98", "00 2e 9e 08"),
                (samples.APPENDIX, "00 2e 9d 98", "00 2e 9d c8"),
                (samples.APPENDIX, "0x002e9d98", "0x002e9dc8"),
                (samples.CHAPTER, "db_size_pages = 2", "db_size_pages = 3"),
                (samples.CHAPTER, "0x0fb1", "0x0fa6"),
                (samples.CHAPTER, "0x0ff1", "0x0ff0"),
                (samples.CHAPTER, "13 字节 |", "14 字节 |"),
                (samples.CHAPTER, "17 17 17 01 7b", "17 15 15 01 79"),
                (samples.CHAPTER, "'hello-rust'", "'hello-rust!'"),
                (samples.CHAPTER, "1|Mini-SQLite in Rust", "1|broken"),
            ]:
                with self.subTest(old=old):
                    path = chapters / source.name
                    original = source.read_text()
                    self.assertIn(old, original)
                    path.write_text(original.replace(old, new, 1))
                    with self.assertRaises(ValueError):
                        samples.check(chapters, generated)
                    path.write_text(original)

            chapter = chapters / samples.CHAPTER.name
            chapter.write_text(chapter.read_text().replace("00 2e 9d 98", "00 2e 9e 08", 1))
            samples.check(chapters, generated, write=True)
            self.assertEqual(chapter.read_bytes(), samples.CHAPTER.read_bytes())

    def test_storage_labs_use_isolated_paths_and_actual_overflow(self):
        chapter_dir = ROOT / "book/chapters"
        for n in (5, 6, 10, 11, 12, 13):
            with self.subTest(chapter=n):
                text = next(chapter_dir.glob(f"ch{n:02}-*.md")).read_text()
                self.assertNotIn("rm -f /tmp/", text)
        text = next(chapter_dir.glob("ch10-*.md")).read_text()
        self.assertIn("body=$(printf '%06000d' 0)", text)
        self.assertIn("SELECT pagetype,payload FROM dbstat WHERE name='t';", text)

    def test_appendix_distinguishes_header_and_frame_crc_and_handoff(self):
        text = next((ROOT / "book/chapters").glob("ch25-*.md")).read_text()
        self.assertIn("第 1 帧的 `prev_crc = 0`", text)
        self.assertNotIn("当前代际随机盐值", text)
        self.assertIn("完整坏帧", text)
        self.assertIn("close_for_handoff()", text)
        self.assertNotIn("密码学般", text)

    def test_lexer_measured_block_follows_the_command_it_describes(self):
        text = next((ROOT / "book/chapters").glob("ch11-*.md")).read_text()
        self.assertLess(text.index("SELECT id, txt, hex(raw) FROM s;"),
                        text.index("<!-- measured:11 -->"))

    def test_type_affinity_doc_preserves_raw_type_and_exact_rowid_alias(self):
        directory = ROOT / "book/chapters"
        for n in (8, 12):
            with self.subTest(chapter=n):
                text = next(directory.glob(f"ch{n:02}-*.md")).read_text()
                self.assertNotIn('col.declared_type.trim().eq_ignore_ascii_case("INTEGER")', text)
        parser = next(directory.glob("ch12-*.md")).read_text()
        self.assertIn("FOO /* TEXT */ BAR", parser)
        self.assertIn("complex or empty quoted column type", parser)
        self.assertIn("cargo test --offline --locked --test v6_type_affinity_edges", parser)

    def test_affinity_worked_example_matches_official_sqlite(self):
        import sys
        sys.path.insert(0, str(ROOT / "book"))
        import verify_samples as samples
        setup = ('CREATE TABLE t(a FOO /* TEXT */ BAR,b FOO /* TEXT */,'
                 'c "INTEGER ",d FOO(1 /* TEXT */));'
                 "INSERT INTO t VALUES('001','001','001','001');")
        query = ("SELECT typeof(a),quote(a),typeof(b),quote(b),"
                 "typeof(c),quote(c),typeof(d),quote(d) FROM t;"
                 "PRAGMA integrity_check;")
        with tempfile.TemporaryDirectory() as temp:
            db = Path(temp) / "affinity.db"
            samples.run(*samples.CARGO, "--", db, setup)
            actual = samples.run(*samples.SQLITE, "-list", db, query).decode().rstrip()
            oracle = samples.run(*samples.SQLITE, "-list", ":memory:", setup + query).decode().rstrip()
            self.assertEqual(actual, oracle)
        text = next((ROOT / "book/chapters").glob("ch12-*.md")).read_text()
        self.assertIn("```text\n" + actual + "\n```", text)
