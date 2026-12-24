# 事务持久化与崩溃恢复规范（Durability Specification）

## 1. `Storage` 抽象与操作系统缓存边界

- `write_at(offset, buf)`、`set_len(len)` 表示文件字节与长度的变化，不等于持久化确认。
- `sync()` 对应 `File::sync_all()`。成功返回之前，不承诺所有修改已经落盘；失败时，实际介质可能已持久化部分甚至全部修改。
- `FaultInjectionStorage` 显式维护 `volatile` 与 `durable` 两份镜像。成功 sync 工作于前者并复制到后者；模拟断电抛弃未同步变化。也支持指定字节范围的撕裂写，以及第 N 次 read/write/len/sync/set_len 调用失败。模型不代表真实磁盘的全部失效方式。

## 2. 连接级事务与 Rollback Journal 提交协议

- `Database::connect()` 创建独立的 `Connection`，每个会话持有自身的 `ActiveTxHandle`。多个 `Database::clone()` 仍代表同一默认会话。
- SQL 写事务首次 DML 升级时在数据库级门闩内复查 RecoveryRequired，若其他写者持租约则 DatabaseLocked，若基线版本过时则 BusySnapshot；成功取得租约直至句柄销毁释放。BEGIN 在同一读者登记临界区捕获读水位、页数及 `WalState::committed_version`；`ActiveTxHandle::base_version` 来自该快照。必须在持写者门闩时比较此版本与当前 WalEngine 版本，而不能先单独采样再获取快照。真正过时的快照需结束会话、重新 BEGIN。纯读事务结束不产生写入。显式事务中的一条 DML 语句由 `StatementGuard` 保护。
- Rollback Journal 在持有单写者租约与 `WalEngine::lock_main_db_for_commit()` 的情况下原地写主库。当存在其他读者时拒绝提交，返回 `DatabaseLocked`，避免原地覆盖读快照。新读者不能穿越此提交门闩。当前实现失败的显式 COMMIT 结束该会话事务；重试需重新 BEGIN。

提交顺序（实现见 `src/transaction/journal.rs`）：

1. 记录原始主库页数。记录既有页首次修改前的 4096 字节镜像于内存写事务 `original_pages`。
2. 先确认 `-mini-journal` 已为空，禁止覆盖已有日志。写全零 24 字节占位头及每笔 `(page_id, crc32, original_page)` 记录。
3. `journal.sync()`，确保备份页落盘。
4. 写有效 `MSJRN001` 头，含记录数、原始页数、头 CRC32。
5. 再次 `journal.sync()`，使 journal 成为可恢复的 Hot Journal。
6. 写回修改页，按新页数设置主文件长度。
7. `main_db.sync()`，确保新主库持久化。
8. 清零日志头、将 journal 截断至零，最后一次 `journal.sync()`；成功后才确认提交。以上共有四次 sync，不是三次。
9. 发布主库缓存；在 `lock_main_db_for_commit` 仍被持有时由 `publish_main_db_commit` 在状态写锁内同步逻辑页数并递增 `committed_version`。若失败后的在线恢复成功，仅同步基线页数，不递增已提交版本。文件存储在打开主库与侧车文件后、恢复与首笔提交前同步父目录并传播错误；提交过程中不删除日志文件名。
10. 恢复有效 Hot Journal：精确校验体长、所有记录 CRC32、有效唯一页号及物理缺页的备份覆盖，再写回原始镜像与原始主库长度、sync 主库、最后清零、截断及 sync journal。有效 HOT 头而记录残缺、损坏，或完整非零头有歧义时，返回 Corrupt 并保留主库与日志。
11. 提交报错时清理缓存。日志失效阶段之前的失败可尝试完整在线恢复；失效步骤（写零头、截断或 sync）失败、已有非空日志或在线恢复失败，均进入 `RecoveryRequired`，禁止新读快照、会话读写、模式切换、Checkpoint 和交接，直到重开恢复。恢复成功也返回原提交错误。最终提交屏障报错时，重启后可能得到完整旧状态或完整新状态，而非混合状态；调用方应重开核验结果，勿盲目重复非幂等操作。

