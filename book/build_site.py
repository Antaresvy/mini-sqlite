"""Compile the original Markdown chapters into a static, offline-capable web book."""
from __future__ import annotations

import argparse
import html
import json
import re
import shutil
from html.parser import HTMLParser
from pathlib import Path

import markdown

from build_pdf import highlight_code_block, inject_diagrams, transform_callouts

ROOT = Path(__file__).resolve().parent.parent
REPO = "https://github.com/KrvyFT/mini-sqlite"
EDITION = "v5"
PARTS = (
    ("序篇", "阅读指南", range(0, 1)),
    ("第一篇", "字节与页基石", range(1, 5)),
    ("第二篇", "表存储引擎", range(5, 11)),
    ("第三篇", "SQL 与字节码执行", range(11, 16)),
    ("第四篇", "索引与查询优化", range(16, 20)),
    ("第五篇", "事务、恢复与并发", range(20, 24)),
    ("第六篇", "工程验证", range(24, 25)),
    ("附录", "参考手册", range(25, 27)),
)


class PlainText(HTMLParser):
    def __init__(self, markup: str):
        super().__init__()
        self.parts: list[str] = []
        self.feed(markup)

    def handle_data(self, data: str) -> None:
        if data.strip():
            self.parts.append(data.strip())


def plain(markup: str) -> str:
    return " ".join(PlainText(markup).parts)


def esc(value: str) -> str:
    return html.escape(value, quote=True)


def prepare_markdown(source: str) -> str:
    """Support CommonMark-style list starts without altering fenced examples."""
    lines = []
    fence = None
    marker = re.compile(r"^(?:[-+*]|[0-9]+[.)])\s+")
    for line in source.splitlines():
        match = re.match(r"^\s*(`{3,}|~{3,})", line)
        if match:
            token = match.group(1)
            if fence is None:
                fence = token
            elif token[0] == fence[0] and len(token) >= len(fence) and line.strip() == token:
                fence = None
        if not fence and not match and marker.match(line) and lines:
            prev = lines[-1]
            if prev.strip() and not marker.match(prev) and not prev.startswith(
                (" ", "\t", "#", ">", "|", "<", "`", "~", "---")
            ):
                lines.append("")
        lines.append(line)
    return "\n".join(lines)


def render(path: Path, index: int) -> dict:
    source = path.read_text(encoding="utf-8")
    source = source.replace("/home/krvy/Projects/mini-sqlite/", "mini-sqlite/")
    converted = markdown.markdown(inject_diagrams(prepare_markdown(source)), extensions=["fenced_code", "tables"],
                                  output_format="html5")
    converted = re.sub(r"<td\b[^>]*>.*?</td>", lambda m: m.group().replace(r"\|", "|"),
                       converted, flags=re.S)
    converted = re.sub(
        r'<pre><code(?:\s+class="language-([^"]+)")?>(.*?)</code></pre>',
        lambda m: ('<div class="code-wrap"><div class="code-toolbar"><span>'
                   + esc(m.group(1) or "text") + '</span><button type="button" class="copy-code">'
                   + '复制代码</button></div><pre><code>'
                   + highlight_code_block(html.unescape(m.group(2)), m.group(1) or "")
                   + '</code></pre></div>'),
        converted, flags=re.S)
    converted = transform_callouts(converted)

    headings: list[tuple[int, str, str]] = []
    h1_count = h2_count = h3_count = 0

    def anchor(m: re.Match) -> str:
        nonlocal h1_count, h2_count, h3_count
        level = int(m.group(1))
        title = plain(m.group(2))
        cid = f"chap-{index:02d}"
        if level == 1:
            h1_count += 1
            if h1_count == 1:
                aid = cid
            else:
                # Markdown permits extra top-level headings. Give them unique
                # local anchors without shifting the PDF's numbered h2 anchors.
                aid = f"{cid}-extra{h1_count - 1}"
                level = 2
        elif level == 2:
            h2_count += 1
            h3_count = 0
            aid = f"{cid}-s{h2_count}"
        else:
            h3_count += 1
            aid = f"{cid}-s{h2_count}-p{h3_count}"
        headings.append((level, aid, title))
        return f'<h{level} id="{aid}">{m.group(2)}</h{level}>'

    converted = re.sub(r"<h([123])>(.*?)</h\1>", anchor, converted, flags=re.S)
    if not headings or headings[0][0] != 1:
        raise ValueError(f"No chapter title in {path}")
    title = headings[0][2]
    chapter = {"index": index, "path": path.stem + ".html", "title": title,
               "headings": headings, "content": converted}
    # Search each section independently. Anchor every result to the actual
    # corresponding heading, and keep code tokens searchable.
    bits = re.split(r'<h[123] id="([^"]+)">.*?</h[123]>', converted, flags=re.S)
    texts = dict(zip(bits[1::2], bits[2::2]))
    chapter["search"] = [
        {"title": label, "chapter": title, "text": plain(texts.get(aid, "")),
         "href": chapter["path"] + "#" + aid}
        for _, aid, label in headings
    ]
    return chapter


