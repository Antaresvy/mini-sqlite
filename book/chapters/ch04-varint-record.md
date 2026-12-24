# 第 4 章：SQLite 1–9 字节大端 Varint 与 Record 编解码

> **运行版本**　章末独立实验使用 `ch4`。正文中的完整 CLI、SQL 和整库测试使用 `ch24`。用 `main` 的书稿脚本重放本机实测数据。

第 2 章定义了文件头，第 3 章让我们可以访问每个物理页。现在试着将一条 SQL 记录保存进去。我们先不讨论 B-Tree 的路由、分裂和回收，只讨论一个基础问题：给定一组 Rust Value，如何形成真正的 SQLite 能够识别的字节？

这有两个层次。首先，我们要编码记录长度、rowid、列描述符、Header 长度等整数。其次，需要组织一组类型和长度不固定的字段，其中某些字段甚至不占用 Body 的任何字节。SQLite 采用 Varint 和 Record serial type 解决这两个问题。本章仅实现 Record payload 的编解码；实际页面 Cell 中还包含 payload 长度、rowid 或子页指针，Overflow Page 将很长的 payload 分为多块。Record 解析器必须取得拼接完整的 payload，不能把 Cell 的本地部分当成整个记录。

## 4.1 为什么不是固定 8 字节整数？

数据库经常存储大量较小的正整数。假设一张表有 1000 条记录，rowid 从 1 递增。只计算 rowid 编码的字节数量：

| 范围 | 行数 | 固定 8 字节 | Varint 字节数 |
| --- | ---: | ---: | ---: |
| 1 到 127 | 127 | 1016 | 127 |
| 128 到 1000 | 873 | 6984 | 1746 |
| 合计 | 1000 | 8000 | 1873 |

仅 rowid 编码就节省 6127 字节。真实数据库页的大小还取决于页头、Cell 指针、Record、填充和碎片，不能用这差值直接推算数据库的最终文件长度，却清楚解释了为何 SQLite 对页内小整数选择紧凑编码。

一个朴素办法是在每个值之前放一个表示长度的字节。值 5 编为长度 1 加数值 5，共需两字节，最常见的小值反而浪费。另一种方法将每个字节的最高位作为 continuation 标志，其余七位为数据。若数字小于 128，仅一字节就能说明“已经结束”和数值本身。对较长数字，前几字节设置 continuation，在最后一个字节停止。

## 4.2 SQLite Varint 与 LEB128 的三个区别

如果你已经实现过 Protobuf 或 WebAssembly，可能想直接引入已有的 Varint crate。然而必须确认协议变体：常见 unsigned LEB128 的低位组先出现，SQLite 的 Varint 高位组放在前面。SQLite 第九字节使用全部八位作为数据，与通常每字节七位的 LEB128 不同。第三，SQLite rowid 负数依据原始 i64 的补码位模式，而不是 ZigZag 压缩。

| 特性 | SQLite Varint | 常见无符号 LEB128 |
| --- | --- | --- |
| 数据组排列 | 高位在前 | 低位在前 |
| 常规数据组 | 低 7 位 + 最高位续接 | 相同标志思路 |
| 64 位最大长度 | 9 字节 | 10 字节 |
| 第 9 字节 | 全部 8 位数据 | 每字节最多 7 位数据 |
| signed rowid | i64 的补码位模式 | 需另订规则 |

以 128 为例，拆成两个七位组，它们是 1 和 0。SQLite 输出 81 00，而 LEB128 输出 80 01。若使用 LEB128 解码 SQLite 的 81 00，可能会得到 1，而不会报告错误。协议错误不一定 crash；它可能产生看似合理的错误查询结果，这比显式报错更难排查。

再看 300：300 = 2 * 128 + 44，高位组为 2，低位组 44 即 0x2c，编码为 82 2c。解码 acc 初始为零，第一步得到 2，第二步 acc = (2 << 7) | 44 = 300。这个公式适用于前八字节，但第九字节有特殊处理。

## 4.3 每个编码长度的边界

对普通的 1 到 8 字节，每个字节贡献七位数据，最大值为 2^(7n)-1。第 8 字节格式可容纳 56 位，超过上限则必须用第九字节格式。

| 长度 n | 最大值 | 最大值编码（十六进制） |
| --- | ---: | --- |
| 1 | 127 | 7f |
| 2 | 16383 | ff 7f |
| 3 | 2097151 | ff ff 7f |
| 4 | 268435455 | ff ff ff 7f |
| 5 | 34359738367 | ff ff ff ff 7f |
| 6 | 4398046511103 | ff ff ff ff ff 7f |
| 7 | 562949953421311 | ff ff ff ff ff ff 7f |
| 8 | 72057594037927935 | ff ff ff ff ff ff ff 7f |
| 9 | 18446744073709551615 | ff ff ff ff ff ff ff ff ff |

不要把第九字节上限定为 2^63-1。前八组共 56 位，第九组完整八位，共 64 位。这是有符号 rowid 的补码可以无损保留的基础。我们的长度函数清楚列出所有边界，它稍后还要参与 Record Header 的自指长度求解。

以下代码取自 `src/format/varint.rs`（当前配套源码节选）：

```rust
use bytes::{BufMut, BytesMut};

use crate::error::{Error, Result};

/// Maximum length in bytes of a SQLite varint.
pub const MAX_VARINT_LEN: usize = 9;

/// Compute the encoded byte length (1..=9) of `v` in SQLite big-endian varint format.
#[inline]
pub const fn varint_len(v: u64) -> usize {
    if v <= 0x7f {
        1
    } else if v <= 0x3fff {
        2
    } else if v <= 0x001f_ffff {
        3
    } else if v <= 0x0fff_ffff {
        4
    } else if v <= 0x07_ffff_ffff {
        5
    } else if v <= 0x03ff_ffff_ffff {
        6
    } else if v <= 0x0001_ffff_ffff_ffff {
        7
    } else if v <= 0x00ff_ffff_ffff_ffff {
        8
    } else {
        9
    }
}
```


核对十六进制掩码的位数：0x0fff_ffff 有 28 个有效位，不是 24 位；0x00ff_ffff_ffff_ffff 是低 56 位全部为 1。许多变长整数 bug 只发生在第一个需要更长编码的值，而非教科书里最常见的 1、42。写测试时要同时测试每个边界前一个值与边界本身。

