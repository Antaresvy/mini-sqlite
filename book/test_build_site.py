"""Verify that the official mdBook renderer publishes the complete online book."""
import hashlib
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
        if tag in ("script", "iframe", "img") and "src" in a and a["src"]:
            self.links.append(a["src"])


class MdBookTests(unittest.TestCase):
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

    def test_web_math_and_shell_listing(self):
        chapter = self.pages["ch06-overflow-page.html"]
        self.assertIn("130688 / 255", chapter)
        for marker in (r"\frac", r"\lfloor", r"\text{", "$$"):
            self.assertNotIn(marker, chapter)
        blocks = re.findall(r"<pre[^>]*>.*?</pre>", self.pages["ch05-slotted-page.html"], re.S)
        self.assertTrue(any("slot_demo.db" in block and "od -An" in block for block in blocks))

    def test_official_mdbook_interface(self):
        for name in ("index.html", "ch01-hex-repl.html", "ch24-testing-beyond.html"):
            page = self.pages[name]
            self.assertIn('id="mdbook-sidebar-toggle"', page)
            self.assertIn('id="mdbook-theme-toggle"', page)
            self.assertIn('id="mdbook-search-toggle"', page)
            self.assertIn('id="mdbook-content"', page)
            self.assertNotIn('class="book-cover"', page)
        self.assertTrue(list(self.out.glob("book-*.js")))
        self.assertTrue(list(self.out.glob("searchindex-*.js")))

    def test_home_page_has_no_nested_section(self):
        home = self.pages["index.html"]
        main = home.split("<main>", 1)[1].split("</main>", 1)[0]
        self.assertNotRegex(main, r"<h[2-6]\b")
        self.assertNotIn("如何阅读", main)
        self.assertIn("从左侧目录按顺序进入各章", main)

    def test_all_chapters_and_pdf(self):
        names = {p.stem + ".html" for p in (ROOT / "book/chapters").glob("*.md")}
        self.assertEqual(len(names), 27)
        self.assertLessEqual(names | {"index.html", "print.html", "toc.html"}, set(self.pages))
        actual = self.out / "mini-sqlite-book.pdf"
        self.assertEqual(hashlib.sha256(actual.read_bytes()).digest(),
                         hashlib.sha256((ROOT / "dist/mini-sqlite-book.pdf").read_bytes()).digest())

    def test_chapter_source_links_match_actual_number(self):
        for i, path in enumerate(sorted((ROOT / "book/chapters").glob("*.md"))):
            page = self.pages[path.stem + ".html"]
            self.assertIn(f'id="chap-{i:02d}"', page)
            self.assertNotRegex(path.read_text(), r'v5-ch(?:apters|\d{2}-)|--edition\s+v5')
            if 1 <= i <= 24:
                self.assertIn(f"https://github.com/Antaresvy/mini-sqlite/tree/ch{i}", page)
                self.assertIn("阶段源码实验", page)
                self.assertNotRegex(page, r'href="[^"]*v5-ch\d{2}-')
                self.assertIn(f"id=\"chap-{i:02d}-s1\"", page)
            self.assertNotIn("[[DIAGRAM:", page)

    def test_diagrams_kept_and_markdown_lists(self):
        for path in sorted((ROOT / "book/chapters").glob("*.md")):
            page = self.pages[path.stem + ".html"]
            self.assertEqual(page.count('class="diagram-box"'), path.read_text().count("[[DIAGRAM:"))
        excerpt = self.pages["ch23-mvcc-snapshot.html"].split("轻而易举：", 1)[1].split("听起来天衣无缝", 1)[0]
        self.assertIn("<ul>", excerpt)
        self.assertEqual(excerpt.count("<li>"), 3)

    def test_internal_links_and_deep_links(self):
        for name, page in self.pages.items():
            if name in ("print.html", "404.html"):
                continue
            for link in self.docs[name].links:
                u = urlsplit(link)
                if u.scheme or u.netloc or not link:
                    continue
                self.assertFalse(u.path.startswith("/"), (name, link))
                target = unquote(u.path) or name
                self.assertTrue((self.out / target).is_file(), (name, link))
                if u.fragment and target.endswith(".html"):
                    self.assertIn(unquote(u.fragment), self.docs[target].ids, (name, link))

    def test_native_search_and_navigation(self):
        data = next(self.out.glob("searchindex-*.js")).read_text()
        self.assertIn("Checkpoint", data)
        self.assertIn("ch23-mvcc-snapshot.html", data)
        self.assertGreater(len(data), 150000)
        ch = self.pages["ch12-pratt-parser.html"]
        self.assertIn('rel="prev" href="ch11-lexer.html"', ch)
        self.assertIn('rel="next prefetch" href="ch13-binder-3vl.html"', ch)
        self.assertIn('href="mini-sqlite-book.pdf"', self.pages["index.html"])
        self.assertIn("ch01-hex-repl.html", self.pages["toc.html"])
        self.assertIn("第 9 章：Table B+Tree", self.pages["toc.html"])


if __name__ == "__main__":
    unittest.main()
