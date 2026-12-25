"""Offline PDF builder with automatic browser discovery and fixed-point TOC pagination."""

import glob
import html
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import markdown

ROOT = Path(__file__).resolve().parent.parent
CHAPTERS_DIR = ROOT / "book" / "chapters"
STYLE_PATH = ROOT / "book" / "styles" / "book.css"
BUILD_DIR = ROOT / "book" / "build"
OUT_PDF = ROOT / "dist" / "mini-sqlite-book.pdf"

sys.path.insert(0, str(ROOT / "book"))
from diagrams import DIAGRAMS  # noqa: E402


def find_browser() -> str:
    env_bin = os.environ.get("CHROME_BIN")
    if env_bin and Path(env_bin).exists():
        return env_bin
    for name in ["google-chrome-stable", "google-chrome", "chromium", "chromium-browser"]:
        found = shutil.which(name)
        if found:
            # Verify wrapper actually resolves its target binary
            try:
                out = subprocess.run([found, "--version"], capture_output=True, text=True, timeout=5)
                if out.returncode == 0:
                    return found
            except Exception:
                pass
    patterns = [
        str(Path.home() / ".cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux*/chrome-headless-shell"),
        str(Path.home() / ".cache/ms-playwright/chromium-*/chrome-linux*/chrome"),
    ]
    for pat in patterns:
        matches = sorted(glob.glob(pat), reverse=True)
        if matches:
            return matches[0]
    raise RuntimeError("No working Chrome/Chromium binary found for PDF rendering.")


RUST_KW = (
    r"\b(pub|fn|let|mut|struct|enum|impl|trait|for|in|match|if|else|while|loop|"
    r"return|break|continue|use|mod|crate|self|Self|where|as|const|ref|type|move|unsafe)\b"
)
RUST_TY = (
    r"\b(u8|u16|u32|u64|usize|i8|i16|i32|i64|i128|f64|bool|str|String|Vec|Option|Result|"
    r"Some|None|Ok|Err|Arc|Mutex|RwLock|Bytes|BytesMut|BTreeMap|HashMap|HashSet|Ordering|"
    r"PageId|RowId|Value|Error|PageBuf|PageReader|PageWriter|DatabaseHeader|SerialType)\b"
)


def highlight_code_block(code_text: str, lang: str) -> str:
    escaped = html.escape(code_text)
    if lang not in ("rust", "rs"):
        return escaped
    # Simple single-pass tokenizer avoiding corrupting HTML tags we insert
    token_re = re.compile(
        r"(//[^\n]*)|(&quot;(?:[^&]|&(?!quot;))*&quot;)|" + RUST_KW + r"|" + RUST_TY + r"|(\b\d+(?:_\d+)*\b)"
    )

    def repl(m: re.Match) -> str:
        if m.group(1):
            return f'<span class="cmt">{m.group(1)}</span>'
        if m.group(2):
            return f'<span class="str">{m.group(2)}</span>'
        if m.group(3):
            return f'<span class="kw">{m.group(3)}</span>'
        if m.group(4):
            return f'<span class="ty">{m.group(4)}</span>'
        if m.group(5):
            return f'<span class="num">{m.group(5)}</span>'
        return m.group(0)

    return token_re.sub(repl, escaped)


def transform_callouts(md_html: str) -> str:
    def replace_bq(m: re.Match) -> str:
        inner = m.group(1)
        if "SQLite 内核揭秘" in inner:
            cls = "callout callout-sqlite"
        elif "Rust 惯用法" in inner:
            cls = "callout callout-rust"
        elif "动手与 sqlite3 互测" in inner or "动手实验" in inner:
            cls = "callout callout-lab"
        else:
            return m.group(0)
        return f'<div class="{cls}">{inner}</div>'

    return re.sub(r"<blockquote>(.*?)</blockquote>", replace_bq, md_html, flags=re.S)


def inject_diagrams(text: str) -> str:
    for key, svg in DIAGRAMS.items():
        text = text.replace(f"[[DIAGRAM:{key}]]", svg)
    if "[[DIAGRAM:" in text:
        raise RuntimeError("Unresolved diagram placeholder")
    return text