## 4.4 编码器：先收集七位组，再倒序输出

直接方案是从最高数据位开始依次选择每个七位组；先用 varint_len 得出 n，再从 n-1 到 0 做位移。对于 1..8 字节很好理解，但第九字节格式的组宽不再相同，仍需独立分支。

配套源码采用另一种易于观察的写法：先在数组从低位到高位收集组，再倒序输出。tmp[0] 是最低七位，不带 continuation，随后每个较高位组设置 0x80；倒序后最高位组处于第一个 byte，最低组位于最后一个 byte。固定长度栈数组避免每个 Varint 都需要堆分配。

以下代码取自 `src/format/varint.rs`（当前配套源码节选）：

```rust
/// Encode `v` using SQLite's 1–9 byte big-endian variable-length integer format.
///
/// Unlike little-endian LEB128, SQLite emits the most-significant bits first, uses bit 7
/// as the continuation flag in bytes 1..=8, and uses **all 8 bits** of byte 9 for data.
pub fn encode_varint(v: u64, out: &mut [u8; MAX_VARINT_LEN]) -> usize {
    if v <= 0x7f {
        out[0] = v as u8;
        return 1;
    }
    if v > 0x00ff_ffff_ffff_ffff {
        out[0] = (((v >> 57) & 0x7f) as u8) | 0x80;
        out[1] = (((v >> 50) & 0x7f) as u8) | 0x80;
        out[2] = (((v >> 43) & 0x7f) as u8) | 0x80;
        out[3] = (((v >> 36) & 0x7f) as u8) | 0x80;
        out[4] = (((v >> 29) & 0x7f) as u8) | 0x80;
        out[5] = (((v >> 22) & 0x7f) as u8) | 0x80;
        out[6] = (((v >> 15) & 0x7f) as u8) | 0x80;
        out[7] = (((v >> 8) & 0x7f) as u8) | 0x80;
        out[8] = (v & 0xff) as u8;
        return 9;
    }

    let mut tmp = [0u8; 8];
    let mut x = v;
    let mut n = 0usize;
    tmp[0] = (x & 0x7f) as u8;
    n += 1;
    x >>= 7;
    while x > 0 {
        tmp[n] = ((x & 0x7f) as u8) | 0x80;
        n += 1;
        x >>= 7;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

#[inline]
pub fn put_varint(v: u64, dst: &mut BytesMut) {
    let mut buf = [0u8; MAX_VARINT_LEN];
    let n = encode_varint(v, &mut buf);
    dst.put_slice(&buf[..n]);
}

#[inline]
pub fn put_varint_i64(v: i64, dst: &mut BytesMut) {
    put_varint(v as u64, dst);
}
```


在高值分支（v 超过 2^56-1），最后八位由 v & 0xff 取出，前面的八组分别来自 57..64、50..57、...、8..15 位，每个都设置续接标志。由于最后一组有完整八位，并不检查它的最高位判断“还有后续字节”。

手工推导 v=2^56：第一个七位数据组是零，第二组为 0x40，其余组为零，编码 80 c0 80 80 80 80 80 80 00。这个 leading zero group 完全合法，因为九字节格式必须使用完整九字节编码以保留 64 位范围。

put_varint 只把 &buf[..n] 追加到 BytesMut，而不是整个九字节数组，否则未用的数据会被误当成下一字段。put_varint_i64 使用 v as u64 得到 i64 的补码位模式；-1 转为 u64::MAX，从而写出九个 ff。负数不是 ZigZag 的一字节编码，不要擅自缩短。

### 设计算法的代价

递归收集七位组也能产生同样结果，递归深度最多九层，不会因合法输入无限递归。但固定数组便于检查边界、明确第九字节规则，也更直接地管理无分配热路径。这个函数会在 Record 和 Cell 中频繁运行，但为了教育用途，我们首先重视协议正确性和可核对性，而不是在没有性能数据的情况下做微优化。

## 4.5 解码器：先检查长度，再读字节

假设坏 Cell 的第一个 byte 是 0xff，而输入在此结束。若直接索引第二字节，Rust 会 panic；更危险的 C 风格代码可能读越界内存。我们设计解析函数时先问两个问题：所有不完整切片是否都能返回错误？正常路径是否只消费自己的字节而不吞掉下一字段？

以下代码取自 `src/format/varint.rs`（当前配套源码节选）：

```rust
/// Decode a SQLite 1–9 byte big-endian varint from `buf`, returning `(value, bytes_consumed)`.
pub fn decode_varint(buf: &[u8]) -> Result<(u64, usize)> {
    if buf.is_empty() {
        return Err(Error::Corrupt(
            "unexpected EOF while decoding varint".into(),
        ));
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
        return Err(Error::Corrupt(
            "truncated varint: continuation bit set without remaining bytes".into(),
        ));
    }
    acc = (acc << 8) | (buf[8] as u64);
    Ok((acc, 9))
}

#[inline]
pub fn decode_varint_i64(buf: &[u8]) -> Result<(i64, usize)> {
    let (u, n) = decode_varint(buf)?;
    Ok((u as i64, n))
}
```


buf.is_empty 是第一道守卫；首字节小于 0x80 时直接返回一字节结果，为常见小值走快速路径。稍长的 Varint 使用迭代器，最多检查前八字节，每一步把 acc 左移 7 位并合入低七位数据，直到 continuation 为零。

只有前八字节全为续接时才必须读取第九字节。若切片长度小于 9，返回 Corrupt；若第九字节存在，acc 左移 8 位而不是七位，合入整个 byte。这里不会循环到第十字节。哪怕输入含上百个 ff，仍然只消费第一个九字节 Varint，后续字节留给调用者。

解码器返回 (u64, usize) 而非仅返回数值。调用者必须知道消费长度，以便推进解析游标。Varint 不像固定 u32，不能对任意字段写死 pos += 4。

| 输入片段（hex） | 返回值 | 消耗 | 剩余 |
| --- | ---: | ---: | --- |
| 00 | 0 | 1 | 无 |
| 7f | 127 | 1 | 无 |
| 81 00 aa | 128 | 2 | aa 属于下一字段 |
| 82 2c | 300 | 2 | 无 |
| 81 80 00 | 16384 | 3 | 无 |
| 81 | — | — | Corrupt |
| ff ff ff ff ff ff ff ff ff | u64::MAX | 9 | 无 |
| 空切片 | — | — | Corrupt |

