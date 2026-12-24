# 第 3 章：Storage 抽象、干净页缓存与事务读写边界

> **运行版本**　章末独立实验使用 `ch3`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

第 2 章从字节解析出 DatabaseHeader。我们现在能够知道一个页面应从哪个位置开始、文件的根页在哪里，以及一些编码和格式限制。接下来的目标是把这些信息变成一个稳定的 I/O 边界。B-Tree 不应该到处散落 File::seek、File::read 和错误处理；SQL 执行器更不应该知道系统调用怎样组成磁盘操作。

本章的核心不是缓存命中率，而是建立正确的职责边界。我们从一个没有日志的教学型存储接口开始，演化为一个可以测试的 Pager、不可变页缓存与事务私有写集。此时已有回滚未提交内存状态的能力，但还没有**跨多个页的持久化提交原子性**。后者要到第 21 章的 Rollback Journal 和第 22 章的 WAL 才真正讨论和实现。

## 3.1 从一次读取开始

想象我们读取 Page 17，它的起始偏移是 `(17 - 1) * 4096 = 65536`。最朴素的代码是打开 File、seek 到 65536，再读取 4096 字节。若读取少于 4096 字节仍然成功返回，B-Tree 便会把未初始化的页面内容当成数据。

因此读取的合同不能只是“给我尽量多的字节”，而是从给定偏移完整读取调用者提供的缓冲区，或得到明确错误。文件头 100 字节是格式层负责的事情；Storage 没有必要知道这 100 字节意味着什么。

另一个问题：Seek 在单个 File 对象上维护一个当前位置。一个线程 seek 到 Page 17，另一个线程立刻 seek 到 Page 2，第一个线程再 read 时就读错了页。我们当然可以给每次 seek+read 一个锁，但这等于强制一切独立页面读取串行。Linux 的 pread/pwrite 允许直接指定偏移；Rust 的 FileExt 提供对应的接口，使用 `read_exact_at` 和 `write_all_at` 完成整个缓冲区的操作。

### 首先划定两个必须不同的动作

一次成功的 write_at 并不等于所有字节已进入可靠介质。数据可能仍位于操作系统的页缓存中。即使 Rust 的 `File` 对象随后被 drop，OS 也不保证相当于一次持久化屏障。若我们在日志写入后尚未同步就覆盖主文件，很可能失去最后可恢复的旧版本，也没有记录完整的新版本。

| 操作 | 返回成功证明了什么 | 尚未证明什么 |
| --- | --- | --- |
| read_at | 给定范围的数据已读入缓冲区 | 页内容格式正确、属于期望快照 |
| write_at | 这一范围的写调用成功 | 停电之后数据仍然存在 |
| set_len | 文件长度发生了指定变化 | 该变化已持久化 |
| sync | 在系统提供的持久化约定下完成同步 | 事务逻辑已正确、文件目录项已经可靠同步 |
| len | 取得当前文件长度 | 不能仅凭长度断言逻辑页数等于物理页数；有效文件头及 WAL 视图需要分别验证 |

将 write_at 与 sync 分开是本书关键架构决策。数据库真正的事务协议由先写什么、何时同步、何时允许覆盖旧数据，以及何时对外报告成功组成。把这两个调用合并为“每写一页就同步”虽然有时显得安全，却不能解决多页原子性，也会使 WAL 和 group-commit 的实现无处下手。

## 3.2 一个可替换后端的 Storage Trait

配套模块首先约定最大教学块大小是 4096，再定义 Storage 的操作合同。它不关心事务或 SQL：


以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
pub type PageBuf = [u8; PAGE_SIZE];

/// Abstract random-access block device separating OS page-cache writes (`write_at`)
/// from durable media barriers (`sync`).
pub trait Storage: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;
    fn sync(&self) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn set_len(&self, len: u64) -> Result<()>;

    /// Identity of this backing store while held in an Arc. Wrappers sharing
    /// a device must forward the underlying identity to exclude other owners.
    fn storage_id(&self) -> usize {
        std::ptr::from_ref(self).cast::<()>() as usize
    }

    /// Confirm that recovery and handoff still operate on the named device.
    fn verify_identity(&self) -> Result<()> {
        Ok(())
    }

    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}
```


`Storage: Send + Sync` 让它可以由共享的 `Arc<dyn Storage>` 持有，因为未来多个连接需要观察同一物理后端；这不意味着仅通过 Send + Sync 就获得数据库事务隔离。后端实现负责各自的内存和文件操作同步，事务管理则必须理解多个操作组成的整体关系。

为什么返回 Result<()> 而不是 Result<usize>？因为这是一个低层的“精确范围”合同。一般的流式 read API 允许部分读取；我们在文件或内存实现内部处理这种情况，调用者收到 Ok 后可以安全地假定缓冲区完整填好。若 EOF，返回 I/O 错误而不把读取了一半的页发布到缓存。

is_empty 只是 len 的派生方法。对某些对象存储或稀疏文件，这可能不代表“逻辑数据库无记录”，仅表示物理字节数为零。一个刚初始化、没有表的 SQLite 库也至少有 Page 1。

使用 trait object 允许我们在不改 Pager、树游标或 WAL 的前提下更换后端：FileStorage 用于真实磁盘，MemoryStorage 用于内存数据库，FaultInjectionStorage 用于确定性测试。代码中每个后端维护自己的数据结构，但对上层呈现统一接口。测试用的内存对象不是通过模拟 SQL API 伪造结果，而是执行同样的页面编解码和数据库操作逻辑。

## 3.3 FileStorage：打开文件不等于获得 SQLite 互操作能力

在 `ch3` 中，实现 FileStorage 的第一步是保留文件描述符，而不是每次操作都重新打开文件。以下代码节选给出打开主文件、内部 sidecar 和检测外部日志的完整路径：

以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
/// Random-access storage with an exclusive nonblocking flock.
pub struct FileStorage {
    file: File,
    path: PathBuf,
}

impl FileStorage {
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

    pub fn path(&self) -> &Path {
        &self.path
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
}
```


`truncate(false)` 在 open 时至关重要。否则只为了显示一页内容打开已有库，就会直接截断它。我们允许创建不存在的文件，但已有文件的初始化必须由 Pager 验证究竟是零长度还是具有真实文件头。mode(0o644) 仅是创建权限表达式，系统的 umask 仍可进一步收紧。

