use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use parking_lot::Mutex;

use crate::catalog::{Catalog, SortOrder, TableMeta};
use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::format::record::encode_record;
use crate::planner::optimizer::{build_physical_plan, explain_plan};
use crate::sql::ast::{CreateIndexStmt, CreateTableStmt, Statement};
use crate::sql::binder::bind_select;
use crate::sql::parser::parse_statements;
use crate::storage::btree::balance::{
    free_table_btree, init_empty_table_root, table_btree_delete, table_btree_insert,
};
use crate::storage::btree::index::{free_index_btree, index_btree_insert, init_empty_index_root};
use crate::storage::btree::table::{allocate_table_rowid, scan_table_all};
use crate::storage::cache::{MainDbCache, WalFrameCache};
use crate::storage::io::{
    FileStorage, MemoryStorage, PAGE_SIZE, Storage, StorageLease, sync_parent_dir,
};
use crate::storage::pager::{PageReader, PageWriter, Pager};
use crate::transaction::journal::{
    RollbackCommitFailure, commit_with_rollback_journal_staged, recover_hot_journal,
};
use crate::transaction::statement::{StatementGuard, WriteTransaction};
use crate::transaction::wal::{
    CheckpointMode, CheckpointResult, FrameNo, WalEngine, WalReadSnapshot,
};
use crate::types::{PageId, RowId, Value};
use crate::vdbe::compiler::compile_plan_to_bytecode;
use crate::vdbe::dml::{DmlVm, compile_dml};
use crate::vdbe::opcode::format_bytecode;
use crate::vdbe::vm::{QueryResult, execute_physical_plan};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    RollbackJournal,
    Wal,
}

/// Opaque per-session explicit transaction owned by a `Connection` or default `Database` session.
pub struct ActiveTxHandle {
    tx: WriteTransaction,
    base_wal_frame: Option<FrameNo>,
    base_version: u64,
    has_written: bool,
    writer_lease: Option<Arc<Mutex<bool>>>,
}

impl Drop for ActiveTxHandle {
    fn drop(&mut self) {
        if let Some(ref lease) = self.writer_lease {
            *lease.lock() = false;
        }
    }
}

type ActiveTx = ActiveTxHandle;

/// High-level thread-safe embedded SQL database supporting:
/// - Level-2 SQLite 3 offline bidirectional interoperability
/// - Rollback Journal (`-mini-journal`) AND WAL + MVCC Snapshot Isolation (`-mini-wal`)
/// - RAII `StatementGuard` Savepoints (`ABORT` conflict semantics)
/// - Full SQL DDL/DML/JOIN/GROUP BY/ORDER BY/EXPLAIN/PRAGMA
#[derive(Clone)]
pub struct Database {
    inner: Arc<DbInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseState {
    Ready,
    RecoveryRequired,
}

struct DbInner {
    db_path: Option<PathBuf>,
    main_db: Arc<dyn Storage>,
    journal_storage: Arc<dyn Storage>,
    wal_storage: Arc<dyn Storage>,
    main_cache: Arc<MainDbCache>,
    wal: Arc<WalEngine>,
    mode: Mutex<JournalMode>,
    db_state: Mutex<DatabaseState>,
    writer_busy: Arc<Mutex<bool>>,
    committed_version: AtomicU64,
    active_tx: Mutex<Option<ActiveTx>>,
    // Allow best-effort final-owner file handoff on drop, except when a
    // consuming checked close has already attempted it.
    auto_handoff_on_drop: bool,
}

impl DbInner {
    fn prepare_handoff(&self) -> Result<()> {
        let writer_busy = self.writer_busy.lock();
        // Check recovery state under the writer gate: an earlier writer may
        // have failed while we were waiting to acquire it.
        if *self.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database requires recovery; handoff blocked".into(),
            ));
        }
        if *writer_busy || self.wal.active_reader_count() > 0 {
            return Err(Error::DatabaseLocked);
        }
        self.main_db.verify_identity()?;
        self.journal_storage.verify_identity()?;
        self.wal_storage.verify_identity()?;
        // An observed zero-length rollback journal alone does not prove the
        // truncation reached durable media. Never hand off if a hot journal
        // remains, and sync the empty log before any competing log protocol.
        if self.journal_storage.len()? != 0 {
            return Err(Error::Transaction(
                "rollback journal is not empty; reopen mini-sqlite for recovery".into(),
            ));
        }
        self.journal_storage.sync()?;
        let res = self.wal.checkpoint(CheckpointMode::Truncate)?;
        if res.busy || res.log_frames > 0 || self.wal.active_reader_count() > 0 {
            return Err(Error::DatabaseLocked);
        }
        self.main_db.sync()?;
        if let Some(ref p) = self.db_path {
            sync_parent_dir(p)?;
        }
        Ok(())
    }
}