如果应用要求整个切片恰好是一个整数，应另行断言 consumed == input.len，而不是修改通用解码器吞掉后续数据。Record Header 中多个 serial code 密集相连，这个合同将在下一节直接使用。

### 边界表测试


以下代码取自 `src/format/varint.rs`（当前配套源码节选）：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundary_varints_and_negative_rowids() {
        let cases: &[u64] = &[
            0,
            1,
            127,
            128,
            255,
            16_383,
            16_384,
            (1 << 21) - 1,
            1 << 21,
            (1 << 28) - 1,
            1 << 28,
            (1 << 35) - 1,
            1 << 35,
            (1 << 42) - 1,
            1 << 42,
            (1 << 49) - 1,
            1 << 49,
            (1 << 56) - 1,
            1 << 56,
            i64::MAX as u64,
            i64::MIN as u64,
            (-1i64) as u64,
            (-42i64) as u64,
            u64::MAX,
        ];
        for &v in cases {
            let mut buf = [0u8; 9];
            let n = encode_varint(v, &mut buf);
            assert_eq!(n, varint_len(v), "varint_len mismatch for {v:#x}");
            let (decoded, consumed) = decode_varint(&buf[..n]).unwrap();
            assert_eq!(consumed, n);
            assert_eq!(decoded, v, "roundtrip mismatch for {v:#x}");
        }

        // Truncated varint must return Error::Corrupt, never panic
        assert!(matches!(decode_varint(&[]), Err(Error::Corrupt(_))));
        assert!(matches!(decode_varint(&[0x81]), Err(Error::Corrupt(_))));
        assert!(matches!(decode_varint(&[0x81; 8]), Err(Error::Corrupt(_))));
    }
}
```


```bash
cargo test --offline --locked roundtrip_boundary_varints_and_negative_rowids
```

这个测试覆盖各个长度边界、u64::MAX、有符号 i64 的补码位模式、截断输入。它能发现许多错误，不过 round-trip 不是最终的证据：如果 encode 和 decode 都使用错了 LEB128 格式，它们可能依然彼此往返成功。必须另外提供协议规定的预期字节或外部 SQLite 生成的样本。

读者可在实验中加入独立的黄金字节向量，对 128 断言 [0x81,0x00]，300 断言 [0x82,0x2c]，u64::MAX 断言九个 ff。这样可以检测同源 encode/decode bug。这种独立 oracle 思想随后也将用于差分测试，与自身实现的比较器进行互锁不同，真正 SQLite 在工程外提供行为依据。

## 4.6 一条 Record 如何表达一组不同的 Value？

考虑两个有相同列数的元组：

- (NULL, 0, 1, -500000, "你好", X'CAFE')
- (7, "seven", NULL, 3.14, "", X'')

它们字段数量相同，但存储类、每个字段和总长度不同。SQLite Record 包含两个部分 Header 与 Body。Header 首先保存 Header 总字节数的 Varint，之后保存每列 serial type 的 Varint。Body 依字段顺序紧密排列，没有 Rust struct 的内存 padding。

Header size 包含它本身 Varint 的长度，而不仅是各 serial type 字节数。NULL、整数 0 和 1 由其专门 serial type 直接表达，Body 不需要字节。我们仿照这种设计，将类型、大小与某些常见数值合并到一个描述符中，使解码器只需读出 Header 就知道 Body 中每段的长度。

```text
+------------------+--------------+--------------+
| header size      | serial type0 | serial type1 |
| varint           | varint       | varint ...   |
+------------------+--------------+--------------+
|field0 value bytes|field1 value bytes|   ...     |
+------------------+------------------+-----------+
```

这个简图没有假设每个字段定长。同一种 Value 的内容变化可改变 serial type，例如 INTEGER 127 和 INTEGER 128 分别需要一个和两个 Body 字节。Text 也可接受任何合法 UTF-8 长度，但 BLOB 不需要符合 UTF-8。

## 4.7 SerialType：磁盘值不是 Rust 枚举内存判别值

| Serial type | 逻辑值 | Body 字节数 | 例子 |
| --- | --- | ---: | --- |
| 0 | NULL | 0 | SQL NULL |
| 1 | INTEGER（8 位） | 1 | -128 |
| 2 | INTEGER（16 位） | 2 | 128 |
| 3 | INTEGER（24 位） | 3 | -500000 |
| 4 | INTEGER（32 位） | 4 | 1000000000 |
| 5 | INTEGER（48 位） | 6 | 9000000000000 |
| 6 | INTEGER（64 位） | 8 | i64::MAX |
| 7 | REAL（IEEE-754 binary64） | 8 | 3.14 |
| 8 | 常量整数 0 | 0 | 0 |
| 9 | 常量整数 1 | 0 | 1 |
| 10、11 | 保留 | — | 不用于正常持久化字段 |
| N>=12 且偶数 | BLOB | (N-12)/2 | code 16 → 两字节 Blob |
| N>=13 且奇数 | TEXT | (N-13)/2 | code 17 → 两字节 Text |

Text 与 Blob 使用奇偶性加长度的编码。空 Blob code 12；空字符串 code 13；NULL code 0。三者 Body 都不占字节，但含义截然不同，不能通过 len == 0 判断 NULL。

UTF-8 的 "你好" 有两个 Unicode 字符但 6 个字节，描述符为 13+2*6=25，而不是 17。Body 直接保存六字节，不需追加字符串终止符。数据库不能按 Rust 的字符数或 C 字符串的 strlen 计算二进制字段内容长度。


以下代码取自 `src/format/serial_type.rs`（当前配套源码节选）：

```rust
use crate::error::{Error, Result};
use crate::types::Value;

/// SQLite Record Serial Type (Schema Format 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialType {
    /// Code 0: SQL NULL (0 bytes)
    Null,
    /// Code 1: 8-bit big-endian two's-complement integer (1 byte)
    Int8,
    /// Code 2: 16-bit big-endian two's-complement integer (2 bytes)
    Int16,
    /// Code 3: 24-bit big-endian two's-complement integer (3 bytes)
    Int24,
    /// Code 4: 32-bit big-endian two's-complement integer (4 bytes)
    Int32,
    /// Code 5: 48-bit big-endian two's-complement integer (6 bytes)
    Int48,
    /// Code 6: 64-bit big-endian two's-complement integer (8 bytes)
    Int64,
    /// Code 7: IEEE-754 64-bit big-endian floating point (8 bytes)
    Float64,
    /// Code 8: Integer constant 0 (0 bytes, Schema Format 4)
    ConstZero,
    /// Code 9: Integer constant 1 (0 bytes, Schema Format 4)
    ConstOne,
    /// Code N >= 12 (even): BLOB of `(N - 12) / 2` bytes
    Blob(usize),
    /// Code N >= 13 (odd): UTF-8 TEXT of `(N - 13) / 2` bytes
    Text(usize),
}