`flock` 是一种 Unix advisory lock，调用此接口的 mini-sqlite 进程彼此能够尊重，但不能宣称它与 SQLite 原生的跨进程锁完全兼容。官方 SQLite 通常采用自己的锁与 WAL 共享内存协议；两个不同程序之间并不能仅凭 flock 保证并发安全。本书只支持**离线双向文件互操作**，必须关闭一端、完成日志处理，再用另一端打开。不能从“Page 1 可解析”推导出“官方 sqlite3 与 mini-sqlite 可以同时写”。

因此我们在打开之前显式检测三个官方 sidecar 文件：-wal、-shm、-journal。它们哪怕此刻看起来没有内容，也有可能属于运行中的官方 SQLite。我们的正确策略是拒绝打开，而不是删除文件、复制主文件导致丢失未 checkpoint 事务，或尝试以我们的自定义日志格式解码官方日志。

注意这里的路径处理使用 OsString 拼接后缀，不把非 UTF-8 路径强制转 String。只有错误信息在显示给人看时调用 display()。Rust 在系统路径与自然语言之间保留这种区别，与上一章的页号和文件偏移分离一样，避免把两个有不同约束的东西混为一谈。

### 锁生命周期与 positioned I/O 实现


以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
impl Drop for FileStorage {
    fn drop(&mut self) {
        // A concurrent fork may briefly keep this descriptor alive before
        // exec. Explicit release allows immediate reopen after handoff.
        // SAFETY: self.file still owns the locked descriptor.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Storage for FileStorage {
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

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.file.read_exact_at(buf, offset)?;
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.file.write_all_at(buf, offset)?;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> Result<()> {
        self.file.set_len(len)?;
        Ok(())
    }
}

/// Sync parent directory entry metadata after creating or unlinking a journal/WAL file.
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


Drop 解开持有的 advisory lock，文件描述符随后由 File 字段关闭。并不进行事务提交，也不会无条件 checkpoint，因为析构函数不能用普通的 Result 向上层返回错误，不能把可能失败的重要持久化操作隐含在自动析构中。上层应显式执行正确的交接方法，等到正常完成后再关闭。

unsafe 调用 libc::flock 的局部安全理由是 file.as_raw_fd 返回由仍存活的 File 持有的有效描述符。它没有把磁盘字节强转成 Rust 的引用，也没有透出一个长寿命裸指针。这是为了建立 OS 互操作边界而做的一次短小的 unsafe，不是对算法正确性的全面证明。

`sync_parent_dir` 的存在是因为创建或删除日志文件时，不只是文件内容，目录项也是状态的一部分。最终版打开主库、创建私有日志后，在数据库允许事务前同步父目录；目录打开或同步失败均返回错误，禁止将其当成成功。显式交接亦同步父目录。该模型仍以操作系统可靠实现 sync 语义为前提，后续恢复章将区分模拟的存储边界与设备实际行为。

### 小实验：为什么“没有 sidecar”不是并发许可证

在临时路径创建一个官方 SQLite 测试库，关闭 sqlite3 后再用 mini-sqlite 的 .dbinfo 读取。反过来，如果你发现官方连接仍存在，不要试图清除一份日志文件来强行通过检查。可以在临时目录中故意创建一个无意义的空 -wal 文件验证拒绝路径：

```bash
d=$(mktemp -d)
sqlite3 "$d/m.db" 'PRAGMA page_size=4096; CREATE TABLE t(x);'
cargo run --offline --locked -- "$d/m.db" ".dbinfo"
touch "$d/m.db-wal"
cargo run --offline --locked -- "$d/m.db" ".dbinfo"
```

第二次命令应失败，报告存在外部 SQLite journal/WAL。该实验只说明 guard 的存在，不证明同时用两个程序访问数据库是安全的。临时样本可在关闭程序后丢弃。

### 一个文件为什么不能有两套日志

如果 `db-mini-wal` 指向主库，清空日志也会把主库截成零字节。因此私有日志使用 `O_NOFOLLOW`，并逐个确认文件类型、硬链接数和文件身份。主库允许使用能解析到真实文件的符号链接。三份文件都必须取得排他锁，否则将活动 WAL 当成另一个主库的第二次打开就能破坏第一份数据库。

`ch3` 的 `opened_log_rejects_a_second_owner` 用两个文件描述符复现这个冲突。`ch24` 再把这些保护组合起来。它先检查并锁住已存在的私有日志，再打开主库并补齐缺少的文件。`StorageLease` 还会检查传入的共享设备，防止同一个内存后端或同一文件描述符被重复分配角色。快照也持有租约，所以销毁数据库句柄后仍不能抢走正在读取的日志。

假定 `alias.db` 是指向 `real.db` 的符号链接。排他锁作用在同一个文件上，而直接给两条路径各自追加 `-mini-wal` 会产生两套日志。即使两个进程从不同时运行，后来的进程也可能读到旧值。

锁定主库后，`open_main_db` 对照文件描述符和规范路径的设备号与 inode。最终版 `Database::open` 用核对过的路径生成两个私有日志名。若请求的符号链接旁残留旧版非空日志，则先报错并保存证据。硬链接没有唯一的规范文件名，因此本实现拒绝打开链接数大于一的主库。实验时请保持目录与文件名稳定。

## 3.4 MemoryStorage：同样的边界，不同介质

有些读者会问：既然文件和内存的读写都以字节为单位，能不能在测试里面直接把 Vec 暴露给 Pager？这样很快，但会让调用者跳过所有偏移边界、长度检查和同步抽象，而且测试路径与真实路径越走越远。我们实现相同的 read_at/write_at/set_len/len 接口，便于将同样的算法在内存中运行。


以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
/// Pure in-memory storage backend (`:memory:`).
#[derive(Default)]
pub struct MemoryStorage {
    data: RwLock<Vec<u8>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            data: RwLock::new(bytes),
        }
    }

    pub fn snapshot_bytes(&self) -> Vec<u8> {
        self.data.read().clone()
    }
}

impl Storage for MemoryStorage {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let data = self.data.read();
        let start = offset as usize;
        let end = start.checked_add(buf.len()).ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "offset overflow",
            ))
        })?;
        if end > data.len() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read_at({start}..{end}) beyond len {}", data.len()),
            )));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut data = self.data.write();
        let start = offset as usize;
        let end = start + buf.len();
        if end > data.len() {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.data.read().len() as u64)
    }

    fn set_len(&self, len: u64) -> Result<()> {
        self.data.write().resize(len as usize, 0);
        Ok(())
    }
}

