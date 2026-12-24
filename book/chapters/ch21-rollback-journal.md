# 第 21 章：Rollback Journal 11 步持久化协议与断电崩溃恢复

> **运行版本**　章末独立实验使用 `ch21`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

> **本章目标**：上一章我们用 `WriteTransaction` 和 `StatementGuard` 守住了内存中的语句级原子性。但只要进程调用 `write_at` 往磁盘写主 `.db` 文件，真正的魔鬼就登场了——**断电、内核崩溃、磁盘 I/O 报错、以及重放恢复途中的二次断电（Double Crash）**。本章将彻底厘清 OS Page Cache 与 `fsync` 的物理鸿沟，完整拆解 SQLite 经典的 **11 步 Rollback Journal 持久化协议**、二进制 `MSJRN001` 格式与幂等恢复算法，并用 `FaultInjectionStorage` 复盘一个曾导致多表半提交泄漏的真实 **P0-3 级事故**。

---

## 21.1 真实世界的磁盘：OS Page Cache vs `fsync` 与撕裂写

初学者最容易犯的持久化误区是：“只要 `file.write_all(&page_bytes)?` 返回了 `Ok(())`，数据就安全落盘了！”

错！在 Linux / macOS / Windows 上，`write()` 或 `pwrite()` 返回 `Ok(())` **仅仅意味着字节从用户态拷贝进了操作系统的页缓存（OS Page Cache）**。在后台刷盘线程把这些脏页真正送进 SSD 闪存颗粒之前，随时可能发生三件灾难性的事情：

1. **脏页全部蒸发**：突然拔掉电源，OS Page Cache 里的所有修改瞬间灰飞烟灭；
2. **乱序落盘（Reordering）**：即使你先 `write(Page 1)` 再 `write(Page 2)`，磁盘调度器为了合并磁道/闪存块，完全可能把 `Page 2` 先落盘、而 `Page 1` 留在内存里丢失！
3. **撕裂写（Torn Write）**：我们的数据库页是 4096 字节，而底层物理扇区可能是 512 字节。如果写入第 3 个扇区时断电，磁盘上就会留下一张**前半页是新数据、后半页是旧数据**的残废页面！

要驯服这三头猛兽，操作系统只给了我们一件武器：**`fsync()`（Rust 中为 `File::sync_all()`）**。`fsync` 是一道**持久化屏障（Durability Barrier）**：只有当 `sync_all()` 返回 `Ok(())` 时，内核才保证此前对该文件描述符的所有写入已经抵达非易失性介质（并且新建或删除文件后，还需要对其**父目录**执行 `sync_parent_dir`，否则目录项本身可能丢失）。

### 用 `FaultInjectionStorage` 精确模拟物理硬件

为了能在单元测试里 100% 确定性地复现断电、撕裂写和二次崩溃，我们在 `src/storage/io.rs` 中把 `Storage` 抽象成明确区分 `write_at`（易失页缓存）与 `sync`（持久化屏障）的 trait，并打造了 `FaultInjectionStorage`：

```rust
// src/storage/io.rs（结构及主要故障注入方法节选）
#[derive(Default)]
struct FaultInner {
    volatile: Vec<u8>,
    durable: Vec<u8>,
    write_count: usize,
    sync_count: usize,
    read_count: usize,
    len_count: usize,
    set_len_count: usize,
    fail_on_write: Option<usize>,
    fail_on_sync: Option<usize>,
    fail_on_read: Option<usize>,
    fail_on_len: Option<usize>,
    fail_on_set_len: Option<usize>,
}

// FaultInjectionStorage 的固有方法节选
pub fn simulate_power_loss(&self) {
    let mut g = self.inner.lock();
    g.volatile = g.durable.clone();
    g.fail_on_write = None;
    g.fail_on_sync = None;
    g.fail_on_read = None;
    g.fail_on_len = None;
    g.fail_on_set_len = None;
}

pub fn simulate_torn_write_and_power_loss(&self, offset: usize, persisted_bytes: usize) {
    let mut g = self.inner.lock();
    let end = (offset + persisted_bytes).min(g.volatile.len());
    if end > offset {
        if g.durable.len() < end {
            g.durable.resize(end, 0);
        }
        let src = g.volatile[offset..end].to_vec();
        g.durable[offset..end].copy_from_slice(&src);
    }
    g.volatile = g.durable.clone();
    g.fail_on_write = None;
    g.fail_on_sync = None;
    g.fail_on_read = None;
    g.fail_on_len = None;
    g.fail_on_set_len = None;
}

pub fn set_fail_on_read(&self, nth: Option<usize>) {
    let mut g = self.inner.lock();
    g.read_count = 0;
    g.fail_on_read = nth;
}

pub fn set_fail_on_len(&self, nth: Option<usize>) {
    let mut g = self.inner.lock();
    g.len_count = 0;
    g.fail_on_len = nth;
}

pub fn set_fail_on_set_len(&self, nth: Option<usize>) {
    let mut g = self.inner.lock();
    g.set_len_count = 0;
    g.fail_on_set_len = nth;
}
```

看看它的美妙之处：
- `write_at()` 和 `set_len()` 只改 `volatile`（模拟 OS Page Cache）；
- `sync()` 才把 `volatile` 复制到 `durable`（模拟 `fsync` 落盘）；
- `simulate_power_loss()` 把 `volatile` 瞬间覆写回 `durable`——所有未 `sync` 的写入立刻蒸发！
- `set_fail_on_write(Some(n))` 、`set_fail_on_sync(Some(n))`、`set_fail_on_read(Some(n))`、`set_fail_on_len(Some(n))`、`set_fail_on_set_len(Some(n))` 可以在精确的第 `n` 次磁盘写、刷盘、读、长度查询或长度调整时注入 `io::Error`，精准打击协议中的任意一步！

---

## 21.2 Rollback Journal 11 步持久化协议全解析

如果一笔转账事务需要同时修改 3 个页（Page 1 头页、Page 2 账户 A、Page 3 账户 B），怎样才能保证无论在**任何微秒**拔掉电源，重启后数据库要么是完整的旧状态、要么是完整的新状态，绝不出现“扣了 A 却没加给 B”的半成品？

答案就是 **Copy-Before-Write（写前备份）**：**在把任何脏页覆写进主 `.db` 之前，先把这些既有页的原始 4096B 镜像完整备份到独立的回滚日志文件（`<db>-mini-journal`）并刷盘！**

[[DIAGRAM:journal_11_steps]]

上图的 11 步经典协议在 `mini-sqlite` 中被精确映射为 `commit_with_rollback_journal` 的 7 个物理动作与 4 道 `sync` 屏障：

