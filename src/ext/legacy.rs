//! Read-only parsers for classic/legacy archive formats:
//! ARJ, ACE, BH (BlakHole), PEA (PeaZip), and PMA (PMarc).
use super::{
    ExtArchive, ExtBuilder, decode_bzip2, decode_deflate_raw, decode_lzma_props, decode_zlib,
    decode_zstd, le_u16, le_u32, le_u64, read_file_bytes,
};
use crate::{Format, Source, Status, checkpoint, index::Index, lzh_write::crc16_arc};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

pub(crate) fn try_open(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    let len = source.length;
    if prefix.len() >= 14 && &prefix[7..14] == b"**ACE**" {
        return open_ace(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.len() >= 4 && prefix.starts_with(b"BH\x05\x07") {
        return open_bh(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.len() >= 10
        && prefix[0] == 0xEA
        && matches!(prefix[1], 1 | 2)
        && is_pea_header(prefix)
    {
        return open_pea(file, len, mode, overrides, cancel).map(Some);
    }
    if is_pma_header(prefix) {
        return open_pma(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.len() >= 10 && prefix[0] == 0x60 && prefix[1] == 0xEA {
        let bhs = usize::from(le_u16(prefix, 2));
        if (30..=2600).contains(&bhs) {
            return open_arj(file, len, mode, overrides, cancel).map(Some);
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// ARJ (methods 0 Stored, 1-3 Huffman/LZSS, 4 Fast LZ77)
// ---------------------------------------------------------------------------

struct ArjBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u32,
}

impl<'a> ArjBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn fill(&mut self, n: u32) {
        while self.bits < n && self.pos < self.data.len() {
            self.buf |= u32::from(self.data[self.pos]) << (24 - self.bits);
            self.pos += 1;
            self.bits += 8;
        }
    }

    fn get_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        self.fill(n);
        let val = self.buf >> (32 - n);
        self.buf <<= n;
        self.bits = self.bits.saturating_sub(n);
        val
    }
}

fn decode_arj_method4(comp: &[u8], orig_size: usize) -> Result<Vec<u8>> {
    let mut br = ArjBitReader::new(comp);
    let mut out = Vec::with_capacity(orig_size.min(64 << 10));
    while out.len() < orig_size {
        let mut len = 0usize;
        while len < 7 && br.get_bits(1) != 0 {
            len += 1;
        }
        if len == 0 {
            out.push(br.get_bits(8) as u8);
        } else {
            let extra_len = br.get_bits(len as u32) as usize;
            let match_len = ((1usize << len) - 1) + extra_len + 2;
            let mut ptr_bits = 0usize;
            while ptr_bits < 4 && br.get_bits(1) != 0 {
                ptr_bits += 1;
            }
            let width = ptr_bits + 9;
            let base = if ptr_bits == 0 {
                0
            } else {
                ((1usize << ptr_bits) - 1) << 9
            };
            let dist = base + (br.get_bits(width as u32) as usize) + 1;
            ensure!(
                dist <= out.len(),
                anyhow!("ARJ4 回溯距离越界").context(Status::Corrupt)
            );
            for _ in 0..match_len {
                if out.len() >= orig_size {
                    break;
                }
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
    Ok(out)
}

fn open_arj(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut is_first = true;

    loop {
        checkpoint(cancel)?;
        let pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if pos + 4 > length {
            break;
        }
        let mut lead = [0u8; 4];
        file.read_exact(&mut lead)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            lead[0] == 0x60 && lead[1] == 0xEA,
            anyhow!("无效 ARJ 头标识").context(Status::Corrupt)
        );
        let basic_size = usize::from(le_u16(&lead, 2));
        if basic_size == 0 {
            break;
        }
        ensure!(
            (30..=2600).contains(&basic_size),
            anyhow!("ARJ 基本头大小异常").context(Status::Corrupt)
        );
        let mut basic = vec![0u8; basic_size];
        file.read_exact(&mut basic)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let mut crc_b = [0u8; 4];
        file.read_exact(&mut crc_b)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let header_crc = le_u32(&crc_b, 0);
        ensure!(
            crc32fast::hash(&basic) == header_crc,
            anyhow!("ARJ 头 CRC32 校验失败").context(Status::Corrupt)
        );
        // Skip extended headers
        loop {
            let mut ext_b = [0u8; 2];
            file.read_exact(&mut ext_b)
                .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
            let ext_size = usize::from(le_u16(&ext_b, 0));
            if ext_size == 0 {
                break;
            }
            let cur = file
                .stream_position()
                .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
            file.seek(SeekFrom::Start(cur + ext_size as u64 + 4))
                .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        }

        let first_hdr_size = usize::from(basic[0]);
        let arj_flags = basic[4];
        let method = basic[5];
        let file_type = basic[6];
        let comp_size = le_u32(&basic, 12) as u64;
        let orig_size = le_u32(&basic, 16) as u64;
        let file_crc = le_u32(&basic, 20);

        ensure!(
            (arj_flags & 0x01) == 0,
            anyhow!("加密 ARJ 归档暂不支持").context(Status::Password)
        );
        policy!(
            (arj_flags & (0x04 | 0x08)) == 0,
            "暂不支持多卷或扩展偏移 ARJ 归档"
        );

        if is_first {
            is_first = false;
            continue;
        }
        let name_start = first_hdr_size.min(basic.len());
        let name_end = basic[name_start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(basic.len(), |i| name_start + i);
        let raw_name = basic[name_start..name_end].to_vec();
        let data_pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            data_pos.saturating_add(comp_size) <= length,
            anyhow!("ARJ 文件数据截断").context(Status::Corrupt)
        );
        file.seek(SeekFrom::Start(data_pos + comp_size))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;

        if file_type == 3 || raw_name.ends_with(b"/") || raw_name.ends_with(b"\\") {
            builder.push_dir(raw_name, false)?;
            continue;
        }
        if file_type > 1 {
            continue;
        }
        let data = match method {
            0 => read_file_bytes(file, data_pos, comp_size)?,
            4 => {
                let comp = read_file_bytes(file, data_pos, comp_size)?;
                decode_arj_method4(&comp, orig_size as usize)?
            }
            1..=3 => {
                return Err(
                    anyhow!("ARJ 方法 {method} (LZSS/Huffman) 暂未启用").context(Status::Policy)
                );
            }
            m => return Err(anyhow!("不支持的 ARJ 压缩方法: {m}").context(Status::Policy)),
        };
        ensure!(
            data.len() as u64 == orig_size,
            anyhow!("ARJ 解压长度不匹配").context(Status::Corrupt)
        );
        builder.push_bytes(raw_name, false, false, data, Some(file_crc))?;
    }
    builder.finish(Format::Arj)
}

// ---------------------------------------------------------------------------
// ACE (CRC16 header, Stored + clean Policy error for ACE 2.0/proprietary)
// ---------------------------------------------------------------------------

fn ace_crc16(bytes: &[u8]) -> u16 {
    // ACE uses the lower 16 bits of bitwise-inverted standard CRC-32.
    (!crc32fast::hash(bytes)) as u16
}

fn ace_file_crc32(bytes: &[u8]) -> u32 {
    !crc32fast::hash(bytes)
}

fn open_ace(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut saw_main = false;

    while file
        .stream_position()
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?
        + 4
        <= length
    {
        checkpoint(cancel)?;
        let mut lead = [0u8; 4];
        file.read_exact(&mut lead)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let head_crc = le_u16(&lead, 0);
        let head_size = usize::from(le_u16(&lead, 2));
        ensure!(
            head_size >= 3,
            anyhow!("ACE 块头过短").context(Status::Corrupt)
        );
        let mut body = vec![0u8; head_size];
        file.read_exact(&mut body)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            ace_crc16(&body) == head_crc,
            anyhow!("ACE 块头 CRC16 校验失败").context(Status::Corrupt)
        );
        let head_type = body[0];
        let head_flags = le_u16(&body, 1);
        let add_size = if (head_flags & 0x0001) != 0 && body.len() >= 7 {
            le_u32(&body, 3) as u64
        } else {
            0
        };
        let data_pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            data_pos.saturating_add(add_size) <= length,
            anyhow!("ACE 块数据截断").context(Status::Corrupt)
        );
        file.seek(SeekFrom::Start(data_pos + add_size))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;

        match head_type {
            0x00 => {
                ensure!(
                    body.len() >= 10 && &body[3..10] == b"**ACE**",
                    anyhow!("无效 ACE 主头签名").context(Status::Corrupt)
                );
                policy!((head_flags & 0x1800) == 0, "暂不支持多卷 ACE 归档");
                saw_main = true;
            }
            0x01 => {
                ensure!(
                    (head_flags & 0x4000) == 0,
                    anyhow!("加密 ACE 条目暂不支持").context(Status::Password)
                );
                ensure!(
                    body.len() >= 29,
                    anyhow!("ACE 文件头过短").context(Status::Corrupt)
                );
                let orig_size = le_u32(&body, 7) as u64;
                let attrs = le_u32(&body, 15);
                let file_crc = le_u32(&body, 19);
                let comp_type = body[23];
                let fname_len = usize::from(le_u16(&body, 27));
                ensure!(
                    29 + fname_len <= body.len(),
                    anyhow!("ACE 文件名越界").context(Status::Corrupt)
                );
                let raw_name = body[29..29 + fname_len].to_vec();
                let is_dir =
                    (attrs & 0x10) != 0 || raw_name.ends_with(b"/") || raw_name.ends_with(b"\\");
                if is_dir {
                    builder.push_dir(raw_name, false)?;
                    continue;
                }
                match comp_type {
                    0 => {
                        let data = read_file_bytes(file, data_pos, add_size)?;
                        ensure!(
                            data.len() as u64 == orig_size,
                            anyhow!("ACE 条目长度不匹配").context(Status::Corrupt)
                        );
                        ensure!(
                            ace_file_crc32(&data) == file_crc,
                            anyhow!("ACE 条目 CRC32 校验失败").context(Status::Corrupt)
                        );
                        builder.push_bytes(raw_name, false, false, data, None)?;
                    }
                    c => {
                        return Err(anyhow!("ACE 压缩方法 {c}（专有 ACE 1.0/2.0 编码）暂不支持")
                            .context(Status::Policy));
                    }
                }
            }
            _ => {}
        }
    }
    ensure!(saw_main, anyhow!("ACE 缺少主头").context(Status::Corrupt));
    builder.finish(Format::Ace)
}

// ---------------------------------------------------------------------------
// BH (BlakHole `BH\x05\x07`, Stored & Deflate)
// ---------------------------------------------------------------------------

fn open_bh(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut count = 0usize;

    while file
        .stream_position()
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?
        + 4
        <= length
    {
        checkpoint(cancel)?;
        let mut sig = [0u8; 4];
        file.read_exact(&mut sig)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if &sig != b"BH\x05\x07" {
            break;
        }
        let mut h = [0u8; 29];
        file.read_exact(&mut h)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let flags = le_u16(&h, 0);
        let method = h[2];
        let crc = le_u32(&h, 7);
        let comp_size = le_u32(&h, 11) as u64;
        let orig_size = le_u32(&h, 15) as u64;
        let name_len = usize::from(le_u16(&h, 23));
        let attr = le_u32(&h, 25);
        ensure!(
            (flags & 0x01) == 0,
            anyhow!("加密 BH 条目暂不支持").context(Status::Password)
        );
        let mut raw_name = vec![0u8; name_len];
        file.read_exact(&mut raw_name)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let data_pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            data_pos.saturating_add(comp_size) <= length,
            anyhow!("BH 条目数据截断").context(Status::Corrupt)
        );
        file.seek(SeekFrom::Start(data_pos + comp_size))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        count += 1;
        let is_dir = (attr & 0x10) != 0 || raw_name.ends_with(b"/") || raw_name.ends_with(b"\\");
        if is_dir {
            builder.push_dir(raw_name, false)?;
            continue;
        }
        let data = match method {
            0 => read_file_bytes(file, data_pos, comp_size)?,
            8 => {
                let comp = read_file_bytes(file, data_pos, comp_size)?;
                decode_deflate_raw(&comp, builder.limit)
                    .or_else(|_| decode_zlib(&comp, builder.limit))?
            }
            m => return Err(anyhow!("不支持的 BH 压缩方法: {m}").context(Status::Policy)),
        };
        ensure!(
            data.len() as u64 == orig_size,
            anyhow!("BH 条目解压长度不匹配").context(Status::Corrupt)
        );
        builder.push_bytes(raw_name, false, false, data, Some(crc))?;
    }
    ensure!(
        count > 0,
        anyhow!("未找到有效的 BH 条目").context(Status::Corrupt)
    );
    builder.finish(Format::Bh)
}

// ---------------------------------------------------------------------------
// PEA (PeaZip native format: 0xEA header + POD/EOS stream objects)
// ---------------------------------------------------------------------------

fn is_pea_header(prefix: &[u8]) -> bool {
    if prefix.len() < 15 {
        return false;
    }
    // Check POD stream marker after 10-byte archive header
    prefix[10..15] == *b"\x00\x00POD"
}

fn open_pea(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 18,
        anyhow!("PEA 文件过短").context(Status::Corrupt)
    );
    let hdr = read_file_bytes(file, 0, 10)?;
    ensure!(
        hdr[0] == 0xEA && matches!(hdr[1], 1 | 2),
        anyhow!("无效 PEA 归档头").context(Status::Corrupt)
    );
    let vol_ctrl = hdr[3];
    policy!(vol_ctrl == 0, "暂不支持多卷 PEA 归档");

    file.seek(SeekFrom::Start(10))
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut saw_stream = false;

    while file
        .stream_position()
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?
        + 5
        <= length
    {
        checkpoint(cancel)?;
        let mut tag = [0u8; 5];
        file.read_exact(&mut tag)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if &tag == b"\x00\x00POD" {
            // Stream header: 1B compression, 1B encryption, 1B check_type
            let mut sh = [0u8; 3];
            file.read_exact(&mut sh)
                .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
            let comp = sh[0];
            let enc = sh[1];
            ensure!(
                enc == 0,
                anyhow!("加密 PEA 流暂不支持").context(Status::Password)
            );
            saw_stream = true;

            loop {
                checkpoint(cancel)?;
                let mut otag = [0u8; 3];
                if file.read_exact(&mut otag).is_err() {
                    break;
                }
                if &otag == b"EOS" {
                    break;
                }
                if &otag == b"OBJ" {
                    let mut oh = [0u8; 15];
                    file.read_exact(&mut oh)
                        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                    let is_dir = oh[0] != 0;
                    let name_len = usize::from(le_u16(&oh, 1));
                    let comp_size = le_u64(&oh, 3);
                    let expected_crc = le_u32(&oh, 11);
                    let mut raw_name = vec![0u8; name_len];
                    file.read_exact(&mut raw_name)
                        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                    let data_pos = file
                        .stream_position()
                        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                    ensure!(
                        data_pos.saturating_add(comp_size) <= length,
                        anyhow!("PEA 对象数据截断").context(Status::Corrupt)
                    );
                    file.seek(SeekFrom::Start(data_pos + comp_size))
                        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                    if is_dir {
                        builder.push_dir(raw_name, true)?;
                        continue;
                    }
                    let raw = read_file_bytes(file, data_pos, comp_size)?;
                    let data = match comp {
                        0 => raw,
                        1 => decode_deflate_raw(&raw, builder.limit)?,
                        2 => decode_bzip2(&raw, builder.limit)?,
                        3 => {
                            ensure!(
                                raw.len() >= 5,
                                anyhow!("PEA LZMA 过短").context(Status::Corrupt)
                            );
                            decode_lzma_props(&raw[..5], &raw[5..], u64::MAX, builder.limit)?
                        }
                        4 => decode_zstd(&raw, builder.limit)?,
                        m => {
                            return Err(
                                anyhow!("不支持的 PEA 压缩算法: {m}").context(Status::Policy)
                            );
                        }
                    };
                    builder.push_bytes(raw_name, true, false, data, Some(expected_crc))?;
                } else {
                    return Err(anyhow!("无效 PEA 对象标签").context(Status::Corrupt));
                }
            }
        } else {
            break;
        }
    }
    ensure!(
        saw_stream,
        anyhow!("PEA 缺少 POD 流头").context(Status::Corrupt)
    );
    builder.finish(Format::Pea)
}

// ---------------------------------------------------------------------------
// PMA (PMarc LHA variant: `-pm0-`, `-pm1-`, `-pm2-`, `-pms-`)
// ---------------------------------------------------------------------------

fn is_pma_header(prefix: &[u8]) -> bool {
    if prefix.len() < 22 || prefix[20] > 2 {
        return false;
    }
    let method = &prefix[2..7];
    if !matches!(method, b"-pm0-" | b"-pm1-" | b"-pm2-" | b"-pms-") {
        return false;
    }
    match prefix[20] {
        0 | 1 => {
            let hdr_len = prefix[0] as usize;
            if hdr_len < 20 || prefix.len() < hdr_len + 2 {
                return false;
            }
            let sum = prefix[2..hdr_len + 2]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            sum == prefix[1]
        }
        _ => true,
    }
}

fn open_pma(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut count = 0usize;

    loop {
        checkpoint(cancel)?;
        let pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if pos >= length {
            break;
        }
        let mut h0 = [0u8; 1];
        file.read_exact(&mut h0)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if h0[0] == 0 {
            break;
        }
        let hdr_len = usize::from(h0[0]);
        ensure!(
            hdr_len >= 20,
            anyhow!("PMA 头过短").context(Status::Corrupt)
        );
        let mut hdr = vec![0u8; hdr_len + 1];
        file.read_exact(&mut hdr)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let cksum = hdr[0];
        let body = &hdr[1..];
        let calc = body.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        let level = body[18];
        if level <= 1 {
            ensure!(
                calc == cksum,
                anyhow!("PMA 头校验和失败").context(Status::Corrupt)
            );
        }
        let mut method = [0u8; 5];
        method.copy_from_slice(&body[0..5]);
        let comp_size = le_u32(body, 5) as u64;
        let orig_size = le_u32(body, 9) as u64;
        let name_len = usize::from(body[19]);
        ensure!(
            20 + name_len + 2 <= body.len(),
            anyhow!("PMA 文件名越界").context(Status::Corrupt)
        );
        let raw_name = body[20..20 + name_len].to_vec();
        let crc16 = le_u16(body, 20 + name_len);

        // Skip Level 1 extended headers
        if level == 1 {
            let ext_off = 20 + name_len + 2;
            if ext_off + 3 <= body.len() {
                let mut next_ext = usize::from(le_u16(body, ext_off + 1));
                while next_ext > 0 {
                    let mut ext_buf = vec![0u8; next_ext];
                    file.read_exact(&mut ext_buf)
                        .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                    if next_ext >= 2 {
                        next_ext = usize::from(le_u16(&ext_buf, next_ext - 2));
                    } else {
                        break;
                    }
                }
            }
        }

        let data_pos = file
            .stream_position()
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        ensure!(
            data_pos.saturating_add(comp_size) <= length,
            anyhow!("PMA 条目数据截断").context(Status::Corrupt)
        );
        file.seek(SeekFrom::Start(data_pos + comp_size))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        count += 1;

        let is_dir = raw_name.ends_with(b"/") || raw_name.ends_with(b"\\");
        if is_dir {
            builder.push_dir(raw_name, false)?;
            continue;
        }
        let data = match &method {
            b"-pm0-" => read_file_bytes(file, data_pos, comp_size)?,
            b"-pm1-" | b"-pm2-" | b"-pms-" => {
                let m = std::str::from_utf8(&method).unwrap_or("?");
                return Err(
                    anyhow!("PMA 压缩方法 {m} 暂不支持，当前支持 -pm0- 存储模式")
                        .context(Status::Policy),
                );
            }
            _ => return Err(anyhow!("不支持的 PMA 压缩方法").context(Status::Policy)),
        };
        ensure!(
            data.len() as u64 == orig_size,
            anyhow!("PMA 条目长度不匹配").context(Status::Corrupt)
        );
        ensure!(
            crc16_arc(&data) == crc16,
            anyhow!("PMA 条目 CRC-16/ARC 校验失败").context(Status::Corrupt)
        );
        builder.push_bytes(raw_name, false, false, data, None)?;
    }
    ensure!(
        count > 0,
        anyhow!("未找到有效的 PMA 条目").context(Status::Corrupt)
    );
    builder.finish(Format::Pma)
}
