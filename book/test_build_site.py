"""Regression coverage for the generated, portable online edition."""
import hashlib
import json
import re
import subprocess
import sys
import tempfile
import unittest
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlsplit, unquote

ROOT = Path(__file__).resolve().parent.parent


class Document(HTMLParser):
    def __init__(self, page):
        super().__init__()
        self.ids = []
        self.links = []
        self.feed(page)

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if "id" in a:
            self.ids.append(a["id"])
        if tag in ("a", "link") and "href" in a:
            self.links.append(a["href"])
        if tag == "script" and "src" in a:
            self.links.append(a["src"])


class OnlineBookTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.out = Path(cls.temp.name) / "mini-sqlite"
        result = subprocess.run([sys.executable, str(ROOT / "book/build_site.py"), "--out", str(cls.out)],
                                capture_output=True, text=True)
        if result.returncode != 0:
            raise AssertionError(result.stderr or result.stdout)
        cls.pages = {p.name: p.read_text() for p in cls.out.glob("*.html")}
        cls.docs = {name: Document(page) for name, page in cls.pages.items()}

    def test_all_chapters_and_download(self):
        names = {p.stem + ".html" for p in (ROOT / "book/chapters").glob("*.md")}
        self.assertEqual(set(self.pages), names | {"index.html"})
        self.assertEqual(len(names), 27)
        pdf = self.out / "mini-sqlite-book.pdf"
        self.assertEqual(hashlib.sha256(pdf.read_bytes()).digest(),
                         hashlib.sha256((ROOT / "dist/mini-sqlite-book.pdf").read_bytes()).digest())

    def test_internal_link_resolution_and_unique_ids(self):
        for name, doc in self.docs.items():
            self.assertEqual(len(doc.ids), len(set(doc.ids)), name)
            for link in doc.links:
                u = urlsplit(link)
                if u.scheme or u.netloc:
                    continue
                self.assertFalse(u.path.startswith("/"), (name, link))
                target = unquote(u.path) or name
                self.assertTrue((self.out / target).is_file(), (name, link))
                if u.fragment and target.endswith(".html"):
                    self.assertIn(unquote(u.fragment), self.docs[target].ids, (name, link))

    def test_content_diagrams_and_chapter_source(self):
        for path in sorted((ROOT / "book/chapters").glob("*.md")):
            page = self.pages[path.stem + ".html"]
            self.assertNotIn("[[DIAGRAM:", page)
            self.assertEqual(page.count("<svg"), path.read_text().count("[[DIAGRAM:"), path.name)
            if 1 <= int(path.stem[2:4]) <= 24:
                self.assertIn("github.com/KrvyFT/mini-sqlite/tree/v5-ch" + path.stem[2:4] + "-", page)
                self.assertIn("阶段源码实验", page)
            self.assertIn("reader.js", page)

    def test_search_sections_have_real_targets(self):
        sections = json.loads((self.out / "search-index.json").read_text())
        self.assertGreater(len(sections), 300)
        for section in sections:
            self.assertLessEqual({"title", "chapter", "text", "href"}, set(section))
            path, fragment = section["href"].split("#")
            self.assertIn(fragment, self.docs[path].ids)
        self.assertTrue(any("Checkpoint" in s["text"] for s in sections))
        self.assertTrue(any("B-Tree" in s["title"] for s in sections))

    def test_markdown_lists_render_as_lists(self):
        chapter = self.pages["ch23-mvcc-snapshot.html"]
        excerpt = chapter.split("轻而易举：", 1)[1].split("听起来天衣无缝", 1)[0]
        self.assertIn("<ul>", excerpt)
        self.assertEqual(excerpt.count("<li>"), 3)

    def test_editorial_cover_and_reader_navigation(self):
        home = self.pages["index.html"]
        chapter = self.pages["ch12-pratt-parser.html"]
        self.assertIn('class="book-cover"', home)
        self.assertIn('class="contents-list"', home)
        self.assertIn('class="part-group" open', chapter)
        self.assertEqual(chapter.count('class="part-group"'), 8)
        self.assertIn('class="inline-outline"', chapter)
        self.assertIn('id="font-decrease"', chapter)
        self.assertIn('id="font-increase"', chapter)
        self.assertIn('aria-controls="sidebar"', chapter)
        self.assertIn('class="reading-meta"', chapter)

    def test_navigation_and_no_external_assets(self):
        home = self.pages["index.html"]
        self.assertIn("ch01-hex-repl.html", home)
        self.assertIn("ch00-preface.html", home)
        self.assertIn("mini-sqlite-book.pdf", home)
        chapter = self.pages["ch12-pratt-parser.html"]
        self.assertRegex(chapter, r'<a[^>]+class="[^"]*prev[^"]*"[^>]+href="ch11-lexer.html"')
        self.assertRegex(chapter, r'<a[^>]+class="[^"]*next[^"]*"[^>]+href="ch13-binder-3vl.html"')
        self.assertNotRegex(chapter, r'<script[^>]+src="https?://')


if __name__ == "__main__":
    unittest.main()
