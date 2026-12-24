# 第 4 章：SQLite 1–9 字节大端 Varint 与 Record 编解码

## 4.1 SQLite Varint ≠ LEB128

在 SQLite 页内，绝大多数整数（Payload 长度、`rowid`、Record Header 长度、Serial Type 编码）都使用 **SQLite 1–9 字节大端变长整数**。请注意一个极易踩坑的细节：**它不是 Huffman 编码，也与 Protobuf/WASM 中常见的小端 LEB128 字节序完全相反**！

- 前 8 个字节：最高位（MSB `0x80`）为续接标志位（`1` 表示后面还有字节，`0` 表示本字节结束），低 7 位承载数据，**高位字节先输出（大端序）**。
- 第 9 个字节（若前 8 字节 MSB 全为 `1`）：**全部 8 位都用于承载数据**，因此最大可完整编码 64 位整数（`8 * 7 + 8 = 64` bits）。

```rust
pub fn decode_varint(buf: &[u8]) -> Result<(u64, usize)> {
    if buf.is_empty() {
        return Err(Error::Corrupt("unexpected EOF while decoding varint".into()));
    }
    if buf[0] < 0x80 {
        return Ok((buf[0] as u64, 1));
    }
    let mut acc = 0u64;
    let max_first_eight = buf.len().min(8);
    for (i, &byte) in buf[..max_first_eight].iter().enumerate() {
        acc = (acc << 7) | ((byte & 0x7f) as u64);
        if byte < 0x80 {
            return Ok((acc, i + 1));
        }
    }
    if buf.len() < 9 {
        return Err(Error::Corrupt("truncated varint".into()));
    }
    acc = (acc << 8) | (buf[8] as u64);
    Ok((acc, 9))
}
```

## 4.2 Record 格式与非标准 24-bit / 48-bit 符号扩展

SQLite 把一行记录编码为两段：`[Header: header_size varint + 各列 serial_type varint]` + `[Body: 紧密拼接的各列字节]`。

| Serial Type | 数据类型 | Body 字节数 | 说明 |
| ---: | :--- | ---: | :--- |
| `0` | `NULL` | `0` | `INTEGER PRIMARY KEY` 别名列也存 `0`！ |
| `1` / `2` | `Int8` / `Int16` | `1` / `2` | 大端补码 |
| `3` | **`Int24`** | **`3`** | 非 Rust 原生宽度，需手工符号扩展！ |
| `4` | `Int32` | `4` | 大端补码 |
| `5` | **`Int48`** | **`6`** | 非 Rust 原生宽度，需手工符号扩展！ |
| `6` / `7` | `Int64` / `Float64` | `8` / `8` | 大端补码 / IEEE-754 |
| `8` / `9` | 常量 `0` / `1` | `0` | Schema Format 4 极极致压缩 |
| `10` / `11` | 保留 | — | 遇到必须返回 `Error::Corrupt` |
| `>= 12` 偶数 / `>= 13` 奇数 | `BLOB` / `TEXT` | `(N-12)/2` / `(N-13)/2` | 变长字节/UTF-8 文本 |

> **💡 SQLite 内核揭秘：算术右移实现零分支符号扩展**
> 对于 24 位有符号整数 `-500_000`，如果直接拼进 `u32` 而不扩展第 23 位符号位，会错读成正数 `16_277_216`。在 Rust 中，只需左移到最高位再对有符号整数算术右移：
> `let signed = ((raw << 8) as i32) >> 8;`（48 位同理：`((raw << 16) as i64) >> 16`）。

另一个隐蔽边界是 **Record Header 自身长度的不动点**：当一张表有 130 列时，`serial_varints.len()` 为 127 字节，加上 header_size 自身的 varint（超过 127 变成 2 字节！）总长跳变为 129。因此 `encode_record` 使用 `while varint_len(header_size) + st_bytes_len != header_size` 循环求不动点。本章对应 Git Tag：`ch04-varint-record`。