```


这组枚举把合法 serial type code 映射为不同 Rust 分支，Text/Blob 附带长度。from_code 负责将外来的整数解释成合法结构，to_code 则用于编码。我们不应对磁盘输入 cast 成 Rust 枚举，因为外部字节的任何整数值都可能出现。


以下代码取自 `src/format/serial_type.rs`（当前配套源码节选）：

```rust
impl SerialType {
    pub fn from_code(code: u64) -> Result<Self> {
        match code {
            0 => Ok(Self::Null),
            1 => Ok(Self::Int8),
            2 => Ok(Self::Int16),
            3 => Ok(Self::Int24),
            4 => Ok(Self::Int32),
            5 => Ok(Self::Int48),
            6 => Ok(Self::Int64),
            7 => Ok(Self::Float64),
            8 => Ok(Self::ConstZero),
            9 => Ok(Self::ConstOne),
            10 | 11 => Err(Error::Corrupt(format!(
                "reserved SQLite record serial type {code}"
            ))),
            n => {
                let len_u64 = if n % 2 == 0 {
                    (n - 12) / 2
                } else {
                    (n - 13) / 2
                };
                let len = usize::try_from(len_u64).map_err(|_| {
                    Error::Corrupt(format!("record field length overflow in serial type {n}"))
                })?;
                if n % 2 == 0 {
                    Ok(Self::Blob(len))
                } else {
                    Ok(Self::Text(len))
                }
            }
        }
    }

    pub fn to_code(self) -> Result<u64> {
        match self {
            Self::Null => Ok(0),
            Self::Int8 => Ok(1),
            Self::Int16 => Ok(2),
            Self::Int24 => Ok(3),
            Self::Int32 => Ok(4),
            Self::Int48 => Ok(5),
            Self::Int64 => Ok(6),
            Self::Float64 => Ok(7),
            Self::ConstZero => Ok(8),
            Self::ConstOne => Ok(9),
            Self::Blob(len) => (len as u64)
                .checked_mul(2)
                .and_then(|x| x.checked_add(12))
                .ok_or_else(|| Error::Execution("blob length overflow".into())),
            Self::Text(len) => (len as u64)
                .checked_mul(2)
                .and_then(|x| x.checked_add(13))
                .ok_or_else(|| Error::Execution("text length overflow".into())),
        }
    }

    #[inline]
    pub const fn content_len(self) -> usize {
        match self {
            Self::Null | Self::ConstZero | Self::ConstOne => 0,
            Self::Int8 => 1,
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 => 4,
            Self::Int48 => 6,
            Self::Int64 | Self::Float64 => 8,
            Self::Blob(n) | Self::Text(n) => n,
        }
    }

```


这里有两个潜在溢出方向。decode 时将 u64 描述的长度转为 usize，如果平台地址空间与整数宽度不允许，就立即返回 Corrupt；encode 时 len * 2 + 常量必须使用 checked_mul 和 checked_add。不要为伪造 serial code 分配对应的大缓冲区。攻击者可能给出接近 u64::MAX 的 code，却只提供几字节 payload，正确做法先验证边界再读取或复制。

content_len 返回合法 serial type 在 Body 中的字节数，不读值，也不写数据。这个函数同时用于 Header 长度预计算、Body 范围验证和记录存储需求统计。集中这一张映射表，避免两个路径对同一数据格式拥有不一致定义。

### 选择最紧凑的整数格式


以下代码取自 `src/format/serial_type.rs`（当前配套源码节选）：

```rust
    /// Choose the most compact SQLite Schema-Format-4 serial type for `value`.
    pub fn for_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(0) => Self::ConstZero,
            Value::Integer(1) => Self::ConstOne,
            Value::Integer(v) => {
                let i = *v;
                if (-128..=127).contains(&i) {
                    Self::Int8
                } else if (-32_768..=32_767).contains(&i) {
                    Self::Int16
                } else if (-8_388_608..=8_388_607).contains(&i) {
                    Self::Int24
                } else if (i32::MIN as i64..=i32::MAX as i64).contains(&i) {
                    Self::Int32
                } else if (-(1i64 << 47)..=(1i64 << 47) - 1).contains(&i) {
                    Self::Int48
                } else {
                    Self::Int64
                }
            }
            Value::Real(f) => {
                if f.is_nan() {
                    Self::Null
                } else {
                    Self::Float64
                }
            }
            Value::Text(s) => Self::Text(s.len()),
            Value::Blob(b) => Self::Blob(b.len()),
        }
    }
}
```


选型逻辑先判断 0 与 1，再通过有顺序的范围检查取最小的宽度。某一个边界同时处在两个候选区间时，前面较小位宽分支优先。这个顺序不能打乱。24 位、48 位不是 Rust 原生宽度，但真正存在于磁盘格式，不能在读取侧省略这些 code；官方 SQLite 确实会生成它们。

f64 的处理遵循本书的 Value 表示合同：普通 Real 换成 Float64，NaN 归为 Null。负零符号位在 Float64 编解码时保留（参见第 2 章 `Value::from_f64`），而 SQLite 的数值比较仍视正负零为相等。当前 codec 并不追求复现官方某些物理优化，例如将值为整数的 REAL 用较小整数 serial code 存储再依据列亲和性还原。它对当前 Value 表示提供确定性编码，SQL 层另行决定语义。

## 4.8 手算一条真正的 Record

用例： [NULL, 0, 1, -500000, "你好", X'CAFE']。

根据表确定 serial codes 为 0, 8, 9, 3, 25, 16。它们都小于 128，因此一共六字节。Header 还包含自身长度的一字节，总长为 7。Body 中 NULL、0、1 不占字节；-500000 的 24 位补码为 F85EE0（计算 2^24-500000=16277216）；"你好" 的 UTF-8 为 E4 BD A0 E5 A5 BD；Blob 为 CA FE。

```text
07 00 08 09 03 19 10 | f8 5e e0 e4 bd a0 e5 a5 bd ca fe
--------- Header -- | ------------------ Body --------
```

整体长度 7+3+6+2=18 字节。注意十进制代码 25 的十六进制为 19，而不是 25。这个样本检验零长度字段、负数、Unicode 与 Blob，独立于 encode/decode 的往返测试。如下 Python 实验与手算互相对照：

```python
header = bytes([7, 0, 8, 9, 3, 25, 16])
body = (-500000).to_bytes(3, "big", signed=True)
body += "你好".encode("utf-8")
body += bytes.fromhex("cafe")
record = header + body
assert len(record) == 18
print(record.hex(" "))
```

真正从 .db 文件获取这个 Record 还要解析 Cell；后续章节会实现它。不要把整个数据库或截断的 Overflow 片段直接传给 decode_record，因为文件头与 Cell 长度前缀不是 Record header。

## 4.9 Header 长度包含自身长度：一个不动点问题

如果 serial varints 合计 126 字节，初始猜测 Header size 127，可以用一字节表示，恰好正确。然而当合计 127 字节时，初始猜测 128，128 需要两个字节 Varint，真正 Header 总长就变为 129。初学者常把 128 写进 Header，随后输出两个字节的 header size 和 127 字节描述符。这样最后一个 serial type 会被误认成 Body 的第一个字节。

设 m 表示 serial varints 字节总数，H 表示 Header 总长。H = m + varint_len(H)。从 m+1 开始迭代直到等式成立。varint_len 单调不减且最大 9，正常长度情况下迅速收敛。

| m | 初始猜测 | 稳定 H | Header size 编码 |
| ---: | ---: | ---: | --- |
| 0 | 1 | 1 | 01 |
| 1 | 2 | 2 | 02 |
| 126 | 127 | 127 | 7f |
| 127 | 128 | 129 | 81 01 |
| 128 | 129 | 130 | 81 02 |
| 16381 | 16382 | 16383 | ff 7f |
| 16382 | 16383 | 16385 | 81 80 01 |

最后一行证明简单计算 m+varint_len(m+1) 也不足够。16382+1=16383，两个字节使 H=16384，而这个值又需要三个字节，最终为 16385。纯 Codec 层可以使用数千个零长度值构造边界测试，不必要求 SQL 层支持创建一张拥有这么多列的表。

### 实现 Record 编码器


以下代码取自 `src/format/record.rs`（当前配套源码节选）：

```rust
use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{Error, Result};
use crate::format::serial_type::SerialType;
use crate::format::varint::{decode_varint, put_varint, varint_len};
use crate::types::Value;

