# 第 1 章：用十六进制观察 SQLite 数据库与搭建 REPL

## 1.1 本章要解决的实际问题

数据库在初学者眼中往往是一个黑盒：我们敲下 `CREATE TABLE` 和 `INSERT`，磁盘上多出一个几 KB 的 `.db` 文件。如果连文件里第一个字节是什么都没有亲眼见过，后面讲 B-Tree、Varint 和页缓存都会像空中楼阁。本章我们先用官方 `sqlite3` 造一个最小数据库，再搭建 `mini-sqlite` 的 CLI 骨架和 `.hex` 十六进制观察工具。

## 1.2 观察官方 SQLite 的物理文件

```bash
sqlite3 demo.db "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES(1, 'hello');"
ls -lh demo.db
# 输出通常为 8192 字节 = 2 个 4096 字节的 Page!
```

> **💡 SQLite 内核揭秘：单文件与固定页**
> 哪怕你只插入了一行 `'hello'`，SQLite 也会分配至少 **2 个 4096 字节的页**（共 8192 字节）：第 1 页（`Page 1`，偏移 `0..4096`）存放 100 字节文件头和 `sqlite_schema` 系统目录表；第 2 页（`Page 2`，偏移 `4096..8192`）存放你刚刚创建的用户表 `t` 的根叶页。

## 1.3 构建 CLI 与 `format_hex_dump`

在 `src/main.rs` 中，我们使用 `clap` 解析命令行参数（可选数据库路径与即时命令），在 `src/format/header.rs` 中实现经典的 16 字节/行十六进制 + ASCII 渲染函数：

```rust
pub fn format_hex_dump(bytes: &[u8], base_offset: usize) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (idx, chunk) in bytes.chunks(16).enumerate() {
        let addr = base_offset + idx * 16;
        let _ = write!(&mut out, "{addr:08x}  ");
        for i in 0..16 {
            if i < chunk.len() {
                let _ = write!(&mut out, "{:02x} ", chunk[i]);
            } else {
                out.push_str("   ");
            }
            if i == 7 { out.push(' '); }
        }
        out.push_str(" |");
        for &b in chunk {
            out.push(if (0x20..=0x7e).contains(&b) { b as char } else { '.' });
        }
        out.push_str("|\n");
    }
    out
}
```

## 1.4 动手与官方 `sqlite3` 交叉验证

> **🔬 动手与 sqlite3 互测**
> 运行 `cargo run -- demo.db ".hex 1 64"`，你会在第 0 行看到熟悉的 `"SQLite format 3\0"`（魔数 `53 51 4c 69 ... 00`），在偏移 `0x10..0x12` 看到大端序 `10 00`（即十进制 `4096`，数据库页大小！）。

```text
00000000  53 51 4c 69 74 65 20 66  6f 72 6d 61 74 20 33 00  |SQLite format 3.|
00000010  10 00 01 01 00 40 20 20  00 00 00 02 00 00 00 02  |.....@  ........|
00000020  00 00 00 00 00 00 00 00  00 00 00 01 00 00 00 04  |................|
```

本章对应 Git Tag：`ch01-hex-repl`。下一章我们将把这 100 字节变成强类型、不可构造非法页号的 Rust 结构体。