| 协议阶段 | 核心动作 | 此时断电重启后的恢复结果 |
| :---: | :--- | :--- |
| **Step 1-3** | 在内存 `WriteTransaction` 中收集所有既有页的首次修改前镜像 `original_pages` | 主 `.db` 与日志均未动 → **完整旧状态** |
| **Step 4 (实现 Step 1)** | 截断 `<db>-mini-journal`，在偏移 `0` 写入 24 字节全零占位头，依次写入每条 `(page_id, crc32, 4096B orig)` 记录 | 日志头全零（非 Hot）→ 恢复器忽略日志并清零 → **完整旧状态** |
| **Step 5 (实现 Step 2)** | **第 1 道屏障：`journal.sync()`**（确保全部原始备份记录落盘） | 日志头仍全零 → 忽略日志 → **完整旧状态** |
| **Step 6 (实现 Step 3)** | 在偏移 `0` 写入正式的 24 字节 `MSJRN001` 魔数头（含 `page_count`、`orig_db_pages`、头部 CRC32） | 若仅留下旧版测试支持的短初始头，可清理；完整非零坏头不能证明未曾热，报错保留日志 |
| **Step 7 (实现 Step 4)** | **第 2 道屏障：`journal.sync()`** —— **跨过 Hot-Journal 点！** | 从此刻起日志“变热”！重启后校验通过 → 重放全部原页 → **完整旧状态** |
| **Step 8-9 (实现 Step 5)** | 将所有 `dirty_pages` 写入主 `.db`，并按 `new_db_pages * 4096` 调整主文件长度 | 主 `.db` 处于撕裂半写状态，但 Hot Journal 完好 → 重启后重放原页并截断回 `orig_db_pages` → **完整旧状态** |
| **Step 10 (实现 Step 6)** | **第 3 道屏障：`main_db.sync()`** —— **主库新状态已完全持久化！** | 此时若在清日志前断电，Hot Journal 仍在 → 重启后仍安全回滚至旧状态（提交尚未返回 `Ok` 给用户，回滚完全合法！） |
| **Step 11 (实现 Step 7)** | 清零日志头、截断日志为 0 字节 + 第 4 道屏障 `journal.sync()`；侧车文件名已在文件打开时持久化 | 日志失效 → **正式跨过 Commit Point，永久保持完整新状态！** |

> **💡 SQLite 内核揭秘：为什么必须有“两步写头 + 两次 `journal.sync()`”？**
> 很多初学者会问：“能不能把魔数头和所有原始页一次性写进日志，只调一次 `journal.sync()`？”
> **绝对不行！** 因为前文说过磁盘会**乱序落盘**：如果只 `sync` 一次，磁盘可能把偏移 `0` 的合法 `MSJRN001` 头部先落盘，而后面的某张原始页还没写完就断电了。更隐蔽的是，如果没有单独校验每条记录的 CRC32，恢复器会把一堆全零垃圾覆盖进完好的主 `.db`！先写全零占位头 + 原始页 → `sync()` → 再写有效魔数头 → `sync()`，在约定的同步模型下保证有效头发布前备份已经落盘。若介质损坏导致记录缺失，恢复器仍须拒绝重放。

### 为什么使用 `-mini-journal` 而不是官方 `-journal`？

在 `src/database.rs` 和 `src/storage/io.rs` 中，你注意到我们的侧车文件叫 `<db>-mini-journal`（以及下一章的 `<db>-mini-wal`），同时 `FileStorage::open_main_db` 在打开主 `.db` 时会主动检测并拒绝存在官方 `-journal`/`-wal`/`-shm` 的数据库，并立即获取 OS 级非阻塞排他建议锁（`flock(LOCK_EX | LOCK_NB)`）：

```rust
// src/storage/io.rs：FileStorage 的方法节选；use 与 impl 外壳见源码。
pub fn open_main_db(path: impl AsRef<Path>) -> Result<Self> {
    let path = path.as_ref();
    Self::reject_external_sqlite_sidecars(path)?;
    // Resolve an existing main-file alias, but never create the target of
    // a dangling link. Only the canonical name owns recovery logs.
    let canonical = match path.symlink_metadata() {
        Ok(_) => path.canonicalize()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(e.into()),
    };
    Self::reject_external_sqlite_sidecars(&canonical)?;
    let storage = Self::open_locked(&canonical, true)?;
    let requested = path.metadata()?;
    let locked = storage.file.metadata()?;
    if (requested.dev(), requested.ino()) != (locked.dev(), locked.ino()) {
        return Err(Error::DatabaseLocked);
    }
    Ok(storage)
}

pub fn open_sidecar(path: impl AsRef<Path>) -> Result<Self> {
    Self::open_locked(path.as_ref(), true)
}

pub(crate) fn existing_sidecar(path: &Path) -> Result<Option<Self>> {
    match Self::open_locked(path, false) {
        Ok(storage) => Ok(Some(storage)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn open_locked(path: &Path, create: bool) -> Result<Self> {
    // Never follow a substituted final component. O_NONBLOCK prevents
    // a special file from stalling open before we can inspect the fd.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::UnsupportedFeature(
            "storage requires a regular file".into(),
        ));
    }
    // SAFETY: file owns this descriptor throughout the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(Error::DatabaseLocked);
        }
        return Err(err.into());
    }
    let storage = Self {
        file,
        path: path.canonicalize()?,
    };
    storage.verify_identity()?;
    Ok(storage)
}

fn reject_external_sqlite_sidecars(db_path: &Path) -> Result<()> {
    let base = db_path.as_os_str();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut candidate = base.to_os_string();
        candidate.push(suffix);
        let sidecar = PathBuf::from(candidate);
        if sidecar.exists() {
            return Err(Error::ExternalJournalPresent(sidecar.display().to_string()));
        }
    }
    Ok(())
}

// impl Storage for FileStorage 中的身份校验
fn verify_identity(&self) -> Result<()> {
    let locked = self.file.metadata()?;
    let named = self.path.symlink_metadata()?;
    if !named.is_file() || (locked.dev(), locked.ino()) != (named.dev(), named.ino()) {
        return Err(Error::DatabaseLocked);
    }
    if locked.nlink() != 1 {
        return Err(Error::UnsupportedFeature(
            "multiple hard links would permit independent recovery logs".into(),
        ));
    }
    Ok(())
}
```

数据库入口会先解析主库实际文件名，打开已存在的两套私有侧车，再打开主库并复核路径身份，缺失的侧车随后创建。三者各自持有非阻塞 flock，拒绝侧车符号链接及任何非普通文件、多硬链接或路径与锁定 inode 不一致的对象。存储租约同时覆盖主库、journal 与 WAL；每次持久化入口复核锁住的对象（第 23 章）。目录结构必须稳定；这些检查不是对任意目录并发替换或官方 SQLite 并发访问的承诺。通过 `v6_storage_edges` 与 `v6_independent_storage` 测试检查文件身份和快照所有权。

在文件模式打开主库和侧车文件后、开始任何事务或恢复前，必须调用并检查 `sync_parent_dir` 持久化父目录项，防止断电后新创建的日志文件在目录树中“消失”：

