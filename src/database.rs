use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::catalog::{Catalog, SortOrder, TableMeta};
use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_SIZE};
use crate::format::record::encode_record;
use crate::planner::optimizer::{build_physical_plan, explain_plan};
use crate::sql::affinity::apply_affinity;
use crate::sql::ast::{
    CreateIndexStmt, CreateTableStmt, DeleteStmt, Expr, InsertStmt, Statement, UpdateStmt,
};
use crate::sql::binder::{BoundTable, bind_expr, bind_select};
use crate::sql::parser::parse_statements;
use crate::storage::btree::balance::{
    free_table_btree, init_empty_table_root, table_btree_delete, table_btree_insert,
};
use crate::storage::btree::index::{
    free_index_btree, index_btree_delete, index_btree_insert, init_empty_index_root,
};
use crate::storage::btree::table::{max_table_rowid, scan_table_all};
use crate::storage::cache::{MainDbCache, WalFrameCache};
use crate::storage::io::{FileStorage, MemoryStorage, PAGE_SIZE, Storage, sync_parent_dir};
use crate::storage::pager::{PageReader, PageWriter, Pager};
use crate::transaction::journal::{commit_with_rollback_journal, recover_hot_journal};
use crate::transaction::statement::{StatementGuard, WriteTransaction};
use crate::transaction::wal::{CheckpointMode, CheckpointResult, FrameNo, WalEngine, WalReadSnapshot};
use crate::types::{PageId, RowId, Value};
use crate::vdbe::compiler::compile_plan_to_bytecode;
use crate::vdbe::expr_eval::{ScopeRows, eval_expr, eval_predicate};
use crate::vdbe::opcode::format_bytecode;
use crate::vdbe::vm::{QueryResult, execute_physical_plan};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    RollbackJournal,
    Wal,
}

/// Opaque per-session explicit write transaction owned by a `Connection`.
pub struct ActiveTxHandle {
    tx: WriteTransaction,
    base_wal_frame: Option<FrameNo>,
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
    active_tx: Mutex<Option<ActiveTx>>,
}

impl Database {
    /// Open or create a file-backed database (acquiring OS `flock`, rejecting external SQLite journals,
    /// and recovering any leftover `-mini-journal` or `-mini-wal`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        let main_db: Arc<dyn Storage> = Arc::new(FileStorage::open_main_db(&db_path)?);
        let j_path = sidecar_path(&db_path, "-mini-journal");
        let w_path = sidecar_path(&db_path, "-mini-wal");
        let journal_storage: Arc<dyn Storage> = Arc::new(FileStorage::open_sidecar(&j_path)?);
        let wal_storage: Arc<dyn Storage> = Arc::new(FileStorage::open_sidecar(&w_path)?);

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
        // 1. Recover any leftover Hot Rollback Journal BEFORE reading Page 1!
        if main_db.len()? > 0 {
            let _ = recover_hot_journal(main_db.as_ref(), journal_storage.as_ref())?;
        }

        // 2. Ensure Page 1 is initialized & validated via Pager.
        let pager = Pager::open(Arc::clone(&main_db))?;
        let main_db_pages = pager.page_count();
        let main_cache = Arc::new(MainDbCache::new(512));
        let wal_cache = Arc::new(WalFrameCache::new(512));
        // Seed root page into shared main cache.
        main_cache.put_clean(PageId::ROOT, pager.read_page(PageId::ROOT)?);