在新打开时，不论当前 journal 易失长度是否为零，都要成功 sync 日志的清理结果后才能构造 Ready 句柄。合法协议切换必须取得数据库写者门闩，检查 RecoveryRequired、活跃读者、持久空 rollback journal 与 WAL Truncate 状态；若同时存在非空自有 Journal/WAL，历史顺序未知，打开立即报 Corrupt，两个日志都保持不变。普通短初始 journal 头恢复仍支持历史小于 24 字节的撕裂头测试；若外部介质损坏将一个 HOT 日志截至不完整头部，现有格式无法区分。这是存储故障模型明确边界，而非通用损坏修复承诺。

## 3. WAL 帧与安全 Checkpoint 协议

- 教学日志 `-mini-wal` 使用自有格式 `MSWAL001`，不兼容 SQLite 官方 WAL。32 字节文件头由 8 字节 magic、8 字节 generation、4 字节 page size、两个 4 字节 salt 和 4 字节头 CRC32 组成。每帧为 24 字节头加 4096 字节页；头中含 page id、提交后总页数、两个 salt、4 字节累积 CRC32 与保留区域。
- 数据库打开前持有三存储 StorageLease，先拒绝同时非空的两个私有日志，确保持久 rollback 日志清理，再通过 WalEngine::open_leased 调用唯一恢复路径 recover_wal_into_state；低层 WalEngine::open 自行租用主库和 WAL，直到最后一个有效提交边界。任何 read_at I/O 错误直接返回，不能把暂时读失败当作无效尾部截断。已恢复提交帧必须继续采用 WAL 模式，避免新事务绕过尚未回写的日志。
- 非空短 WAL 头、完整坏头、任一完整帧的 header/salt/CRC/保留位/提交页号异常，全部返回 `Error::Corrupt` 并保留原日志字节（包括最后一整帧）。仅验证通过但没有提交标记的完整尾帧、合法前缀后的不足一整帧字节允许截断。首次 WAL 头写入中断与旧历史被外部截断不可区分，采取保守失败策略；同样无法检测恰好截断到有效提交边界的外部破坏。
- 清理 rollback journal 后先扫描 WAL，再决定验证独立物理主库还是合并视图。无已提交 WAL 时，头内页数非零且 version_valid_for 等于 change_counter 才可信；无效页数按完整物理文件推导，mark==0 的快照头也须保留此逻辑页数（见 v7_page_count）。若已有提交帧，物理主库可能因未完成 Checkpoint 而长度不足或末页不完整；需要验证每个缺失/不完整逻辑页都有已提交 WAL 版本，解析合并视图中的 Page 1 并核对逻辑页数，再加载 schema。不能仅因主库文件头宣称的页数大于物理页数就拒绝可恢复数据，也不能通过填零来容忍不可恢复的缺页。
- 新提交先完整预检所有已确认提交帧，再截去旧的未发布尾部并追加帧。预检失败保留现有日志，禁止将新的确认事务添加到无法重启恢复的损坏历史上。非末帧 `db_pages_on_commit == 0`，末帧携带提交后页数。必须先 `wal.sync()` 才向 `WalState` 发布批次，在同一状态写锁内更新帧索引、已提交帧号、逻辑页数和 `committed_version`；读者不会读取未发布的帧，也不能为已提交的新快照捕获旧版本号。
- `WalState` 使用共享的 `WalIndex` 与 `SnapshotRegistry`。登记时在同一状态临界区原子捕获 read mark、页数及进程内提交版本；登记后读根页出错则显式注销；已构建句柄由 RAII 注销，并保留三存储租约至最后快照释放；提交和 Checkpoint 在共同门闩下重新校验 StorageLease，交接重新核对文件身份。
- 恢复和提交发布均在 FrameEntry 中保留已验证的完整帧头和前一累计 CRC。每次实际 WAL 读取（含热缓存）验证精确 WAL 头与完整帧字节、重算 payload 累计校验值，再复用完全相等的版本 Arc。不可将缓存命中、冷启动验证完成、自洽的当前磁盘 CRC 当作可靠身份。CRC32 是非加密校验，不能防御有意制造碰撞或整个自洽日志被外部重写。
- Checkpoint 先在单写者门闩内完整预检全部已确认帧（包括被更新覆盖、此前已 Passive 回写的帧），并缓存本次真正需要回写的已验证页镜像。任一验证读/metadata/CRC 错误均保留 WAL、不改主库或回写水位，也不得执行 Truncate。成功预检后直接写这些已验证缓冲区，不进行第二次未经校验的读取。该保守校验有 O(F) 历史帧读取与排序开销（F 为当前代际提交帧数）。
- Checkpoint 只允许回写最小活跃 read mark 及之前的已提交帧：`safe_limit = readers.min_read_mark().unwrap_or(committed_frame)`。对每页取指定范围内最新帧，调整文件长度后同步主库，成功才推进回写水位。旧读者仍在时不截断 WAL。
- 无任何活跃读者且已回写全部提交帧后，Truncate 才能清除日志。Checkpoint 与日志模式变化均不属于新逻辑提交，不能重置或递增 `committed_version`；它是单个打开实例的版本号，不是持久化格式字段。主库已同步时，WAL 成功截断后先失效旧索引/缓存、推进代际，再同步 WAL 长度；最后同步失败也不能留下指向缺失字节的索引。重启若旧 durable WAL 重现，仍可按有效提交前缀回放。当前进程中由 WAL 切换到 Rollback Journal 时仍须成功同步空 WAL 的长度，即使上一次截断同步失败已令内存 committed_frame 为零，禁止旧 WAL 在重启时覆盖后来已确认的原地提交。
- 模式切换和对外交接须没有活动写者，模式变化须没有其他活跃快照；Truncate 必须报告不 busy 且 log_frames 为零。离线交接还要求最终关闭所有 mini-sqlite 会话，不同时用官方 sqlite3 直接打开同一文件。

