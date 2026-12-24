"""Stage the existing chapters, then build the web edition with Rust's mdBook."""
from __future__ import annotations

import argparse
import html
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

from diagrams import DIAGRAMS

ROOT = Path(__file__).resolve().parent.parent
BOOK = ROOT / "book"
REPO = "https://github.com/KrvyFT/mini-sqlite"
PARTS = (
    ("第一篇：字节与页基石", range(1, 5)),
    ("第二篇：表存储引擎", range(5, 11)),
    ("第三篇：SQL 与字节码执行", range(11, 16)),
    ("第四篇：索引与查询优化", range(16, 20)),
    ("第五篇：事务、恢复与并发", range(20, 24)),
    ("第六篇：工程验证", range(24, 25)),
)


def executable() -> str:
    choices = [os.environ.get("MDBOOK"), shutil.which("mdbook"), str(Path.home() / ".local/bin/mdbook")]
    for choice in choices:
        if choice and Path(choice).is_file():
            return choice
    raise RuntimeError("mdBook not found; install Rust's mdBook (tested version 0.5.4) or set MDBOOK")


def chapter_title(source: str) -> str:
    return re.sub(r"`([^ `]+)`", r"\1", source.splitlines()[0].removeprefix("# ").strip())


def short_title(title: str) -> str:
    return re.sub(r"^(第\s*\d+\s*章[:：]\s*|序言[:：]\s*|附录\s*[AB][:：]\s*)", "", title)


def prepare_chapter(source: str, index: int, name: str) -> str:
    """Keep prose and fenced code unchanged; add compatible heading IDs and web links."""
    source = source.replace("/home/krvy/Projects/mini-sqlite/", "mini-sqlite/")
    for key, figure in DIAGRAMS.items():
        caption = re.search(r"<figcaption>(.*?)</figcaption>", figure, re.S)
        if caption is None:
            raise ValueError(f"Diagram {key} has no caption")
        label = html.escape(caption[1], quote=True)
        markup = (f'<figure class="diagram-box"><img src="diagrams/{key}.svg" alt="{label}">'
                  f'<figcaption>{label}</figcaption></figure>')
        source = source.replace(f"[[DIAGRAM:{key}]]", markup)
    if "[[DIAGRAM:" in source:
        raise ValueError(f"Unresolved diagram in {name}")
    lines: list[str] = []
    fence: str | None = None
    h1 = h2 = h3 = 0
    for line in source.splitlines():
        marker = re.match(r"^\s*(`{3,}|~{3,})", line)
        if marker:
            token = marker.group(1)
            if fence is None:
                fence = token
            elif token[0] == fence[0] and len(token) >= len(fence) and line.strip() == token:
                fence = None
            lines.append(line)
            continue
        heading = re.match(r"^(#{1,3})\s+(.+)$", line) if fence is None else None
        if heading:
            level = len(heading[1])
            title = heading[2]
            cid = f"chap-{index:02d}"
            if level == 1:
                h1 += 1
                aid = cid if h1 == 1 else f"{cid}-extra{h1-1}"
            elif level == 2:
                h2 += 1
                h3 = 0
                aid = f"{cid}-s{h2}"
            else:
                h3 += 1
                aid = f"{cid}-s{h2}-p{h3}"
            line = f"{heading[1]} {title} {{#{aid}}}"
            lines.append(line)
            if level == 1 and h1 == 1:
                source_link = (f"[本章源码]({REPO}/tree/ch{index}) · "
                               if 1 <= index <= 24 else "")
                lines.extend(["", f"{source_link}[Markdown 原文]({REPO}/blob/main/book/chapters/{name})"
                              " · [完整 PDF](mini-sqlite-book.pdf)", ""])
            continue
        if fence is None:
            # CommonMark treats bare Rust generics as HTML tags. Escape their
            # opening angle bracket in prose, not in fenced or inline code.
            spans = re.split(r"(`+[^\n]*?`+)", line)
            for part in range(0, len(spans), 2):
                spans[part] = re.sub(r"(?<=\w)<(?=[A-Z][A-Za-z0-9_]*(?:[<>,: ]|$)|usize>)",
                                     "&lt;", spans[part])
            line = "".join(spans)
        lines.append(line)
    return "\n".join(lines) + "\n"


