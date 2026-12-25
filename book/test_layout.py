"""Publication regressions shared by the print and web editions."""
import html
import re
import unittest

from build_pdf import CHAPTERS_DIR, render_chapters


class LayoutTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.body, _ = render_chapters()

    def test_code_blocks(self):
        self.assertNotIn('```', self.body)
        blocks = [html.unescape(re.sub('<[^>]*>', '', text)).strip()
                  for text in re.findall('<pre><code>(.*?)</code></pre>', self.body, re.S)]
        for path in CHAPTERS_DIR.glob('*.md'):
            source = path.read_text()
            for match in re.finditer(r'^(> | +)```\w*\n(.*?)^\1``` *$', source, re.M | re.S):
                block = '\n'.join(line.removeprefix(match[1]).rstrip() if line != '>' else ''
                                  for line in match[2].splitlines()).strip()
                self.assertTrue(block in blocks, (path, block[:80]))

    def test_math(self):
        for raw in [r'\frac', r'\text{', r'\lfloor', r'\begin{cases}', '$$']:
            self.assertEqual(self.body.count(raw), 0, raw)

    def test_chapter23_commands(self):
        source = next(CHAPTERS_DIR.glob('ch23-*')).read_text()
        intro, block = source.split('验证 MVCC、Checkpoint 保护与 P0-4 回归')[1].split('> ```bash', 1)
        count = len(re.findall('^> cargo test ', block.split('> ```')[0], re.M))
        self.assertIn(f'以下 {count} 条测试命令', intro)
        self.assertEqual(count, 8)
