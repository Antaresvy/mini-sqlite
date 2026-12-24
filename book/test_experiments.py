"""Guard the actual transition from reading a chapter back to the book tooling."""
import unittest
from verify_book import CHAPTERS_DIR, verify_experiment

class Experiments(unittest.TestCase):
    def test_all_published_instructions(self):
        for n in range(1,25):
            with self.subTest(n=n):
                verify_experiment(next(CHAPTERS_DIR.glob(f"ch{n:02}-*.md")).read_text(), n)

    def test_reject_bad_instructions(self):
        sample=next(CHAPTERS_DIR.glob("ch03-*.md")).read_text()
        for original, bad in [
            ("git switch main",""),
            ("--test chapter_03","--test chapter_02"),
            ("book/verify_chapter_versions.py","book/missing.py"),
            ("git switch --detach ch3","git switch --detach ch2"),
        ]:
            with self.subTest(original=original):
                self.assertIn(original,sample)
                with self.assertRaises(ValueError):
                    verify_experiment(sample.replace(original,bad),3)

if __name__=="__main__":
    unittest.main()