def stage(root: Path) -> None:
    paths = sorted((BOOK / "chapters").glob("*.md"))
    if len(paths) != 27 or [int(p.stem[2:4]) for p in paths] != list(range(27)):
        raise ValueError("Expected preface, 24 numbered chapters, and two appendices")
    src = root / "src"
    src.mkdir()
    (src / "diagrams").mkdir()
    for key, figure in DIAGRAMS.items():
        svg = re.search(r"<svg\b.*?</svg>", figure, re.S)
        if svg is None:
            raise ValueError(f"Missing SVG for {key}")
        (src / "diagrams" / (key + ".svg")).write_text(svg[0], encoding="utf-8")
    (root / "theme").mkdir()
    shutil.copyfile(BOOK / "mdbook/book.toml", root / "book.toml")
    shutil.copyfile(BOOK / "mdbook/diagrams.css", root / "theme/diagrams.css")
    titles = {}
    for i, path in enumerate(paths):
        source = path.read_text(encoding="utf-8")
        titles[i] = short_title(chapter_title(source))
        (src / path.name).write_text(prepare_chapter(source, i, path.name), encoding="utf-8")
    (src / "home.md").write_text(
        f"""# 用 Rust 实现 SQLite

**从字节到并发事务**

这是一部 Rust 数据库内核实战教材。我们从 SQLite 3 的真实二进制文件出发，逐步实现页式存储、Table B+Tree、Index B-Tree、SQL 解析与字节码执行、事务恢复及并发快照。

- [开始阅读：序言]({paths[0].name})
- [下载完整 PDF](mini-sqlite-book.pdf)
- [GitHub 源码]({REPO})
- [逐章教学代码]({REPO}/tree/chapters)

全书由 6 篇、24 章以及两篇附录组成。每一章都对应一个独立、可编译的 Git 标签：`ch1` 到 `ch24`。例如，第 9 章使用 `git checkout ch9`。

## 如何阅读

1. 从左侧目录按顺序进入各章。
2. 使用页面中的本章源码链接，获取对应阶段的完整代码。
3. 运行实验、测试并理解算法，再继续下一章。

本书提供的是 SQLite 兼容教学子集，当前为修订候选稿；不能将通过测试等同于生产安全保证。
""", encoding="utf-8")
    entries = ["# Summary", "", "[用 Rust 实现 SQLite](home.md)", "",
               f"[序言：{titles[0]}]({paths[0].name})", ""]
    for part, numbers in PARTS:
        entries.extend([f"# {part}", ""])
        entries.extend(f"- [第 {i} 章：{titles[i]}]({paths[i].name})" for i in numbers)
        entries.append("")
    entries.extend(["---", "", f"[附录 A：{titles[25]}]({paths[25].name})",
                    f"[附录 B：{titles[26]}]({paths[26].name})", ""])
    (src / "SUMMARY.md").write_text("\n".join(entries), encoding="utf-8")
    # Placeholders are present during rendering so the project's local link
    # is valid; the original PDF is copied in after rendering.
    (src / "mini-sqlite-book.pdf").touch()


def build(out: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="mini-sqlite-mdbook-") as temp:
        project = Path(temp)
        stage(project)
        generated = project / "html"
        subprocess.run([executable(), "build", str(project), "-d", str(generated)], check=True)
        # Only replace the repository's dedicated generated-output directory;
        # an arbitrary --out may contain unrelated files and is not cleared.
        if out == (BOOK / "build/site").resolve() and out.is_dir():
            shutil.rmtree(out)
        out.mkdir(parents=True, exist_ok=True)
        shutil.copytree(generated, out, dirs_exist_ok=True)
        for obsolete in ("reader.css", "reader.js", "search-index.json"):
            (out / obsolete).unlink(missing_ok=True)
        shutil.copyfile(ROOT / "dist/mini-sqlite-book.pdf", out / "mini-sqlite-book.pdf")
        (out / ".nojekyll").touch()
    print(f"mdBook generated 27 reading chapters plus the book introduction: {out}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "book/build/site")
    args = parser.parse_args()
    build(args.out.resolve())