impl Drop for DbInner {
    fn drop(&mut self) {
        // Drop of the last owner rolls back the default session; it must
        // never auto-commit. Detached snapshots may still keep logs needed.
        self.active_tx.get_mut().take();
        // A normal file-backed close attempts the handoff as a convenience,
        // but Drop cannot report I/O failures. Caller-supplied storages retain
        // explicit crash-test/embedding semantics (no implicit checkpoint).
        if self.auto_handoff_on_drop && self.db_path.is_some() {
            let _ = self.prepare_handoff();
        }
    }
}

impl Database {
    /// Open or create a file-backed database (acquiring OS `flock`, rejecting external SQLite journals,
    /// and recovering any leftover `-mini-journal` or `-mini-wal`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let requested = path.as_ref();
        // Inspect and lock both existing logs before creating missing files.
        // A rejected alias or a busy log must not initialize a new database.
        let resolved = match requested.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                // Earlier releases could have written logs beside the alias.
                for suffix in ["-mini-journal", "-mini-wal"] {
                    let alias = sidecar_path(requested, suffix);
                    if let Some(log) = FileStorage::existing_sidecar(&alias)?
                        && !log.is_empty()?
                    {
                        return Err(Error::ExternalJournalPresent(alias.display().to_string()));
                    }
                }
                requested.canonicalize()?
            }
            Ok(_) => requested.to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => requested.to_owned(),
            Err(e) => return Err(e.into()),
        };
        let j_path = sidecar_path(&resolved, "-mini-journal");
        let w_path = sidecar_path(&resolved, "-mini-wal");
        let journal = FileStorage::existing_sidecar(&j_path)?;
        let wal = FileStorage::existing_sidecar(&w_path)?;
        let file = FileStorage::open_main_db(requested)?;
        let db_path = file.path().to_owned();
        if resolved.canonicalize()? != db_path {
            return Err(Error::DatabaseLocked);
        }
        let open_log = |log: Option<FileStorage>, suffix: &str| -> Result<Arc<dyn Storage>> {
            let path = sidecar_path(&db_path, suffix);
            match log {
                Some(log) if log.path() == path => Ok(Arc::new(log)),
                Some(_) => Err(Error::DatabaseLocked),
                None => Ok(Arc::new(FileStorage::open_sidecar(path)?)),
            }
        };
        let main_db: Arc<dyn Storage> = Arc::new(file);
        let journal_storage = open_log(journal, "-mini-journal")?;
        let wal_storage = open_log(wal, "-mini-wal")?;

        // Establish the directory entries for the main file and both private
        // logs before acknowledging any write to them.
        sync_parent_dir(&db_path)?;
        Self::init_with_storages(
            Some(db_path),
            main_db,
            journal_storage,
            wal_storage,
            JournalMode::RollbackJournal,
        )
    }

    /// Open a pure in-memory database (`:memory:`).
    pub fn open_in_memory() -> Result<Self> {
        Self::init_with_storages(
            None,
            Arc::new(MemoryStorage::new()),
            Arc::new(MemoryStorage::new()),
            Arc::new(MemoryStorage::new()),
            JournalMode::RollbackJournal,
        )
    }

    /// Open a `Database` backed by caller-supplied `Storage` backends (ideal for `FaultInjectionStorage` tests).
    pub fn open_with_storages(
        main_db: Arc<dyn Storage>,
        journal_storage: Arc<dyn Storage>,
        wal_storage: Arc<dyn Storage>,
        mode: JournalMode,
    ) -> Result<Self> {
        Self::init_with_storages(None, main_db, journal_storage, wal_storage, mode)
    }

    fn init_with_storages(
        db_path: Option<PathBuf>,
        main_db: Arc<dyn Storage>,
        journal_storage: Arc<dyn Storage>,
        wal_storage: Arc<dyn Storage>,
        mode: JournalMode,
    ) -> Result<Self> {
        let lease = StorageLease::acquire(&[&main_db, &journal_storage, &wal_storage])?;
        // 1. Recover any leftover Hot Rollback Journal BEFORE reading Page 1!
        // A legal mode transition clears and syncs the old log before the
        // new persistence protocol can write. Simultaneous nonempty logs
        // mean ambiguous history (e.g. an older buggy executable); never
        // guess their relative ordering or modify either before diagnosis.
        if wal_storage.len()? > 0 && journal_storage.len()? > 0 {
            return Err(Error::Corrupt(
                "both rollback journal and WAL are nonempty; preserving both logs".into(),
            ));
        }
        // Always establish durable journal cleanliness: even a currently
        // empty main file must not bypass a potentially HOT journal.
        let _ = recover_hot_journal(main_db.as_ref(), journal_storage.as_ref())?;

        // 2. Recover WAL first, using only the count of complete main pages.
        // The physical main file may contain Page 1 from a newer checkpoint
        // without the file extension referenced by that header.
        let physical_pages = u32::try_from(main_db.len()? / PAGE_SIZE as u64)
            .map_err(|_| Error::Corrupt("main page count exceeds u32".into()))?;
        let main_cache = Arc::new(MainDbCache::new(512));
        let wal_cache = Arc::new(WalFrameCache::new(512));
        let wal = Arc::new(WalEngine::open_leased(
            Arc::clone(&main_db),
            Arc::clone(&wal_storage),
            Arc::clone(&main_cache),
            Arc::clone(&wal_cache),
            physical_pages,
            lease,
        )?);

        // 3. With a committed WAL, validate the merged view rather than the
        // (possibly torn/incomplete) standalone file. Otherwise retain the
        // strict Pager path, including initialization of an empty database.
        if wal.committed_frame() > 0 {
            wal.validate_recovered_overlay()?;
        } else {
            let pager = Pager::open(Arc::clone(&main_db))?;
            main_cache.put_clean(PageId::ROOT, pager.read_page(PageId::ROOT)?);
            wal.sync_main_db_pages(pager.page_count());
        }

        // 4. Fail-safe: validate sqlite_schema compatibility right on open.
        {
            let snap = wal.begin_read()?;
            let _ = Catalog::load(&snap)?;
        }

        // P0-1 fix: if recovered WAL contains committed frames, stay in WAL mode so
        // subsequent commits NEVER bypass uncheckpointed WAL frames!
        let effective_mode = if wal.committed_frame() > 0 {
            JournalMode::Wal
        } else {
            mode
        };

        Ok(Self {
            inner: Arc::new(DbInner {
                db_path,
                main_db,
                journal_storage,
                wal_storage,
                main_cache,
                wal,
                mode: Mutex::new(effective_mode),
                db_state: Mutex::new(DatabaseState::Ready),
                writer_busy: Arc::new(Mutex::new(false)),
                committed_version: AtomicU64::new(0),
                active_tx: Mutex::new(None),
                auto_handoff_on_drop: true,
            }),
        })
    }

    pub fn set_journal_mode(&self, mode: JournalMode) -> Result<()> {
        // Check RecoveryRequired while holding the writer gate. Otherwise a
        // failed commit could change state between the check and acquiring it.
        let writer_busy = self.inner.writer_busy.lock();
        if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database requires recovery; journal mode switch blocked".into(),
            ));
        }
        if *writer_busy {
            return Err(Error::DatabaseLocked);
        }
        let mut cur = self.inner.mode.lock();
        if *cur != mode {
            if self.inner.wal.active_reader_count() > 0 {
                return Err(Error::DatabaseLocked);
            }
            // Mode switching must never carry a previous HOT rollback log
            // into a new persistence protocol.
            let clean = self.inner.journal_storage.len().and_then(|len| {
                if len != 0 {
                    Err(Error::Transaction(
                        "rollback journal requires recovery".into(),
                    ))
                } else {
                    self.inner.journal_storage.sync()
                }
            });
            if let Err(error) = clean {
                *self.inner.db_state.lock() = DatabaseState::RecoveryRequired;
                return Err(error);
            }
        }
        if *cur == JournalMode::Wal && mode == JournalMode::RollbackJournal {
            // P0-4 fix: NEVER switch away from WAL while active readers block Truncate Checkpoint!
            let res = self.inner.wal.checkpoint(CheckpointMode::Truncate)?;
            if res.busy || res.log_frames > 0 {
                return Err(Error::DatabaseLocked);
            }
        }
        *cur = mode;
        Ok(())
    }

    /// Create an independent SQL `Connection` with its own isolated `BEGIN`/`COMMIT` state.
    pub fn connect(&self) -> crate::connection::Connection {
        crate::connection::Connection::new(self.clone())
    }

    pub(crate) fn begin_session_tx(&self) -> Result<ActiveTxHandle> {
        let base_version = self.inner.committed_version.load(AtomicOrdering::SeqCst);
        let snap = Arc::new(self.begin_read_snapshot()?);
        let mark = snap.read_mark();
        let catalog = Catalog::load(snap.as_ref())?;
        let tx = WriteTransaction::new(snap, catalog);
        Ok(ActiveTxHandle {
            tx,
            base_wal_frame: Some(mark),
            base_version,
            has_written: false,
            writer_lease: None,
        })
    }

    fn upgrade_session_to_writer(&self, handle: &mut ActiveTxHandle) -> Result<()> {
        if handle.has_written {
            return Ok(());
        }
        if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database is in RecoveryRequired state; writes blocked".into(),
            ));
        }
        {
            let mut busy = self.inner.writer_busy.lock();
            if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
                return Err(Error::Transaction(
                    "database is in RecoveryRequired state; writes blocked".into(),
                ));
            }
            if *busy {
                return Err(Error::DatabaseLocked);
            }
            if handle.base_version != self.inner.committed_version.load(AtomicOrdering::SeqCst) {
                return Err(Error::BusySnapshot);
            }
            *busy = true;
        }
        handle.has_written = true;
        handle.writer_lease = Some(Arc::clone(&self.inner.writer_busy));
        Ok(())
    }

    pub(crate) fn commit_session_tx(&self, handle: &mut ActiveTxHandle) -> Result<()> {
        if !handle.has_written {
            return Ok(());
        }
        self.commit_write_tx(&mut handle.tx, handle.base_wal_frame)
    }

    pub(crate) fn execute_in_session_tx(
        &self,
        handle: &mut ActiveTxHandle,
        stmt: &Statement,
    ) -> Result<QueryResult> {
        if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database is in RecoveryRequired state; session SQL blocked".into(),
            ));
        }
        match stmt {
            Statement::Select(sel) => {
                let bound = bind_select(&handle.tx.catalog, sel)?;
                let plan = build_physical_plan(&handle.tx.catalog, &bound);
                execute_physical_plan(&handle.tx, &plan, bound.tables.len())
            }
            Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropTable { .. }
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                self.upgrade_session_to_writer(handle)?;
                let mut guard = StatementGuard::begin(&mut handle.tx);
                apply_dml_or_ddl(guard.tx_mut(), stmt)?;
                guard.commit();
                Ok(QueryResult::empty())
            }
            Statement::Explain(inner) => explain_with_catalog(&handle.tx.catalog, inner),
            _ => self.execute_autocommit_statement(stmt),
        }
    }

    /// Execute a single statement in an isolated autocommit context, NEVER reading `Database::active_tx`.
    pub(crate) fn execute_autocommit_statement(&self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::Pragma { name, value } => self.execute_pragma(name, value.as_deref()),
            Statement::Explain(inner) => self.execute_explain(inner),
            Statement::Select(sel) => {
                let snap = self.begin_read_snapshot()?;
                let catalog = Catalog::load(&snap)?;
                let bound = bind_select(&catalog, sel)?;
                let plan = build_physical_plan(&catalog, &bound);
                execute_physical_plan(&snap, &plan, bound.tables.len())
            }
            Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropTable { .. }
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                let mut handle = self.begin_session_tx()?;
                self.upgrade_session_to_writer(&mut handle)?;
                apply_dml_or_ddl(&mut handle.tx, stmt)?;
                self.commit_write_tx(&mut handle.tx, handle.base_wal_frame)?;
                Ok(QueryResult::empty())
            }
            _ => Err(Error::Transaction(
                "explicit transaction control must be executed on a session".into(),
            )),
        }
    }

    pub fn journal_mode(&self) -> JournalMode {
        *self.inner.mode.lock()
    }

    /// Acquire an isolated MVCC read snapshot (automatically unregistered on `Drop`).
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

    /// Check whether a read snapshot may legally upgrade to a write transaction (`BusySnapshot` on conflict).
    pub fn check_snapshot_upgrade(&self, snap: &WalReadSnapshot) -> Result<()> {
        self.inner.wal.validate_write_upgrade(snap.read_mark())
    }

    /// Perform a WAL checkpoint respecting all active readers in the Snapshot Registry.
    pub fn wal_checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        let writer_busy = self.inner.writer_busy.lock();
        if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
            return Err(Error::Transaction(
                "database requires recovery; checkpoint blocked".into(),
            ));
        }
        if *writer_busy {
            return Err(Error::DatabaseLocked);
        }
        self.inner.wal.checkpoint(mode)
    }

    pub fn active_reader_count(&self) -> usize {
        self.inner.wal.active_reader_count()
    }

    /// Synchronize the committed main database and both private logs. This
    /// is only a preparation barrier: callers must release ALL handles and
    /// snapshots before opening the file with official SQLite.
    /// Use close_for_handoff when an exclusive checked close is required.
    pub fn prepare_for_sqlite3(&self) -> Result<()> {
        self.inner.prepare_handoff()
    }

    /// Consume the last Database or Connection-owned handle and return any
    /// handoff failure. Active transactions, readers and other Database
    /// owners are rejected; no uncommitted transaction is ever committed.
    /// A failure does not authorize opening the file in SQLite.
    pub fn close_for_handoff(self) -> Result<()> {
        let mut inner = Arc::try_unwrap(self.inner).map_err(|_| Error::DatabaseLocked)?;
        // Do not silently retry a failed explicit close in Drop. Reopening
        // mini-sqlite later will recover its private logs.
        inner.auto_handoff_on_drop = false;
        if inner.active_tx.get_mut().is_some() {
            return Err(Error::DatabaseLocked);
        }
        inner.prepare_handoff()
    }

    /// Read the schema visible to the default SQL session, including uncommitted
    /// DDL and the catalog of a read-only transaction's original snapshot.
    pub(crate) fn session_catalog(&self) -> Result<Catalog> {
        let active = self.inner.active_tx.lock();
        if let Some(ref handle) = *active {
            if *self.inner.db_state.lock() == DatabaseState::RecoveryRequired {
                return Err(Error::Transaction(
                    "database is in RecoveryRequired state; session SQL blocked".into(),
                ));
            }
            return Ok(handle.tx.catalog.clone());
        }
        drop(active);
        let snap = self.begin_read_snapshot()?;
        Catalog::load(&snap)
    }

    /// Execute one or more semicolon-delimited SQL statements, returning the last
    /// result table (including a query with columns but zero rows). Statements
    /// without a result table, such as COMMIT, do not replace a previous result.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        let stmts = parse_statements(sql)?;
        let mut last = QueryResult::empty();
        for stmt in stmts {
            let result = self.execute_statement(&stmt)?;
            if !result.columns.is_empty() {
                last = result;
            }
        }
        Ok(last)
    }

    pub fn execute_statement(&self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::Begin => {
                let mut active = self.inner.active_tx.lock();
                if active.is_some() {
                    return Err(Error::Transaction(
                        "cannot start a transaction within a transaction".into(),
                    ));
                }
                *active = Some(self.begin_session_tx()?);
                Ok(QueryResult::empty())
            }
            Statement::Commit => {
                let active_opt = self.inner.active_tx.lock().take();
                let Some(mut active) = active_opt else {
                    return Err(Error::Transaction("no active transaction to commit".into()));
                };
                self.commit_session_tx(&mut active)?;
                Ok(QueryResult::empty())
            }
            Statement::Rollback => {
                let active_opt = self.inner.active_tx.lock().take();
                if active_opt.is_none() {
                    return Err(Error::Transaction(
                        "no active transaction to rollback".into(),
                    ));
                }
                Ok(QueryResult::empty())
            }
            _ => {
                let mut active = self.inner.active_tx.lock();
                if let Some(ref mut atx) = *active {
                    self.execute_in_session_tx(atx, stmt)
                } else {
                    drop(active);
                    self.execute_autocommit_statement(stmt)
                }
            }
        }
    }

    fn execute_pragma(&self, name: &str, value: Option<&str>) -> Result<QueryResult> {
        match name.to_ascii_lowercase().as_str() {
            "journal_mode" => {
                if let Some(v) = value {
                    match v.to_ascii_lowercase().as_str() {
                        "wal" => self.set_journal_mode(JournalMode::Wal)?,
                        "delete" | "journal" => {
                            self.set_journal_mode(JournalMode::RollbackJournal)?
                        }
                        other => {
                            return Err(Error::Execution(format!(
                                "unsupported journal_mode '{other}'"
                            )));
                        }
                    }
                }
                let mode_str = match self.journal_mode() {
                    JournalMode::Wal => "wal",
                    JournalMode::RollbackJournal => "delete",
                };
                Ok(QueryResult {
                    columns: vec!["journal_mode".into()],
                    rows: vec![vec![Value::Text(mode_str.into())]],
                })
            }
            "wal_checkpoint" => {
                let mode = match value.map(|s| s.to_ascii_uppercase()).as_deref() {
                    Some("TRUNCATE") => CheckpointMode::Truncate,
                    None | Some("PASSIVE") => CheckpointMode::Passive,
                    Some(other) => {
                        return Err(Error::UnsupportedFeature(format!(
                            "unsupported wal_checkpoint mode '{other}'"
                        )));
                    }
                };
                let res = self.wal_checkpoint(mode)?;
                Ok(QueryResult {
                    columns: vec!["busy".into(), "log".into(), "checkpointed".into()],
                    rows: vec![vec![
                        Value::Integer(if res.busy { 1 } else { 0 }),
                        Value::Integer(res.log_frames as i64),
                        Value::Integer(res.checkpointed_frames as i64),
                    ]],
                })
            }
            "integrity_check" => {
                let snap = self.begin_read_snapshot()?;
                let problems = crate::integrity::run_integrity_check(&snap)?;
                let rows = if problems.is_empty() {
                    vec![vec![Value::Text("ok".into())]]
                } else {
                    problems.into_iter().map(|p| vec![Value::Text(p)]).collect()
                };
                Ok(QueryResult {
                    columns: vec!["integrity_check".into()],
                    rows,
                })
            }
            _ => Ok(QueryResult::empty()),
        }
    }

    fn execute_explain(&self, inner: &Statement) -> Result<QueryResult> {
        let snap = self.begin_read_snapshot()?;
        let catalog = Catalog::load(&snap)?;
        explain_with_catalog(&catalog, inner)
    }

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
                self.inner.wal.sync_main_db_pages(tx.header.db_size_pages);
                self.inner
                    .committed_version
                    .fetch_add(1, AtomicOrdering::SeqCst);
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
                self.inner
                    .committed_version
                    .fetch_add(1, AtomicOrdering::SeqCst);
                Ok(())
            }
        }
    }

    /// Expose direct read-only inspection of `wal_storage` (used by crash recovery tests).
    pub fn wal_storage(&self) -> &Arc<dyn Storage> {
        &self.inner.wal_storage
    }

    /// Expose direct inspection of `main_db` (used by crash recovery tests).
    pub fn main_storage(&self) -> &Arc<dyn Storage> {
        &self.inner.main_db
    }

    /// Expose direct inspection of `journal_storage` (used by crash recovery tests).
    pub fn journal_storage(&self) -> &Arc<dyn Storage> {
        &self.inner.journal_storage
    }
}