def chapter_title(ch: dict) -> str:
    return re.sub(r"^(第\s*\d+\s*章[:：]\s*|序言[:：]\s*|附录\s*[AB][:：]\s*)", "", ch["title"])


def chapter_menu(chapters: list[dict], current: int | None) -> str:
    result = ['<a class="home-link' + (' current' if current is None else '') +
              '" href="index.html">书籍首页</a>']
    for label, name, numbers in PARTS:
        opened = " open" if current in numbers else ""
        result.append(f'<details class="part-group"{opened}><summary class="part-label">'
                      f'<span>{label}</span><strong>{name}</strong><i aria-hidden="true">›</i></summary>'
                      '<div class="part-chapters">')
        for index in numbers:
            ch = chapters[index]
            active = ' class="current" aria-current="page"' if index == current else ""
            num = "序" if index == 0 else ("A" if index == 25 else "B" if index == 26 else f"{index:02d}")
            result.append(f'<a{active} href="{ch["path"]}"><span class="chapter-no">{num}</span>'
                          f'<span>{esc(chapter_title(ch))}</span></a>')
        result.append('</div></details>')
    return "\n".join(result)


def shell(chapters, current, title, contents, sections=""):
    return f"""<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="description" content="用 Rust 实现 SQLite：从字节到并发事务。24 章渐进式数据库内核实战。">
<meta name="theme-color" content="#f9f9fc">
<title>{esc(title)} · Mini-SQLite</title>
<link rel="stylesheet" href="reader.css">
<script src="reader.js" defer></script>
</head>
<body data-chapter="{current if current is not None else 'home'}">
<a class="skip" href="#main">跳到正文</a>
<header class="topbar">
  <div class="top-left">
  <button type="button" id="menu-toggle" aria-controls="sidebar" aria-expanded="false" aria-label="显示或收起章节目录"><span class="menu-icon" aria-hidden="true"></span></button>
  <a class="brand" href="index.html"><span class="mark" aria-hidden="true">m<span>.</span></span><span>Mini-SQLite <small>技术电子书</small></span></a>
  </div>
  <div class="top-actions">
    <button id="open-search" type="button" class="top-button" aria-label="搜索全书"><span class="search-icon" aria-hidden="true"></span><span class="search-label">搜索全书</span><kbd>/</kbd></button>
    <a class="top-link" href="mini-sqlite-book.pdf">PDF</a>
    <a class="top-link github-link" href="{REPO}">GitHub ↗</a>
    <button id="theme-toggle" type="button" class="top-button icon" aria-label="切换阅读主题">◐</button>
  </div>
  <div class="reading-progress" aria-hidden="true"><span id="progress-bar"></span></div>
</header>
<div id="backdrop" hidden></div>
<div class="layout">
  <aside id="sidebar" aria-label="章节目录">
    <div class="side-intro"><span class="eyebrow">阅读目录</span><span class="small-label">24 章 · 2 附录</span></div>
    <nav class="chapter-menu" aria-label="全书目录">
      {chapter_menu(chapters, current)}
    </nav>
    <div class="side-end"><a href="{REPO}">源码与实验 ↗</a><a href="mini-sqlite-book.pdf">下载完整 PDF ↗</a></div>
  </aside>
  <main id="main" tabindex="-1">{contents}</main>
  <aside class="section-sidebar" aria-label="本页提纲">{sections}</aside>
</div>
<dialog id="search-dialog" aria-label="全书搜索">
  <div class="dialog-header"><label for="search-input">搜索全书</label><button type="button" id="close-search" aria-label="关闭搜索">×</button></div>
  <input type="search" id="search-input" placeholder="输入章节、概念或代码，例如 WAL" autocomplete="off">
  <p id="search-status" role="status">输入关键词，检索全部章节内容。</p>
  <ul id="search-results"></ul>
</dialog>
</body></html>"""


