"use strict";
const $ = id => document.getElementById(id);
const root = document.documentElement;
const store = {
  get(key) { try { return localStorage.getItem("mini-sqlite:" + key); } catch { return null; } },
  set(key, value) { try { localStorage.setItem("mini-sqlite:" + key, value); } catch {} }
};
const savedTheme = store.get("theme");
if (savedTheme === "light" || savedTheme === "dark") root.dataset.theme = savedTheme;
$("theme-toggle").addEventListener("click", () => {
  const dark = root.dataset.theme ? root.dataset.theme === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  root.dataset.theme = dark ? "light" : "dark";
  store.set("theme", root.dataset.theme);
});

function setMenu(open) {
  document.body.classList.toggle("menu-open", open);
  $("menu-toggle").setAttribute("aria-expanded", String(open));
  $("backdrop").hidden = !open;
}
$("menu-toggle").addEventListener("click", () => setMenu(!document.body.classList.contains("menu-open")));
$("backdrop").addEventListener("click", () => setMenu(false));
document.querySelectorAll("#sidebar a").forEach(a => a.addEventListener("click", () => setMenu(false)));
document.addEventListener("keydown", e => { if (e.key === "Escape") setMenu(false); });
const activeChapter = document.querySelector(".chapter-menu [aria-current=page]");
if (activeChapter) {
  // Scroll only the chapter sidebar, never the reader itself.
  const sidebar = $("sidebar");
  sidebar.scrollTop = Math.max(0, activeChapter.offsetTop - sidebar.clientHeight / 2);
  const current = location.pathname.split("/").pop();
  store.set("last", JSON.stringify({page: current, title: activeChapter.textContent.trim()}));
} else {
  try {
    const last = JSON.parse(store.get("last"));
    if (last && /^ch\d{2}-[a-z0-9-]+\.html$/.test(last.page)) {
      const resume = $("resume");
      resume.href = last.page;
      resume.textContent = "继续上次阅读：" + last.title + " →";
      resume.hidden = false;
    }
  } catch {}
}

document.querySelectorAll(".copy-code").forEach(button => button.addEventListener("click", async () => {
  const text = button.closest(".code-wrap").querySelector("pre code").textContent;
  try {
    if (navigator.clipboard && window.isSecureContext) await navigator.clipboard.writeText(text);
    else {
      const field = document.createElement("textarea");
      field.value = text; field.style.position = "fixed"; field.style.opacity = "0";
      document.body.append(field); field.select();
      const ok = document.execCommand("copy"); field.remove();
      if (!ok) throw new Error("Copy failed");
    }
    button.textContent = "已复制";
  } catch { button.textContent = "请手动复制"; }
  setTimeout(() => { button.textContent = "复制代码"; }, 1700);
}));

const headings = Array.from(document.querySelectorAll(".prose h2[id], .prose h3[id]"));
const toc = new Map(Array.from(document.querySelectorAll(".section-inner nav a"), a => [a.hash.slice(1), a]));
let previousActive;
let ticking = false;
function updateScroll() {
  const max = Math.max(1, document.documentElement.scrollHeight - innerHeight);
  $("progress-bar").style.width = Math.min(100, scrollY / max * 100) + "%";
  let heading;
  for (const h of headings) {
    if (h.getBoundingClientRect().top <= 115) heading = h;
    else break;
  }
  const item = heading && toc.get(heading.id);
  if (item !== previousActive) {
    previousActive?.classList.remove("active");
    item?.classList.add("active");
    previousActive = item;
  }
  ticking = false;
}
addEventListener("scroll", () => {
  if (!ticking) { ticking = true; requestAnimationFrame(updateScroll); }
}, {passive:true});
updateScroll();

const dialog = $("search-dialog"), input = $("search-input"), results = $("search-results"), status = $("search-status");
let indexPromise;
function getIndex() {
  return indexPromise ||= fetch("search-index.json").then(r => {
    if (!r.ok) throw new Error("Index unavailable");
    return r.json();
  }).then(data => data.map(row => ({...row, haystack:(row.title + " " + row.chapter + " " + row.text).toLocaleLowerCase()})))
  .catch(error => { indexPromise = undefined; throw error; });
}
function showSearch() {
  if (!dialog.open) dialog.showModal();
  input.focus();
  getIndex().catch(() => { status.textContent = "无法加载搜索索引，请刷新后重试。"; });
}
$("open-search").addEventListener("click", showSearch);
$("close-search").addEventListener("click", () => dialog.close());
document.addEventListener("keydown", e => {
  if ((e.key === "/" && !/INPUT|TEXTAREA/.test(document.activeElement.tagName) && !e.ctrlKey && !e.metaKey)
      || ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k")) {
    e.preventDefault(); showSearch();
  }
});
dialog.addEventListener("click", e => { if (e.target === dialog) dialog.close(); });
let searchVersion = 0;
async function search() {
  const version = ++searchVersion;
  const query = input.value.trim().toLocaleLowerCase();
  results.replaceChildren();
  if (!query) { status.textContent = "输入关键词，检索全部章节内容。"; return; }
  status.textContent = "搜索中…";
  try {
    const list = await getIndex();
    if (version !== searchVersion) return;
    const terms = query.split(/\s+/);
    const matches = list.filter(r => terms.every(t => r.haystack.includes(t)));
    matches.sort((a,b) => score(b)-score(a));
    function score(r) {
      const label = (r.title + " " + r.chapter).toLocaleLowerCase();
      return terms.reduce((n,t) => n + (label.includes(t) ? 2 : 0), 0);
    }
    status.textContent = matches.length ? "找到 " + matches.length + " 个小节（最多显示 35 条）" : "没有匹配的小节。";
    for (const row of matches.slice(0,35)) {
      const item = document.createElement("li"), link = document.createElement("a");
      link.href = row.href;
      const section = document.createElement("small"); section.textContent = row.chapter;
      const title = document.createElement("strong"); title.textContent = row.title;
      const preview = document.createElement("span");
      const pos = row.text.toLocaleLowerCase().indexOf(terms[0]), start = Math.max(0, pos - 30);
      preview.textContent = (start ? "…" : "") + row.text.slice(start,start + 125) + (row.text.length > start + 125 ? "…" : "");
      link.append(section,title,preview); item.append(link); results.append(item);
    }
  } catch { if (version === searchVersion) status.textContent = "无法加载搜索索引，请刷新后重试。"; }
}
input.addEventListener("input",search);
input.addEventListener("keydown", e => {
  if (e.key === "Enter") { const first = results.querySelector("a"); if (first) first.click(); }
});
results.addEventListener("click", e => {
  const a = e.target.closest("a");
  if (a && a.pathname === location.pathname) dialog.close();
});