```


RwLock 使多个只读访问可并发读取内部 Vec，写操作需要独占数据。每次操作返回时释放锁，并不将锁跨整个事务生命周期持有。它只保护 Rust 的内存安全，不负责事务隔离。

当 write_at 的目标范围超出当前长度时，后端以 0 扩展 Vec，使相邻字节具有确定值。对于真实 FileStorage，写入超过现有文件长度时也可能形成稀疏区。数据库层不应该依赖某个具体后端“新分配的页一定全是 0”，而是在扩容时主动初始化完整 PageBuf。这样未来将 MemoryStorage 换成 mmap、direct I/O 或云对象块后端也不会改变上层不变量。

MemoryStorage 的 sync 是空操作，因为这个后端生命周期内没有非易失性存储的概念。成功返回只表示可以继续，不表示断电后恢复能力。测试应使用 FaultInjectionStorage 来证明协议中的持久化屏障，而不是在 MemoryStorage 上自欺欺人。

当前实现将 u64 offset 转成 usize，并在部分写路径直接做加法；它假定上层只发出在目标平台内存范围内的有效地址与长度。若扩展成面对任意外部 offset 的公开服务，需要在写、截断、故障注入等路径补齐 checked_add、try_from 和资源上限。这里限制调用合同，而不声称能安全处理超过平台寻址范围的任意字节请求。

## 3.5 FaultInjectionStorage：我们怎样让“断电”成为单元测试？

本书不会要求读者在写入测试期间拔掉电脑电源。更有价值的是一个可重复的模型，它模拟两个不同的世界：

1. volatile：系统当前可以读取到的字节，包含尚未同步的修改。
2. durable：上一次成功 sync 后的持久化镜像。
3. 模拟断电：放弃 volatile，用 durable 替换。

我们希望同一个测试可以准确指定第 3 次 write_at 或第 2 次 sync 出错，且多次运行都复现同样故障。真正的系统掉电和不同硬件可能产生比模型更复杂的重排、写放大和失效行为，本模型不替代所有生产环境的持久性验证，但非常适合教学中对协议次序的确定性推理。


以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
#[derive(Default)]
struct FaultInner {
    volatile: Vec<u8>,
    durable: Vec<u8>,
    write_count: usize,
    sync_count: usize,
    read_count: usize,
    set_len_count: usize,
    fail_on_write: Option<usize>,
    fail_on_sync: Option<usize>,
    fail_on_read: Option<usize>,
    fail_on_set_len: Option<usize>,
}

/// Deterministic fault-injection storage modeling OS page-cache volatility vs durable media.
///
/// Unsynced writes stay only in `volatile`; `simulate_power_loss()` rolls `volatile`
/// back to `durable` (or applies a partial torn write before discarding the rest).
#[derive(Clone, Default)]
pub struct FaultInjectionStorage {
    inner: Arc<Mutex<FaultInner>>,
}

impl FaultInjectionStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_durable_bytes(bytes: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FaultInner {
                volatile: bytes.clone(),
                durable: bytes,
                ..Default::default()
            })),
        }
    }

    /// Discard every write/truncate performed since the last successful `sync()`.
    pub fn simulate_power_loss(&self) {
        let mut g = self.inner.lock();
        g.volatile = g.durable.clone();
        g.fail_on_write = None;
        g.fail_on_sync = None;
        g.fail_on_read = None;
        g.fail_on_set_len = None;
    }

    /// Persist only `[offset .. offset + persisted_bytes)` from `volatile` into `durable`,
    /// then lose all remaining unsynced writes (simulating a torn page/frame on power loss).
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
        g.fail_on_set_len = None;
    }

    /// Trigger an `io::Error` on the `nth` (1-based) future `write_at` call.
    pub fn set_fail_on_write(&self, nth: Option<usize>) {
        let mut g = self.inner.lock();
        g.write_count = 0;
        g.fail_on_write = nth;
    }

    /// Trigger an `io::Error` on the `nth` (1-based) future `sync` call.
    pub fn set_fail_on_sync(&self, nth: Option<usize>) {
        let mut g = self.inner.lock();
        g.sync_count = 0;
        g.fail_on_sync = nth;
    }

    /// Trigger an I/O error on the nth future read without changing any bytes.
    pub fn set_fail_on_read(&self, nth: Option<usize>) {
        let mut g = self.inner.lock();
        g.read_count = 0;
        g.fail_on_read = nth;
    }

    /// Trigger an I/O error before the nth future file-length change.
    pub fn set_fail_on_set_len(&self, nth: Option<usize>) {
        let mut g = self.inner.lock();
        g.set_len_count = 0;
        g.fail_on_set_len = nth;
    }

    pub fn durable_bytes(&self) -> Vec<u8> {
        self.inner.lock().durable.clone()
    }

    pub fn volatile_bytes(&self) -> Vec<u8> {
        self.inner.lock().volatile.clone()
    }
}
```


`FaultInjectionStorage::clone()` 共享 Arc<Mutex<FaultInner>>，不会复制两个相互独立的镜像。因此测试可以把一个 clone 注入 Pager，同时持有另一个 clone 检查 durable_bytes 和设置故障。构造 from_durable_bytes 则创建具有初始镜像的新后端，用于“重启之后”的实验。

simulate_torn_write_and_power_loss 只把指定范围的 volatile 数据复制到 durable，再进行模拟重启。有了它，我们可以构造“整页只写入前 800 字节”“WAL Frame 只写入前 32 字节”等具体反例，而不是假设所有写入必然全有或全无。特别注意这不是模拟任意扇区重排的一般证明，只是一种具体故障模型。

当前回归修订还增加了 read_at 与 set_len 的独立故障计数器，用于区分临时读错误、文件截断失败与磁盘内容损坏。设置 nth 失败位置会重置对应计数器，因此 `set_fail_on_write(Some(3))` 是未来第三次 write_at，而不是创建数据库以来第三次调用。每一种故障设置都由测试明确控制，不让历史测试状态相互干扰。


以下代码取自 `src/storage/io.rs`（当前配套源码节选）：

```rust
impl Storage for FaultInjectionStorage {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut g = self.inner.lock();
        g.read_count += 1;
        if g.fail_on_read == Some(g.read_count) {
            return Err(Error::Io(io::Error::other("injected read_at failure")));
        }
        let start = offset as usize;
        let end = start + buf.len();
        if end > g.volatile.len() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "FaultInjectionStorage read past EOF",
            )));
        }
        buf.copy_from_slice(&g.volatile[start..end]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut g = self.inner.lock();
        g.write_count += 1;
        if g.fail_on_write == Some(g.write_count) {
            return Err(Error::Io(io::Error::other("injected write_at failure")));
        }
        let start = offset as usize;
        let end = start + buf.len();
        if end > g.volatile.len() {
            g.volatile.resize(end, 0);
        }
        g.volatile[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let mut g = self.inner.lock();
        g.sync_count += 1;
        if g.fail_on_sync == Some(g.sync_count) {
            return Err(Error::Io(io::Error::other("injected fsync failure")));
        }
        g.durable = g.volatile.clone();
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.inner.lock().volatile.len() as u64)
    }

    fn set_len(&self, len: u64) -> Result<()> {
        let mut g = self.inner.lock();
        g.set_len_count += 1;
        if g.fail_on_set_len == Some(g.set_len_count) {
            return Err(Error::Io(io::Error::other("injected set_len failure")));
        }
        g.volatile.resize(len as usize, 0);
        Ok(())
    }
}
```


