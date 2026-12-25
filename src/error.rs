use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("corrupt database file: {0}")]
    Corrupt(String),

    #[error("unsupported SQLite feature: {0}")]
    UnsupportedFeature(String),

    #[error("database is locked by another process or transaction")]
    DatabaseLocked,

    #[error("external SQLite journal/WAL file present ({0}); checkpoint or close in sqlite3 first")]
    ExternalJournalPresent(String),

    #[error(
        "snapshot is stale and cannot be upgraded to a write transaction (SQLITE_BUSY_SNAPSHOT)"
    )]
    BusySnapshot,

    #[error("payload too large: {actual} bytes exceeds limit {limit}")]
    PayloadTooLarge { actual: usize, limit: usize },

    #[error("SQL syntax error at line {line}, column {column}: {message}")]
    Syntax {
        line: usize,
        column: usize,
        message: String,
    },

    #[error("schema error: {0}")]
    Schema(String),

    #[error("constraint violation: {0}")]
    Constraint(String),

    #[error("type/execution error: {0}")]
    Execution(String),

    #[error("transaction error: {0}")]
    Transaction(String),
}

pub type Result<T> = std::result::Result<T, Error>;