fn explain_with_catalog(catalog: &Catalog, inner: &Statement) -> Result<QueryResult> {
    let combined = match inner {
        Statement::Select(sel) => {
            let bound = bind_select(catalog, sel)?;
            let plan = build_physical_plan(catalog, &bound);
            let plan_text = explain_plan(&plan, 0);
            let compiled = compile_plan_to_bytecode(&plan, bound.tables.len());
            format!(
                "-- Physical Plan --\n{plan_text}\n-- VDBE Bytecode --\n{}",
                format_bytecode(&compiled.ops)
            )
        }
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            format!(
                "-- DML Bytecode --\n{}",
                compile_dml(catalog, inner)?.explain()
            )
        }
        _ => {
            return Err(Error::Execution(
                "EXPLAIN supports SELECT, INSERT, UPDATE, DELETE".into(),
            ));
        }
    };
    Ok(QueryResult {
        columns: vec!["plan".into()],
        rows: combined
            .lines()
            .map(|line| vec![Value::Text(line.to_string())])
            .collect(),
    })
}

fn apply_dml_or_ddl(tx: &mut WriteTransaction, stmt: &Statement) -> Result<()> {
    match stmt {
        Statement::CreateTable(ct) => exec_create_table(tx, ct),
        Statement::CreateIndex(ci) => exec_create_index(tx, ci),
        Statement::DropTable { name, if_exists } => exec_drop_table(tx, name, *if_exists),
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            let program = compile_dml(&tx.catalog, stmt)?;
            DmlVm::new(program, tx)?.run()
        }
        _ => unreachable!(),
    }
}

