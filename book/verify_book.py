#!/usr/bin/env python3
"""Verify the runnable test commands advertised by the current edition and its PDF.

Run after cargo test --offline --locked and book/build_pdf.py. Test filters that
match zero tests are failures, unlike Cargo's default behavior. This does not
pretend explanatory Rust fragments are standalone programs.
"""
import argparse
import re
import shlex
import subprocess
from pathlib import Path

from build_pdf import ROOT, CHAPTERS_DIR, OUT_PDF, extract_page_numbers, render_chapters

# Capture fenced shell lines and inline code only; prose is not executable.
COMMAND = re.compile(r"cargo test(?:[ \t]+[A-Za-z0-9_:.*/'\"-]+)*")


def test_commands():
    found = {}
    for chapter in sorted(CHAPTERS_DIR.glob("*.md")):
        for line_no, line in enumerate(chapter.read_text().splitlines(), 1):
            for match in COMMAND.finditer(line):
                cmd = match.group(0)
                argv = shlex.split(cmd)
                if len(argv) < 2 or any("cargo" == x for x in argv[2:]):
                    continue
                key = tuple(argv[2:])
                found.setdefault(key, []).append(f"{chapter.name}:{line_no}")
    return found


def verify_tests(run: bool):
    for args, sites in test_commands().items():
        if any(re.fullmatch(r"chapter_\d{2}", x) for x in args):
            # Run in the corresponding isolated git tag via verify_chapter_versions.py.
            continue
        # Exact invocation as printed in the book, but enforce locked/offline
        # and add --list when testing discovery. A filter yielding zero tests
        # must never receive a green check.
        cargo_args = list(args)
        if "--" in cargo_args:
            i = cargo_args.index("--")
            cargo_args = cargo_args[:i]
        cmd = ["cargo", "test", "--offline", "--locked"] + [
            x for x in cargo_args if x not in ("--offline", "--locked")
        ]
        result = subprocess.run(cmd + ["--", "--list"], cwd=ROOT,
                                text=True, capture_output=True)
        tests = [line for line in result.stdout.splitlines() if line.endswith(": test")]
        desc = shlex.join(cmd)
        if result.returncode or not tests:
            raise RuntimeError(f"{desc} at {sites} matches no tests or failed:\n{result.stderr}")
        print(f"{len(tests):>3} tests  {desc}")
        if run:
            subprocess.run(cmd, cwd=ROOT, check=True, stdout=subprocess.DEVNULL)


def verify_pdf():
    _, entries = render_chapters()
    pages = subprocess.check_output(["pdfinfo", str(OUT_PDF)], text=True)
    count = int(re.search(r"^Pages:\s+(\d+)", pages, re.M).group(1))
    actual = extract_page_numbers(OUT_PDF, entries)
    missing = [title for _, anchor, title in entries if anchor not in actual]
    if missing or count < 350:
        raise RuntimeError(f"PDF has {count} pages and {len(missing)} missing destinations: {missing[:6]}")
    if any(not (1 <= int(p) <= count) for p in actual.values()):
        raise RuntimeError("A named destination points outside the PDF")
    ordered = [int(actual[a]) for _, a, _ in entries]
    if ordered != sorted(ordered):
        raise RuntimeError("PDF TOC destinations out of chapter order")
    print(f"PDF: {count} pages, {len(actual)}/{len(entries)} named destinations")


if __name__ == "__main__":
    args = argparse.ArgumentParser()
    args.add_argument("--run", action="store_true", help="execute each matched test selection as well")
    args.add_argument("--skip-pdf", action="store_true")
    opts = args.parse_args()
    verify_tests(opts.run)
    if not opts.skip_pdf:
        verify_pdf()
