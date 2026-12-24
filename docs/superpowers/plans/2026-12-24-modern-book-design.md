# Modern Online Book Implementation Plan

> Required workflow: execute directly, test-driven development and verification before completion.

**Goal:** 更新 GitHub Pages 阅读体验，不改变书籍内容与数据库引擎。
**Architecture:** 静态 Python 生成器输出语义化目录、封面和章节控件；CSS 与 JS 仅控制页面样式和交互。
**Tech Stack:** Python Markdown、HTML、CSS、原生 JavaScript、GitHub Actions。
**Spec:** docs/superpowers/specs/2026-12-24-modern-book-design.md

## Tasks

- [x] 增加生成结构测试：封面、分篇 details、当前篇展开、窄屏小节导航、阅读调整。
- [x] 实现新页面结构、设计系统和自适应导航。
- [x] 验证已有 27 页、611 个搜索小节、源码标签、PDF、浏览器功能与不同屏幕截图。
发布验收：推送 main，等待 Pages 工作流，再检查线上页面。