fn exec_create_table(tx: &mut WriteTransaction, stmt: &CreateTableStmt) -> Result<()> {
    if tx
        .catalog
        .indexes
        .iter()
        .any(|i| i.name.eq_ignore_ascii_case(&stmt.name))
    {
        return Err(Error::Schema(format!("index {} already exists", stmt.name)));
    }
    if tx.catalog.find_table(&stmt.name).is_some() {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("table {} already exists", stmt.name)));
    }
    if stmt.name.to_ascii_lowercase().starts_with("sqlite_") || stmt.columns.is_empty() {
        return Err(Error::Schema(format!(
            "invalid user table definition: {}",
            stmt.name
        )));
    }
    let mut seen_cols = HashSet::new();
    let pk_count = stmt.columns.iter().filter(|c| c.primary_key).count();
    for col in &stmt.columns {
        if !seen_cols.insert(col.name.to_ascii_lowercase()) {
            return Err(Error::Schema(format!(
                "duplicate column name: {}",
                col.name
            )));
        }
        let is_rowid_alias =
            col.primary_key && pk_count == 1 && col.declared_type.eq_ignore_ascii_case("INTEGER");
        if col.unique || (col.primary_key && !is_rowid_alias) {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for UNIQUE or non-rowid PRIMARY KEY on '{}.{}' is not supported (use INTEGER PRIMARY KEY or CREATE UNIQUE INDEX)",
                stmt.name, col.name
            )));
        }
    }
    let root = init_empty_table_root(tx)?;
    let schema_rowid = allocate_table_rowid(tx, PageId::ROOT)?;

    let schema_rec = encode_record(&[
        Value::Text("table".into()),
        Value::Text(stmt.name.clone()),
        Value::Text(stmt.name.clone()),
        Value::Integer(root.get() as i64),
        Value::Text(stmt.raw_sql.clone()),
    ])?;
    table_btree_insert(tx, PageId::ROOT, schema_rowid, &schema_rec, false)?;
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;
    Ok(())
}

