//! Read-only adapters for extended archive, disk image, installer, legacy, and stream formats.
pub(crate) mod bzip1;
pub(crate) mod disk;
pub(crate) mod fs;
pub(crate) mod installer;
pub(crate) mod legacy;
pub(crate) mod proprietary;

use crate::{
    Entry, Format, Source, Status, checkpoint, decode,
    index::{Index, MAX_FILE, MAX_RATIO, MAX_TOTAL},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

pub(crate) const MAX_MEM_PAYLOAD: u64 = 128 << 20;

#[derive(Clone, Debug)]
pub(crate) enum ExtPayload {
    Empty,
    Bytes(Vec<u8>),
}

pub(crate) struct ExtArchive {
    format: Format,
    payloads: Vec<ExtPayload>,
}

impl ExtArchive {
    pub(crate) fn new(format: Format, payloads: Vec<ExtPayload>) -> Self {
        Self { format, payloads }
    }

    pub(crate) fn format(&self) -> Format {
        self.format
    }

    pub(crate) fn visit(
        &self,
        _source: &Source,
        items: &[Entry],
        only: Option<usize>,
        check: &dyn Fn() -> Result<()>,
        mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.payloads.len() == items.len(),
            anyhow!("extended archive entry mismatch").context(Status::Corrupt)
        );
        let range = only.map_or(0..items.len(), |i| i..i + 1);
        for i in range {
            check()?;
            match &self.payloads[i] {
                ExtPayload::Empty => {
                    let mut empty = io::empty();
                    accept(i, &mut empty)?;
                }
                ExtPayload::Bytes(data) => {
                    let mut cursor = io::Cursor::new(data.as_slice());
                    accept(i, &mut cursor)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct ExtBuilder<'a> {
    pub(crate) index: Index,
    pub(crate) payloads: Vec<ExtPayload>,
    pub(crate) limit: u64,
    pub(crate) mem_used: u64,
    pub(crate) mode: &'a str,
    pub(crate) overrides: &'a HashMap<usize, String>,
}

impl<'a> ExtBuilder<'a> {
    pub(crate) fn new(
        source_len: u64,
        mode: &'a str,
        overrides: &'a HashMap<usize, String>,
    ) -> Self {
        Self {
            index: Index::default(),
            payloads: Vec::new(),
            limit: source_len.saturating_mul(MAX_RATIO).min(MAX_TOTAL),
            mem_used: 0,
            mode,
            overrides,
        }
    }

    fn mode_for(&self, i: usize) -> &str {
        self.overrides
            .get(&i)
            .map(String::as_str)
            .unwrap_or(self.mode)
    }

    pub(crate) fn push_bytes(
        &mut self,
        raw_name: Vec<u8>,
        utf8: bool,
        dir: bool,
        data: Vec<u8>,
        expected_crc: Option<u32>,
    ) -> Result<()> {
        let size = data.len() as u64;
        policy!(!dir || size == 0, "目录条目不能包含数据");
        policy!(size <= MAX_FILE, "条目大小超过上限");
        policy!(
            size <= self.limit.saturating_sub(self.index.total),
            "归档压缩比或总大小超限"
        );
        self.mem_used = self.mem_used.saturating_add(size);
        policy!(self.mem_used <= MAX_MEM_PAYLOAD, "扩展格式内存预算超限");
        let crc = if dir { 0 } else { crc32fast::hash(&data) };
        if let Some(exp) = expected_crc {
            ensure!(
                crc == exp,
                anyhow!("条目 CRC32 校验失败").context(Status::Corrupt)
            );
        }
        let idx = self.index.items.len();
        let (decoded, enc) = decode(&raw_name, utf8, self.mode_for(idx))?;
        let name = normalize_entry_name(&decoded, dir)?;
        self.index.push(Entry {
            raw_name: raw_name.into_boxed_slice(),
            name,
            enc,
            size,
            dir,
            crc,
            zip_method: None,
        })?;
        self.payloads.push(if dir || size == 0 {
            ExtPayload::Empty
        } else {
            ExtPayload::Bytes(data)
        });
        Ok(())
    }

    pub(crate) fn push_dir(&mut self, raw_name: Vec<u8>, utf8: bool) -> Result<()> {
        self.push_bytes(raw_name, utf8, true, Vec::new(), None)
    }

    pub(crate) fn finish(self, format: Format) -> Result<(ExtArchive, Index)> {
        ensure!(
            self.overrides.keys().all(|&i| i < self.index.items.len()),
            "编码索引超出范围"
        );
        self.index.check_parents()?;
        Ok((ExtArchive::new(format, self.payloads), self.index))
    }
}

pub(crate) fn normalize_entry_name(raw: &str, dir: bool) -> Result<String> {
    let mut s = raw.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_owned();
    }
    if dir {
        s = s.trim_end_matches('/').to_owned();
    }
    ensure!(
        !s.is_empty(),
        anyhow!("归档条目名称为空").context(Status::Policy)
    );
    Ok(s)
}

pub(crate) fn try_open_magic(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    checkpoint(cancel)?;
    if let Some(res) = proprietary::try_open(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    if let Some(res) = disk::try_open_magic(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    if let Some(res) = installer::try_open_msi(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    if let Some(res) = legacy::try_open(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    Ok(None)
}

pub(crate) fn try_open_post_iso(
    file: &mut File,
    source: &Source,
    _prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    checkpoint(cancel)?;
    disk::try_open_udf(file, source, mode, overrides, cancel)
}

pub(crate) fn try_open_post_zip(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    checkpoint(cancel)?;
    if let Some(res) = installer::try_open_nsis(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    if let Some(res) = disk::try_open_img(file, source, prefix, mode, overrides, cancel)? {
        return Ok(Some(res));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Shared bounded codec helpers
// ---------------------------------------------------------------------------

pub(crate) fn read_bounded(mut reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let cap = limit.min(MAX_MEM_PAYLOAD);
    let mut out = Vec::new();
    let mut buf = [0u8; 32 << 10];
    loop {
        let n = reader.read(&mut buf).context(Status::Corrupt)?;
        if n == 0 {
            break;
        }
        let next = (out.len() as u64).saturating_add(n as u64);
        policy!(next <= cap, "解压大小超过内存预算");
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

pub(crate) fn decode_deflate_raw(input: &[u8], limit: u64) -> Result<Vec<u8>> {
    read_bounded(flate2::read::DeflateDecoder::new(input), limit)
}

pub(crate) fn decode_zlib(input: &[u8], limit: u64) -> Result<Vec<u8>> {
    read_bounded(flate2::read::ZlibDecoder::new(input), limit)
}

pub(crate) fn decode_bzip2(input: &[u8], limit: u64) -> Result<Vec<u8>> {
    #[cfg(windows)]
    {
        read_bounded(bzip2::read::BzDecoder::new(input), limit)
    }
    #[cfg(not(windows))]
    {
        let _ = (input, limit);
        Err(anyhow!("当前平台未启用 Bzip2 解码").context(Status::Policy))
    }
}

pub(crate) fn decode_zstd(input: &[u8], limit: u64) -> Result<Vec<u8>> {
    let dec = crate::stream::zstd_decoder(io::Cursor::new(input))?;
    read_bounded(dec, limit)
}

pub(crate) fn decode_lzma_props(
    props: &[u8],
    data: &[u8],
    uncomp_size: u64,
    limit: u64,
) -> Result<Vec<u8>> {
    ensure!(
        props.len() == 5,
        anyhow!("invalid LZMA props length").context(Status::Corrupt)
    );
    let props_byte = props[0];
    let dict_size = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
    let need_kb = lzma_rust2::lzma_get_memory_usage_by_props(dict_size, props_byte)
        .context(Status::Corrupt)?;
    policy!(need_kb <= 128 * 1024, "LZMA 字典内存超出限制");
    let mut reader =
        lzma_rust2::LzmaReader::new_with_props(data, uncomp_size, props_byte, dict_size, None)
            .context(Status::Corrupt)?;
    reader.set_relaxed_end_condition(true);
    read_bounded(reader, limit)
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust RFC 3174 SHA-1 (no extra Cargo.toml dependencies)
// ---------------------------------------------------------------------------

pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn base64_decode(input: &[u8]) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut n = 0usize;
    let mut pad = 0usize;
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            buf[n] = 0;
            n += 1;
            pad += 1;
        } else if let Some(v) = val(b) {
            ensure!(pad == 0, anyhow!("invalid base64").context(Status::Corrupt));
            buf[n] = v;
            n += 1;
        } else {
            return Err(anyhow!("invalid base64 char").context(Status::Corrupt));
        }
        if n == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if pad < 2 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
            }
            if pad < 1 {
                out.push((buf[2] << 6) | buf[3]);
            }
            n = 0;
            pad = 0;
        }
    }
    ensure!(n == 0, anyhow!("truncated base64").context(Status::Corrupt));
    Ok(out)
}

#[inline]
pub(crate) fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
#[inline]
pub(crate) fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
pub(crate) fn le_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
#[inline]
pub(crate) fn be_u16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}
#[inline]
pub(crate) fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
pub(crate) fn be_u64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

pub(crate) fn utf16le_lossy_cstr(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for ch in bytes.as_chunks::<2>().0 {
        let u = u16::from_le_bytes([ch[0], ch[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

pub(crate) fn utf16be_lossy(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for ch in bytes.as_chunks::<2>().0 {
        units.push(u16::from_be_bytes([ch[0], ch[1]]));
    }
    String::from_utf16_lossy(&units)
}

pub(crate) fn read_file_bytes(file: &mut File, offset: u64, len: u64) -> Result<Vec<u8>> {
    policy!(len <= MAX_MEM_PAYLOAD, "读取块超出内存上限");
    file.seek(SeekFrom::Start(offset))
        .context(Status::Corrupt)?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).context(Status::Corrupt)?;
    Ok(buf)
}