写失败的位置非常讲究：先增加计数，再在修改 volatile 前返回 injected write_at failure。同步失败则在复制 durable 之前返回错误。因此这个实现能验证“写操作返回失败且没有该次完整数据更新”和“同步失败没有形成新 durable 镜像”的协议。部分已经持久化的数据通过独立的 torn write 方法模拟。

我们可以写一个不涉及 SQL 的小实验，先把字节写入并同步，再写不同值而不同步，重启后应观察旧值。把以下测试保存为配套工程的一份独立实验文件 `tests/storage_walkthrough.rs`（最终版配套仓库已包含此文件；第 3.10 节还给出 Pager 本身的单元测试）。

```rust
use mini_sqlite::storage::io::{FaultInjectionStorage, Storage};

#[test]
fn unsynced_bytes_are_lost() {
    let storage = FaultInjectionStorage::new();
    storage.write_at(0, b"OLD").unwrap();
    storage.sync().unwrap();
    storage.write_at(0, b"NEW").unwrap();

    assert_eq!(storage.volatile_bytes(), b"NEW");
    assert_eq!(storage.durable_bytes(), b"OLD");
    storage.simulate_power_loss();

    let mut buf = [0u8; 3];
    storage.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"OLD");
}
```

在最终版运行 `cargo test --offline --locked --test storage_walkthrough`。阶段版本请先运行本章末尾的独立实验。后续回滚日志和 WAL 的真实故障矩阵会扩大这个思想：不仅检测单段字节，而且验证多个表、多个记录经过提交失败后是否回到完整旧状态或完整新状态。

## 3.6 Pager：在物理设备之上建立页面语义

Storage 的输入是任意字节偏移；B-Tree 的输入应该是一页完整的数据。Pager 负责以下工作：

- 读取文件长度和第一页中的 DatabaseHeader。
- 若设备完全为空，则创建有效的 Page 1。
- 计算页号对应的文件偏移，拒绝超出上界的页访问。
- 缓存已经提交的页面，并为后来的 WAL 帧缓存保留位置。
- 向 B-Tree 暴露 PageReader 接口，不让树算法依赖具体日志实现。

最重要的是，我们只让需要修改页面的代码接受 PageWriter，而不是接受裸 Storage。如果 B-Tree 可以直接写 FileStorage，就很难审查它是否遵循事务协议。


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::storage::cache::{MainDbCache, WalFrameCache};
use crate::storage::io::{PAGE_SIZE, PageBuf, Storage};
use crate::types::PageId;

pub const DEFAULT_CACHE_PAGES: usize = 512;

/// Unified read interface consumed by B-Trees, Overflow chains, and Schema readers.
///
/// By coding all storage structures against `PageReader`, the exact same B-Tree cursor
/// runs seamlessly on a direct read-only `Pager`, an MVCC `ReadTransaction` snapshot,
/// or a `WriteTransaction` reading its own uncommitted `dirty_pages`.
pub trait PageReader {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>>;
    fn page_count(&self) -> u32;
    fn header(&self) -> &DatabaseHeader;
}

/// Unified page mutation boundary ensuring all page writes stay inside a transaction's
/// private write-set until committed through the active journal/WAL protocol.
pub trait PageWriter: PageReader {
    fn write_page(&mut self, id: PageId, page: PageBuf) -> Result<()>;
    fn extend_new_page(&mut self) -> Result<PageId>;
    fn set_page_count(&mut self, count: u32);
    fn header_mut(&mut self) -> &mut DatabaseHeader;
}

/// Low-level page manager coordinating `Storage` and version-safe clean page caches.
pub struct Pager {
    storage: Arc<dyn Storage>,
    main_cache: MainDbCache,
    wal_cache: WalFrameCache,
    header: DatabaseHeader,
}