fn exec_create_index(tx: &mut WriteTransaction, stmt: &CreateIndexStmt) -> Result<()> {
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();
    if tx.catalog.find_table(&stmt.name).is_some() {
        return Err(Error::Schema(format!("table {} already exists", stmt.name)));
    }
    if tx
        .catalog
        .indexes
        .iter()
        .any(|i| i.name.eq_ignore_ascii_case(&stmt.name))
    {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("index {} already exists", stmt.name)));
    }
    if stmt.name.to_ascii_lowercase().starts_with("sqlite_") || stmt.columns.is_empty() {
        return Err(Error::Schema(format!(
            "invalid user index definition: {}",
            stmt.name
        )));
    }
    for (name, _) in &stmt.columns {
        if table.find_column(name).is_none() {
            return Err(Error::Schema(format!(
                "no such column: {}.{name}",
                table.name
            )));
        }
    }

    let root = init_empty_index_root(tx)?;
    let schema_rowid = allocate_table_rowid(tx, PageId::ROOT)?;
    let schema_rec = encode_record(&[
        Value::Text("index".into()),
        Value::Text(stmt.name.clone()),
        Value::Text(table.name.clone()),
        Value::Integer(root.get() as i64),
        Value::Text(stmt.raw_sql.clone()),
    ])?;
    table_btree_insert(tx, PageId::ROOT, schema_rowid, &schema_rec, false)?;
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;

    // Backfill all existing rows into the new Index B-Tree!
    let idx_meta = tx
        .catalog
        .indexes
        .iter()
        .find(|i| i.name.eq_ignore_ascii_case(&stmt.name))
        .unwrap()
        .clone();
    let orders: Vec<SortOrder> = idx_meta.columns.iter().map(|c| c.order).collect();
    let existing = scan_table_all(tx, table.root_page)?;
    for (rid, row_vals) in existing {
        let row_vals = table.materialize_row(row_vals)?;
        let key_cols = extract_index_cols(&table, &idx_meta.columns, rid, &row_vals);
        index_btree_insert(tx, root, &key_cols, rid, &orders, idx_meta.unique)?;
    }
    Ok(())
}

