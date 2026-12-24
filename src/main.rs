use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use clap::{Arg, Command};
use mini_sqlite::catalog::Catalog;
use mini_sqlite::database::Database;
use mini_sqlite::format::header::{DatabaseHeader, HEADER_SIZE, SUPPORTED_PAGE_SIZE, format_hex_dump};
use mini_sqlite::types::PageId;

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

    let db_path = matches.get_one::<String>("db").map(PathBuf::from);
    let db = match &db_path {
        Some(p) => Database::open(p)?,
        None => Database::open_in_memory()?,
    };

    if let Some(cmd) = matches.get_one::<String>("cmd") {
        run_cmd(&db, db_path.as_ref(), cmd)?;
        db.prepare_for_sqlite3()?;
        return Ok(());
    }

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    println!("mini-sqlite v0.1.0 (enter .help for usage, .quit to exit)");
    for line in stdin.lock().lines() {
        print!("mini-sqlite> ");
        stdout.flush()?;
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, ".quit" | ".exit") {
            break;
        }
        if let Err(err) = run_cmd(&db, db_path.as_ref(), trimmed) {
            eprintln!("Error: {err}");
        }
    }
    db.prepare_for_sqlite3()?;
    Ok(())
}

fn run_cmd(db: &Database, db_path: Option<&PathBuf>, cmd: &str) -> anyhow::Result<()> {
    match cmd {
        ".help" => {
            println!(".dbinfo          Show parsed 100-byte SQLite file header");
            println!(".tables          List user tables in sqlite_schema");
            println!(".schema          Print CREATE DDL statements from sqlite_schema");
            println!(".hex [page] [n]  Hex-dump first n bytes (default 128) of 1-based page");
            println!(".checkpoint      Flush committed WAL frames to main .db");
            println!(".quit            Checkpoint and exit REPL");
            return Ok(());
        }
        ".tables" => {
            let snap = db.begin_read_snapshot()?;
            let cat = Catalog::load(&snap)?;
            let names: Vec<&str> = cat.tables.iter().map(|t| t.name.as_str()).collect();
            if !names.is_empty() {
                println!("{}", names.join("  "));
            }
            return Ok(());
        }
        ".schema" => {
            let snap = db.begin_read_snapshot()?;
            let cat = Catalog::load(&snap)?;
            for entry in &cat.raw_entries {
                if let Some(sql) = &entry.sql {
                    println!("{sql};");
                }
            }
            return Ok(());
        }
        ".checkpoint" => {
            let res = db.wal_checkpoint(mini_sqlite::transaction::CheckpointMode::Truncate)?;
            println!(
                "busy={} log={} checkpointed={}",
                res.busy as u8, res.log_frames, res.checkpointed_frames
            );
            return Ok(());
        }
        ".dbinfo" => {
            let path = db_path.ok_or_else(|| anyhow::anyhow!("no file-backed database opened"))?;
            let mut file = File::open(path)?;
            let mut buf = [0u8; HEADER_SIZE];
            file.read_exact(&mut buf)?;
            let hdr = DatabaseHeader::parse(&buf)?;
            println!("database page size:  {}", hdr.page_size);
            println!("write format:        {}", hdr.write_version);
            println!("read format:         {}", hdr.read_version);
            println!("reserved bytes:      {}", hdr.reserved_space);
            println!("file change counter: {}", hdr.change_counter);
            println!("database page count: {}", hdr.db_size_pages);
            println!("freelist page count: {}", hdr.total_freelist_pages);
            println!("schema cookie:       {}", hdr.schema_cookie);
            println!("schema format:       {}", hdr.schema_format);
            println!("text encoding:       1 (utf8)");
            println!("sqlite version:      {}", hdr.sqlite_version_number);
            return Ok(());
        }
        _ => {}
    }

    if let Some(rest) = cmd.strip_prefix(".hex") {
        let path = db_path.ok_or_else(|| anyhow::anyhow!("no file-backed database opened"))?;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let raw_page: u32 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(1);
        let limit: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(128);
        let page_id = PageId::try_from_u32(raw_page, ".hex command")?;
        let offset = page_id.file_offset(SUPPORTED_PAGE_SIZE as usize);
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; limit.min(SUPPORTED_PAGE_SIZE as usize)];
        let n = file.read(&mut buf)?;
        print!("{}", format_hex_dump(&buf[..n], offset as usize));
        return Ok(());
    }

    let res = db.execute(cmd)?;
    if !res.columns.is_empty() {
        println!("{}", res.columns.join("|"));
    }
    let body = res.to_sqlite_list();
    if !body.is_empty() {
        println!("{body}");
    }
    Ok(())
}
