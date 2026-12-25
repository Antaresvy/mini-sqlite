use std::path::PathBuf;

use clap::{Arg, Command};
use mini_sqlite::database::Database;
use mini_sqlite::repl::{execute_repl_command, run_repl};

fn main() -> anyhow::Result<()> {
    let matches = Command::new("mini-sqlite")
        .version("0.1.0")
        .about("Educational SQLite-compatible relational database engine in Rust")
        .arg(
            Arg::new("db")
                .help("Path to SQLite database file (defaults to :memory:)")
                .required(false)
                .index(1),
        )
        .arg(
            Arg::new("cmd")
                .help("Optional SQL statement or meta-command to execute immediately")
                .required(false)
                .index(2),
        )
        .get_matches();

    let db_path = matches
        .get_one::<String>("db")
        .filter(|path| path.as_str() != ":memory:")
        .map(PathBuf::from);
    let db = match &db_path {
        Some(p) => Database::open(p)?,
        None => Database::open_in_memory()?,
    };

    if let Some(cmd) = matches.get_one::<String>("cmd") {
        execute_repl_command(&db, db_path.as_ref(), cmd)?;
        db.close_for_handoff()?;
        return Ok(());
    }

    run_repl(&db, db_path.as_ref())?;
    db.close_for_handoff()?;
    Ok(())
}