```rust
// src/storage/io.rs
pub fn sync_parent_dir(file_path: &Path) -> Result<()> {
    if let Some(parent) = file_path.parent() {
        let dir_path = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let dir = File::open(dir_path)?;
        dir.sync_all()?;
    }
    Ok(())
}
```

独立扩展名避免把私有 `MSJRN001` 日志误当作官方日志。也正因为官方 sqlite3 不会回放它，不能在内部日志未完成清理时直接交接。成功执行显式 `close_for_handoff()`（或成功准备并关闭所有 mini-sqlite 句柄）后，主库才供官方 SQLite 离线访问。普通文件句柄析构仅尽力交接，不提供强确认。

---

## 21.3 二进制格式与 `commit_with_rollback_journal` 源码精读

在 `src/transaction/journal.rs` 中，`-mini-journal` 的磁盘布局简洁到可以用两张表一眼看穿：

**1. 24 字节文件头（Offset `0..24`）**

| 偏移 | 长度 | 字段 | 说明 |
| :---: | :---: | :--- | :--- |
| `0..8` | 8B | `JOURNAL_MAGIC` | 固定 ASCII `b"MSJRN001"`（全零表示非 Hot） |
| `8..12` | 4B | `page_count` | 大端 `u32`，本次备份的原始页记录数 |
| `12..16` | 4B | `orig_db_pages` | 大端 `u32`，事务开始前主 `.db` 的总页数（用于回滚截断） |
| `16..20` | 4B | `header_crc32` | 对前 16 字节 `h[0..16]` 计算的 CRC32 |
| `20..24` | 4B | `reserved` | 保留清零 |

**2. 4104 字节单页记录（每条紧接排列，共 `page_count` 条）**

| 偏移 | 长度 | 字段 | 说明 |
| :---: | :---: | :--- | :--- |
| `0..4` | 4B | `page_id` | 大端 `u32`，1-based 页号 |
| `4..8` | 4B | `record_crc32` | 对 `page_id.to_be_bytes() \|\| page_bytes` 计算的 CRC32 |
| `8..4104` | 4096B | `orig_page` | 事务修改前该页的原始 4096 字节镜像 |

现在直接对照阅读 `src/transaction/journal.rs` 的真实实现：

```rust
// src/transaction/journal.rs
pub const JOURNAL_MAGIC: &[u8; 8] = b"MSJRN001";
pub const JOURNAL_HEADER_SIZE: usize = 24;
/// Each record = `page_id: u32 BE` + `crc32: u32 BE` + `4096B original page`.
pub const JOURNAL_RECORD_SIZE: usize = 8 + PAGE_SIZE;

pub fn commit_with_rollback_journal(
    main_db: &dyn Storage,
    journal: &dyn Storage,
    orig_db_pages: u32,
    original_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    new_db_pages: u32,
) -> Result<()> {
    commit_with_rollback_journal_staged(
        main_db,
        journal,
        orig_db_pages,
        original_pages,
        dirty_pages,
        new_db_pages,
    )
    .map_err(RollbackCommitFailure::into_error)
}

/// Distinguish failures where a newly prepared journal can still be safely
/// recovered from failures where durable invalidation is not known.
#[derive(Debug)]
pub(crate) enum RollbackCommitFailure {
    BeforeInvalidation(Error),
    RequiresRecovery(Error),
}

impl RollbackCommitFailure {
    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::BeforeInvalidation(error) | Self::RequiresRecovery(error) => error,
        }
    }
}

impl From<Error> for RollbackCommitFailure {
    fn from(error: Error) -> Self {
        Self::BeforeInvalidation(error)
    }
}

pub(crate) fn commit_with_rollback_journal_staged(
    main_db: &dyn Storage,
    journal: &dyn Storage,
    orig_db_pages: u32,
    original_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    dirty_pages: &BTreeMap<PageId, Arc<PageBuf>>,
    new_db_pages: u32,
) -> std::result::Result<(), RollbackCommitFailure> {
    // Never overwrite previous recovery evidence. A Ready database should
    // have a durably empty journal from open/recovery or the previous commit.
    if journal
        .len()
        .map_err(RollbackCommitFailure::RequiresRecovery)?
        != 0
    {
        return Err(RollbackCommitFailure::RequiresRecovery(Error::Transaction(
            "rollback journal is not empty; recovery required before commit".into(),
        )));
    }
    // Step 1: Write placeholder zeroed header (not yet hot) + all original page records.
    journal.set_len(0)?;
    let zeros = [0u8; JOURNAL_HEADER_SIZE];
    journal.write_at(0, &zeros)?;

    let mut offset = JOURNAL_HEADER_SIZE as u64;
    let mut written_records = 0u32;
    for (&pid, orig_buf) in original_pages {
        if pid.get() > orig_db_pages {
            continue;
        }
        let mut rec = vec![0u8; JOURNAL_RECORD_SIZE];
        rec[0..4].copy_from_slice(&pid.get().to_be_bytes());
        let crc = crc32_page(pid, orig_buf);
        rec[4..8].copy_from_slice(&crc.to_be_bytes());
        rec[8..8 + PAGE_SIZE].copy_from_slice(orig_buf.as_ref());
        journal.write_at(offset, &rec)?;
        offset += JOURNAL_RECORD_SIZE as u64;
        written_records += 1;
    }

    // Step 2: Sync backup records BEFORE marking journal magic valid.
    journal.sync()?;

    // Step 3: Write valid magic header (makes journal "hot" and recoverable).
    let hdr = encode_journal_header(written_records, orig_db_pages);
    journal.write_at(0, &hdr)?;

    // Step 4: Sync valid header — from this moment onward, any crash restores `orig_db_pages`!
    journal.sync()?;

    // Step 5: Write dirty pages into main `.db` and adjust file length.
    for (&pid, page_buf) in dirty_pages {
        if pid.get() <= new_db_pages {
            main_db.write_at(pid.file_offset(PAGE_SIZE), page_buf.as_ref())?;
        }
    }
    main_db.set_len((new_db_pages as u64) * (PAGE_SIZE as u64))?;

    // Step 6: Sync main `.db` so new state is durable BEFORE invalidating journal.
    main_db.sync()?;

    // Step 7: Invalidate the journal only after the new main image is durable.
    // If any invalidation operation fails, volatile header/length can appear
    // clear while the old HOT journal is still durable. Do not run online
    // recovery on that ambiguous view or allow another transaction.
    invalidate_journal(journal).map_err(RollbackCommitFailure::RequiresRecovery)?;
    Ok(())
}

fn invalidate_journal(journal: &dyn Storage) -> Result<()> {
    journal.write_at(0, &[0u8; JOURNAL_HEADER_SIZE])?;
    journal.set_len(0)?;
    journal.sync()
}
```