/// Encode a slice of SQL `Value`s into a SQLite Record payload.
pub fn encode_record(values: &[Value]) -> Result<Bytes> {
    let mut serial_types = Vec::with_capacity(values.len());
    let mut serial_varints = BytesMut::with_capacity(values.len() * 2);
    let mut body_len = 0usize;

    for val in values {
        let st = SerialType::for_value(val);
        let code = st.to_code()?;
        put_varint(code, &mut serial_varints);
        body_len = body_len
            .checked_add(st.content_len())
            .ok_or_else(|| Error::Execution("record body size overflow".into()))?;
        serial_types.push(st);
    }

    // Header size includes its own varint length; solve fixed point (handles 127->129 boundary).
    let st_bytes_len = serial_varints.len();
    let mut header_size = st_bytes_len + 1;
    while varint_len(header_size as u64) + st_bytes_len != header_size {
        header_size = st_bytes_len + varint_len(header_size as u64);
    }

    let mut out = BytesMut::with_capacity(header_size + body_len);
    put_varint(header_size as u64, &mut out);
    out.extend_from_slice(&serial_varints);

    for (val, st) in values.iter().zip(serial_types) {
        encode_field_body(val, st, &mut out);
    }
    Ok(out.freeze())
}
```


第一次遍历 values 得到 serial types、各个 Varint 并累计 body_len。checked_add 检测 Body 长度累加溢出。随后根据 Header 不动点求总长，申请 BytesMut，写入稳定后的 H 与 serial varints，最后编码字段。这个过程比先乱猜 Header 长度、写完 Body 后再整体移动数据更容易审查。

BytesMut::with_capacity 只预分配内存，实际长度随写入增长。因此 encode_field_body 不需要共享可变游标，也不会写未初始化的内存。不过这一调用仍假设输入可合理分配；若扩展成为暴露任意不可信巨大 Value 的服务，还需设字段数和总字节上限并检查 header_size + body_len。在当前实现中，长 payload 处理和资源限制还会由 Overflow 层及调用边界提供。

## 4.10 写入 24/48 位补码与 REAL


以下代码取自 `src/format/record.rs`（当前配套源码节选）：

```rust
fn encode_field_body(val: &Value, st: SerialType, out: &mut BytesMut) {
    match (val, st) {
        (_, SerialType::Null | SerialType::ConstZero | SerialType::ConstOne) => {}
        (Value::Integer(i), SerialType::Int8) => out.put_i8(*i as i8),
        (Value::Integer(i), SerialType::Int16) => out.put_i16(*i as i16),
        (Value::Integer(i), SerialType::Int24) => {
            let b = (*i).to_be_bytes();
            out.put_slice(&b[5..8]);
        }
        (Value::Integer(i), SerialType::Int32) => out.put_i32(*i as i32),
        (Value::Integer(i), SerialType::Int48) => {
            let b = (*i).to_be_bytes();
            out.put_slice(&b[2..8]);
        }
        (Value::Integer(i), SerialType::Int64) => out.put_i64(*i),
        (Value::Real(f), SerialType::Float64) => out.put_f64(*f),
        (Value::Text(s), SerialType::Text(_)) => out.put_slice(s.as_bytes()),
        (Value::Blob(b), SerialType::Blob(_)) => out.put_slice(b),
        _ => unreachable!("SerialType::for_value matched every Value variant"),
    }
}
```


Int24 取 i64 大端表示的最后三字节，因为 SerialType::for_value 已经证明原始值在 24 位有符号范围之内，舍弃高位扩展位不会丢失信息。Int48 同理保留最后六字节。正数与负数走同一个编码分支。

若未经范围验证的 i64 直接截成 24 位，大值将回绕，因此选型与写入分支之间必须保持不变量：serial type 来自同一个 Value。encode_field_body 不是供外部随意构造任意 Value/SerialType 组合的公开接口；unreachable! 表示内部出现了违反约定的程序缺陷，不能作为解析不可信文件的错误处理。

Real 使用 BytesMut 的 put_f64 大端编码，而不是把宿主平台内存顺序直接复制进文件，更不是 cast 成 i64 丢失小数。TEXT 使用 as_bytes，BLOB 可直接复制任意字节。

## 4.11 解码 Record：先封住 Header，再走 Body


以下代码取自 `src/format/record.rs`（当前配套源码节选）：

```rust
/// Decode a complete SQLite Record payload into `Vec<Value>`.
pub fn decode_record(payload: &[u8]) -> Result<Vec<Value>> {
    if payload.is_empty() {
        return Err(Error::Corrupt("empty record payload".into()));
    }
    let (hdr_size_u64, mut pos) = decode_varint(payload)?;
    let hdr_size = usize::try_from(hdr_size_u64)
        .map_err(|_| Error::Corrupt("record header size overflow".into()))?;
    if hdr_size < pos || hdr_size > payload.len() {
        return Err(Error::Corrupt(format!(
            "invalid record header size {hdr_size} (payload len {})",
            payload.len()
        )));
    }

    let mut serial_types = Vec::new();
    while pos < hdr_size {
        let (code, used) = decode_varint(&payload[pos..hdr_size])?;
        pos += used;
        serial_types.push(SerialType::from_code(code)?);
    }
    if pos != hdr_size {
        return Err(Error::Corrupt("record header varints misaligned".into()));
    }

    let mut body_pos = hdr_size;
    let mut values = Vec::with_capacity(serial_types.len());
    for st in serial_types {
        let len = st.content_len();
        let end = body_pos
            .checked_add(len)
            .ok_or_else(|| Error::Corrupt("record body offset overflow".into()))?;
        if end > payload.len() {
            return Err(Error::Corrupt(format!(
                "truncated record body: need {end} bytes, have {}",
                payload.len()
            )));
        }
        let slice = &payload[body_pos..end];
        body_pos = end;
        values.push(decode_field_body(st, slice)?);
    }

    Ok(values)
}
```


关键在于两个边界。第一个是 Header 范围：读取 header size 与消费长度，将 u64 安全转换成 usize，并验证 Header 至少大于等于 size Varint 的字节数且不超过 payload.len。之后解析 serial code 必须使用 &payload[pos..hdr_size]，不能使用 &payload[pos..]。这样一个在 Header 尾部开始的残缺 Varint 不会吞食 Body 字节。

第二个是 Body：对每列调用 content_len，再用 checked_add 计算 end，确认 end 不大于 payload.len，才取得切片和解码值。这样 Int24、f64 等固定宽度分支即使使用固定数组索引，也是在调用边界经过长度验证的。零长度字段获得空切片，然后从 serial type 得出 NULL 或常量整数。

当前 decode_record 在读完所声明字段后返回 values，没有另行要求 body_pos == payload.len()；输入若有多余 trailing bytes，并不一定被拒绝。实际 Cell 层负责 payload 边界，进一步的严格验证和 integrity_check 可以关注尾字节及预期列数量。不要把现有 codec 说成能拒绝所有可能的 malformed Record。应当设计专门的回归测试，确认证明覆盖了哪些情况。

### 从字节恢复有符号整数


以下代码取自 `src/format/record.rs`（当前配套源码节选）：

```rust
fn decode_field_body(st: SerialType, slice: &[u8]) -> Result<Value> {
    match st {
        SerialType::Null => Ok(Value::Null),
        SerialType::ConstZero => Ok(Value::Integer(0)),
        SerialType::ConstOne => Ok(Value::Integer(1)),
        SerialType::Int8 => Ok(Value::Integer((slice[0] as i8) as i64)),
        SerialType::Int16 => Ok(Value::Integer(
            i16::from_be_bytes([slice[0], slice[1]]) as i64
        )),
        SerialType::Int24 => {
            let raw = ((slice[0] as u32) << 16) | ((slice[1] as u32) << 8) | (slice[2] as u32);
            // Arithmetic right shift sign-extends bit 23 cleanly across bits 24..31.
            let signed = ((raw << 8) as i32) >> 8;
            Ok(Value::Integer(signed as i64))
        }
        SerialType::Int32 => {
            Ok(Value::Integer(
                i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]) as i64,
            ))
        }
        SerialType::Int48 => {
            let raw = ((slice[0] as u64) << 40)
                | ((slice[1] as u64) << 32)
                | ((slice[2] as u64) << 24)
                | ((slice[3] as u64) << 16)
                | ((slice[4] as u64) << 8)
                | (slice[5] as u64);
            // Arithmetic right shift sign-extends bit 47 cleanly across bits 48..63.
            let signed = ((raw << 16) as i64) >> 16;
            Ok(Value::Integer(signed))
        }
        SerialType::Int64 => Ok(Value::Integer(i64::from_be_bytes(
            slice.try_into().unwrap(),
        ))),
        SerialType::Float64 => {
            let f = f64::from_be_bytes(slice.try_into().unwrap());
            Ok(Value::from_f64(f))
        }
        SerialType::Text(_) => {
            let s = std::str::from_utf8(slice)
                .map_err(|e| Error::Corrupt(format!("invalid UTF-8 in TEXT record field: {e}")))?;
            Ok(Value::Text(s.to_owned()))
        }
        SerialType::Blob(_) => Ok(Value::Blob(Bytes::copy_from_slice(slice))),
    }
}
```


Int24 先把三个字节放入 u32 的低 24 位，得到 0x00F85EE0。直接 cast 为 i64 会得到正数 16277216，显然与原来的 -500000 不符。正确方法是左移 8 位，把原来 24 位的符号位移到 i32 的最高位，然后转换为 i32、算术右移 8 位。算术右移补上符号位，得到 0xFFF85EE0，转为 i64 后依然是 -500000。48 位用同样方法左移/右移 16 位。

检查一下数学上的解释：n 位补码整数，若最高位 1，则表示 unsigned_raw - 2^n，否则就是 unsigned_raw。这一公式可以作为 Python oracle：

```python
for h in ("000000", "7fffff", "800000", "f85ee0", "ffffff"):
    raw = int(h, 16)
    expected = raw - (1 << 24) if raw & (1 << 23) else raw
    assert expected == int.from_bytes(bytes.fromhex(h),
                                     "big", signed=True)
    print(h, expected)