impl Pager {
```


### 先理解两个 Trait 的关系

PageReader 提供 read_page、page_count 和 header；三个方法都从同一个读取视图中取值。未来同一 B-Tree 游标可能运行在主库的已提交视图、WAL 读快照或写事务私有视图中。每个视图必须确保 page_count 与读取到的页版本来自一致的提交边界。

PageWriter: PageReader 是 Rust 的 supertrait 语法。能写的事务通常也必须读（例如插入时读父节点和子节点，再重建页面）。这三个配合起来是一组最小能力：

- `write_page` 用于替换指定页面的内容，但不分配额外页号。
- `extend_new_page` 增加逻辑页数并返回新页号。
- `set_page_count` 与 header_mut 更新逻辑元数据，后续释放页管理控制何时调用。

这些方法不暴露 commit。一个树组件只拿到 PageWriter，不能擅自提交调用它的事务；由上层在整条 SQL 语句或完整事务结束后处理提交。分层也能防止“树插入刚成功就刷盘，而接下来更新索引失败”这种语句原子性破坏。

### 初次打开如何建立 Page 1


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
    /// Open an existing SQLite database or initialize a fresh empty Page 1 if storage is empty.
    pub fn open(storage: Arc<dyn Storage>) -> Result<Self> {
        let file_len = storage.len()?;
        let main_cache = MainDbCache::new(DEFAULT_CACHE_PAGES);
        let wal_cache = WalFrameCache::new(DEFAULT_CACHE_PAGES);

        if file_len == 0 {
            let mut page1 = [0u8; PAGE_SIZE];
            let header = DatabaseHeader::new_default(1);
            header.encode(&mut page1[..HEADER_SIZE])?;
            // Initialize an empty Table Leaf B-Tree header at offset 100 on Page 1 (`sqlite_schema`).
            page1[100] = 0x0D; // Table B-Tree Leaf
            page1[101..103].copy_from_slice(&0u16.to_be_bytes()); // first freeblock = 0
            page1[103..105].copy_from_slice(&0u16.to_be_bytes()); // cell count = 0
            page1[105..107].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes()); // cell content start = 4096
            page1[107] = 0; // fragmented free bytes = 0

            storage.write_at(0, &page1)?;
            storage.sync()?;
            main_cache.put_clean(PageId::ROOT, Arc::new(page1));

            return Ok(Self {
                storage,
                main_cache,
                wal_cache,
                header,
            });
        }

        if file_len < HEADER_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "file size {file_len} is smaller than 100-byte SQLite header"
            )));
        }
        if file_len % (PAGE_SIZE as u64) != 0 {
            return Err(Error::Corrupt(format!(
                "file size {file_len} is not a multiple of {PAGE_SIZE}-byte page size"
            )));
        }

        let mut page1 = [0u8; PAGE_SIZE];
        storage.read_at(0, &mut page1)?;
        let mut header = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
        let physical_pages = u32::try_from(file_len / PAGE_SIZE as u64)
            .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
        // An absent or stale in-header size is not authoritative. SQLite
        // derives the size from physical length in either case.
        if !header.has_valid_db_size() {
            header.db_size_pages = physical_pages;
        } else if header.db_size_pages > physical_pages {
            return Err(Error::Corrupt(format!(
                "header declares {} pages, but file only holds {} pages",
                header.db_size_pages, physical_pages
            )));
        }

        main_cache.put_clean(PageId::ROOT, Arc::new(page1));
        Ok(Self {
            storage,
            main_cache,
            wal_cache,
            header,
        })
    }
```


空设备是唯一允许创建新头的情况。如果长度为零，我们确实是在创建新的数据库；否则必须检查已有格式，不能因为 magic 错误而“初始化”覆盖已有文件。新 Page 1 的前 100 字节由 header encode 填充，接着在偏移 100 写入 0x0d，设置空 Table Leaf 页的四个关键字段。空 content area 起点为 4096，而不是 0。这是第 5 章 Slotted Page 的最小特例。

只有初始化页写入成功且同步成功后，Pager 才把它放入 MainDbCache。这体现一个很重要的顺序：不能先把准备写出的页面加入“clean”缓存，然后在同步失败时继续提供这个尚不确定是否持久化的页面。

已有文件路径上，当前实现要求文件长度是支持的页面大小 4096 的倍数，并读取第一整页。非零且两个计数器一致的文件头才有有效页数；缺失或过时（即使非零）的页数均回退实际长度。只有有效声明超过实际页数才明确报损坏，且转换为 u32 时检查范围。恢复之后重载文件头也使用同一规则。第 2 章已介绍这一合同，主线测试 v7_page_count 覆盖真实旧计数器组合。

## 3.7 干净缓存不是写缓冲：为什么选择 Arc？

如果程序只是单线程读取，可以用 `HashMap<PageId, PageBuf>` 缓存每个页面。但 B-Tree 搜索通常要在访问父节点时同时访问子节点，索引回表需要两个遍历器；若 read_page 返回缓存锁中 Vec 的引用，就会把数据借用的生命周期绑定到那个锁，持锁访问下一页可能死锁，也会严重限制并发。

一种选择是每次返回独立 PageBuf 的深拷贝，它简单但每次读都复制 4096 字节。我们选择 Arc<PageBuf>：缓存持有 Arc，调用者克隆一个 Arc 后可以释放缓存锁，页面本身保持不可变。Arc 克隆涉及原子引用计数的开销，并不能保证所有页面操作“零成本”，但不必每次复制 4 KiB 数据。B-Tree 游标现在可以长期持有自己的只读页图像，而缓存淘汰只减少另一个引用。

### 为什么不能把未提交页放到同一个 LRU？

举个跨页转账的例子。事务先从 Page 10 扣掉 100，再向 Page 20 增加 100。若 LRU 的容量小到只能持有一页，修改 Page 20 时 Page 10 就被淘汰。假如淘汰顺便将脏页写进主文件，此刻停电会只看到账户余额减少，没有对应的增加。即使不发生停电，另一个只读连接也可能从同一个按 PageId 索引的缓存看到未提交的新余额。

因此我们一开始就拆开缓存与写集，而不是等事务章再大规模重构。三个不同身份的数据不应共享同一种键：

| 内容 | 关键标识 | 是否允许修改 | 生命周期 |
| --- | --- | --- | --- |
| 主库干净页缓存 | PageId | 否 | 淘汰、checkpoint 或版本切换时失效 |
| WAL 帧缓存 | (generation, frame_no) | 否 | 对应日志 generation 有效期间 |
| 写事务私有 dirty_pages | PageId（位于事务内） | 通过替换其 Arc 写入 | 到提交、回滚结束 |

MainDbCache 隐藏内部 Mutex<LruCache<...>>，只提供 `put_clean` 而不是 `put_dirty`。这个命名是 API 层提供的不变量提醒，不是类型系统对字节是否提交的形式化证明。调用者仍必须等提交成功后才调用。


以下代码取自 `src/storage/cache.rs`（当前配套源码节选）：

```rust
use std::num::NonZeroUsize;
use std::sync::Arc;

use lru::LruCache;
use parking_lot::Mutex;

use crate::storage::io::PageBuf;
use crate::types::PageId;

/// Cache of clean, committed pages residing in the main `.db` file.
///
/// Invariant: Never holds uncommitted dirty pages. Eviction from `MainDbCache`
/// never performs disk writes and can never violate transaction atomicity.
pub struct MainDbCache {
    inner: Mutex<LruCache<PageId, Arc<PageBuf>>>,
}

impl MainDbCache {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(16)).unwrap();
        Self {
            inner: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn get(&self, id: PageId) -> Option<Arc<PageBuf>> {
        self.inner.lock().get(&id).cloned()
    }

    pub fn put_clean(&self, id: PageId, page: Arc<PageBuf>) {
        self.inner.lock().put(id, page);
    }

    pub fn invalidate(&self, id: PageId) {
        self.inner.lock().pop(&id);
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

/// Version-aware cache of committed WAL frame pages indexed by `(wal_generation, frame_no)`.
///
/// Because a WAL frame within a given `generation` is immutable once written,
/// concurrent MVCC readers at different `read_mark` snapshots can safely share
/// `WalFrameCache` without ever seeing each other's wrong page version.
pub struct WalFrameCache {
    inner: Mutex<LruCache<(u64, u64), Arc<PageBuf>>>,
}

impl WalFrameCache {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(16)).unwrap();
        Self {
            inner: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn get(&self, generation: u64, frame_no: u64) -> Option<Arc<PageBuf>> {
        self.inner.lock().get(&(generation, frame_no)).cloned()
    }

    pub fn put(&self, generation: u64, frame_no: u64, page: Arc<PageBuf>) {
        self.inner.lock().put((generation, frame_no), page);
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}
```


WAL generation 不能省略。举例：某一时刻日志的第 1 帧属于版本 A，checkpoint 完成后日志重置，新的第 1 帧属于版本 B。如果使用帧号作为唯一键，那么第二次查第 1 帧可能仍然返回 A。如果 generation 与 frame_no 联合唯一，两个值就不会混淆。第 22 章讨论重置时如何推进这一代数，并且确保旧读者不会访问已重置的日志。

代码中 LruCache 申请的容量下限为 16，所以教学示意的“缓存容量为 1”只是用来解释错误方案，并非对该实现最小容量的描述。现在即使进行超过容量的页面读取或写集操作，主库干净缓存的淘汰也不产生任何 write_at 调用。

### Pager 的只读路径与失效策略


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    pub fn main_cache(&self) -> &MainDbCache {
        &self.main_cache
    }