请注意备份写入循环中的细节：`if pid.get() > orig_db_pages { continue; }`。如果本事务扩展了新页（例如原库只有 3 页，本事务新分配了 Page 4），Page 4 在事务前根本不存在，因此**不需要**写入原始页镜像；一旦回滚，只需 `main_db.set_len(orig_db_pages * 4096)` 直接截断回 3 页，Page 4 自然消失得无影无踪！

头部编解码与逐页 CRC32 校验函数同样精炼透明：

```rust
// src/transaction/journal.rs
fn encode_journal_header(page_count: u32, orig_db_pages: u32) -> [u8; JOURNAL_HEADER_SIZE] {
    let mut h = [0u8; JOURNAL_HEADER_SIZE];
    h[0..8].copy_from_slice(JOURNAL_MAGIC);
    h[8..12].copy_from_slice(&page_count.to_be_bytes());
    h[12..16].copy_from_slice(&orig_db_pages.to_be_bytes());
    let mut hasher = Hasher::new();
    hasher.update(&h[0..16]);
    h[16..20].copy_from_slice(&hasher.finalize().to_be_bytes());
    h[20..24].fill(0);
    h
}

fn decode_journal_header(h: &[u8; JOURNAL_HEADER_SIZE]) -> Option<(u32, u32)> {
    if &h[0..8] != JOURNAL_MAGIC || h[20..24] != [0; 4] {
        return None;
    }
    let stored_crc = u32::from_be_bytes([h[16], h[17], h[18], h[19]]);
    let mut hasher = Hasher::new();
    hasher.update(&h[0..16]);
    if hasher.finalize() != stored_crc {
        return None;
    }
    let page_count = u32::from_be_bytes([h[8], h[9], h[10], h[11]]);
    let orig_db_pages = u32::from_be_bytes([h[12], h[13], h[14], h[15]]);
    Some((page_count, orig_db_pages))
}

fn crc32_page(pid: PageId, page: &PageBuf) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(&pid.get().to_be_bytes());
    hasher.update(page);
    hasher.finalize()
}
```

注意 `crc32_page` 将 `pid.get().to_be_bytes()` 与 4096B `page` 拼接在一起计算校验和——这样即使发生极端磁盘位翻转篡改了记录里的 `page_id`（试图把 Page 2 的内容错写回 Page 5），CRC32 也会立刻捕获并拒绝破坏主库！

---

## 21.4 幂等恢复算法 `recover_hot_journal`

数据库每次重新打开时，在**读取 Page 1 文件头之前**（因为 Page 1 本身可能已经被半写撕裂了！），必须先执行 `recover_hot_journal`：

```rust
// src/transaction/journal.rs
pub fn recover_hot_journal(main_db: &dyn Storage, journal: &dyn Storage) -> Result<bool> {
    let jlen = journal.len()?;
    if jlen < JOURNAL_HEADER_SIZE as u64 {
        // Supported interrupted first-header case. There is no complete HOT
        // header to validate; a short initial journal never authorizes main
        // writes in this protocol. External truncation below header size is
        // not detectable by the format (the legacy short-header test relies
        // on this startup recovery policy).
        if jlen > 0 {
            journal.set_len(0)?;
        }
        // Even a zero *volatile* length must be synced before accepting a
        // new Ready handle: failed final invalidation may have left an old
        // HOT image on durable storage.
        journal.sync()?;
        return Ok(false);
    }

    let mut hdr = [0u8; JOURNAL_HEADER_SIZE];
    journal.read_at(0, &mut hdr)?;
    if hdr == [0u8; JOURNAL_HEADER_SIZE] {
        // A zero placeholder was never hot, or was invalidated after
        // syncing main. In either case establish durable emptiness.
        journal.set_len(0)?;
        journal.sync()?;
        return Ok(false);
    }
    let (page_count, orig_db_pages) = decode_journal_header(&hdr).ok_or_else(|| {
        Error::Corrupt("ambiguous nonzero rollback journal header; preserving journal".into())
    })?;

    let expected_len =
        (JOURNAL_HEADER_SIZE as u64) + (page_count as u64) * (JOURNAL_RECORD_SIZE as u64);
    if jlen != expected_len || orig_db_pages == 0 || page_count > orig_db_pages {
        // A valid HOT header proves main writes may already have occurred.
        // Missing records (or impossible metadata) are not a cold journal.
        return Err(Error::Corrupt(format!(
            "inconsistent HOT rollback journal: length {jlen}, expected {expected_len}, records {page_count}, original pages {orig_db_pages}; preserving journal"
        )));
    }

    // Validate ALL records' CRC32 checksums before modifying main `.db` (idempotent recovery).
    let mut verified_pages: Vec<(PageId, PageBuf)> = Vec::with_capacity(page_count as usize);
    let mut seen = BTreeSet::new();
    let mut offset = JOURNAL_HEADER_SIZE as u64;
    for _ in 0..page_count {
        let mut rec = vec![0u8; JOURNAL_RECORD_SIZE];
        journal.read_at(offset, &mut rec)?;
        offset += JOURNAL_RECORD_SIZE as u64;

        let raw_pid = u32::from_be_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let stored_crc = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let pid = PageId::try_from_u32(raw_pid, "rollback journal record")?;
        if pid.get() > orig_db_pages || !seen.insert(pid) {
            return Err(Error::Corrupt(format!(
                "invalid or duplicate rollback journal page {pid}; preserving journal"
            )));
        }
        let mut page = [0u8; PAGE_SIZE];
        page.copy_from_slice(&rec[8..8 + PAGE_SIZE]);
        if crc32_page(pid, &page) != stored_crc {
            return Err(Error::Corrupt(format!(
                "CRC32 mismatch in rollback journal for {pid}"
            )));
        }
        verified_pages.push((pid, page));
    }

    // Never synthesize missing original pages by extending with zeroes.
    // Any incomplete physical suffix must be represented in the backup.
    let physical_pages = main_db.len()? / PAGE_SIZE as u64;
    if physical_pages < u64::from(orig_db_pages) {
        let covered = seen
            .iter()
            .filter(|pid| u64::from(pid.get()) > physical_pages)
            .count();
        let missing = u64::from(orig_db_pages) - physical_pages;
        if covered as u64 != missing {
            return Err(Error::Corrupt(
                "HOT rollback journal does not cover missing original main pages; preserving journal".into()
            ));
        }
    }

    // Replay original page images back onto main `.db`.
    for (pid, page) in &verified_pages {
        main_db.write_at(pid.file_offset(PAGE_SIZE), page)?;
    }
    main_db.set_len((orig_db_pages as u64) * (PAGE_SIZE as u64))?;
    main_db.sync()?;

    // Cleanly invalidate journal only AFTER main `.db` is synced.
    invalidate_journal(journal)?;
    Ok(true)
}
```

