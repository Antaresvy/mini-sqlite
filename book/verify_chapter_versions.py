#!/usr/bin/env python3
"""Build every chapter tag in an isolated clone without modifying the main checkout."""
from pathlib import Path
import re
import os
import subprocess
import tempfile
import argparse

ROOT = Path(__file__).resolve().parent.parent

def run(*args, cwd=ROOT, **kwargs):
    return subprocess.run(args, cwd=cwd, check=True, text=True, **kwargs)

def out(*args, cwd=ROOT):
    return run(*args, cwd=cwd, capture_output=True).stdout.strip()

def main():
    os.environ.setdefault("CARGO_BUILD_JOBS", "2")
    parser = argparse.ArgumentParser(description=__doc__)
    # Published short tags are the primary interface. Optional historical
    # editions refer only to refs retained in a local archival checkout.
    parser.add_argument("--edition", choices=("current", "v2", "v3", "v4", "v5"),
                        default="current",
                        help="current: ch1…ch24; other editions: archived long tags")
    edition = parser.parse_args().edition
    if edition == "current":
        actual = {t for t in out("git", "tag", "--list", "ch*").splitlines()
                  if re.fullmatch(r"ch[1-9]\d*", t)}
        tags = [f"ch{i}" for i in range(1, 25)]
        assert actual == set(tags), f"Expected ch1…ch24, got {sorted(actual)}"
        # A standard clone may expose the teaching branch only as origin/chapters.
        for ref in ("refs/heads/chapters", "refs/remotes/origin/chapters"):
            if subprocess.run(["git", "show-ref", "--verify", "--quiet", ref],
                              cwd=ROOT).returncode == 0:
                assert out("git", "rev-list", "-n1", ref) == out("git", "rev-list", "-n1", tags[-1]), ref
                # A local candidate can be ahead of the last published branch.
                break
        else:
            raise RuntimeError("Missing chapters branch or origin/chapters")
    else:
        tags = sorted(t for t in out("git", "tag", "--list", f"{edition}-ch*").splitlines()
                      if re.fullmatch(rf"{edition}-ch\d\d-.+", t))
        assert [t[5:7] for t in tags] == [f"{i:02d}" for i in range(1, 25)], tags
    commits = [out("git", "rev-list", "-n1", tag) for tag in tags]
    assert len(set(commits)) == 24, "chapter tags not all distinct"
    with tempfile.TemporaryDirectory(prefix="mini-sqlite-verify-chapters-") as temp:
        clone = Path(temp) / "repo"
        run("git", "clone", "--quiet", "--no-checkout", str(ROOT), str(clone))
        prev = None
        for n, (tag, commit) in enumerate(zip(tags, commits), start=1):
            if prev:
                run("git", "merge-base", "--is-ancestor", prev, commit)
                changed = out("git", "diff", "--name-only", prev, commit)
                assert any(p.startswith(("src/", "tests/")) for p in changed.splitlines()), tag
            run("git", "checkout", "--quiet", "--detach", tag, cwd=clone)
            chapter = f"{n:02d}"
            print(f"{tag} {commit[:8]}", flush=True)
            result = run("cargo", "test", "--offline", "--locked",
                         "--test", f"chapter_{chapter}", cwd=clone, capture_output=True)
            result_line = [line for line in result.stdout.splitlines() if line.startswith("test result:")]
            assert result_line and not result_line[-1].startswith("test result: ok. 0 passed"), result.stdout
            print(result_line[-1], flush=True)
            run("cargo", "fmt", "--all", "--", "--check", cwd=clone)
            if edition in ("current", "v5"):
                run("cargo", "clippy", "--offline", "--locked", "--all-targets",
                    "--", "-D", "warnings", cwd=clone)
            suite = out("cargo", "test", "--offline", "--locked", cwd=clone)
            passed = sum(map(int, re.findall(r"test result: ok\. (\d+) passed", suite)))
            assert passed, tag
            print(f"{tag} total={passed}", flush=True)
            prev = commit

if __name__ == "__main__":
    main()