def render_home(chapters: list[dict]) -> str:
    groups = []
    for label, title, nums in PARTS:
        if label in {"序篇", "附录"}:
            continue
        links = "".join(f'<li><a href="{chapters[i]["path"]}"><span>{i:02d}</span>'
                        f'{esc(chapter_title(chapters[i]))}<b>↗</b></a></li>' for i in nums)
        groups.append(f'<section class="part-card"><div class="card-heading"><small>{label}</small>'
                      f'<h2>{title}</h2></div><ul>{links}</ul></section>')
    main = f"""<div class="home-content">
    <section class="hero">
      <div class="hero-copy">
        <div class="hero-label"><span></span> 开源技术电子书 <b>/</b> RUST 2024</div>
        <h1>用 Rust 实现<br class="desktop-break"> SQLite</h1>
        <p class="hero-subtitle">从字节到并发事务</p>
        <p class="hero-lede">从一个真实的数据库文件出发，亲手构建页式存储、B-Tree、SQL 编译器、字节码虚拟机与崩溃恢复机制。</p>
        <div class="hero-actions"><a class="primary" href="{chapters[0]["path"]}">开始阅读 <span>→</span></a>
        <a class="secondary" href="mini-sqlite-book.pdf" download>下载 PDF <span>↓</span></a>
        <a class="text-action" href="{REPO}">源码 ↗</a></div>
        <a id="resume" class="resume" hidden></a>
      </div>
      <div class="book-cover" aria-label="Mini-SQLite 封面：从 SQL 到持久化存储">
        <div class="cover-kicker"><span>MINI-SQLITE</span><span>01 — 24</span></div>
        <div class="cover-title">DATABASE<br>INTERNALS<span>.</span></div>
        <div class="cover-stack" aria-hidden="true">
          <div><span class="cover-index">01</span><span>SQL</span><span>Parser</span></div>
          <div><span class="cover-index">02</span><span>VDBE</span><span>VM</span></div>
          <div><span class="cover-index">03</span><span>B-TREE</span><span>Storage</span></div>
          <div><span class="cover-index">04</span><span>WAL</span><span>Recovery</span></div>
        </div>
        <div class="cover-footer"><span>FROM BYTES TO TRANSACTIONS</span><span>RUST</span></div>
      </div>
    </section>
    <div class="stats"><div><strong>24</strong><span>渐进章节</span></div>
      <div><strong>6</strong><span>核心篇章</span></div>
      <div><strong>Rust</strong><span>真实代码实验</span></div>
      <div><strong>SQLite</strong><span>文件格式与 SQL 子集</span></div></div>
    <div class="note"><strong>修订候选稿 · {EDITION.upper()}</strong><p>教学工程，待独立复审；通过测试不等同于生产安全保证。在线版与仓库中原始教材内容同步。</p></div>
    <div class="section-heading"><span class="eyebrow">目录 / CONTENTS</span><h2>从第一字节开始</h2><p>六篇连续的课程，每一章都有独立源码和可运行实验。</p></div>
    <a class="preface-link" href="{chapters[0]["path"]}"><small>序言</small><span>{esc(chapter_title(chapters[0]))}</span><b>→</b></a>
    <div class="contents-list">{''.join(groups)}</div>
    <section class="appendices"><h2>参考与速查</h2>
      <a href="{chapters[25]["path"]}">{esc(chapters[25]["title"])}</a>
      <a href="{chapters[26]["path"]}">{esc(chapters[26]["title"])}</a></section>
    <footer class="book-footer">Mini-SQLite · <a href="{REPO}">项目仓库</a> · <a href="mini-sqlite-book.pdf">纸质排版版 PDF</a></footer>
    </div>"""
    return shell(chapters, None, "用 Rust 实现 SQLite", main)