为什么称这段恢复逻辑是**完全幂等（Idempotent）**的？
- **先全量校验、后落盘修改**：在往 `main_db` 写任何一个字节之前，先把所有 `page_count` 条记录读出并逐条核对 `crc32_page(pid, &page)`。
- **支持 Double Crash（恢复途中二次断电）**：假设重放完前 2 页时突然再次拔掉电源！因为“清零日志头 + 截断日志”位于 `main_db.sync()` **之后**，所以此时磁盘上的 Hot Journal 依然原封不动。第 3 次重启时，`recover_hot_journal` 会再次把全部原始页重新覆盖一遍并 `sync()`，结果与只崩溃一次分毫不差！

为了把所有崩溃窗口一网打尽，请逐行核对下面这张 **Rollback Journal 全生命周期崩溃矩阵**：

| 崩溃时刻 | `main_db` 磁盘状态 | `-mini-journal` 磁盘状态 | 重启后 `recover_hot_journal` 动作 | 最终结果 |
| :--- | :--- | :--- | :--- | :---: |
| Step 1~2 期间 | 完整旧状态 | 零头 + 残缺/完整原页 | 头部全零 → 证明为未激活占位或已失效头 → 清理日志并 sync | **完整旧状态** |
| Step 3~4 期间 | 完整旧状态 | 头撕裂或未落盘 | 非空短初始头（兼容历史测试）可以清理；完整异常非零头报损坏保留，完整有效头才重放 | 完整旧状态或明确拒绝打开 |
| Step 5 写脏页中途 | **撕裂/半写状态** | **完整 Hot Journal** | 校验全部记录 CRC → 逐页覆写原页 → 截断至 `orig_db_pages` → `sync` → 清日志 | **完整旧状态** |
| Step 6 与 Step 7 之间 | 完整新状态 | **完整 Hot Journal** | 重放原页回滚到旧状态（因 `COMMIT` 尚未返回 `Ok`，合法！） | **完整旧状态** |
| 恢复重放途中（Double Crash） | 部分原页 + 部分新页 | **Hot Journal 仍完好！** | 再次重放全部原页 → `sync` → 清日志（**完全幂等**） | **完整旧状态** |
| Step 7 清日志并 `sync` 之后 | 完整新状态 | 0 字节 | 同步空日志，成功才返回 `Ok(false)`；同步失败拒绝打开 | **完整新状态** |

---

## 21.5 真实踩坑复盘（P0-3）：多页 `COMMIT` 失败为何把 `a=1, b=0` 泄漏给了下一笔事务？

这是我们在外部验收评审中挖出的最惊心动魄的 **P0 级持久化事故**！先看 `tests/acceptance_review.rs` 里的复现用例：

```rust
// tests/acceptance_review.rs
#[test]
fn aborted_multi_page_commit_must_not_leak_into_next_transaction() {
    let main = Arc::new(FaultInjectionStorage::new());
    let j = Arc::new(FaultInjectionStorage::new());
    let w = Arc::new(MemoryStorage::new());
    let open = || {
        Database::open_with_storages(
            main.clone(),
            j.clone(),
            w.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap()
    };
    let db = open();
    db.execute("CREATE TABLE a(v INTEGER);CREATE TABLE b(v INTEGER);INSERT INTO a VALUES(0);INSERT INTO b VALUES(0);").unwrap();
    db.execute("BEGIN;UPDATE a SET v=1;UPDATE b SET v=1;")
        .unwrap();
    // 页 1 和表 a 写出，表 b 写入失败。连接必须先恢复或拒绝后续写入。
    main.set_fail_on_write(Some(3));
    assert!(db.execute("COMMIT;").is_err());
    main.set_fail_on_write(None);
    let next = db.execute("CREATE TABLE c(x INTEGER);");
    drop(db);
    let db = open();
    let a = db.execute("SELECT v FROM a").unwrap().to_sqlite_list();
    let b = db.execute("SELECT v FROM b").unwrap().to_sqlite_list();
    assert_eq!(
        (a, b),
        ("0".to_string(), "0".to_string()),
        "next write: {next:?}"
    );
}
```

### 事故还原：为什么旧版代码会永久提交出 `a=1, b=0`？

追踪一下当时 `COMMIT;` 失败后、**进程没有退出**、调用方继续在同一个 `Database` 实例上执行 `CREATE TABLE c(x INTEGER);` 时发生了什么：

1. 事务修改了 3 个页：Page 1（文件头）、表 `a` 的页（`v=1`）、表 `b` 的页（`v=1`）。
2. `commit_with_rollback_journal` 完成了 Step 1-4（Hot Journal 已安全落盘，存着 `a=0, b=0`）。
3. 进入 Step 5 写主 `.db`：
   - 第 1 次 `write_at`：Page 1 写进 `main_db` ✅
   - 第 2 次 `write_at`：表 `a`（`v=1`）写进 `main_db` ✅
   - 第 3 次 `write_at`：表 `b` 触发 `FaultInjectionStorage` 注入的 I/O 失败 ❌！`commit_with_rollback_journal` 返回 `Err(Io)`！
4. **致命漏洞爆发**：旧版 `Database::commit_write_tx` 收到 `Err` 后，仅仅是把错误 `return Err(...)` 抛给了上层，**既没有立刻用 Hot Journal 回滚 `main_db`，也没有清空 `main_cache`，更没有禁止后续写入！**
5. 紧接着，调用方恢复了磁盘故障（`set_fail_on_write(None)`）并执行下一条语句 `CREATE TABLE c(x INTEGER);`：
   - 新事务调用 `commit_with_rollback_journal`，**第一行 `journal.set_len(0)?` 就一把抹掉了刚才那个救命的 Hot Journal**！
   - 于是半写残留在主 `.db` 里的 `a=1, b=0` 被**永久固化**进数据库，原子性被彻底击穿！

### 根治方案：立即在线 Hot-Journal 回滚 + `DatabaseState::RecoveryRequired` 熔断

看看 `src/database.rs` 中修复后的 `commit_write_tx`：