def lift_nested_fences(source: str) -> str:
    """Python-Markdown only recognizes fences at the document root."""
    def lift(match):
        prefix, lang, body = match.groups()
        lines = [line.removeprefix(prefix) if line != ">" else ""
                 for line in body.splitlines()]
        fence = chr(96) * 3
        return "\n\n" + fence + lang + "\n" + "\n".join(lines) + "\n" + fence + "\n\n"

    return re.sub(r"^(> | +)\x60{3}(\w*)\n(.*?)^\1\x60{3} *$", lift, source, flags=re.M | re.S)


def render_chapters():
    files = sorted(CHAPTERS_DIR.glob("*.md"))
    if not files:
        raise RuntimeError(f"No chapter markdown files found in {CHAPTERS_DIR}")

    chapters_html = []
    toc_entries = []  # (level, anchor_id, title_plain)

    for idx, f in enumerate(files):
        raw = f.read_text(encoding="utf-8")
        raw = inject_diagrams(lift_nested_fences(raw))
        converted = markdown.markdown(
            raw,
            extensions=["fenced_code", "tables"],
            output_format="html5",
        )
        # Python-Markdown retains the table delimiter escape inside code
        # spans. Print the actual SQL/Rust operator without touching listings.
        converted = re.sub(
            r"<td\b[^>]*>.*?</td>",
            lambda cell: cell.group().replace(r"\|", "|"),
            converted,
            flags=re.S,
        )
        # Apply syntax highlighting to fenced code blocks
        converted = re.sub(
            r'<pre><code(?:\s+class="language-([^"]+)")?>(.*?)</code></pre>',
            lambda m: f'<pre><code>{highlight_code_block(html.unescape(m.group(2)), m.group(1) or "")}</code></pre>',
            converted,
            flags=re.S,
        )
        converted = transform_callouts(converted)

        # Extract h1 and h2 for TOC and insert deterministic anchor IDs
        chap_id = f"chap-{idx:02d}"

        def tag_h1(m: re.Match) -> str:
            title = html.unescape(re.sub(r"<[^>]+>", "", m.group(1)).strip())
            toc_entries.append((1, chap_id, title))
            return f'<h1 class="chapter-title" id="{chap_id}">{m.group(1)}</h1>'

        converted = re.sub(r"<h1>(.*?)</h1>", tag_h1, converted, count=1, flags=re.S)

        h2_idx = 0

        def tag_h2(m: re.Match) -> str:
            nonlocal h2_idx
            h2_idx += 1
            hid = f"{chap_id}-s{h2_idx}"
            title = html.unescape(re.sub(r"<[^>]+>", "", m.group(1)).strip())
            toc_entries.append((2, hid, title))
            return f'<h2 id="{hid}">{m.group(1)}</h2>'

        converted = re.sub(r"<h2>(.*?)</h2>", tag_h2, converted, flags=re.S)
        chapters_html.append(f'<section class="chapter">{converted}</section>')

    return "\n".join(chapters_html), toc_entries


def build_cover_html() -> str:
    return """
<section class="cover-page">
  <div>
    <span class="cover-badge">RUST SYSTEMS &amp; DATABASE INTERNALS · MINI-SQLITE · 修订候选稿</span>
    <h1 class="cover-title">用 Rust 实现 SQLite<br/>从字节到并发事务</h1>
    <p class="cover-subtitle">
      对标 Tokio Mini-Redis 渐进式实战风格 · 兼容真实 SQLite 3 二进制文件格式（Level 2）·
      涵盖 Table B+Tree、Index B-Tree 中序语义、Overflow 溢出页、SQL 三值逻辑、VDBE 字节码、
      Rollback Journal 崩溃恢复与 WAL + Snapshot Registry 并发快照隔离。
    </p>
    <div class="cover-stats">
      <div class="cover-stat"><strong>六篇 24 章</strong><span>循序渐进 · 零跳跃</span></div>
      <div class="cover-stat"><strong>Rust 2024</strong><span>源码与回归实验</span></div>
      <div class="cover-stat"><strong>SQLite 3.55</strong><span>官方 CLI 交叉互测</span></div>
    </div>
  </div>
  <div class="cover-footer">
    配套教学内核：<code>mini-sqlite</code> &nbsp;|&nbsp;
    测试验证：BTreeMap 属性测试 · 多重集差分测试 · 故障注入崩溃矩阵 · Barrier 确定性并发测试
  </div>
</section>
"""


