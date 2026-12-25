use std::sync::Arc;

use parking_lot::Mutex;

use crate::catalog::Catalog;
use crate::database::{ActiveTxHandle, Database};
use crate::error::{Error, Result};
use crate::sql::ast::Statement;
use crate::sql::parser::parse_statements;
use crate::transaction::wal::{CheckpointMode, CheckpointResult, WalReadSnapshot};
use crate::vdbe::QueryResult;

/// Independent SQL session handle with its own isolated explicit transaction context.
///
/// Unlike cloning `Database`, two `Connection` instances created via `db.connect()` maintain
/// completely separate `BEGIN`/`COMMIT`/`ROLLBACK` lifecycles while sharing the underlying
/// storage, clean caches, WAL engine, and Snapshot Registry.
pub struct Connection {
    db: Database,
    session_tx: Mutex<Option<ActiveTxHandle>>,
}

impl Connection {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            session_tx: Mutex::new(None),
        }
    }

    /// Execute a batch of SQL statements, returning the last result table,
    /// even if it has zero rows, or an empty result if none was produced.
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
                let mut g = self.session_tx.lock();
                if g.is_some() {
                    return Err(Error::Transaction(
                        "cannot start a transaction within a transaction".into(),
                    ));
                }
                *g = Some(self.db.begin_session_tx()?);
                Ok(QueryResult::empty())
            }
            Statement::Commit => {
                let Some(mut handle) = self.session_tx.lock().take() else {
                    return Err(Error::Transaction("no active transaction to commit".into()));
                };
                self.db.commit_session_tx(&mut handle)?;
                Ok(QueryResult::empty())
            }
            Statement::Rollback => {
                if self.session_tx.lock().take().is_none() {
                    return Err(Error::Transaction(
                        "no active transaction to rollback".into(),
                    ));
                }
                Ok(QueryResult::empty())
            }
            _ => {
                let mut g = self.session_tx.lock();
                if let Some(ref mut handle) = *g {
                    self.db.execute_in_session_tx(handle, stmt)
                } else {
                    drop(g);
                    self.db.execute_autocommit_statement(stmt)
                }
            }
        }
    }

    pub fn begin_read_snapshot(&self) -> Result<WalReadSnapshot> {
        self.db.begin_read_snapshot()
    }

    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointResult> {
        self.db.wal_checkpoint(mode)
    }

    pub fn database(&self) -> &Database {
        &self.db
    }
}

#[allow(dead_code)]
fn _keep_imports() {
    let _: Option<Arc<Catalog>> = None;
}