    pub fn wal_cache(&self) -> &WalFrameCache {
        &self.wal_cache
    }

    pub fn reload_header_from_main(&mut self) -> Result<()> {
        let len = self.storage.len()?;
        if len < PAGE_SIZE as u64 {
            return Err(Error::Corrupt("main database missing Page 1".into()));
        }
        let mut page1 = [0u8; PAGE_SIZE];
        self.storage.read_at(0, &mut page1)?;
        let mut hdr = DatabaseHeader::parse(&page1[..HEADER_SIZE])?;
        if len % PAGE_SIZE as u64 != 0 {
            return Err(Error::Corrupt(format!(
                "file size {len} is not a multiple of {PAGE_SIZE}-byte page size"
            )));
        }
        let phys = u32::try_from(len / PAGE_SIZE as u64)
            .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
        if !hdr.has_valid_db_size() {
            hdr.db_size_pages = phys;
        } else if hdr.db_size_pages > phys {
            return Err(Error::Corrupt(format!(
                "header declares {} pages, but file only holds {} pages",
                hdr.db_size_pages, phys
            )));
        }
        self.header = hdr;
        self.main_cache.clear();
        self.main_cache.put_clean(PageId::ROOT, Arc::new(page1));
        Ok(())
    }

    pub fn set_committed_header(&mut self, header: DatabaseHeader) {
        self.header = header;
    }

    /// Read a clean page directly from `MainDbCache` or underlying main `Storage`
    /// given an explicit `max_pages` bound.
    pub fn read_main_page_bounded(&self, id: PageId, max_pages: u32) -> Result<Arc<PageBuf>> {
        if id.get() > max_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds database page count {max_pages}"
            )));
        }
        if let Some(cached) = self.main_cache.get(id) {
            return Ok(cached);
        }
        let mut buf = [0u8; PAGE_SIZE];
        self.storage.read_at(id.file_offset(PAGE_SIZE), &mut buf)?;
        let arc = Arc::new(buf);
        self.main_cache.put_clean(id, Arc::clone(&arc));
        Ok(arc)
    }
}

impl PageReader for Pager {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        self.read_main_page_bounded(id, self.header.db_size_pages)
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

```


首先检查 id.get() 大于 max_pages 的情况，再尝试读取缓存。这里看似可以反过来——若已在缓存直接返回，岂不是更快？但旧页号可能在文件收缩后仍由某个旧 Arc 保持，其存在不意味着当前逻辑视图可以访问它。必须先检查上界，再查询缓存。

缓存未命中时，在栈上创建 `[0u8; PAGE_SIZE]`，读取完整页，再包装 Arc。若读取失败，函数不会安装一个部分填充的页面。若主数据库经过外部日志恢复或 checkpoint 更新，reload_header_from_main 读取新文件头、清空主库缓存、安装清洁的 Page 1。主库的缓存清理不能替代 WAL version cache 的代际处理，这两者各自有独立的意义。

Arc 的不可变性并不证明获取的页属于正确快照。当 checkpoint 将主库中的旧版本替换为新版本时，仍存活的读者怎样选择正确的版本、是否允许 checkpoint 推进，是 WAL 引擎与 Snapshot Registry 的职责。我们在第 3 章只建立可用的抽象，不提前给出没有证据的并发保证。

## 3.8 写集交易：先在内存中积累变化

早期 B-Tree 只需要知道“我能写几个逻辑页，而且在本次写操作中可以读到之前修改的页”，不需要知道如何处理断电恢复。我们引入 InMemoryWriteTx，它借用一个可变 Pager，持有逻辑头部副本和按 PageId 索引的私有写集。这不是最终 Database::Connection 的并发事务实现。


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
///
/// Introduced in Chapter 3 so early B-Tree and CRUD chapters already isolate uncommitted
/// writes inside a transaction write-set rather than mutating or evicting from `MainDbCache`.
/// Chapters 20–23 extend this exact boundary with Savepoints, Rollback Journal, and WAL.
pub struct InMemoryWriteTx<'p> {
    pager: &'p mut Pager,
    header: DatabaseHeader,
    dirty_pages: BTreeMap<PageId, Arc<PageBuf>>,
}

impl<'p> InMemoryWriteTx<'p> {
    pub fn begin(pager: &'p mut Pager) -> Self {
        let header = pager.header().clone();
        Self {
            pager,
            header,
            dirty_pages: BTreeMap::new(),
        }
    }

    pub fn dirty_pages(&self) -> &BTreeMap<PageId, Arc<PageBuf>> {
        &self.dirty_pages
    }

    /// Flush buffered dirty pages to `Pager`'s storage and update `MainDbCache`.
```


当 begin 开始时，克隆 DatabaseHeader，而不是引用或直接改 Pager 的 committed header。写事务内增加 db_size_pages 只改变该副本，因此逻辑页数也拥有自己的事务版本。借用 `&mut Pager` 使任何别的代码在这个教学事务存活期间都不能通过同一个 Rust 对象直接获得另一可变或只读 Pager 访问。

之后第 20–23 章将用独立会话、写者管理、读快照扩展这些原则。不要用这里只存在一个 &mut 引用的事实推导后来的所有连接都是串行且无脏读。真实连接事务的锁与状态必须按照运行时身份管理。

### 读取应优先看到本次写入


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
impl PageReader for InMemoryWriteTx<'_> {
    fn read_page(&self, id: PageId) -> Result<Arc<PageBuf>> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "{id} exceeds transaction page count {}",
                self.header.db_size_pages
            )));
        }
        if let Some(dirty) = self.dirty_pages.get(&id) {
            return Ok(Arc::clone(dirty));
        }
        self.pager
            .read_main_page_bounded(id, self.pager.page_count())
    }

    fn page_count(&self) -> u32 {
        self.header.db_size_pages
    }

    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
}