fn exec_drop_table(tx: &mut WriteTransaction, name: &str, if_exists: bool) -> Result<()> {
    let Some(table) = tx.catalog.find_table(name).cloned() else {
        if if_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("no such table: {name}")));
    };
    // P0-5 fix: reclaim EVERY B-Tree & Overflow page of all secondary indexes and the table itself!
    let indexes: Vec<_> = tx.catalog.indexes_for_table(&table.name).cloned().collect();
    for ix in &indexes {
        free_index_btree(tx, ix.root_page)?;
        if !table_btree_delete(tx, PageId::ROOT, ix.schema_rowid)? {
            return Err(Error::Corrupt(format!(
                "missing schema row for index '{}'",
                ix.name
            )));
        }
    }
    free_table_btree(tx, table.root_page)?;
    if !table_btree_delete(tx, PageId::ROOT, table.schema_rowid)? {
        return Err(Error::Corrupt(format!(
            "missing schema row for table '{}'",
            table.name
        )));
    }
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;
    Ok(())
}

fn extract_index_cols(
    table: &TableMeta,
    ix_cols: &[crate::catalog::IndexColumnMeta],
    rowid: RowId,
    row_vals: &[Value],
) -> Vec<Value> {
    ix_cols
        .iter()
        .map(|ic| {
            if table.rowid_alias_col == Some(ic.table_col_idx) {
                Value::Integer(rowid.get())
            } else {
                row_vals
                    .get(ic.table_col_idx)
                    .cloned()
                    .unwrap_or(Value::Null)
            }
        })
        .collect()
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[allow(dead_code)]
fn _keep_header_import() -> usize {
    let _ = DatabaseHeader::new_default(1);
    let _ = PAGE_SIZE;
    HEADER_SIZE
}