```rust
// src/database.rs
fn commit_write_tx(
    &self,
    tx: &mut WriteTransaction,
    base_wal_frame: Option<FrameNo>,
) -> Result<()> {
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database is in RecoveryRequired state after an aborted commit; reopen to recover"
                .into(),
        ));
    }

    let dirty = tx.finalize_dirty_pages()?;
    let mode = *self.inner.mode.lock();

    match mode {
        JournalMode::RollbackJournal => {
            // This transaction owns one registered snapshot. Unlike WAL,
            // rollback mode cannot overwrite the main DB while another
            // session still reads its old page versions.
            let _commit_guard = self.inner.wal.lock_main_db_for_commit()?;
            let res = commit_with_rollback_journal_staged(
                self.inner.main_db.as_ref(),
                self.inner.journal_storage.as_ref(),
                tx.orig_db_pages(),
                &tx.original_pages,
                &dirty,
                tx.header.db_size_pages,
            );
            if let Err(failure) = res {
                self.inner.main_cache.clear();
                // Recover a failed data-write phase if possible, but never
                // infer durability from a volatile empty journal after
                // the final invalidation barrier failed.
                let recovered = match &failure {
                    RollbackCommitFailure::BeforeInvalidation(_) => recover_hot_journal(
                        self.inner.main_db.as_ref(),
                        self.inner.journal_storage.as_ref(),
                    )
                    .and_then(|_| {
                        let len = self.inner.main_db.len()?;
                        if len == 0 || len % PAGE_SIZE as u64 != 0 {
                            return Err(Error::Corrupt("invalid recovered main length".into()));
                        }
                        let pages = u32::try_from(len / PAGE_SIZE as u64).map_err(|_| {
                            Error::Corrupt("recovered page count exceeds u32".into())
                        })?;
                        self.inner.wal.sync_main_db_pages(pages);
                        Ok(())
                    }),
                    RollbackCommitFailure::RequiresRecovery(_) => Err(Error::Transaction(
                        "ambiguous journal invalidation; reopen to resolve".into(),
                    )),
                };
                if recovered.is_err() {
                    *self.inner.db_state.lock() = DatabaseState::RecoveryRequired;
                }
                return Err(failure.into_error());
            }
            for (&pid, buf) in &dirty {
                if pid.get() <= tx.header.db_size_pages {
                    self.inner.main_cache.put_clean(pid, Arc::clone(buf));
                } else {
                    self.inner.main_cache.invalidate(pid);
                }
            }
            self.inner
                .wal
                .publish_main_db_commit(tx.header.db_size_pages);
            // File-backed open already durably established the main
            // and sidecar names. The commit protocol synchronizes their
            // file contents before returning success.
            Ok(())
        }
        JournalMode::Wal => {
            let _ =
                self.inner
                    .wal
                    .commit_pages(base_wal_frame, &dirty, tx.header.db_size_pages)?;
            Ok(())
        }
    }
}

pub fn begin_read_snapshot(&self) -> Result<WalReadSnapshot> {
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database is in RecoveryRequired state; reopen before reading".into(),
        ));
    }
    let snapshot = self.inner.wal.begin_read()?;
    // Check after registration, so a rollback writer cannot poison the
    // database between this check and acquiring a snapshot (its commit
    // gate rejects every other live reader). A failed recovery can leave
    // partially changed main pages: never expose them through a SELECT.
    if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
        return Err(Error::Transaction(
            "database is in RecoveryRequired state; reopen before reading".into(),
        ));
    }
    Ok(snapshot)
}
```

当前实现通过以下两道保险限制这类故障。写入前的 `lock_main_db_for_commit` 同时在共享门闩内复核 `StorageLease` 并拒绝额外活跃读者。第九版把进程内提交版本移入 `WalState`：主文件同步、日志失效同步及缓存发布成功后，`publish_main_db_commit` 在提交门闩仍被持有时统一发布页数和递增版本；新读者不能在两者之间注册快照。在线恢复成功只调用 `sync_main_db_pages` 修复基线页数，而不制造一次逻辑新提交；WAL 模式则由 `commit_pages` 自己完成已提交帧与版本的原子发布（第 22 章）。
1. **第一道保险（按阶段恢复）**：`BeforeInvalidation` 失败清空缓存并尝试在线恢复；恢复必须包括成功同步主库与日志清理屏障，再验证实际主库长度。最终日志失效阶段失败、或遇到已有非空日志，属于 `RequiresRecovery`，直接关闭操作权限，不能拿当前易失的空日志当持久化证据。
2. **第二道保险（熔断锁定）**：如果在线恢复失败，或者进入 `RequiresRecovery` 失败分支，立刻把 `db_state` 置为 `DatabaseState::RecoveryRequired`！此后禁止创建新读取快照、写入、日志模式切换、Checkpoint 与对外交接，绝不允许新事务覆盖尚未回放的 Hot Journal，或 SELECT 读取可能不一致的半写主库，直到用户重新打开数据库完成恢复！

> **🦀 Rust 惯用法与避坑：为什么原提交错误必须返回给调用者？**
> 即使在线 `recover_hot_journal` 成功把磁盘恢复干净了，`commit_write_tx` 依然通过 `failure.into_error()` 返回原错误——因为刚才调用未能得到成功的持久化确认。尤其是最后一次日志同步报错，可能出现旧状态或新状态两种恢复结果，调用者应重开核验，而不能无条件重放非幂等业务操作。如果吞掉了 `commit_err` 返回 `Ok(())`，调用方会误以为 `UPDATE a, b` 已经提交了。

### 第五轮审核反例：易失空日志并不等价于已持久提交

审查版本曾经存在如下跨协议时间线：

1. Rollback Journal 的旧页镜像已落盘，主库的新值 1 也已同步。
2. 最后的零头写与 `set_len(0)` 成功，但最后一次 `journal.sync()` 失败。此时进程能读到的日志长度为 0，磁盘上的旧 **HOT Journal** 却仍然存在。
3. 旧失败处理把 `recover_hot_journal` 返回的“当前日志为空”误判为恢复成功，连接继续可写，甚至允许切到 WAL。
4. WAL 中的后续值 2 提交成功、完成 Checkpoint；断电时旧持久日志重新出现。
5. 重启先回滚旧日志，把已经确认的后续值 2 还原成更旧的 0。这是一笔失败的事务跨越日志模式，破坏未来已确认事务的持久性。

这次修复没有简单地把同一个 `sync` 重试后当作所有情况成功，而是区分失败阶段。最终失效步骤的写零头、截断或 sync 任一报错，数据库进入 `RecoveryRequired`，即使 `len() == 0` 也不能继续 SELECT、DML、COMMIT、PRAGMA 切模式、Checkpoint 或交接。必须销毁旧句柄再完成新的恢复流程：

| 观察到的状态 | 新打开的处理 | 能看到的值 |
| :--- | :--- | :--- |
| 断电后仍有完整 HOT Journal | 校验全部记录、回写旧页、sync 主库、sync 日志失效 | 旧的已确认状态 |
| 未断电直接重开，日志易失长度已为 0 | 必须先成功 sync 空日志，失败停止打开，可继续重试 | 主库已完整同步的新状态 |
| 日志头全零、体仍存在 | 清理并同步日志（主库在零头前已同步，或原本只是占位） | 整体旧或新，不能是半笔交易 |
| 有效 HOT 头、体长不符或 CRC 错误 | 保留主库与日志，报 `Error::Corrupt` | 不允许暴露可能只提交一半的主库 |
| 私有 WAL 与 Rollback Journal 同时非空 | 在回放前直接报损坏，不猜测历史顺序 | 两个原日志均保留 |