        // 3. Open/recover WAL engine (replays committed frames, truncates torn tail).
        let wal = Arc::new(WalEngine::open(
            Arc::clone(&main_db),
            Arc::clone(&wal_storage),
            Arc::clone(&main_cache),
            Arc::clone(&wal_cache),
            main_db_pages,
        )?);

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
                active_tx: Mutex::new(None),
            }),
        })
    }

    pub fn set_journal_mode(&self, mode: JournalMode) -> Result<()> {
        let mut cur = self.inner.mode.lock();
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
        let snap = Arc::new(self.inner.wal.begin_read()?);
        let mark = snap.read_mark();
        let catalog = Catalog::load(snap.as_ref())?;
        let tx = WriteTransaction::new(snap, catalog);
        Ok(ActiveTxHandle {
            tx,
            base_wal_frame: Some(mark),
        })
    }

    pub(crate) fn commit_session_tx(&self, handle: &mut ActiveTxHandle) -> Result<()> {
        self.commit_write_tx(&mut handle.tx, handle.base_wal_frame)
    }

    pub(crate) fn execute_in_session_tx(
        &self,
        handle: &mut ActiveTxHandle,
        stmt: &Statement,
    ) -> Result<QueryResult> {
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
                let mut guard = StatementGuard::begin(&mut handle.tx);
                apply_dml_or_ddl(guard.tx_mut(), stmt)?;
                guard.commit();
                Ok(QueryResult::empty())
            }
            _ => self.execute_statement(stmt),
        }
    }

    pub fn journal_mode(&self) -> JournalMode {
        *self.inner.mode.lock()
    }

    /// Acquire an isolated MVCC read snapshot (automatically unregistered on `Drop`).
    pub fn begin_read_snapshot(&self) -> Result<WalReadSnapshot> {
        self.inner.wal.begin_read()
    }

    /// Check whether a read snapshot may legally upgrade to a write transaction (`BusySnapshot` on conflict).
    pub fn check_snapshot_upgrade(&self, snap: &WalReadSnapshot) -> Result<()> {
        self.inner.wal.validate_write_upgrade(snap.read_mark())
    }

    /// Perform a WAL checkpoint respecting all active readers in the Snapshot Registry.
    pub fn wal_checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        self.inner.wal.checkpoint(mode)
    }

    pub fn active_reader_count(&self) -> usize {
        self.inner.wal.active_reader_count()
    }

    /// Checkpoint and clean up internal sidecar files so the main `.db` file is ready for official `sqlite3`.
    /// Returns `Err(Error::DatabaseLocked)` if active readers still block a full Truncate Checkpoint!
    pub fn prepare_for_sqlite3(&self) -> Result<()> {
        let res = self.inner.wal.checkpoint(CheckpointMode::Truncate)?;
        if res.busy || res.log_frames > 0 {
            return Err(Error::DatabaseLocked);
        }
        self.inner.main_db.sync()?;
        if let Some(ref p) = self.inner.db_path {
            let _ = sync_parent_dir(p);
        }
        Ok(())
    }

    /// Execute one or more semicolon-delimited SQL statements, returning the last non-empty `QueryResult`.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        let stmts = parse_statements(sql)?;
        let mut last = QueryResult::empty();
        for stmt in stmts {
            last = self.execute_statement(&stmt)?;
        }
        Ok(last)
    }

    pub fn execute_statement(&self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::Begin => {
                let mut active = self.inner.active_tx.lock();
                if active.is_some() {
                    return Err(Error::Transaction("cannot start a transaction within a transaction".into()));
                }
                let snap = Arc::new(self.inner.wal.begin_read()?);
                let mark = snap.read_mark();
                let catalog = Catalog::load(snap.as_ref())?;
                let tx = WriteTransaction::new(snap, catalog);
                *active = Some(ActiveTx {
                    tx,
                    base_wal_frame: Some(mark),
                });
                Ok(QueryResult::empty())
            }
            Statement::Commit => {
                let active_opt = self.inner.active_tx.lock().take();
                let Some(mut active) = active_opt else {
                    return Err(Error::Transaction("no active transaction to commit".into()));
                };
                self.commit_write_tx(&mut active.tx, active.base_wal_frame)?;
                Ok(QueryResult::empty())
            }
            Statement::Rollback => {
                let active_opt = self.inner.active_tx.lock().take();
                if active_opt.is_none() {
                    return Err(Error::Transaction("no active transaction to rollback".into()));
                }
                Ok(QueryResult::empty())
            }
            Statement::Pragma { name, value } => self.execute_pragma(name, value.as_deref()),
            Statement::Explain(inner) => self.execute_explain(inner),
            Statement::Select(sel) => {
                let active = self.inner.active_tx.lock();
                if let Some(ref atx) = *active {
                    let bound = bind_select(&atx.tx.catalog, sel)?;
                    let plan = build_physical_plan(&atx.tx.catalog, &bound);
                    execute_physical_plan(&atx.tx, &plan, bound.tables.len())
                } else {
                    drop(active);
                    let snap = self.inner.wal.begin_read()?;
                    let catalog = Catalog::load(&snap)?;
                    let bound = bind_select(&catalog, sel)?;
                    let plan = build_physical_plan(&catalog, &bound);
                    execute_physical_plan(&snap, &plan, bound.tables.len())
                }
            }
            Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropTable { .. }
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                let mut active = self.inner.active_tx.lock();
                if let Some(ref mut atx) = *active {
                    // Inside an explicit transaction: wrap statement in RAII `StatementGuard`!
                    let mut guard = StatementGuard::begin(&mut atx.tx);
                    apply_dml_or_ddl(guard.tx_mut(), stmt)?;
                    guard.commit();
                    Ok(QueryResult::empty())
                } else {
                    // Autocommit single-statement transaction.
                    let snap = Arc::new(self.inner.wal.begin_read()?);
                    let mark = snap.read_mark();
                    let catalog = Catalog::load(snap.as_ref())?;
                    let mut tx = WriteTransaction::new(snap, catalog);
                    apply_dml_or_ddl(&mut tx, stmt)?;
                    self.commit_write_tx(&mut tx, Some(mark))?;
                    Ok(QueryResult::empty())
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
                    _ => CheckpointMode::Passive,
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
                let snap = self.inner.wal.begin_read()?;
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
        let Statement::Select(sel) = inner else {
            return Err(Error::Execution("EXPLAIN currently supports SELECT".into()));
        };
        let snap = self.inner.wal.begin_read()?;
        let catalog = Catalog::load(&snap)?;
        let bound = bind_select(&catalog, sel)?;
        let plan = build_physical_plan(&catalog, &bound);
        let plan_text = explain_plan(&plan, 0);
        let compiled = compile_plan_to_bytecode(&plan, bound.tables.len());
        let combined = format!(
            "-- Physical Plan --\n{plan_text}\n-- VDBE Bytecode --\n{}",
            format_bytecode(&compiled.ops)
        );
        Ok(QueryResult {
            columns: vec!["plan".into()],
            rows: combined
                .lines()
                .map(|l| vec![Value::Text(l.to_string())])
                .collect(),
        })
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
                let res = commit_with_rollback_journal(
                    self.inner.main_db.as_ref(),
                    self.inner.journal_storage.as_ref(),
                    tx.orig_db_pages(),
                    &tx.original_pages,
                    &dirty,
                    tx.header.db_size_pages,
                );
                if let Err(commit_err) = res {
                    // P0-3 fix: rollback partial main_db writes immediately via Hot Journal,
                    // invalidate clean cache, or lock connection in RecoveryRequired state!
                    self.inner.main_cache.clear();
                    match recover_hot_journal(
                        self.inner.main_db.as_ref(),
                        self.inner.journal_storage.as_ref(),
                    ) {
                        Ok(_) => {
                            let len = self.inner.main_db.len().unwrap_or(PAGE_SIZE as u64);
                            self.inner
                                .wal
                                .sync_main_db_pages((len / PAGE_SIZE as u64) as u32);
                        }
                        Err(_) => {
                            *self.inner.db_state.lock() = DatabaseState::RecoveryRequired;
                        }
                    }
                    return Err(commit_err);
                }
                for (&pid, buf) in &dirty {
                    if pid.get() <= tx.header.db_size_pages {
                        self.inner.main_cache.put_clean(pid, Arc::clone(buf));
                    } else {
                        self.inner.main_cache.invalidate(pid);
                    }
                }
                self.inner.wal.sync_main_db_pages(tx.header.db_size_pages);
                if let Some(ref p) = self.inner.db_path {
                    let _ = sync_parent_dir(p);
                }
                Ok(())
            }
            JournalMode::Wal => {
                let _ = self.inner.wal.commit_pages(
                    base_wal_frame,
                    &dirty,
                    tx.header.db_size_pages,
                )?;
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

fn apply_dml_or_ddl(tx: &mut WriteTransaction, stmt: &Statement) -> Result<()> {
    match stmt {
        Statement::CreateTable(ct) => exec_create_table(tx, ct),
        Statement::CreateIndex(ci) => exec_create_index(tx, ci),
        Statement::DropTable { name, if_exists } => exec_drop_table(tx, name, *if_exists),
        Statement::Insert(ins) => exec_insert(tx, ins),
        Statement::Update(upd) => exec_update(tx, upd),
        Statement::Delete(del) => exec_delete(tx, del),
        _ => unreachable!(),
    }
}

fn exec_create_table(tx: &mut WriteTransaction, stmt: &CreateTableStmt) -> Result<()> {
    if tx.catalog.find_table(&stmt.name).is_some() {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(Error::Schema(format!("table {} already exists", stmt.name)));
    }
    // P0-7 fix: reject UNIQUE / non-rowid PRIMARY KEY (e.g. `INT PRIMARY KEY`) that require
    // implicit `sqlite_autoindex_*` B-Trees so we NEVER produce corrupt SQLite files!
    let pk_count = stmt.columns.iter().filter(|c| c.primary_key).count();
    for col in &stmt.columns {
        let is_rowid_alias =
            col.primary_key && pk_count == 1 && col.declared_type.trim().eq_ignore_ascii_case("INTEGER");
        if col.unique && !is_rowid_alias {
            return Err(Error::UnsupportedFeature(format!(
                "implicit autoindex for UNIQUE or non-rowid PRIMARY KEY on '{}.{}' is not supported (use INTEGER PRIMARY KEY or CREATE UNIQUE INDEX)",
                stmt.name, col.name
            )));
        }
    }
    let root = init_empty_table_root(tx)?;
    let schema_rowid = max_table_rowid(tx, PageId::ROOT)?
        .and_then(RowId::next_after)
        .unwrap_or(RowId::FIRST);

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
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();

    let root = init_empty_index_root(tx)?;
    let schema_rowid = max_table_rowid(tx, PageId::ROOT)?
        .and_then(RowId::next_after)
        .unwrap_or(RowId::FIRST);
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
        table_btree_delete(tx, PageId::ROOT, ix.schema_rowid)?;
    }
    free_table_btree(tx, table.root_page)?;
    table_btree_delete(tx, PageId::ROOT, table.schema_rowid)?;
    tx.header_mut().schema_cookie = tx.header().schema_cookie.wrapping_add(1);
    tx.catalog = Catalog::load(tx)?;
    Ok(())
}

fn exec_insert(tx: &mut WriteTransaction, stmt: &InsertStmt) -> Result<()> {
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();
    let indexes: Vec<_> = tx.catalog.indexes_for_table(&table.name).cloned().collect();

    for raw_row in &stmt.values {
        let mut full_row = vec![Value::Null; table.columns.len()];
        if let Some(ref target_cols) = stmt.columns {
            if target_cols.len() != raw_row.len() {
                return Err(Error::Execution(
                    "column count does not match VALUES count".into(),
                ));
            }
            for (col_name, expr) in target_cols.iter().zip(raw_row.iter()) {
                let (ci, _) = table.find_column(col_name).ok_or_else(|| {
                    Error::Schema(format!("table {} has no column named {col_name}", table.name))
                })?;
                let bound = bind_expr(&[], expr)?;
                full_row[ci] = eval_expr(&bound, &Vec::new())?;
            }
        } else {
            if raw_row.len() != table.columns.len() {
                return Err(Error::Execution(format!(
                    "table {} has {} columns but {} values were supplied",
                    table.name,
                    table.columns.len(),
                    raw_row.len()
                )));
            }
            for (ci, expr) in raw_row.iter().enumerate() {
                let bound = bind_expr(&[], expr)?;
                full_row[ci] = eval_expr(&bound, &Vec::new())?;
            }
        }

        // Apply column affinities & check NOT NULL constraints.
        let mut rowid_opt: Option<RowId> = None;
        for (ci, col) in table.columns.iter().enumerate() {
            if col.is_rowid_alias {
                match &full_row[ci] {
                    Value::Null => {}
                    Value::Integer(r) => rowid_opt = Some(RowId(*r)),
                    other => {
                        let coerced = apply_affinity(other, col.affinity);
                        if let Value::Integer(r) = coerced {
                            rowid_opt = Some(RowId(r));
                        } else {
                            return Err(Error::Constraint(format!(
                                "INTEGER PRIMARY KEY column '{}' requires integer value",
                                col.name
                            )));
                        }
                    }
                }
                // SQLite stores NULL in the Record slot of an `INTEGER PRIMARY KEY` alias column!
                full_row[ci] = Value::Null;
            } else {
                full_row[ci] = apply_affinity(&full_row[ci], col.affinity);
                if col.not_null && full_row[ci].is_null() {
                    return Err(Error::Constraint(format!(
                        "NOT NULL constraint failed: {}.{}",
                        table.name, col.name
                    )));
                }
            }
        }

        let rowid = match rowid_opt {
            Some(r) => r,
            None => max_table_rowid(tx, table.root_page)?
                .and_then(RowId::next_after)
                .unwrap_or(RowId::FIRST),
        };

        let encoded = encode_record(&full_row)?;
        table_btree_insert(tx, table.root_page, rowid, &encoded, false)?;

        for ix in &indexes {
            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let key_cols = extract_index_cols(&table, &ix.columns, rowid, &full_row);
            index_btree_insert(tx, ix.root_page, &key_cols, rowid, &orders, ix.unique)?;
        }
    }
    Ok(())
}

/// Two-phase `UPDATE`: collects matching `(old_rowid, old_vals, new_rowid, new_vals)` first,
/// cleanly eliminating the Halloween problem on `UPDATE t SET id = id + 1`.
fn exec_update(tx: &mut WriteTransaction, stmt: &UpdateStmt) -> Result<()> {
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();
    let indexes: Vec<_> = tx.catalog.indexes_for_table(&table.name).cloned().collect();
    let scope = vec![BoundTable {
        scope_idx: 0,
        meta: table.clone(),
        alias: table.name.clone(),
    }];
    let filter_expr = stmt
        .filter
        .as_ref()
        .map(|e| bind_expr(&scope, e))
        .transpose()?;
    let bound_assigns: Vec<(usize, _)> = stmt
        .assignments
        .iter()
        .map(|(col_name, expr)| {
            let (ci, _) = table.find_column(col_name).ok_or_else(|| {
                Error::Schema(format!("no such column: {}.{}", table.name, col_name))
            })?;
            Ok((ci, bind_expr(&scope, expr)?))
        })
        .collect::<Result<_>>()?;

    let existing = scan_table_all(tx, table.root_page)?;
    let mut updates: Vec<(RowId, Vec<Value>, RowId, Vec<Value>)> = Vec::new();
    for (old_rid, old_vals) in existing {
        let sr: ScopeRows = vec![Some((old_rid, old_vals.clone()))];
        if let Some(ref f) = filter_expr
            && !eval_predicate(f, &sr)?
        {
            continue;
        }
        let mut new_rid = old_rid;
        let mut new_vals = old_vals.clone();
        for (ci, expr) in &bound_assigns {
            let val = eval_expr(expr, &sr)?;
            let col = &table.columns[*ci];
            if col.is_rowid_alias {
                match apply_affinity(&val, col.affinity) {
                    Value::Integer(r) => new_rid = RowId(r),
                    _ => {
                        return Err(Error::Constraint(
                            "INTEGER PRIMARY KEY must be updated to an integer".into(),
                        ));
                    }
                }
                new_vals[*ci] = Value::Null;
            } else {
                let coerced = apply_affinity(&val, col.affinity);
                if col.not_null && coerced.is_null() {
                    return Err(Error::Constraint(format!(
                        "NOT NULL constraint failed: {}.{}",
                        table.name, col.name
                    )));
                }
                new_vals[*ci] = coerced;
            }
        }
        updates.push((old_rid, old_vals, new_rid, new_vals));
    }

    // Phase 2 (P1-3 fix): update row-by-row in scan order so PRIMARY KEY / UNIQUE collisions
    // (such as `UPDATE t SET id = id + 1` on rows 1, 2) abort with UNIQUE constraint failed
    // while StatementGuard rolls back the entire statement!
    for (old_rid, old_vals, new_rid, new_vals) in &updates {
        for ix in &indexes {
            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let old_key = extract_index_cols(&table, &ix.columns, *old_rid, old_vals);
            index_btree_delete(tx, ix.root_page, &old_key, *old_rid, &orders)?;
        }
        table_btree_delete(tx, table.root_page, *old_rid)?;

        let encoded = encode_record(new_vals)?;
        table_btree_insert(tx, table.root_page, *new_rid, &encoded, false)?;
        for ix in &indexes {
            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let new_key = extract_index_cols(&table, &ix.columns, *new_rid, new_vals);
            index_btree_insert(tx, ix.root_page, &new_key, *new_rid, &orders, ix.unique)?;
        }
    }
    Ok(())
}

/// Two-phase `DELETE`: collects matching `(rowid, vals)` before mutating table and index B-Trees.
fn exec_delete(tx: &mut WriteTransaction, stmt: &DeleteStmt) -> Result<()> {
    let table = tx
        .catalog
        .find_table(&stmt.table_name)
        .ok_or_else(|| Error::Schema(format!("no such table: {}", stmt.table_name)))?
        .clone();
    let indexes: Vec<_> = tx.catalog.indexes_for_table(&table.name).cloned().collect();
    let scope = vec![BoundTable {
        scope_idx: 0,
        meta: table.clone(),
        alias: table.name.clone(),
    }];
    let filter_expr = stmt
        .filter
        .as_ref()
        .map(|e| bind_expr(&scope, e))
        .transpose()?;

    let existing = scan_table_all(tx, table.root_page)?;
    let mut to_delete = Vec::new();
    for (rid, vals) in existing {
        let sr: ScopeRows = vec![Some((rid, vals.clone()))];
        if let Some(ref f) = filter_expr
            && !eval_predicate(f, &sr)?
        {
            continue;
        }
        to_delete.push((rid, vals));
    }

    for (rid, vals) in to_delete {
        for ix in &indexes {
            let orders: Vec<SortOrder> = ix.columns.iter().map(|c| c.order).collect();
            let key_cols = extract_index_cols(&table, &ix.columns, rid, &vals);
            index_btree_delete(tx, ix.root_page, &key_cols, rid, &orders)?;
        }
        table_btree_delete(tx, table.root_page, rid)?;
    }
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
#[allow(unused_imports)]
use Expr as _Expr;
