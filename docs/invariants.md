# 核心系统不变量清单（System Invariants）

1. **页号非零不变量（`PageId`）**：有效物理页号从 `1` 开始，由私有封装 `PageId(NonZeroU32)` 在类型层面保证；文件格式中表示空指针的 `0` 在解析边界立即转换为 `Option<PageId>::None`。
2. **Page 1 头部偏移不变量**：Page 1 的前 `100` 字节固定为数据库文件头，其 B-Tree 页头从字节偏移 `100` 开始；所有 `page_id >= 2` 的 B-Tree 页头从字节偏移 `0` 开始。
3. **干净共享缓存不变量**：`MainDbCache` 永远只存放已提交且可由持久 WAL 或主库恢复的干净页面镜像（Checkpoint 可在主库 sync 之前缓存已提交 WAL 页）；任何未提交修改只存在于 `WriteTransaction::dirty_pages` 中，绝不因 LRU 淘汰提前污染主数据库文件。
4. **Table B+Tree vs Index B-Tree 存键不变量**：
   - Table B+Tree（`0x0D`/`0x05`）：100% 业务记录位于叶节点 `0x0D`，内部节点 `0x05` 仅存 `(left_child, separator_rowid)`。
   - Index B-Tree（`0x0A`/`0x02`）：内部节点 `0x02` 存储完整索引记录且**不在任何子节点重复出现**；任何全扫描与范围扫描必须执行中序遍历（左子树 → 当前内部键 → 右邻子树）。
5. **溢出阈值与链表有界不变量**：在 4096B 页且 0 保留字节下，Table Leaf 本地 Payload 上限为 `4061B`，Index Leaf/Interior 上限为 `1002B`；遍历任何 Overflow 或 Freelist 链表时访问页数严格不超过数据库总页数且无重复页号。
6. **语句级原子性不变量（`ABORT`）**：单条多行 DML 语句中途报错时，`StatementGuard` 必须将事务写集、页分配水位与内存元数据精确回退至该语句执行前的 `Savepoint`，同时保留同一事务内前序已成功语句的修改。
7. **WAL 快照隔离与安全 Checkpoint 不变量**：
   - 开启 `ReadTransaction` 时原子捕获 `read_mark = committed_frame` 并登记入 `WalState::readers`。
   - Checkpoint 仅允许将 `frame_no <= readers.min_read_mark().unwrap_or(committed_frame)` 的已提交帧回写主数据库文件，确保任何活跃读事务回退读取主库时绝不会读到 `> read_mark` 的未来版本。

   - `WalState` 的多版本索引与活跃读者分别由 `WalIndex`、`SnapshotRegistry` 实现，不再保存第二份平行索引。根页读失败后必须注销已登记快照；正常句柄由 Drop 注销。
8. **独立会话与数据库单写者租约**：各 Connection 管理自身事务槽位；升级写事务先检查已提交版本并获取数据库级租约，直到句柄销毁释放。纯读 COMMIT 不生成日志帧。Rollback Journal 提交在共同门闩下检查除自身外无读者；禁止覆盖旧快照。
9. **持久化发布顺序**：WAL 帧在 sync 成功后方可发布提交水位；追加前去除未发布尾部。Checkpoint 主库 sync 成功方可推进回写水位，无读者且所有帧回写后才能截断。截断成功后，即使日志 sync 失败，也不能留有指向缺失文件区域的索引。
10. **故障封锁不变量**：Rollback Journal 提交失败后，在线恢复若仍失败则禁止新读快照、写入、切换日志模式、Checkpoint 与离线交接，直到重开恢复。一个未确认提交可能在重启后得到完整旧状态或完整新状态，不能得到两者混合。
11. **对外交接不变量**：没有活动读写者，Truncate 返回 `busy == false && log_frames == 0`，最终关闭所有 mini-sqlite 连接后再由官方 SQLite 打开。自有 WAL 与 journal 文件格式不是 SQLite 官方日志格式。