当前日志格式保留了一项向后兼容的启动假设：不足 24 字节的非空短日志头按中断的首次准备处理，沿用早期 `rollback_journal_ignores_unsynced_torn_journal_header` 测试。它不能区分外部恰好截掉已确认 HOT 头的介质损坏；这不是任意外部破坏下的恢复保证。完整非零坏头则一律保留并报错，不再视作冷日志。有效 HOT 头承诺的体长必须与实际字节精确匹配，每个原始页号非零、不重复且在原页数范围内；物理缺页必须有备份覆盖，禁止填零伪造恢复结果。

```bash
cargo test --offline --locked --test v4_review journal_
cargo test --offline --locked --test journal_recovery_extended
```

真实测试执行结果：审核原始两项通过，独立扩展的六项测试通过。扩展套件枚举最终三种失效错误与直接重开/断电两种路径，连续三次重开 durable sync 失败，跨各记录边界截短 HOT 日志、逐字段破坏头和记录、重放及读取再失败，以及两个私有日志同时非空的六种组合。只有经过完整恢复后的新事务才允许切换 WAL 并提交，再经过交接和断电验证值 32/42 或 100/200 不被旧 HOT 日志覆盖。

---

## 21.6 真正的“二次崩溃（Double Crash）”测试实战

光靠纸上谈兵证明幂等性是不够的。来看 `tests/crash_recovery.rs` 中的 `rollback_journal_recovers_from_hot_journal_and_double_crash`，它用 `FaultInjectionStorage` 精确编排了一场**“写主库崩溃 → 重启恢复写到一半再次崩溃 → 第三次重启完美恢复”**的硬核演练：

```rust
// tests/crash_recovery.rs
#[test]
fn rollback_journal_recovers_from_hot_journal_and_double_crash() {
    let main_db = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap();
        db.execute("CREATE TABLE acct(id INTEGER PRIMARY KEY, bal INTEGER);")
            .unwrap();
        db.execute("INSERT INTO acct VALUES(1, 100), (2, 200);")
            .unwrap();

        // Inject failure on main_db write #1 AND on journal sync so inline rollback cannot clear
        // the Hot Journal before simulated abrupt power loss!
        main_db.set_fail_on_write(Some(1));
        journal.set_fail_on_sync(Some(3)); // fails step 7 journal invalidation if reached
        let err = db.execute("UPDATE acct SET bal = 999 WHERE id = 1;");
        assert!(err.is_err(), "injected write failure should abort commit");
        // Simulate abrupt power loss discarding unsynced writes while leaving Hot Journal intact!
        main_db.simulate_power_loss();
        journal.simulate_power_loss();
        assert!(journal.len().unwrap() > 0, "Hot Journal must still be on disk for crash recovery");
    }

    // Reopen #1: inject failure DURING Hot-Journal recovery itself (genuine Double Crash!).
    main_db.set_fail_on_write(Some(1));
    assert!(
        Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .is_err()
    );
    main_db.simulate_power_loss();
    journal.simulate_power_loss();
    assert!(journal.len().unwrap() > 0, "Hot Journal must survive crashed recovery for idempotent retry");

    // Reopen #2: idempotent Hot-Journal recovery completes cleanly -> MUST restore (100, 200)!
    let recovered = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::RollbackJournal,
    )
    .unwrap();
    let rows = recovered.execute("SELECT id, bal FROM acct ORDER BY id ASC;").unwrap();
    assert_eq!(rows.to_sqlite_list(), "1|100\n2|200");
    assert_eq!(recovered.execute("PRAGMA integrity_check;").unwrap().to_sqlite_list(), "ok");
}
```

紧随其后的 `rollback_journal_ignores_unsynced_torn_journal_header` 测试则向日志偏移 0 写入 10 字节残缺魔数 `b"MSJRN001\x00\x01"`，验证恢复器能果断识别出撕裂头并清零，完好保留主库里的 `42`：

```rust
// tests/crash_recovery.rs
#[test]
fn rollback_journal_ignores_unsynced_torn_journal_header() {
    let main_db = Arc::new(FaultInjectionStorage::new());
    let journal = Arc::new(FaultInjectionStorage::new());
    let wal = Arc::new(MemoryStorage::new());

    {
        let db = Database::open_with_storages(
            main_db.clone(),
            journal.clone(),
            wal.clone(),
            JournalMode::RollbackJournal,
        )
        .unwrap();
        db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES(1, 42);")
            .unwrap();
    }

    // Simulate a torn journal write (only 10 bytes hit disk before power loss).
    journal.write_at(0, b"MSJRN001\x00\x01").unwrap();
    journal.sync().unwrap();

    let db2 = Database::open_with_storages(
        main_db.clone(),
        journal.clone(),
        wal.clone(),
        JournalMode::RollbackJournal,
    )
    .unwrap();
    assert_eq!(db2.execute("SELECT v FROM t;").unwrap().to_sqlite_list(), "42");
    assert_eq!(journal.len().unwrap(), 0);
}
```

> **🔬 动手与 sqlite3 互测：跑通断电崩溃与多页泄漏回归**
> 在终端运行以下测试，观察所有故障注入用例毫秒级通过：
> ```bash
> cargo test --test crash_recovery rollback_journal
> cargo test --offline --locked --test acceptance_review aborted_multi_page_commit_must_not_leak_into_next_transaction
> cargo test --offline --locked --test durability_matrix rollback_journal_every_write_sync_and_truncate_boundary_is_atomic
> cargo test --offline --locked --test durability_matrix failed_inline_recovery_blocks_reads_writes_and_handoff_until_reopen
> cargo test --offline --locked --test journal_recovery_extended
> ```
> 你也可以把任意一个用 `mini-sqlite` 在 Rollback Journal 模式下提交完的 `.db` 文件交给官方 `sqlite3 <db> "PRAGMA integrity_check;"`，在已清理侧车日志并关闭所有 mini-sqlite 会话后验证输出是否为 `ok`。

补充实验：最新 `tests/durability_matrix.rs` 对主库与 journal 在写、同步和长度修改的每个边界分别注入一次错误。每次测试重新创建两个表 `a(10)` 与 `b(20)`，在单个事务中将其改为 `(11,21)`，随后丢弃易失字节再重启。提交成功的分支只允许新状态；报错分支允许旧状态或完整新状态（最后的持久化确认失败时结果不确定），但严格拒绝 `(10,21)` 或 `(11,20)`，然后执行 `PRAGMA integrity_check`。这比仅测试一张表的一次写失败强得多。该矩阵共 24 个边界位置，包含超出实际调用次数的对照项；单独的二次崩溃实验仍由 `tests/crash_recovery.rs` 负责。真实文件系统可能发生重排序、扇区撕裂或持久介质损坏，本模型并不证明所有硬件上的绝对耐久性。

在 Rollback Journal 中，写提交之前还需取得 `WalEngine::lock_main_db_for_commit`。方法持有与 `begin_read` 相同的门闩，检查除了当前写事务自身以外是否存在活跃快照，直到写主库、同步、发布缓存或完成在线恢复才释放。其他线程不可能在旧读者计数检查之后、主库页尚未完成更新时插进新快照。

