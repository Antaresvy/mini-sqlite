# Mini-SQLite 第 1 章（第十一轮修订教材同步（主线 0d681cc））

本章的源码与测试位于 `ch1`。先运行 `cargo test --offline --locked --test chapter_01`，再运行 `cargo test --offline --locked` 检查已经完成的各章。

本章支持 .hex PAGE BYTES、.help 和 .quit，仅读取已有文件。完整 CLI、交接和 SQL 实验使用 `ch24`。全书复核脚本随主线提供，在干净的学习副本运行以下命令。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