impl PageWriter for InMemoryWriteTx<'_> {
    fn write_page(&mut self, id: PageId, mut page: PageBuf) -> Result<()> {
        if id.get() > self.header.db_size_pages {
            return Err(Error::Corrupt(format!(
                "cannot write {id} beyond current page count {}",
                self.header.db_size_pages
            )));
        }
        if id.is_root_page() {
            self.header.encode(&mut page[..HEADER_SIZE])?;
        }
        self.dirty_pages.insert(id, Arc::new(page));
        Ok(())
    }

    fn extend_new_page(&mut self) -> Result<PageId> {
        let next = self
            .header
            .db_size_pages
            .checked_add(1)
            .ok_or_else(|| Error::Execution("database page count overflow".into()))?;
        let id = PageId::new(next).unwrap();
        self.header.db_size_pages = next;
        self.dirty_pages.insert(id, Arc::new([0u8; PAGE_SIZE]));
        Ok(id)
    }

    fn set_page_count(&mut self, count: u32) {
        self.header.db_size_pages = count;
        self.dirty_pages.retain(|pid, _| pid.get() <= count);
    }

    fn header_mut(&mut self) -> &mut DatabaseHeader {
        &mut self.header
    }
}
```


write_page 采用 PageBuf 值参数，这使调用者在写集外可以复制一个旧页、修改自己的数组，再把整个新页交给事务。写入根页时，需要把事务当前的 DatabaseHeader 编码进前缀，防止高层重建槽页时头部元数据被意外覆盖。若稍后事务又调整 header，正式写回时还会做最终编码。

extend_new_page 使用 checked_add，保证逻辑页数不回绕到零，并在写集中立即放入全零数组。因而同一事务可以直接读取自己的新页。未提交的新 PageId 不会被放入 MainDbCache，Pager 的 committed page count 也不会增加。

set_page_count 更新逻辑上界，并丢弃写集中已超出新上界的页面。它是低层能力；不能据此认定任何缩页行为都安全。树和 Freelist 必须首先确定那些页不再被引用，不允许随便调用 set_page_count 截掉某个有效的索引树。上层还需与日志协议协调截断，以及使可能缓存的旧页失效。

## 3.9 写回的顺序：有回滚内存，还没有崩溃原子性

教学阶段提供 `commit_in_place`。这一步将写集写回主文件，同步后更新干净缓存与提交头。它只是早期章节用于验证树结构的便捷机制，不能取代 Rollback Journal 或 WAL。


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
    pub fn commit_in_place(mut self) -> Result<()> {
        self.header.change_counter = self.header.change_counter.wrapping_add(1);
        self.header.version_valid_for = self.header.change_counter;

        let mut page1 = match self.dirty_pages.get(&PageId::ROOT) {
            Some(p) => **p,
            None => *self.pager.read_page(PageId::ROOT)?,
        };
        self.header.encode(&mut page1[..HEADER_SIZE])?;
        self.dirty_pages.insert(PageId::ROOT, Arc::new(page1));

        for (&pid, page) in &self.dirty_pages {
            if pid.get() <= self.header.db_size_pages {
                self.pager
                    .storage()
                    .write_at(pid.file_offset(PAGE_SIZE), page.as_ref())?;
            }
        }
        let target_len = (self.header.db_size_pages as u64) * (PAGE_SIZE as u64);
        self.pager.storage().set_len(target_len)?;
        self.pager.storage().sync()?;

        for (pid, page) in self.dirty_pages {
            if pid.get() <= self.header.db_size_pages {
                self.pager.main_cache().put_clean(pid, page);
            } else {
                self.pager.main_cache().invalidate(pid);
            }
        }
        self.pager.set_committed_header(self.header);
        Ok(())
    }

    /// Explicitly discard all uncommitted page mutations without touching main storage.
    pub fn rollback(self) {
        drop(self);
    }
}
```


我们按顺序读一下这段函数。第一步增加 change_counter，使 version_valid_for 与它相同；第二步取 Page 1 最新图像并编码 header；第三步顺序写入 dirty_pages；第四步调整文件长度；第五步同步；最终才更新主缓存与 Pager 提交版 header。

这个顺序对于“正常执行成功”的教学阶段足够直观，但请不要把它当作一个数据库崩溃恢复算法。它很明确地在同步之前覆盖主文件。如果 write_at 的第 N 次调用失败，已经写过的其他页可能留在 volatile，甚至部分已经写进 durable；如果断电发生在若干页覆盖后，主库可能同时包含新旧页。没有旧页日志或完整提交帧，就无法从这种状态恢复。

同样，当前示例在缩小逻辑页数时只针对迭代到的 dirty 页处理缓存项。历史清洁页的失效、回收后的重新分配、读取快照的保护都还需要完整事务引擎控制。读者不要在真实数据上通过这个教学型 commit_in_place 做事务安全保证。后续公开的 Database 提交走日志模式的实际路径，并且针对失败后的 RecoveryRequired 等状态进行回归验证。

rollback 更简单：丢弃事务写集及其 header 副本，没有任何 I/O。这个机制成立是因为前面一直坚持“dirty page 不进入 main cache，也不在提交前写回主库”。如果我们早先设计了一套会在淘汰时刷脏页的缓存，就无法用 drop 回滚事务。

## 3.10 验收：只在写集里增长的数据库