## 4. 验证与局限

```bash
cargo test --offline --locked --test crash_recovery
cargo test --offline --locked --test durability_matrix
cargo test --offline --locked --test v4_review journal_
cargo test --offline --locked --test journal_recovery_extended
cargo test --offline --locked --test v3_review wal_
cargo test --offline --locked --test wal_recovery_extended -- --nocapture
cargo test --offline --locked --test wal_live_integrity
cargo test --offline --locked --test new_review
cargo test --offline --locked --test concurrency
cargo test --offline --locked --test v9_snapshot
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked --all-targets
```

第三轮补强：`durability_matrix.rs` 的 10 个测试包含 41 次独立故障边界执行（含无故障对照，Rollback Journal 24 次、WAL 提交 7 次、Checkpoint 10 次）及七个专项回归。断言事务原子性、已确认提交数据、读隔离、失败恢复后的封锁、失效快照注销与 WAL 索引不悬空。故障注入测试不是任意硬件断电的形式化证明；跨进程并发、生产级 SQLite 日志兼容、目录项持久化硬件验证、所有损坏输入的恢复策略仍属于明确局限。

第四轮补强：`wal_recovery_extended.rs` 七个新测试族，覆盖增长 Checkpoint 每个写位置、长度调整/sync 失败后不同主库持久字节前缀或孤立页面片段，逐字段破坏每个完整 WAL 帧及非空短头，已写入但未获确认的 WAL 追加的部分持久化边界，读取/大小查询错误，物理缺页未被已提交 WAL 覆盖的拒绝路径，以及重算有效 CRC 仍出现 Page 1 原始页数和提交标记冲突的拒绝路径。第三轮精确复现的两项 WAL P0 测试仍原样保留于 `tests/v3_review.rs`。该模型不能证明任意磁盘故障下的可恢复性；模糊损坏情形保留原文件并报错，不声称自动修复。

本轮独立运行：原始 WAL 审核 2/2，扩展测试 7/7（40 个持久字节前缀变体及 40 个页面片段变体通过），上一轮 durability_matrix 10/10、crash_recovery 4/4。