def build_toc_html(toc_entries, page_map) -> str:
    items = ['<section class="toc-container"><h1 class="toc-heading">目 录</h1>']
    for level, anchor, title in toc_entries:
        pnum = page_map.get(anchor, "—")
        cls = "toc-entry toc-level-1" if level == 1 else "toc-entry toc-level-2"
        items.append(
            f'<a class="{cls}" href="#{anchor}">'
            f'<span>{html.escape(title)}</span>'
            f'<span class="toc-dots"></span>'
            f'<span class="toc-page-num">{pnum}</span>'
            f"</a>"
        )
    items.append("</section>")
    return "\n".join(items)


def extract_page_numbers(pdf_path: Path, toc_entries) -> dict:
    """Resolve the PDF's actual named destinations, never heuristic text matches.

    Chromium creates named destinations for internal hyperlinks. Poppler reports
    the physical page that each link really targets, even if headings share text
    or are split across lines. Missing/duplicate destinations are build failures.
    """
    output = subprocess.check_output(["pdfinfo", "-dests", str(pdf_path)], text=True)
    expected = {anchor for _, anchor, _ in toc_entries}
    page_map = {}
    for line in output.splitlines():
        match = re.match(r'^\s*(\d+)\s+\[.*?\]\s+"([^"]+)"\s*$', line)
        if not match:
            continue
        page, anchor = match.groups()
        if anchor not in expected:
            continue
        if anchor in page_map:
            raise RuntimeError(f"Duplicate PDF destination: {anchor}")
        page_map[anchor] = page
    return page_map


def compile_pdf(browser: str, html_path: Path, pdf_path: Path):
    with tempfile.TemporaryDirectory(prefix="mini-sqlite-chrome-") as user_data:
        _compile_pdf(browser, html_path, pdf_path, user_data)


def _compile_pdf(browser, html_path, pdf_path, user_data):
    if pdf_path.exists():
        pdf_path.unlink()
    cmd = [
        browser,
        "--headless",
        "--disable-gpu",
        "--no-sandbox",
        "--disable-dev-shm-usage",
        "--disable-crash-reporter",
        "--disable-breakpad",
        f"--user-data-dir={user_data}",
        "--no-pdf-header-footer",
        "--generate-pdf-document-outline",
        f"--print-to-pdf={pdf_path}",
        html_path.as_uri(),
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
    if res.returncode != 0 or not pdf_path.exists():
        raise RuntimeError(f"Browser PDF render failed: {res.stderr}")


def main():
    BUILD_DIR.mkdir(parents=True, exist_ok=True)
    OUT_PDF.parent.mkdir(parents=True, exist_ok=True)
    browser = find_browser()
    print(f"Using PDF renderer: {browser}")

    css = STYLE_PATH.read_text(encoding="utf-8")
    cover_html = build_cover_html()
    body_html, toc_entries = render_chapters()

    # Fixed-point convergence loop for exact TOC physical page numbers
    page_map = {anchor: "000" for _, anchor, _ in toc_entries}
    html_path = BUILD_DIR / "book.html"
    tmp_pdf = BUILD_DIR / "book.pdf"

    max_iters = 6
    converged = False
    for it in range(1, max_iters + 1):
        toc_html = build_toc_html(toc_entries, page_map)
        doc = f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"/>
<title>用 Rust 实现 SQLite：从字节到并发事务</title>
<style>{css}</style>
</head>
<body>
{cover_html}
{toc_html}
{body_html}
</body>
</html>"""
        html_path.write_text(doc, encoding="utf-8")
        compile_pdf(browser, html_path, tmp_pdf)
        new_map = extract_page_numbers(tmp_pdf, toc_entries)
        print(f"  Iteration {it}: resolved {len(new_map)}/{len(toc_entries)} TOC anchors")
        if new_map == page_map and len(new_map) == len(toc_entries):
            converged = True
            break
        page_map = new_map

    if not converged:
        missing = [t for _, a, t in toc_entries if a not in page_map]
        raise RuntimeError(
            f"PDF TOC failed to converge to 100% ({len(page_map)}/{len(toc_entries)}). Missing: {missing[:10]}"
        )

    info = subprocess.check_output(["pdfinfo", str(tmp_pdf)], text=True)
    count = int(re.search(r"^Pages:\s+(\d+)", info, re.M).group(1))
    if count < 350:
        raise RuntimeError(f"PDF publication requires at least 350 pages; got {count}")
    print(f"Physical pages: {count}; named destinations verified: {len(page_map)}/{len(toc_entries)}")
    shutil.copy2(tmp_pdf, OUT_PDF)
    print(f"PDF exported to {OUT_PDF} ({OUT_PDF.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
