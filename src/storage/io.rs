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

    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Thread-safe `pread`/`pwrite` file storage with optional `flock` exclusive advisory lock.
pub struct FileStorage {
    file: File,
    path: PathBuf,
    holds_flock: bool,
}

impl FileStorage {
    /// Open or create a main SQLite `.db` file:
    /// 1. Rejects opening if external official SQLite `-wal`, `-shm`, or `-journal` files exist.
    /// 2. Acquires an OS-level non-blocking exclusive advisory lock (`flock`).
    pub fn open_main_db(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        Self::reject_external_sqlite_sidecars(&path)?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&path)?;

        let fd = file.as_raw_fd();
        // SAFETY: `fd` is a valid open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(Error::DatabaseLocked);
            }
            return Err(Error::Io(err));
        }

        // flock identifies the inode, while log names use paths. Resolve
        // symlinks and verify that the name still refers to the locked file.
        let path = path.canonicalize()?;
        let locked = file.metadata()?;
        let named = path.metadata()?;
        if (locked.dev(), locked.ino()) != (named.dev(), named.ino()) {
            return Err(Error::DatabaseLocked);
        }
        if locked.nlink() != 1 {
            return Err(Error::UnsupportedFeature(
                "multiple hard links would permit independent recovery logs".into(),
            ));
        }
        Self::reject_external_sqlite_sidecars(&path)?;
        Ok(Self {
            file,
            path,
            holds_flock: true,
        })
    }

    /// Open or create a `mini-sqlite` internal sidecar file (`-mini-journal` or `-mini-wal`).
    pub fn open_sidecar(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&path)?;
        Ok(Self {
            file,
            path,
            holds_flock: false,
        })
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

impl Drop for FileStorage {
    fn drop(&mut self) {
        if self.holds_flock {
            let fd = self.file.as_raw_fd();
            // SAFETY: `fd` remains valid until `self.file` drops right after `Drop::drop`.
            unsafe {
                let _ = libc::flock(fd, libc::LOCK_UN);
            }
        }
    }
}

impl Storage for FileStorage {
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
        g.fail_on_len = None;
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
        g.fail_on_len = None;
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

    /// Trigger an I/O error on the nth future file-size query.
    pub fn set_fail_on_len(&self, nth: Option<usize>) {
        let mut g = self.inner.lock();
        g.len_count = 0;
        g.fail_on_len = nth;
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
        let mut g = self.inner.lock();
        g.len_count += 1;
        if g.fail_on_len == Some(g.len_count) {
            return Err(Error::Io(io::Error::other("injected len failure")));
        }
        Ok(g.volatile.len() as u64)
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
