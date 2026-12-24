# 事务持久化与崩溃恢复规范（Durability Specification）

## 1. `Storage` 抽象与操作系统缓存边界

- `write_at(offset, buf)`、`set_len(len)` 表示文件字节与长度的变化，不等于持久化确认。
- `sync()` 对应 `File::sync_all()`。成功返回之前，不承诺所有修改已经落盘；失败时，实际介质可能已持久化部分甚至全部修改。
- `FaultInjectionStorage` 显式维护 `volatile` 与 `durable` 两份镜像。成功 sync 工作于前者并复制到后者；模拟断电抛弃未同步变化。也支持指定字节范围的撕裂写，以及第 N 次 read/write/len/sync/set_len 调用失败。模型不代表真实磁盘的全部失效方式。

## 2. 连接级事务与 Rollback Journal 提交协议

- `Database::connect()` 创建独立的 `Connection`，每个会话持有自身的 `ActiveTxHandle`。多个 `Database::clone()` 仍代表同一默认会话。
- 写事务第一次升级时持有数据库级写者租约，直到句柄销毁才释放；比较 `base_version` 与当前已提交版本，拒绝过时写集。纯读事务结束不产生写入。显式事务中的一条 DML 语句由 `StatementGuard` 保护。
- Rollback Journal 在持有单写者租约与 `WalEngine::lock_main_db_for_commit()` 的情况下原地写主库。当存在其他读者时拒绝提交，返回 `DatabaseLocked`，避免原地覆盖读快照。新读者不能穿越此提交门闩。当前实现失败的显式 COMMIT 结束该会话事务；重试需重新 BEGIN。

提交顺序（实现见 `src/transaction/journal.rs`）：

1. 记录原始主库页数。记录既有页首次修改前的 4096 字节镜像于内存写事务 `original_pages`。
2. 截断旧 `-mini-journal`，写全零 24 字节占位头及每笔 `(page_id, crc32, original_page)` 记录。
3. `journal.sync()`，确保备份页落盘。
4. 写有效 `MSJRN001` 头，含记录数、原始页数、头 CRC32。
5. 再次 `journal.sync()`，使 journal 成为可恢复的 Hot Journal。
6. 写回修改页，按新页数设置主文件长度。
7. `main_db.sync()`，确保新主库持久化。
8. 清零日志头、将 journal 截断至零，最后一次 `journal.sync()`；成功后才确认提交。以上共有四次 sync，不是三次。
9. 发布主库缓存与已提交版本。文件存储另尝试同步父目录（当前为 best-effort，不能声称已处理所有文件创建/目录同步失败）。
10. 恢复有效 Hot Journal：先校验全部记录的 CRC32，再写回原始镜像与原始主库长度，sync 主库，最后清零、截断及 sync journal。恢复在最后屏障前再次失效可重试。
11. 提交报错时清理主库缓存并尝试在线恢复；恢复失败进入 `RecoveryRequired`，禁止新读快照、写入、模式切换、Checkpoint 和对外交接。恢复成功也返回原提交错误。最终提交屏障报错时，重启后可能得到完整旧状态或完整新状态，而非混合状态；调用方应重开核验结果，勿盲目重复非幂等操作。

## 3. WAL 帧与安全 Checkpoint 协议