def render_chapter(chapters: list[dict], ch: dict, tags: dict[int, str]) -> str:
    i = ch["index"]
    scope = next(name for _, name, nums in PARTS if i in nums)
    controls = []
    if i in tags:
        controls.append(f'<a href="{REPO}/tree/{tags[i]}">本章源码 ↗</a>')
    controls.append(f'<a href="{REPO}/blob/main/book/chapters/{ch["path"].replace(".html", ".md")}">Markdown ↗</a>')
    prev = (f'<a class="prev" href="{chapters[i - 1]["path"]}"><small>← 上一章</small>'
            f'<strong>{esc(chapter_title(chapters[i - 1]))}</strong></a>') if i > 0 else '<a class="prev" href="index.html"><small>← 返回</small><strong>书籍首页</strong></a>'
    next_link = (f'<a class="next" href="{chapters[i + 1]["path"]}"><small>下一章 →</small>'
                 f'<strong>{esc(chapter_title(chapters[i + 1]))}</strong></a>') if i + 1 < len(chapters) else '<a class="next" href="index.html"><small>阅读完成 →</small><strong>返回目录</strong></a>'
    nav_links = "".join(f'<a class="depth-{level}" href="#{aid}">{esc(label)}</a>'
                        for level, aid, label in ch["headings"] if level > 1)
    sections = '<div class="section-inner"><div class="eyebrow">本章内容</div><nav aria-label="本章小节">' + nav_links + '</nav><a class="back-top" href="#main">↑ 返回顶部</a></div>'
    inline = '<details class="inline-outline"><summary>本章内容</summary><nav aria-label="本章小节">' + nav_links + '</nav></details>'
    article = ch["content"].replace("</h1>", "</h1>" + inline, 1)
    kind = f"CHAPTER {i:02d} / 24" if 1 <= i <= 24 else "PREFACE" if i == 0 else f"APPENDIX {'A' if i == 25 else 'B'}"
    content = f"""<div class="reader">
      <div class="breadcrumb"><a href="index.html">书籍首页</a><span> / </span>{esc(scope)}</div>
      <div class="reading-meta"><span class="chapter-kicker">{kind}</span><div class="chapter-tools">{''.join(controls)}
        <div class="font-controls" role="group" aria-label="正文字号"><button type="button" id="font-decrease" aria-label="缩小正文字号">A−</button><button type="button" id="font-increase" aria-label="放大正文字号">A+</button></div></div></div>
      <article class="prose">{article}</article>
      <nav class="pager" aria-label="章节切换">{prev}{next_link}</nav>
      <footer class="book-footer">Mini-SQLite · {EDITION.upper()} 候选稿 · <a href="mini-sqlite-book.pdf">完整 PDF</a></footer>
    </div>"""
    return shell(chapters, i, ch["title"], content, sections)


def build(out: Path) -> None:
    paths = sorted((ROOT / "book/chapters").glob("*.md"))
    if len(paths) != 27 or [int(p.stem[2:4]) for p in paths] != list(range(27)):
        raise ValueError("Expected preface, 24 chapters, and 2 appendices")
    chapters = [render(p, i) for i, p in enumerate(paths)]
    tags = {}
    for ch in chapters[1:25]:
        match = re.search(rf'\b{EDITION}-ch{ch['index']:02d}-[a-z0-9-]+', ch["content"])
        if not match:
            raise ValueError(f"Missing v5 stage tag in {ch['path']}")
        tags[ch["index"]] = match.group()
    out.mkdir(parents=True, exist_ok=True)
    (out / "index.html").write_text(render_home(chapters), encoding="utf-8")
    for ch in chapters:
        (out / ch["path"]).write_text(render_chapter(chapters, ch, tags), encoding="utf-8")
    (out / "search-index.json").write_text(
        json.dumps([s for ch in chapters for s in ch["search"]], ensure_ascii=False, separators=(",", ":")),
        encoding="utf-8")
    for asset in ("reader.css", "reader.js"):
        shutil.copyfile(ROOT / "book/web" / asset, out / asset)
    shutil.copyfile(ROOT / "dist/mini-sqlite-book.pdf", out / "mini-sqlite-book.pdf")
    (out / ".nojekyll").touch()
    print(f"Built {len(chapters)} reading pages + homepage; {sum(len(ch['search']) for ch in chapters)} search sections in {out}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "book/build/site")
    args = parser.parse_args()
    build(args.out.resolve())
