use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use clap::{Arg, Command};
use mini_sqlite::format::header::{
    DatabaseHeader, HEADER_SIZE, SUPPORTED_PAGE_SIZE, format_hex_dump,
};
use mini_sqlite::types::PageId;

fn main() -> anyhow::Result<()> {
    let matches = Command::new("mini-sqlite")
        .version("0.1.0")
        .about("Educational SQLite-compatible database engine in Rust")
        .arg(
            Arg::new("db")
                .help("Path to SQLite database file")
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
    if let Some(cmd) = matches.get_one::<String>("cmd") {
        run_meta_or_sql(db_path.as_ref(), cmd)?;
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
        if let Err(err) = run_meta_or_sql(db_path.as_ref(), trimmed) {
            eprintln!("Error: {err}");
        }
    }
    Ok(())
}

fn run_meta_or_sql(db_path: Option<&PathBuf>, cmd: &str) -> anyhow::Result<()> {
    if cmd == ".help" {
        println!(".dbinfo          Show parsed 100-byte SQLite file header");
        println!(".tables          List user tables in sqlite_schema");
        println!(".schema          Print CREATE DDL statements from sqlite_schema");
        println!(".hex [page] [n]  Hex-dump first n bytes (default 128) of 1-based page");
        println!(".quit            Exit REPL");
        return Ok(());
    }
    let path = db_path.ok_or_else(|| anyhow::anyhow!("no database file opened"))?;

    if matches!(cmd, ".tables" | ".schema") {
        let storage = std::sync::Arc::new(mini_sqlite::storage::FileStorage::open_main_db(path)?);
        let pager = mini_sqlite::storage::Pager::open(storage)?;
        let catalog = mini_sqlite::catalog::Catalog::load(&pager)?;
        if cmd == ".tables" {
            let names: Vec<&str> = catalog.tables.iter().map(|t| t.name.as_str()).collect();
            if !names.is_empty() {
                println!("{}", names.join("  "));
            }
        } else {
            for entry in &catalog.raw_entries {
                if let Some(sql) = &entry.sql {
                    println!("{sql};");
                }
            }
        }
        return Ok(());
    }

    let mut file = File::open(path)?;

    if cmd == ".dbinfo" {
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

    if let Some(rest) = cmd.strip_prefix(".hex") {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let raw_page: u32 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(1);
        let limit: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(128);
        let page_id = PageId::try_from_u32(raw_page, ".hex command")?;
        let offset = page_id.file_offset(SUPPORTED_PAGE_SIZE as usize);
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; limit.min(SUPPORTED_PAGE_SIZE as usize)];
        let n = file.read(&mut buf)?;
        print!("{}", format_hex_dump(&buf[..n], offset as usize));
        return Ok(());
    }

    anyhow::bail!("unrecognized command in bootstrap stage: {cmd}")
}