- 教学日志 `-mini-wal` 使用自有格式 `MSWAL001`，不兼容 SQLite 官方 WAL。32 字节文件头由 8 字节 magic、8 字节 generation、4 字节 page size、两个 4 字节 salt 和 4 字节头 CRC32 组成。每帧为 24 字节头加 4096 字节页；头中含 page id、提交后总页数、两个 salt、4 字节累积 CRC32 与保留区域。
- `WalEngine::open()` 调用唯一恢复路径 `recover_wal_into_state`，直到最后一个有效提交边界。任何 read_at I/O 错误直接返回，不能把暂时读失败当作无效尾部截断。已恢复提交帧必须继续采用 WAL 模式，避免新事务绕过尚未回写的日志。
- 非空短 WAL 头、完整坏头、任一完整帧的 header/salt/CRC/保留位/提交页号异常，全部返回 `Error::Corrupt` 并保留原日志字节（包括最后一整帧）。仅验证通过但没有提交标记的完整尾帧、合法前缀后的不足一整帧字节允许截断。首次 WAL 头写入中断与旧历史被外部截断不可区分，采取保守失败策略；同样无法检测恰好截断到有效提交边界的外部破坏。
- 冷启动先扫描 WAL，后决定验证独立物理主库还是合并视图。若已有提交帧，物理主库可能因未完成 Checkpoint 而长度不足或末页不完整；需要验证每个缺失/不完整逻辑页都有已提交 WAL 版本，解析合并视图中的 Page 1 并核对逻辑页数，再加载 schema。不能仅因主库文件头宣称的页数大于物理页数就拒绝可恢复数据，也不能通过填零来容忍不可恢复的缺页。
- 新提交先截去旧的未发布尾部，再追加帧。非末帧 `db_pages_on_commit == 0`，末帧携带提交后页数。必须先 `wal.sync()` 才向 `WalState` 发布批次，读者不会读取未发布的帧。
- `WalState` 使用共享的 `WalIndex` 与 `SnapshotRegistry`。登记时原子捕获 read mark 和页数；登记后读根页出错则显式注销；已构建句柄由 RAII 注销。
- Checkpoint 只允许回写最小活跃 read mark 及之前的已提交帧：`safe_limit = readers.min_read_mark().unwrap_or(committed_frame)`。对每页取指定范围内最新帧，调整文件长度后同步主库，成功才推进回写水位。旧读者仍在时不截断 WAL。
- 无任何活跃读者且已回写全部提交帧后，Truncate 才能清除日志。主库已同步时，WAL 成功截断后先失效旧索引/缓存、推进代际，再同步 WAL 长度；最后同步失败也不能留下指向缺失字节的索引。重启若旧 durable WAL 重现，仍可按有效提交前缀回放。
- 模式切换和对外交接须没有活动写者，模式变化须没有其他活跃快照；Truncate 必须报告不 busy 且 log_frames 为零。离线交接还要求最终关闭所有 mini-sqlite 会话，不同时用官方 sqlite3 直接打开同一文件。

## 4. 验证与局限

```bash
cargo test --offline --locked --test crash_recovery
cargo test --offline --locked --test durability_matrix
cargo test --offline --locked --test v3_review wal_
cargo test --offline --locked --test wal_recovery_extended -- --nocapture
cargo test --offline --locked --test new_review
cargo test --offline --locked --test concurrency
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked --all-targets
```

第三轮补强：`durability_matrix.rs` 的 10 个测试包含 41 次独立故障边界执行（含无故障对照，Rollback Journal 24 次、WAL 提交 7 次、Checkpoint 10 次）及七个专项回归。断言事务原子性、已确认提交数据、读隔离、失败恢复后的封锁、失效快照注销与 WAL 索引不悬空。故障注入测试不是任意硬件断电的形式化证明；跨进程并发、生产级 SQLite 日志兼容、目录项持久化硬件验证、所有损坏输入的恢复策略仍属于明确局限。

第四轮补强：`wal_recovery_extended.rs` 七个新测试族，覆盖增长 Checkpoint 每个写位置、长度调整/sync 失败后不同主库持久字节前缀或孤立页面片段，逐字段破坏每个完整 WAL 帧及非空短头，已写入但未获确认的 WAL 追加的部分持久化边界，读取/大小查询错误，物理缺页未被已提交 WAL 覆盖的拒绝路径，以及重算有效 CRC 仍出现 Page 1 原始页数和提交标记冲突的拒绝路径。第三轮精确复现的两项 WAL P0 测试仍原样保留于 `tests/v3_review.rs`。该模型不能证明任意磁盘故障下的可恢复性；模糊损坏情形保留原文件并报错，不声称自动修复。

本轮独立运行：原始 WAL 审核 2/2，扩展测试 7/7（40 个持久字节前缀变体及 40 个页面片段变体通过），上一轮 durability_matrix 10/10、crash_recovery 4/4。
