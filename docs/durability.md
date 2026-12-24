# 事务持久化与崩溃恢复规范（Durability Specification）

## 1. `Storage` 抽象与操作系统缓存边界

- `write_at(offset, buf)` 仅表示字节写入操作系统页缓存（OS Page Cache），断电时可能全部丢失或仅部分落盘（Torn Write）。
- `sync()` 对应 `File::sync_all()`（`fsync`），仅当 `sync()` 成功返回后，此前写入的数据才被视为在持久化介质上落盘。
- `FaultInjectionStorage` 在测试中显式维护两份镜像：`volatile_image`（含未 `sync` 写入）与 `durable_image`（仅在 `sync()` 时从 `volatile_image` 推进），用于确定性模拟任意时刻断电或半页撕裂写。

## 2. Rollback Journal 11 步提交协议

1. 确认当前连接持有数据库写事务锁。
2. 记录事务开始时的主库总页数 `orig_db_pages`。
3. 首次修改任一既有页面 `p <= orig_db_pages` 前，将其修改前原始 4096B 镜像及 CRC32 校验和追加写入 `<db>-mini-journal` 数据区（同一事务内多次修改同一页仅记录首次原始镜像）。
4. 提交开始：先将日志头魔数置为未就绪占位状态，写入 `orig_db_pages` 与已备份页计数 `page_count`，然后 `journal.sync()` 刷盘所有原始页镜像。
5. 写入正式有效 Journal Magic 头并再次 `journal.sync()`——至此日志正式生效（Hot Journal 点）。
6. 将写集中的所有修改页按偏移写入主数据库文件；若事务释放了尾部页面则 `db.set_len()` 截断主库。
7. 调用 `db.sync()` 确保主库所有新页面持久化落盘。
8. 将日志头清零并截断/删除 `<db>-mini-journal`，同步父目录元数据——至此事务正式持久提交。
9. 更新 `MainDbCache` 中的干净页镜像。
10. 若上述第 8 步之前发生崩溃，下次打开数据库时检测到有效 `<db>-mini-journal`：校验日志头与每条记录 CRC32，将所有备份原始页写回主库，按 `orig_db_pages * 4096` 截断主库，`db.sync()`，最后清理日志文件（恢复过程本身完全幂等，恢复中途再次崩溃仍可重新恢复）。

## 3. WAL 提交帧与安全 Checkpoint 协议

- WAL 文件以 32 字节头开头（魔数、版本、页大小、Checkpoint 序号、`salt1`, `salt2`、头部校验和）。
- 每个 Frame 由 24 字节 Frame Header + 4096 字节页面数据组成；Frame Header 含 `page_id`、`db_pages_on_commit`、`salt1/salt2` 与从 WAL 头连续累积的双 32 位校验和。
- **提交边界判定**：非提交中间帧的 `db_pages_on_commit == 0`，事务最后一帧的 `db_pages_on_commit == 新数据库总页数 (> 0)` 并紧随 `wal.sync()`。恢复时仅接纳“校验和连续有效且以 `db_pages_on_commit > 0` 结尾”的完整事务前缀帧序列。
- **Checkpoint 约束**：设活跃读事务最小快照水位为 $R_{\min}$，Checkpoint 仅允许将 `frame_no <= R_{\min}` 的已提交帧写回主库并 `db.sync()`；唯当无任何活跃读者且所有已提交帧均已回写主库时，才允许 `TRUNCATE` 重置 WAL 文件。
