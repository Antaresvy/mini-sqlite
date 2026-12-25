use std::io::{Read, Seek, SeekFrom};
pub fn read_page_prefix(
    r: &mut (impl Read + Seek),
    page: u32,
    n: usize,
) -> std::io::Result<Vec<u8>> {
    if page == 0 || n > 4096 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "1-based page and at most 4096 bytes",
        ));
    }
    r.seek(SeekFrom::Start((u64::from(page) - 1) * 4096))?;
    let mut bytes = vec![0; n];
    let mut count = 0;
    while count < n {
        let got = r.read(&mut bytes[count..])?;
        if got == 0 {
            break;
        }
        count += got;
    }
    bytes.truncate(count);
    Ok(bytes)
}
pub fn dump(bytes: &[u8]) -> String {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(i, c)| {
            format!(
                "{:08x}: {}\n",
                i * 16,
                c.iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect()
}