---

## 21.7 本章小结与关键不变量

| 不变量编号 | 核心不变量 | 所在文件 |
| :---: | :--- | :--- |
| **I-21.1** | 必须先写零头+全部原页记录 → `journal.sync()` → 再写 `MSJRN001` 有效头 → `journal.sync()` | `src/transaction/journal.rs` |
| **I-21.2** | `recover_hot_journal` 修改主 `.db` 前必须校验全部记录的 CRC32，且仅在 `main_db.sync()` 后清零日志 | `src/transaction/journal.rs` |
| **I-21.3** | 打开数据库时必须在读取 Page 1 之前先执行 `recover_hot_journal` | `src/database.rs` |
| **I-21.4** | 提交失败清缓存；失效阶段前尝试可靠在线恢复，失效阶段错误、已有日志或恢复失败均进入 `RecoveryRequired` | `src/database.rs` |
| **I-21.5** | `FaultInjectionStorage` 严格隔离 `volatile` 与 `durable`，所有崩溃测试必须覆盖真正的 Double Crash | `src/storage/io.rs`, `tests/crash_recovery.rs` |

本章对应教学标签：`ch21`。虽然 Rollback Journal 已经实现了本教学模型下的事务原子性与持久化协议，但细心的读者一定发现了它的两大性能与并发痛点——每次提交包含 4 次 `sync` + 主库随机写 + 读写互斥。下一章，我们将用 **WAL（Write-Ahead Logging）** 把这套架构彻底翻转过来！

---

## 21.8 思考题与动手练习

1. **为什么 `commit_with_rollback_journal` 的第 7 步是“先写零头再 `set_len(0)`”，而不是直接 `std::fs::remove_file`？**
   思考：在 Linux ext4/xfs 文件系统上，删除文件（`unlink`）涉及父目录元数据修改（必须 `sync_parent_dir`），而截断/清零头（对应 SQLite 的 `PRAGMA journal_mode = TRUNCATE` / `PERSIST`）为什么往往比 `DELETE` 模式更快？如果只清零头但不截断，重启时 `recover_hot_journal` 会如何处理？
2. **第 6 步与第 7 步之间断电的语义**：
   假设 `main_db.sync()`（第 6 步）已经成功，但还没来得及清零日志（第 7 步）就断电了。重启后 `recover_hot_journal` 会把刚刚写好的新状态又回滚成旧状态。这违反 ACID 的持久性（Durability）吗？（提示：站在调用者视角，`COMMIT` 函数是否已经返回了 `Ok(())`？）
3. **验证 `FaultInjectionStorage` 的撕裂写**：
   利用 `FaultInjectionStorage::simulate_torn_write_and_power_loss`，编写一个新测试：在写入 `main_db` 第 1 个脏页后只持久化前 512 字节就断电，验证重启后 `recover_hot_journal` 能把这半张撕裂页完美修复，且 `PRAGMA integrity_check` 返回 `ok`。
4. **为什么 `sync_parent_dir` 在首次创建 `-mini-journal` 时至关重要？**
   如果文件系统把新创建的 `-mini-journal` 的数据块落盘了，但父目录的 dentry（文件名到 inode 的映射）尚未落盘就断电，重启后 `open_sidecar` 会看到什么？

### 把交接规则反过来验证

从回滚日志切到 WAL 之前，需要确认旧回滚日志已经持久失效。反过来同样成立。若 WAL 截断成功但同步报错，立即重开时操作系统可能仍然报告长度为零。这一刻切换到回滚日志并提交，下一次掉电可能让旧 WAL 重现。第 22 章将把空 WAL 的同步也纳入打开协议。

<!-- measured:21 -->

**本机实测**　两台引擎各自建库，核对最后一条查询。这里保留 Rust 的列标题。

```sql
PRAGMA journal_mode=DELETE;
CREATE TABLE t(v); BEGIN; INSERT INTO t VALUES(5); COMMIT;
SELECT v FROM t;
```

```text
v
5
```

<!-- end:21 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch21`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch21
cargo test --offline --locked --test chapter_21
cargo test --offline --locked
```

下面是 `ch21` 中的 `tests/chapter_21.rs` 全文。

```rust
use mini_sqlite::{storage::MemoryStorage, transaction::recover_hot_journal};
#[test]
fn no_hot_journal() {
    assert!(!recover_hot_journal(&MemoryStorage::new(), &MemoryStorage::new()).unwrap());
}

#[test]
fn incomplete_hot_journal_is_not_a_cold_journal() {
    use mini_sqlite::{
        storage::{FaultInjectionStorage, PAGE_SIZE, PageReader, Pager, Storage},
        transaction::commit_with_rollback_journal,
        types::PageId,
    };
    use std::{collections::BTreeMap, sync::Arc};
    let main = Arc::new(FaultInjectionStorage::new());
    let journal = FaultInjectionStorage::new();
    let p = Pager::open(main.clone()).unwrap();
    let original = p.read_page(PageId::ROOT).unwrap();
    let mut page = *original;
    page[1000] = 12;
    let mut enlarged = p.header().clone();
    enlarged.db_size_pages = 2;
    enlarged.encode(&mut page[..100]).unwrap();
    let mut page2 = [0u8; PAGE_SIZE];
    page2[0] = 13;
    page2[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    let originals = BTreeMap::from([(PageId::ROOT, original)]);
    let dirty = BTreeMap::from([
        (PageId::ROOT, Arc::new(page)),
        (PageId::new(2).unwrap(), Arc::new(page2)),
    ]);
    main.set_fail_on_write(Some(2));
    assert!(
        commit_with_rollback_journal(main.as_ref(), &journal, 1, &originals, &dirty, 2).is_err()
    );
    let len = journal.len().unwrap();
    assert!(len > 24);
    assert_eq!(&journal.durable_bytes()[..8], b"MSJRN001");
    journal.set_len(len - 1).unwrap();
    journal.sync().unwrap();
    let before = main.volatile_bytes();
    let jbefore = journal.volatile_bytes();
    assert!(recover_hot_journal(main.as_ref(), &journal).is_err());
    assert_eq!(main.volatile_bytes(), before);
    assert_eq!(journal.volatile_bytes(), jbefore);
}

#[test]
fn empty_journal_recovery_preserves_initialized_main() {
    use mini_sqlite::storage::{PageReader, Pager, Storage};
    use std::sync::Arc;
    let main = Arc::new(MemoryStorage::new());
    let p = Pager::open(main.clone()).unwrap();
    let before = main.snapshot_bytes();
    assert_eq!(p.page_count(), 1);
    let journal = MemoryStorage::new();
    assert!(!recover_hot_journal(main.as_ref(), &journal).unwrap());
    assert_eq!(main.snapshot_bytes(), before);
    assert_eq!(journal.len().unwrap(), 0);
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
