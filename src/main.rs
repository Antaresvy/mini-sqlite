use mini_sqlite::hex::{dump, read_page_prefix};
use std::{
    fs::File,
    io::{self, BufRead},
};
fn main() -> anyhow::Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    let path = args
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("usage: mini-sqlite DB [command]"))?;
    let mut f = File::open(path)?;
    let run = |f: &mut File, s: &str| -> anyhow::Result<()> {
        let words = s.split_whitespace().collect::<Vec<_>>();
        match words.as_slice() {
            [".help"] => println!(".hex PAGE BYTES | .quit"),
            [".hex", p, n] => print!("{}", dump(&read_page_prefix(f, p.parse()?, n.parse()?)?)),
            _ => anyhow::bail!("only .hex PAGE BYTES is supported"),
        }
        Ok(())
    };
    if let Some(s) = args.get(2) {
        run(&mut f, s)?;
    } else {
        for l in io::stdin().lock().lines() {
            let l = l?;
            if l.trim() == ".quit" {
                break;
            }
            if let Err(e) = run(&mut f, &l) {
                eprintln!("{e}");
            }
        }
    }
    Ok(())
}