第五轮补强：`wal_live_integrity.rs` 6 个测试族，26 个冷/暖缓存现场 WAL 头、帧头、保留区与 payload 破坏变体成功拒绝；进一步检查重算有效 CRC 后的不同帧身份、被覆盖及已经 Passive 回写的帧、五处预检读错误均未产生任何主库部分写入、缓存旧快照，以及连续两次 WAL 截断同步失败后的 mode-switch 重试和持久化语义。`v4_review::checkpoint_must_not_publish_corruption_after_recovery_scan` 反例已通过。上述保护依赖实际设备正确反馈字节与同步结果，无法仅凭用户态 CRC32 保证任意恶意设备行为。

第五轮 rollback journal 补强：原始 `v4_review` 两项 journal 用例与六项 `journal_recovery_extended.rs` 扩展均通过。扩展覆盖最终三种失效错误 × 重开/断电模式（6 序列）、连续清理 sync 失败、有效 HOT 体残缺及内容损坏、读取/长度查询/重放失败多次重试、两种私有日志同时非空（6 组合）；并验证新 ACK WAL 事务不会被旧 HOT 日志撤销。旧版四项 crash_recovery 与十项 durability_matrix 原样通过。

## v5 重开与重新断电

`recover_wal_into_state` 遇到空 WAL 时调用 `sync()`。上一次截断可能只改变了缓存中的长度。若省略同步，回滚日志模式确认的新值会在断电后再次被旧 WAL 遮盖。若合法 WAL 仅含头或没有完整提交的追加，清空并同步后才能进入下一次写事务。完整坏帧、短头、读错误和启动时同时非空的两种日志仍按原规则拒绝恢复。

`tests/v5_boundaries.rs` 枚举三轮共八条路径。在失败的 WAL 交接与重开之间选择是否断电，回滚日志提交后再次断电，逐次核对已确认值。另有一次专门让重开时的空 WAL 同步失败，要求拒绝打开，直到屏障成功。测试使用内存注入模型，不能覆盖所有真实介质或文件系统故障。

## v6 完整 WAL 的重开持久化屏障

WAL 恢复先在独立临时 `WalState` 中扫描、核对累计 CRC 和提交边界，必要时裁去未提交尾部；即使所有帧完整且校验正确，仍必须成功同步 WAL，才能发布恢复索引。原因是上一次 WAL sync 失败后完整提交可能只存在于页缓存。如果直接允许 Checkpoint 回写主库，再次掉电可能导致跨表事务部分生效。屏障失败保留可恢复日志并返回错误，不允许发布临时索引。

主库、私有 Journal 和 WAL 独立持有非阻塞排他文件锁。自定义 Storage 使用进程内租约拒绝已被占用的底层身份；快照同样持有租约，包装器需转发真实底层 Storage ID。这是为防止同一文件同时充当主库与日志，而不是与官方 SQLite 的并发锁协议兼容。

原始反例见 `tests/v6_recovery.rs`；扩展故障、文件身份及锁测试见 `tests/v6_storage_edges.rs`。在内存故障模型中验证完整 WAL 恢复、后续 Checkpoint 写入故障和再次断电。遇到无法判定是否安全重放的损坏仍拒绝打开并保留现场；不代表任意真实设备故障都能恢复。

## 第九版（第十轮）快照版本发布边界修订

旧实现单独采样数据库原子版本再取得读快照，WAL 与 Rollback Journal 均可能在 BEGIN 与 COMMIT 交错时产生已经看到新值却携带旧版本号的快照，错误拒绝写升级。现将提交版本放在 `WalState` 中，借助既有 `write_lock` 与状态写锁把数据、页数、提交版本的发布和读者登记对齐。不改变写者租约的获得顺序，仍须复查 RecoveryRequired；旧快照的 BusySnapshot 仍为正常保护。`tests/v9_snapshot.rs` 的两种门控竞争回归及控制组全部通过；另 2400 次未经延时注入的交错试验未观察到修订前 65 次出现的错误拒绝。故障注入和交错测试仍不能覆盖所有可能调度。
