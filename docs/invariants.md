# 核心系统不变量清单（System Invariants）

1. **页号非零不变量（`PageId`）**：有效物理页号从 `1` 开始，由私有封装 `PageId(NonZeroU32)` 在类型层面保证；文件格式中表示空指针的 `0` 在解析边界立即转换为 `Option<PageId>::None`。
2. **Page 1 头部偏移不变量**：Page 1 的前 `100` 字节固定为数据库文件头，其 B-Tree 页头从字节偏移 `100` 开始；所有 `page_id >= 2` 的 B-Tree 页头从字节偏移 `0` 开始。
3. **干净共享缓存不变量**：`MainDbCache` 永远只存放已提交并同步至主库文件的干净页面镜像；任何未提交修改只存在于 `WriteTransaction::dirty_pages` 中，绝不因 LRU 淘汰提前污染主数据库文件。
4. **Table B+Tree vs Index B-Tree 存键不变量**：
   - Table B+Tree（`0x0D`/`0x05`）：100% 业务记录位于叶节点 `0x0D`，内部节点 `0x05` 仅存 `(left_child, separator_rowid)`。
   - Index B-Tree（`0x0A`/`0x02`）：内部节点 `0x02` 存储完整索引记录且**不在任何子节点重复出现**；任何全扫描与范围扫描必须执行中序遍历（左子树 → 当前内部键 → 右邻子树）。
5. **溢出阈值与链表有界不变量**：在 4096B 页且 0 保留字节下，Table Leaf 本地 Payload 上限为 `4061B`，Index Leaf/Interior 上限为 `1002B`；遍历任何 Overflow 或 Freelist 链表时访问页数严格不超过数据库总页数且无重复页号。
6. **语句级原子性不变量（`ABORT`）**：单条多行 DML 语句中途报错时，`StatementGuard` 必须将事务写集、页分配水位与内存元数据精确回退至该语句执行前的 `Savepoint`，同时保留同一事务内前序已成功语句的修改。
7. **WAL 快照隔离与安全 Checkpoint 不变量**：
   - 开启 `ReadTransaction` 时原子捕获 `read_mark = committed_frame` 并登记入 `WalState::readers`。
   - Checkpoint 仅允许将 `frame_no <= min(readers.values()).unwrap_or(committed_frame)` 的已提交帧回写主数据库文件，确保任何活跃读事务回退读取主库时绝不会读到 `> read_mark` 的未来版本。
