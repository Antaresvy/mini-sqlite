//! Write exactly the 100 encoded bytes used by Appendix A to standard output.
use mini_sqlite::format::header::{DatabaseHeader, HEADER_SIZE};
use std::io::{self, Write};

fn main() -> anyhow::Result<()> {
    let mut bytes = [0; HEADER_SIZE];
    DatabaseHeader::new_default(1).encode(&mut bytes)?;
    io::stdout().write_all(&bytes)?;
    Ok(())
}