以下代码取自 `src/storage/pager.rs`（当前配套源码节选）：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::io::FaultInjectionStorage;

    #[test]
    fn pager_clean_cache_never_leaks_uncommitted_dirty_pages() {
        let fault = Arc::new(FaultInjectionStorage::new());
        let mut pager = Pager::open(fault.clone()).unwrap();
        assert_eq!(pager.page_count(), 1);

        // Start a write transaction, allocate 20 pages, modify Page 1, then drop/rollback.
        {
            let mut tx = InMemoryWriteTx::begin(&mut pager);
            for _ in 0..20 {
                let pid = tx.extend_new_page().unwrap();
                let mut buf = [0xABu8; PAGE_SIZE];
                buf[0] = 0x0D;
                tx.write_page(pid, buf).unwrap();
            }
            assert_eq!(tx.page_count(), 21);
            tx.rollback();
        }

        // Underlying storage and Pager clean cache must remain completely untouched at 1 page!
        assert_eq!(pager.page_count(), 1);
        assert_eq!(fault.durable_bytes().len(), PAGE_SIZE);
    }
}
```


运行已存在的单元测试：

```bash
cargo test --offline --locked pager_clean_cache_never_leaks_uncommitted_dirty_pages
```

根据代码可推导出测试经过的状态：

| 时刻 | Pager 已提交页数 | tx 逻辑页数 | durable 长度 |
| --- | --- | --- | --- |
| 初始化后 | 1 | 不存在 | 4096 |
| tx.begin | 1 | 1 | 4096 |
| 增加 20 页 | 1 | 21 | 4096 |
| rollback | 1 | 不存在 | 4096 |

测试在借用期间只访问 tx，借用结束后再重新访问 Pager。由于底层为 FaultInjectionStorage，持久化长度可直接读取。断言只验证此次分配和回滚的结果，而不是一个完整的崩溃事务矩阵。稍后的独立连接测试、WAL 并发测试与故障注入测试会对真正的提交路径施加更强约束。

阅读原测试时还可以看到注释与实际断言之间的差别：注释提到修改 Page 1，但循环实际上分配并写入新的页；测试断言页数与 durable 长度。没有对原第一页所有字节进行比较，因此补一个更精确的实验很有意义：记录 `fault.durable_bytes()`，在内存写集中修改某个已经存在的 Page 1 数据区，再 rollback，对比字节数组完全相等。不要仅比较长度，因为一整页覆盖后长度依然一样。

### 手工验证真实文件

```bash
d=$(mktemp -d)
cargo run --offline --locked -- "$d/fresh.db" ".dbinfo"
sqlite3 "$d/fresh.db" 'PRAGMA integrity_check; PRAGMA page_count;'
```

新建数据库的官方完整性检查应返回 ok，页数为 1。这里第一次读取 `.dbinfo` 的副作用是对不存在的路径初始化数据库，所以不能用它代替只读文件鉴定工具去操作没有备份的未知文件。真正的互操作通过“一端正常结束后，另一端读取”验证。若需要保留严格只读语义，应该添加一种单独的只读打开路径，而不是修改已经对外提供的数据库接口含义。

## 3.11 重构代价、开放问题与练习

此刻我们拥有了一个 PageReader API，相比直接给树传 File 对象，它使页面复制、缓存、I/O、传递所有权的边界更明确。然而这种抽象也有代价：

- Arc<PageBuf> 每个读图像包含分配和引用计数。大规模热点查询可能需要更专业的 pin/unpin 缓冲池，但后者必须保持相同的版本隔离语义。
- 事务写集保留所有修改页，占据的内存随事务大小线性增加。真实产品可采用有日志保护的 spill 策略，但决不能重新引入无保护的脏页直接淘汰写回。
- 文件后端使用 Unix FileExt、flock，移植到 Windows 时应为 Storage 编写相应实现，而不改变整个 B-Tree API。
- 故障注入模型提供了可重复的断电语义，并不能代表每一种实际文件系统、硬盘及写回策略。生产数据库需要更严谨的 fsync、目录同步和平台协议证明。
- 读取的 PageBuf 不拥有模式信息，验证到底哪些字节构成有效 B-Tree 交由 Cell/SlottedPage 层负责。Storage 不能猜测每一页的类型。

练习一：为 FaultInjectionStorage 实现一个只用于实验的写失败场景，设置第 2 次写失败，确认第一次写已出现在 volatile，未进行 sync 时 durable 仍保持旧图像。绘制各步状态，区分 Err 与断电事件。

练习二：把 16 个以上干净页面填入一个小容量 MainDbCache，持有其中一个 Arc 并触发淘汰；验证该 Arc 仍能访问旧数据。这个观察仅证明内存生命周期，不证明它是当前事务应选择的快照版本。

练习三：有两个读者一个写者的场景中，假设把 cache key 从 (generation, frame_no) 改为 frame_no。写下 checkpoint reset 前后的缓存查询反例，说明为什么 generation 是安全性的一部分。

练习四：阅读 Pager::open 的两条分支，再设计损坏文件长度（仅 99 字节、4097 字节）、文件声明 10 页但实际仅 1 页的反例。实验只能在临时文件中进行，并记录 Error 的实际类别与消息，不要在打开失败后修改原文件试图“修好”。

本章对应教学标签 `ch3`，配套源码中的接口在后续章节逐步扩展。我们现在有了可靠的页面读取边界、可替换的存储设备以及不会把未提交数据混入干净缓存的写集。下一章我们进入页面里真正的数据内容：用 SQLite 的特殊 Varint 编码表示小整数，用 Record header 与 serial type 将一行变化多端的 SQLite Value 变成跨语言可读的字节。

<!-- measured:3 -->

**本机实测**　Rust 初始化空库后，用 SQLite 依次检查完整性和总页数。

```text
ok
1
```

<!-- end:3 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch3`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch3
cargo test --offline --locked --test chapter_03
cargo test --offline --locked
```

下面是 `ch3` 中的 `tests/chapter_03.rs` 全文。

```rust
use mini_sqlite::storage::{MemoryStorage, PageReader, Pager};
use mini_sqlite::types::PageId;
use std::sync::Arc;
#[test]
fn root_and_bounds() {
    let p = Pager::open(Arc::new(MemoryStorage::new())).unwrap();
    assert_eq!(p.read_page(PageId::ROOT).unwrap()[100], 13);
    assert!(p.read_page(PageId::new(2).unwrap()).is_err());
}

#[test]
fn opened_log_rejects_a_second_owner() {
    use mini_sqlite::storage::FileStorage;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab-mini-wal");
    let log = FileStorage::open_sidecar(&path).unwrap();
    assert!(FileStorage::open_main_db(&path).is_err());
    drop(log);
    FileStorage::open_main_db(&path).unwrap();
}

#[test]
fn stale_page_count_is_not_authoritative_on_open_or_reload() {
    use mini_sqlite::storage::Storage;
    let backing = Arc::new(MemoryStorage::new());
    let mut p = Pager::open(backing.clone()).unwrap();
    let mut h = p.header().clone();
    backing.set_len(3 * 4096).unwrap();
    h.db_size_pages = 1;
    h.version_valid_for = h.change_counter.wrapping_add(1);
    let mut raw = [0; 100];
    h.encode(&mut raw).unwrap();
    backing.write_at(0, &raw).unwrap();
    p.reload_header_from_main().unwrap();
    assert_eq!(p.page_count(), 3);
    drop(p);
    let p = Pager::open(backing.clone()).unwrap();
    assert_eq!(p.page_count(), 3);
    assert!(p.read_page(PageId::new(3).unwrap()).is_ok());
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