```

输出 0、8388607、-8388608、-500000、-1。每个值都处于适合测试的边界或具有代表性的负整数。TEXT 验证 std::str::from_utf8，非法字节返回错误；BLOB 则直接复制，不做这种转换。若为让非法 TEXT 看起来正常而偷偷使用 replacement 字符，写回时可能丢失原始信息。第 2 章的文件头验证已经明确 UTF-8 边界：UTF-16 不能被简单强制当作 UTF-8 读取。

### 读回 REAL 列中的整数编码

用官方 SQLite 建一张只有 `a REAL` 的表，插入 `5.0`。紧凑编码可以把它写成一字节整数。`decode_record` 只看字节，因此可能返回 `Integer(5)`。第 8 章拿到列定义之后，`TableMeta::materialize_row` 会把 REAL 列中的整数恢复成 `Real(5.0)`。测试 `a/2` 时，前者执行整数除法得到 2，后者才得到 2.5。把转换放在行物化阶段，就能保留普通整数列的精度。

## 4.12 RowId 与 Record 字段不可混为一谈

Table Leaf Cell 先包含 payload length、rowid，再包含 Record。rowid 单独使用 SQLite Varint；Record 的 INTEGER 字段按 serial type 使用规定长度的补码。不要拿 Record 中一个整数的 Body 替代 rowid 的 Varint bytes。

一个易同时踩到这两种规则的场景是 INTEGER PRIMARY KEY 列：在支持的 rowid table 中，它通常是物理 Cell rowid 的别名。Record 中对应位置保存 NULL，读取整行时由 schema 层依据 Cell 的 rowid 填充别名。不能在通用 decode_record 中猜测第一个 NULL 是 rowid。如果某张表的第一列本来允许 NULL，这样猜会改变真实数据。

索引键比较也不等于对 Record 字节直接排序。INTEGER -1 的 Body 可能为 ff，INTEGER 1 由 code 9 表示、不需要 Body；若依据磁盘字节字典序比较，完全可能得到一个与 SQLite 数值顺序不同的结果。Index B-Tree 必须解析键并使用符合 SQL 语义的比较器，第 13 与第 16 章继续这一问题。物理编码与逻辑比较分离，正是第二章 Value 不 derive Ord 的原因。

## 4.13 Codec 测试：不仅关心函数自身是否一致


以下代码取自 `src/format/record.rs`（当前配套源码节选）：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_serial_types_including_24bit_48bit_and_large_headers() {
        let row = vec![
            Value::Null,
            Value::Integer(0),                     // SerialType 8 (0B)
            Value::Integer(1),                     // SerialType 9 (0B)
            Value::Integer(-1),                    // SerialType 1 (1B)
            Value::Integer(-128),                  // SerialType 1 min
            Value::Integer(127),                   // SerialType 1 max
            Value::Integer(-32_768),               // SerialType 2 min
            Value::Integer(8_388_607),             // SerialType 3 (24-bit max)
            Value::Integer(-8_388_608),            // SerialType 3 (24-bit min)
            Value::Integer(-500_000),              // SerialType 3 negative
            Value::Integer(1_000_000_000),         // SerialType 4 (32-bit)
            Value::Integer((1i64 << 47) - 1),      // SerialType 5 (48-bit max)
            Value::Integer(-(1i64 << 47)),         // SerialType 5 (48-bit min)
            Value::Integer(-9_000_000_000_000),    // SerialType 5 negative
            Value::Integer(i64::MAX),              // SerialType 6 (64-bit max)
            Value::Integer(i64::MIN),              // SerialType 6 (64-bit min)
            Value::from_f64(std::f64::consts::PI), // SerialType 7
            Value::Text("你好，Rust SQLite!".into()),
            Value::Blob(Bytes::from_static(&[0x00, 0xDE, 0xAD, 0xBE, 0xEF])),
        ];

        let encoded = encode_record(&row).unwrap();
        let decoded = decode_record(&encoded).unwrap();
        assert_eq!(decoded.len(), row.len());
        for (a, b) in row.iter().zip(decoded.iter()) {
            assert!(a.bit_identical(b), "mismatch: {a:?} vs {b:?}");
        }

        // Test 130-column record crossing the 127-byte header_size varint boundary!
        let wide: Vec<Value> = (0..130).map(Value::Integer).collect();
        let wide_enc = encode_record(&wide).unwrap();
        let wide_dec = decode_record(&wide_enc).unwrap();
        assert_eq!(wide_dec.len(), 130);
        for (a, b) in wide.iter().zip(wide_dec.iter()) {
            assert!(a.bit_identical(b));
        }

        // Reserved serial type 10 must fail with Corrupt
        assert!(matches!(decode_record(&[2, 10]), Err(Error::Corrupt(_))));
    }
}
```


运行两种现有 codec 测试：

```bash
cargo test --offline --locked roundtrip_boundary_varints_and_negative_rowids
cargo test --offline --locked roundtrip_all_serial_types_including_24bit_48bit_and_large_headers
```

第一种关注 Varint 边界与负 rowid；第二种构造各种 Value，验证 Record 编码再解码后表示相等。测试明确含 24 位、48 位最大最小值、负数、正常 Real、Unicode TEXT、BLOB，以及 Header 超过 127 字节边界的 130 列记录。在这里 bit_identical 的目的只是验证支持值的表示，不是实现 SQL WHERE 条件的比较。

### 真正的 SQLite 文件作为第二份独立证据

在当前完整配套工程中，而不是本章尚未实现 B-Tree 的独立早期程序，可以创建外部库并验证记录结果：

```bash
d=$(mktemp -d)
sqlite3 "$d/record.db" \
  "PRAGMA page_size=4096; CREATE TABLE t(a,b,c,d,e,f); \
   INSERT INTO t VALUES(NULL,0,1,-500000,'你好',X'CAFE');"
sqlite3 -nullvalue NULL "$d/record.db" \
  "SELECT a,b,c,d,e FROM t;"
cargo run --offline --locked -- "$d/record.db" \
  "SELECT a,b,c,d,e FROM t;"
```

官方输出内容是 NULL|0|1|-500000|你好，mini-sqlite 还会打印列名表头。我们这里只选择前五列，让两端统一输出可显示文本；如果选择 f，mini-sqlite 格式化 Blob 的显示值为 X'CAFE'，官方 CLI 直接展示 BLOB 则未必相同。两种输出格式差异不意味文件损坏。真正可复验的方式是依据支持的查询范围比较字段类型、语义或 payload 字节。

#### 实机核对负零的符号位

单列 NUMERIC 的负零不是 INTEGER 0，而是保留符号位的 REAL。使用本机 SQLite 3.55.0 创建新文件，再由最终版 mini-sqlite 更新同一值并交接：

```bash
lab=$(mktemp -d)
db="$lab/signed-zero.db"
sqlite3 -init /dev/null "$db" "PRAGMA page_size=4096; CREATE TABLE t(n NUMERIC); INSERT INTO t VALUES(-0.0);"
cargo run --offline --locked -q -- "$db" ".hex 2 4096" | tail -n 1
cargo run --offline --locked -q -- "$db" "UPDATE t SET n=n;"
cargo run --offline --locked -q -- "$db" ".hex 2 4096" | tail -n 1
sqlite3 -init /dev/null "$db" "SELECT typeof(n),quote(n) FROM t; PRAGMA integrity_check;"
```

本机实测（更新前后字节相同）：

```text
00001ff0  00 00 00 00 0a 01 02 07  80 00 00 00 00 00 00 00  |................|
00001ff0  00 00 00 00 0a 01 02 07  80 00 00 00 00 00 00 00  |................|
real|0.0
ok
```

真正的 Cell 从 0x1ff4 开始：0a（10 字节 Record）、01（rowid）、02（Record 头长）、07（Float64 类型），以及 IEEE-754 大端八字节 80 00 00 00 00 00 00 00。首位为符号位，其余位均为零，证明这不是正零或 INTEGER 0。SQL 文本展示为 0.0 不代表符号位丢失。

本章基础验收仍是 Codec 单元测试，而完整外部双向差分实验在树、Schema、SQL 等阶段逐步扩展。“编解码互相一致”和“官方 SQLite 能够正确读取”是两份不同证据，必须分别建立。

## 4.14 练习：破坏一个不变量并观察失败位置

在一个独立实验文件中构造如下反例；不要对已有通过的测试或真实数据库做破坏性修改。每个例子都可以从几字节 payload 直接调用 decode_record：

1. [0x02, 0x0a]：Header 长 2，serial code 10 保留，应在 SerialType::from_code 失败。
2. [0x02, 0x01]：声称一个 Int8 字段，但是没有 Body，应在 Body 范围检查失败。
3. [0x02, 0x81, 0x00]：Header 长 2，serial Varint 在 Header 最后一字节开始，却直到 Body 才遇到终止。应拒绝吞读 Body。
4. [0x02, 0x0f, 0xff]：一字节 TEXT，非法 UTF-8。应在 from_utf8 返回 Corrupt。
5. [0x03, 0x08, 0x09]：两个零长度 Body 常量 0、1，应成功且两值不同。
6. [0x02, 0x0c]：空 BLOB，不得被误解为 NULL。

下一步生成各种 serial code，包括大于 payload.len 的巨额值。对每一个仅做小输入、有资源上限的实验，确认解析错误不应导致超大分配或 panic。Record codec 是这一练习的理想环境，因为它不依赖外部文件或 SQL Parser。

再写一份精确的 Header 长度边界测试：构造 126、127、128 个 Value::Null，它们各对应一字节 serial type。直接 decode_varint(encoded) 检查 H 分别为 127、129、130，再验证解出正确数量的 NULL。此测试将不动点数学结论与真实代码绑定，避免“只测 130 列，没有测精确跳变边界”。

## 4.15 小结：有了可验证的 Payload

本章完成了 SQLite 的 Varint 与 Record 编解码。我们理解了整数的字节协议、Header 自指长度、非原生位宽整数与不同存储类的边界，也知道最低限度的 codec 测试和外部验证分别能证明什么。

教学标签 `ch4` 对应 codec 的实现阶段，可用 `git show ch4:src/format/varint.rs` 查阅源码。本书的代码节选来自配套版本；整库实验请在 `ch24` 运行。

下一章要解决“怎样将变长记录放入固定 4096 字节的 PageBuf，且能够有序查找、插入、删除及回收页内碎片”。现在我们无需重新发明记录格式，每个 Cell 可以携带已经编码好的 payload；只要 Cell 层保证正确切分和重组，Record 解码器便有了清晰、可独立验证的职责。这种先构建最小正确组件再逐层组装的节奏，正是 Tokio 实战式教程所倡导的学习方式。

<!-- measured:4 -->

**本机实测**　Page 2 第一个 Cell 的页内偏移和完整字节，最后两行来自 Rust 查询。

```text
0x0fec  12 01 07 00 08 09 03 19 10 f8 5e e0 e4 bd a0 e5 a5 bd ca fe
a|b|c|d|e
NULL|0|1|-500000|你好
```

<!-- end:4 -->

## 阶段源码实验

在干净的学习副本内切换到 `ch4`。先单独运行本章实验，再运行这个标签已包含的全部测试，检查前面各章的行为是否仍然成立。

```bash
git switch --detach ch4
cargo test --offline --locked --test chapter_04
cargo test --offline --locked
```

下面是 `ch4` 中的 `tests/chapter_04.rs` 全文。

```rust
use mini_sqlite::{
    format::{decode_record, encode_record},
    types::Value,
};
#[test]
fn record_roundtrip() {
    let v = vec![
        Value::Null,
        Value::Integer(-32769),
        Value::Text("编码".into()),
    ];
    let p = encode_record(&v).unwrap();
    assert!(
        decode_record(&p)
            .unwrap()
            .iter()
            .zip(v.iter())
            .all(|(a, b)| a.bit_identical(b))
    );
    assert!(decode_record(&p[..p.len() - 1]).is_err());
}

#[test]
fn record_keeps_real_negative_zero_sign_bit() {
    let v = Value::from_f64(-0.0);
    let encoded = encode_record(std::slice::from_ref(&v)).unwrap();
    assert!(decode_record(&encoded).unwrap()[0].bit_identical(&Value::Real(-0.0)));
}
```

全书复核脚本只在主线提供。请先回到 `main`。脚本会另建临时副本，逐章检出和测试，不会移动你当前的分支。

```bash
git switch main
python3 book/verify_chapter_versions.py
```
