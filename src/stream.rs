//! Sequential formats are scanned without unpacking. Each subsequent pass rewinds the
//! original handle, rechecks member identity, and passes a bounded reader to the caller.
use super::{
    Entry, Format, Source, Status, checkpoint, decode,
    index::{Index, MAX_FILE, MAX_ITEMS, MAX_RATIO, MAX_TOTAL},
    safe,
    tar_links::{LinkKind, RawLink, TarLinks},
};
use anyhow::{Context, Result, ensure};
use flate2::bufread::MultiGzDecoder;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Cursor, Read, Seek},
    sync::atomic::AtomicBool,
};

#[path = "cpio.rs"]
pub(crate) mod cpio;
#[path = "uue.rs"]
pub(crate) mod uue;

const MAX_METADATA: u64 = 128 << 20;
const MAX_EXTRA: u64 = 1 << 20;
const BLOCK: usize = 512;
pub const XZ_MAGIC: &[u8] = b"\xfd7zXZ\x00";
pub const LZIP_MAGIC: &[u8] = b"LZIP";
#[cfg(windows)]
pub const LZ4_MAGIC: &[u8] = b"\x04\x22\x4d\x18";
const XZ_MEM_LIMIT_KIB: u32 = 128 * 1024;
const LZIP_MAX_DICT: u64 = 128 << 20;
const ZSTD_MAX_WINDOW_LOG: u32 = 27;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Xz,
    Lzip,
    Zstd,
    #[cfg(windows)]
    Lz4,
    Z,
    Bz1,
    Lzma,
}

pub fn lzma_alone_header_valid(prefix: &[u8], file_len: u64) -> bool {
    if file_len < 18 || prefix.len() < 14 {
        return false;
    }
    let props = prefix[0];
    if props >= 225 {
        return false;
    }
    let lc = props % 9;
    let lp = (props / 9) % 5;
    if lc + lp > 4 {
        return false;
    }
    let dict_size = u32::from_le_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]);
    let dict_ok = (4096..=(128 << 20)).contains(&dict_size)
        && (dict_size.is_power_of_two()
            || (dict_size.is_multiple_of(3) && (dict_size / 3).is_power_of_two()));
    if !dict_ok {
        return false;
    }
    let uncomp = u64::from_le_bytes([
        prefix[5], prefix[6], prefix[7], prefix[8], prefix[9], prefix[10], prefix[11], prefix[12],
    ]);
    if uncomp != u64::MAX && uncomp > MAX_FILE {
        return false;
    }
    prefix[13] == 0x00
}

pub fn zstd_signature(bytes: &[u8]) -> bool {
    matches!(
        bytes.get(..4),
        Some([0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18])
    )
}

pub(crate) fn zstd_decoder<R: BufRead>(
    input: R,
) -> Result<zstd::stream::read::Decoder<'static, R>> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(input).context(Status::Corrupt)?;
    decoder
        .window_log_max(ZSTD_MAX_WINDOW_LOG)
        .context(Status::Corrupt)?;
    Ok(decoder)
}

pub fn prefix(input: &mut impl Read) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(2 * BLOCK);
    input
        .take((2 * BLOCK) as u64)
        .read_to_end(&mut buf)
        .context(Status::Corrupt)?;
    Ok(buf)
}

pub fn tar_signature(buf: &[u8], allow_empty: bool) -> bool {
    if buf.len() < BLOCK {
        return false;
    }
    if buf[257..262] == *b"ustar" {
        return true;
    }
    if buf[..BLOCK].iter().all(|&b| b == 0) {
        return allow_empty
            && buf.len() >= 2 * BLOCK
            && buf[BLOCK..2 * BLOCK].iter().all(|&b| b == 0);
    }
    let h = tar::Header::from_byte_slice(&buf[..BLOCK]);
    let sum = buf[..148]
        .iter()
        .chain(&buf[156..BLOCK])
        .map(|b| u32::from(*b))
        .sum::<u32>()
        + 8 * 32;
    h.cksum().is_ok_and(|v| v == sum)
}

struct Payload {
    reader: Box<dyn Read>,
    name: Option<Vec<u8>>,
}

impl Payload {
    fn open(source: &Source, compression: Compression) -> Result<Self> {
        let mut f = source.handle.as_file().try_clone()?;
        f.rewind()?;
        if compression == Compression::Lzip {
            let mut hdr = [0u8; 6];
            f.read_exact(&mut hdr).context(Status::Corrupt)?;
            ensure!(
                &hdr[..4] == LZIP_MAGIC && hdr[4] == 1,
                anyhow::anyhow!("invalid LZIP header").context(Status::Corrupt)
            );
            let ds = hdr[5];
            let base = 1u64 << (ds & 0x1f);
            let dict = base - (base / 16) * u64::from((ds >> 5) & 0x7);
            policy!(dict <= LZIP_MAX_DICT, "LZIP dictionary size limit exceeded");
            f.rewind()?;
            let input = BufReader::with_capacity(128 << 10, f);
            return Ok(Self {
                reader: Box::new(lzma_rust2::LzipReader::new(input)),
                name: None,
            });
        }
        if compression == Compression::Lzma {
            let mut hdr = [0u8; 13];
            f.read_exact(&mut hdr).context(Status::Corrupt)?;
            let props_byte = hdr[0];
            let dict_size = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
            let uncomp_size = u64::from_le_bytes([
                hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11], hdr[12],
            ]);
            ensure!(
                props_byte < 225,
                anyhow::anyhow!("invalid LZMA properties byte").context(Status::Corrupt)
            );
            policy!(
                uncomp_size == u64::MAX || uncomp_size <= MAX_FILE,
                "LZMA declared size limit exceeded"
            );
            let need_kb = lzma_rust2::lzma_get_memory_usage_by_props(dict_size, props_byte)
                .context(Status::Corrupt)?;
            policy!(need_kb <= XZ_MEM_LIMIT_KIB, "LZMA memory limit exceeded");
            let input = BufReader::with_capacity(128 << 10, f);
            let mut reader = lzma_rust2::LzmaReader::new_with_props(
                input,
                uncomp_size,
                props_byte,
                dict_size,
                None,
            )
            .context(Status::Corrupt)?;
            reader.set_relaxed_end_condition(true);
            return Ok(Self {
                reader: Box::new(reader),
                name: None,
            });
        }
        let input = BufReader::with_capacity(128 << 10, f);
        match compression {
            Compression::None => Ok(Self {
                reader: Box::new(input),
                name: None,
            }),
            Compression::Gzip => {
                let reader = MultiGzDecoder::new(input);
                let name = reader
                    .header()
                    .and_then(|h| h.filename())
                    .map(<[u8]>::to_vec);
                Ok(Self {
                    reader: Box::new(reader),
                    name,
                })
            }
            Compression::Xz => Ok(Self {
                reader: Box::new(lzma_rust2::XzReader::new_mem_limit(
                    input,
                    true,
                    XZ_MEM_LIMIT_KIB,
                )),
                name: None,
            }),
            Compression::Zstd => Ok(Self {
                reader: Box::new(zstd_decoder(input)?),
                name: None,
            }),
            #[cfg(windows)]
            Compression::Lz4 => Ok(Self {
                reader: Box::new(Lz4Reader(Some(lz4_flex::frame::FrameDecoder::new(input)))),
                name: None,
            }),
            Compression::Z => Ok(Self {
                reader: Box::new(super::lzw::ZReader::new(input).context(Status::Corrupt)?),
                name: None,
            }),
            Compression::Bz1 => Ok(Self {
                reader: Box::new(
                    super::ext::bzip1::Bz1Reader::new(input).context(Status::Corrupt)?,
                ),
                name: None,
            }),
            Compression::Lzip | Compression::Lzma => unreachable!(),
        }
    }
}

#[cfg(windows)]
struct Lz4Reader(Option<lz4_flex::frame::FrameDecoder<BufReader<std::fs::File>>>);

#[cfg(windows)]
impl Read for Lz4Reader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while let Some(mut decoder) = self.0.take() {
            match decoder.read(output) {
                Ok(count) if count != 0 => {
                    self.0 = Some(decoder);
                    return Ok(count);
                }
                Ok(_) => {}
                Err(error) => {
                    let Some(lz4_flex::frame::Error::SkippableFrame(length)) = error
                        .get_ref()
                        .and_then(|source| source.downcast_ref::<lz4_flex::frame::Error>())
                    else {
                        return Err(error);
                    };
                    decoder.get_mut().seek_relative(i64::from(*length))?;
                }
            }
            let mut input = decoder.into_inner();
            if !input.fill_buf()?.is_empty() {
                self.0 = Some(lz4_flex::frame::FrameDecoder::new(input));
            }
        }
        Ok(0)
    }
}

#[cfg(windows)]
fn check_lz4_frame(source: &Source, cancel: &AtomicBool) -> Result<()> {
    // The decoder may report EOF when a block header is missing. Check the
    // encoded boundaries so the final content checksum and terminator are required.
    let mut file = source.handle.as_file().try_clone()?;
    let mut offset = 0;
    while offset < source.length {
        checkpoint(cancel)?;
        file.seek(std::io::SeekFrom::Start(offset))?;
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).context(Status::Corrupt)?;
        if matches!(magic, [0x50..=0x5f, 0x2a, 0x4d, 0x18]) {
            let mut length = [0u8; 4];
            file.read_exact(&mut length).context(Status::Corrupt)?;
            offset += 8 + u64::from(u32::from_le_bytes(length));
            continue;
        }
        ensure!(magic.as_slice() == LZ4_MAGIC, Status::Corrupt);
        let mut descriptor = [0u8; 2];
        file.read_exact(&mut descriptor).context(Status::Corrupt)?;
        let flags = descriptor[0];
        let block_checksum = if flags & 0x10 != 0 { 4 } else { 0 };
        let content_checksum = if flags & 0x04 != 0 { 4 } else { 0 };
        offset += 7;
        if flags & 0x08 != 0 {
            offset += 8;
        }
        if flags & 0x01 != 0 {
            offset += 4;
        }
        loop {
            checkpoint(cancel)?;
            ensure!(offset + 4 <= source.length, Status::Corrupt);
            file.seek(std::io::SeekFrom::Start(offset))?;
            let mut block = [0; 4];
            file.read_exact(&mut block).context(Status::Corrupt)?;
            let word = u32::from_le_bytes(block);
            offset += 4;
            if word == 0 {
                offset += content_checksum;
                break;
            }
            let length = u64::from(word & 0x7fff_ffff);
            ensure!(length > 0 && length <= 4 << 20, Status::Corrupt);
            offset += length + block_checksum;
        }
    }
    ensure!(offset == source.length, Status::Corrupt);
    Ok(())
}

pub(crate) fn checksum(
    r: &mut dyn Read,
    limit: u64,
    check: &dyn Fn() -> Result<()>,
) -> Result<(u64, u32)> {
    let mut buf = [0; 64 << 10];
    let mut crc = crc32fast::Hasher::new();
    let mut size = 0;
    loop {
        check()?;
        let n = r.read(&mut buf).context(Status::Corrupt)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        policy!(size <= limit, "stream size or compression ratio limit");
        crc.update(&buf[..n]);
    }
    Ok((size, crc.finalize()))
}

pub fn scan(
    source: &Source,
    compression: Compression,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(Format, Index)> {
    #[cfg(windows)]
    if compression == Compression::Lz4 {
        check_lz4_frame(source, cancel)?;
    }
    let Payload { reader, name } = Payload::open(source, compression)?;
    scan_inner(
        source,
        reader,
        name,
        compression,
        source.length,
        false,
        mode,
        overrides,
        cancel,
    )
}

pub fn scan_reader(
    source: &Source,
    reader: Box<dyn Read + '_>,
    compression: Compression,
    base_len: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(Format, Index)> {
    scan_inner(
        source,
        reader,
        None,
        compression,
        base_len,
        true,
        mode,
        overrides,
        cancel,
    )
}

pub fn scan_cpio_reader(
    source: &Source,
    mut reader: Box<dyn Read + '_>,
    base_len: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Index> {
    let check = || checkpoint(cancel);
    let mut index = Index::default();
    let mode_for = |i| overrides.get(&i).map(String::as_str).unwrap_or(mode);
    let limit = base_len.saturating_mul(MAX_RATIO).min(MAX_TOTAL);
    let _ = source;
    cpio::walk_cpio(&mut reader, &check, |entry, r| {
        policy!(
            entry.size <= limit.saturating_sub(index.total),
            "compression ratio limit"
        );
        let (s, enc) = decode(&entry.raw, false, mode_for(index.items.len()))?;
        let s = s.replace('\\', "/");
        let mut path = s.as_str();
        while let Some(p) = path.strip_prefix("./") {
            path = p;
        }
        if entry.dir {
            path = path.strip_suffix('/').unwrap_or(path);
        }
        index.push(Entry {
            raw_name: entry.raw.into_boxed_slice(),
            name: path.to_string(),
            enc,
            size: entry.size,
            dir: entry.dir,
            crc: 0,
            zip_method: None,
        })?;
        let (actual, crc) = checksum(r, entry.size, &check)?;
        ensure!(
            actual == entry.size,
            anyhow::anyhow!("short CPIO member").context(Status::Corrupt)
        );
        index.items.last_mut().unwrap().crc = crc;
        Ok(true)
    })?;
    ensure!(
        overrides.keys().all(|&i| i < index.items.len()),
        "invalid entry encoding override"
    );
    index.check_parents()?;
    Ok(index)
}

#[allow(clippy::too_many_arguments)]
fn scan_inner(
    source: &Source,
    mut reader: Box<dyn Read + '_>,
    name: Option<Vec<u8>>,
    compression: Compression,
    base_len: u64,
    enforce_tar: bool,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(Format, Index)> {
    let check = || checkpoint(cancel);
    let head = prefix(&mut reader)?;
    if enforce_tar {
        ensure!(
            tar_signature(&head, true),
            anyhow::anyhow!("加密容器内不是有效的 TAR 归档").context(Status::Corrupt)
        );
    }
    let mut index = Index::default();
    let mut links = Vec::new();
    let mode_for = |i| overrides.get(&i).map(String::as_str).unwrap_or(mode);
    let limit = base_len.saturating_mul(MAX_RATIO).min(MAX_TOTAL);
    #[cfg(windows)]
    let lz4 = compression == Compression::Lz4;
    #[cfg(not(windows))]
    let lz4 = false;
    // A compressed stream of zero bytes is also a possible empty TAR. Use the suffix
    // only to disambiguate this one case, never to assert a non-empty TAR.
    let empty_hint = enforce_tar
        || compression == Compression::None
        || matches!(
            Format::for_output(&source.path).ok(),
            Some(Format::TarGz | Format::TarXz | Format::TarLz | Format::TarZstd)
        )
        || source
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                let lower = n.to_ascii_lowercase();
                lower.ends_with(".tar.z")
                    || lower.ends_with(".tar.bz")
                    || lower.ends_with(".tar.lzma")
            })
        || name.as_deref().is_some_and(|n| n.ends_with(b".tar"));
    #[cfg(windows)]
    let empty_hint =
        empty_hint || (lz4 && Format::for_output(&source.path).ok() == Some(Format::TarLz4));
    let format = if compression == Compression::None && !enforce_tar && uue::uue_signature(&head) {
        let hdr = uue::parse_header(&head).context(Status::Corrupt)?;
        let (name, enc) = decode(&hdr.raw_name, false, mode_for(0))?;
        policy!(!name.contains(['/', '\\']), "UUE 文件名不能包含目录");
        safe(&name)?;
        let mut uue_reader =
            uue::UueReader::new(Cursor::new(&head[hdr.body_offset..]).chain(reader));
        let (size, crc) = checksum(&mut uue_reader, limit.min(MAX_FILE), &check)?;
        index.push(Entry {
            raw_name: hdr.raw_name.into_boxed_slice(),
            name,
            enc,
            size,
            dir: false,
            crc,
            zip_method: None,
        })?;
        Format::Uue
    } else if !enforce_tar && !lz4 && cpio::cpio_signature(&head) {
        let mut stream = Cursor::new(head.as_slice()).chain(reader);
        cpio::walk_cpio(&mut stream, &check, |entry, r| {
            policy!(
                entry.size <= limit.saturating_sub(index.total),
                "compression ratio limit"
            );
            let (s, enc) = decode(&entry.raw, false, mode_for(index.items.len()))?;
            let s = s.replace('\\', "/");
            let mut path = s.as_str();
            while let Some(p) = path.strip_prefix("./") {
                path = p;
            }
            if entry.dir {
                path = path.strip_suffix('/').unwrap_or(path);
            }
            index.push(Entry {
                raw_name: entry.raw.into_boxed_slice(),
                name: path.to_string(),
                enc,
                size: entry.size,
                dir: entry.dir,
                crc: 0,
                zip_method: None,
            })?;
            let (actual, crc) = checksum(r, entry.size, &check)?;
            ensure!(
                actual == entry.size,
                anyhow::anyhow!("short CPIO member").context(Status::Corrupt)
            );
            index.items.last_mut().unwrap().crc = crc;
            Ok(true)
        })?;
        match compression {
            Compression::None => Format::Cpio,
            Compression::Gzip => Format::CpioGz,
            Compression::Xz => Format::CpioXz,
            Compression::Lzip => Format::CpioLz,
            Compression::Z => Format::Cpio,
            Compression::Zstd => Format::CpioZstd,
            Compression::Bz1 | Compression::Lzma => Format::Cpio,
            #[cfg(windows)]
            Compression::Lz4 => unreachable!(),
        }
    } else if !enforce_tar && compression != Compression::None && !tar_signature(&head, empty_hint)
    {
        let mut stream = Cursor::new(head.as_slice()).chain(reader);
        let (raw, entry_mode) = if compression == Compression::Gzip
            && let Some(n) = name.filter(|n| !n.is_empty())
        {
            (n, mode_for(0))
        } else {
            let label = match compression {
                Compression::Xz => "invalid xz stem",
                Compression::Lzip => "invalid lzip stem",
                Compression::Zstd => "invalid zstd stem",
                #[cfg(windows)]
                Compression::Lz4 => "invalid LZ4 stem",
                Compression::Z => "invalid .Z stem",
                Compression::Bz1 => "invalid .bz stem",
                Compression::Lzma => "invalid .lzma stem",
                _ => "invalid gzip stem",
            };
            (
                source
                    .path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .context(label)?
                    .as_bytes()
                    .to_vec(),
                "utf-8",
            )
        };
        let (name, enc) = decode(&raw, false, entry_mode)?;
        match compression {
            Compression::Gzip => policy!(!name.contains(['/', '\\']), "GZIP 文件名不能包含目录"),
            Compression::Xz => policy!(!name.contains(['/', '\\']), "XZ 文件名不能包含目录"),
            Compression::Lzip => policy!(!name.contains(['/', '\\']), "LZIP 文件名不能包含目录"),
            Compression::Zstd => policy!(!name.contains(['/', '\\']), "ZSTD 文件名不能包含目录"),
            #[cfg(windows)]
            Compression::Lz4 => policy!(!name.contains(['/', '\\']), "LZ4 文件名不能包含目录"),
            Compression::Z => policy!(!name.contains(['/', '\\']), "Z 文件名不能包含目录"),
            Compression::Bz1 => policy!(!name.contains(['/', '\\']), "BZ 文件名不能包含目录"),
            Compression::Lzma => policy!(!name.contains(['/', '\\']), "LZMA 文件名不能包含目录"),
            Compression::None => unreachable!(),
        }
        safe(&name)?;
        let (size, crc) = checksum(&mut stream, limit.min(MAX_FILE), &check)?;
        index.push(Entry {
            raw_name: raw.into_boxed_slice(),
            name,
            enc,
            size,
            dir: false,
            crc,
            zip_method: None,
        })?;
        match compression {
            Compression::Gzip => Format::Gzip,
            Compression::Xz => Format::Xz,
            Compression::Lzip => Format::Lz,
            Compression::Zstd => Format::Zstd,
            #[cfg(windows)]
            Compression::Lz4 => Format::Lz4,
            Compression::Z => Format::Z,
            Compression::Bz1 => Format::Bz,
            Compression::Lzma => Format::Lzma,
            Compression::None => unreachable!(),
        }
    } else {
        let mut stream = Cursor::new(head.as_slice()).chain(reader);
        walk_tar(&mut stream, &check, |entry, r| {
            policy!(!lz4 || entry.link.is_none(), "TAR.LZ4 不支持链接");
            policy!(
                entry.size <= limit.saturating_sub(index.total),
                "compression ratio limit"
            );
            let (s, enc) = decode(&entry.raw, entry.utf8, mode_for(index.items.len()))?;
            let s = s.replace('\\', "/");
            let mut path = s.as_str();
            while let Some(p) = path.strip_prefix("./") {
                path = p;
            }
            if entry.dir {
                path = path.strip_suffix('/').unwrap_or(path);
            }
            if let Some(link) = entry.link {
                let i = index.items.len();
                let (target, _) = decode(&link.target, link.utf8, mode_for(i))?;
                links.push((i, link, target.replace('\\', "/")));
            }
            index.push(Entry {
                raw_name: entry.raw.into_boxed_slice(),
                name: path.to_string(),
                enc,
                size: entry.size,
                dir: entry.dir,
                crc: 0,
                zip_method: None,
            })?;
            let (actual, crc) = checksum(r, entry.size, &check)?;
            ensure!(
                actual == entry.size,
                anyhow::anyhow!("short TAR member").context(Status::Corrupt)
            );
            index.items.last_mut().unwrap().crc = crc;
            Ok(true)
        })?;
        match compression {
            Compression::None => Format::Tar,
            Compression::Gzip => Format::TarGz,
            Compression::Xz => Format::TarXz,
            Compression::Lzip => Format::TarLz,
            Compression::Zstd => Format::TarZstd,
            #[cfg(windows)]
            Compression::Lz4 => Format::TarLz4,
            Compression::Z => Format::TarZ,
            Compression::Bz1 => Format::TarBz,
            Compression::Lzma => Format::TarLzma,
        }
    };
    ensure!(
        overrides.keys().all(|&i| i < index.items.len()),
        "invalid entry encoding override"
    );
    index.check_parents()?;
    index.tar_links = TarLinks::plan(&index.items, links)?;
    Ok((format, index))
}

pub fn visit(
    source: &Source,
    format: Format,
    items: &[Entry],
    links: &TarLinks,
    only: Option<usize>,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let compression = match format {
        Format::Tar | Format::Cpio | Format::Uue => Compression::None,
        Format::Gzip | Format::TarGz | Format::CpioGz => Compression::Gzip,
        Format::Xz | Format::TarXz | Format::CpioXz => Compression::Xz,
        Format::Lz | Format::TarLz | Format::CpioLz => Compression::Lzip,
        Format::Zstd | Format::TarZstd | Format::CpioZstd => Compression::Zstd,
        #[cfg(windows)]
        Format::Lz4 | Format::TarLz4 => Compression::Lz4,
        Format::Z | Format::TarZ => Compression::Z,
        Format::Bz | Format::TarBz => Compression::Bz1,
        Format::Lzma | Format::TarLzma => Compression::Lzma,
        _ => anyhow::bail!("不支持的流式格式"),
    };
    let mut payload = Payload::open(source, compression)?;
    #[cfg(windows)]
    if format == Format::Lz4 {
        return accept(0, &mut payload.reader);
    }
    if format == Format::Uue {
        let head = prefix(&mut payload.reader)?;
        let hdr = uue::parse_header(&head).context(Status::Corrupt)?;
        let expected = items.first().context(Status::Corrupt)?;
        ensure!(
            expected.raw_name.as_ref() == hdr.raw_name.as_slice(),
            anyhow::anyhow!("UUE header changed after scan").context(Status::Corrupt)
        );
        let mut uue_reader =
            uue::UueReader::new(Cursor::new(&head[hdr.body_offset..]).chain(payload.reader));
        return accept(0, &mut uue_reader);
    }
    if matches!(
        format,
        Format::Gzip
            | Format::Xz
            | Format::Lz
            | Format::Zstd
            | Format::Z
            | Format::Bz
            | Format::Lzma
    ) {
        return accept(0, &mut payload.reader);
    }
    if matches!(
        format,
        Format::Cpio | Format::CpioGz | Format::CpioXz | Format::CpioLz | Format::CpioZstd
    ) {
        return visit_cpio_reader(payload.reader, items, only, check, accept);
    }
    visit_reader(payload.reader, items, links, only, check, accept)
}

pub fn visit_cpio_reader(
    mut reader: Box<dyn Read + '_>,
    items: &[Entry],
    only: Option<usize>,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut i = 0;
    cpio::walk_cpio(&mut reader, check, |entry, r| {
        let expected = items
            .get(i)
            .context("extra CPIO member")
            .context(Status::Corrupt)?;
        policy!(
            expected.raw_name.as_ref() == entry.raw
                && entry.size == expected.size
                && entry.dir == expected.dir,
            "CPIO member changed after scan"
        );
        let current = i;
        i += 1;
        if only.is_none_or(|wanted| wanted == current) {
            accept(current, r)?;
            return Ok(only.is_none());
        }
        let (size, crc) = checksum(r, expected.size, check)?;
        ensure!(
            size == expected.size && crc == expected.crc,
            anyhow::anyhow!("CPIO member changed").context(Status::Corrupt)
        );
        Ok(true)
    })?;
    ensure!(
        i == only.map_or(items.len(), |n| n + 1),
        anyhow::anyhow!("missing CPIO member").context(Status::Corrupt)
    );
    Ok(())
}

pub fn visit_reader(
    mut reader: Box<dyn Read + '_>,
    items: &[Entry],
    links: &TarLinks,
    only: Option<usize>,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut i = 0;
    walk_tar(&mut reader, check, |entry, r| {
        let expected = items
            .get(i)
            .context("extra TAR member")
            .context(Status::Corrupt)?;
        policy!(
            expected.raw_name.as_ref() == entry.raw
                && entry.size == expected.size
                && entry.dir == expected.dir
                && links.matches(i, entry.link.as_ref()),
            "TAR member changed after scan"
        );
        let current = i;
        i += 1;
        if only.is_none_or(|wanted| wanted == current) {
            accept(current, r)?;
            return Ok(only.is_none());
        }
        let (size, crc) = checksum(r, expected.size, check)?;
        ensure!(
            size == expected.size && crc == expected.crc,
            anyhow::anyhow!("TAR member changed").context(Status::Corrupt)
        );
        Ok(true)
    })?;
    ensure!(
        i == only.map_or(items.len(), |n| n + 1),
        anyhow::anyhow!("missing TAR member").context(Status::Corrupt)
    );
    Ok(())
}

struct Member {
    raw: Vec<u8>,
    utf8: bool,
    size: u64,
    dir: bool,
    link: Option<RawLink>,
}

#[derive(Default)]
struct Extra {
    name: Option<Vec<u8>>,
    utf8: bool,
    link: Option<Vec<u8>>,
    link_utf8: bool,
    size: Option<u64>,
    pending: bool,
}

impl Extra {
    fn parse(&mut self, kind: tar::EntryType, bytes: &[u8]) -> Result<()> {
        self.pending = true;
        if kind.is_gnu_longname() {
            policy!(self.name.is_none(), "duplicate long TAR name");
            self.name = Some(bytes.strip_suffix(&[0]).unwrap_or(bytes).to_vec());
            return Ok(());
        }
        if kind.is_gnu_longlink() {
            policy!(self.link.is_none(), "duplicate long TAR link");
            self.link = Some(bytes.strip_suffix(&[0]).unwrap_or(bytes).to_vec());
            return Ok(());
        }
        for field in tar::PaxExtensions::new(bytes) {
            let field = field.context(Status::Corrupt)?;
            let global = kind.is_pax_global_extensions();
            match field.key_bytes() {
                b"path" => {
                    policy!(!global && self.name.is_none(), "ambiguous PAX path");
                    self.name = Some(field.value_bytes().to_vec());
                    self.utf8 = true;
                }
                b"size" => {
                    policy!(!global && self.size.is_none(), "ambiguous PAX size");
                    self.size = Some(
                        field
                            .value()
                            .context(Status::Corrupt)?
                            .parse()
                            .context(Status::Corrupt)?,
                    );
                }
                b"linkpath" => {
                    policy!(!global && self.link.is_none(), "ambiguous PAX link path");
                    self.link = Some(field.value_bytes().to_vec());
                    self.link_utf8 = true;
                }
                b"SCHILY.realsize" | b"SCHILY.filetype" => {
                    policy!(false, "unsupported TAR sparse metadata")
                }
                key if key.starts_with(b"GNU.sparse.") => policy!(false, "unsupported sparse TAR"),
                _ => {}
            }
        }
        Ok(())
    }
}

// Raw mode keeps extension payloads under our cap before buffering them. The tar crate
// validates each header and bounds the reader to exactly that member's stored size.
fn walk_tar(
    input: &mut dyn Read,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(Member, &mut dyn Read) -> Result<bool>,
) -> Result<()> {
    let mut extra = Extra::default();
    let mut overhead = 0u64;
    let mut count = 0usize;
    {
        let mut tar = tar::Archive::new(&mut *input);
        for result in tar.entries().context(Status::Corrupt)?.raw(true) {
            check()?;
            let mut part = result.context(Status::Corrupt)?;
            let kind = part.header().entry_type();
            let size = part.size();
            count += 1;
            policy!(count <= MAX_ITEMS * 3, "TAR header limit");
            overhead += BLOCK as u64 + (512 - size % 512) % 512;
            if kind.is_gnu_longname()
                || kind.is_gnu_longlink()
                || kind.is_pax_local_extensions()
                || kind.is_pax_global_extensions()
            {
                policy!(
                    size <= MAX_EXTRA && overhead + size <= MAX_METADATA,
                    "TAR extension size limit"
                );
                overhead += size;
                let mut bytes = vec![0; size as usize];
                part.read_exact(&mut bytes).context(Status::Corrupt)?;
                extra.parse(kind, &bytes)?;
                continue;
            }
            policy!(
                overhead <= MAX_METADATA && size <= MAX_FILE,
                "TAR size limit"
            );
            policy!(
                kind.is_file() || kind.is_dir() || kind.is_symlink() || kind.is_hard_link(),
                "TAR 不支持设备或特殊文件"
            );
            policy!(extra.size.is_none_or(|s| s == size), "conflicting TAR size");
            let pending = std::mem::take(&mut extra);
            let link = if kind.is_symlink() || kind.is_hard_link() {
                policy!(size == 0, "TAR 链接不能含有文件数据");
                let target = pending
                    .link
                    .or_else(|| part.link_name_bytes().map(|b| b.into_owned()));
                let target = target
                    .filter(|b| !b.is_empty() && b.len() <= 65535 && !b.contains(&0))
                    .context("TAR 链接目标无效")
                    .context(Status::Policy)?;
                Some(RawLink {
                    kind: if kind.is_symlink() {
                        LinkKind::Symbolic
                    } else {
                        LinkKind::Hard
                    },
                    target,
                    utf8: pending.link_utf8,
                })
            } else {
                policy!(pending.link.is_none(), "非链接条目含有 TAR 链接目标");
                None
            };
            let raw = pending
                .name
                .unwrap_or_else(|| part.path_bytes().into_owned());
            policy!(raw.len() <= 65535 && !raw.contains(&0), "invalid TAR name");
            if kind.is_dir() && matches!(&raw[..], b"." | b"./") && size == 0 {
                continue;
            }
            let entry = Member {
                raw,
                utf8: pending.utf8,
                size,
                dir: kind.is_dir(),
                link,
            };
            if !accept(entry, &mut part)? {
                return Ok(());
            }
        }
    }
    ensure!(
        !extra.pending,
        anyhow::anyhow!("dangling TAR metadata").context(Status::Corrupt)
    );
    // entries() consumes the first zero block. Require a complete second one, only
    // zero padding thereafter, and EOF so a gzip decoder also verifies its trailer.
    let mut tail = [0u8; 32 << 10];
    let mut bytes = 0;
    loop {
        check()?;
        let n = input.read(&mut tail).context(Status::Corrupt)?;
        if n == 0 {
            break;
        }
        ensure!(
            tail[..n].iter().all(|&b| b == 0),
            anyhow::anyhow!("unexpected TAR trailer").context(Status::Corrupt)
        );
        bytes += n;
        policy!(bytes <= 16 << 20, "excessive TAR padding");
    }
    ensure!(
        bytes >= BLOCK && bytes.is_multiple_of(BLOCK),
        anyhow::anyhow!("truncated TAR trailer").context(Status::Corrupt)
    );
    Ok(())
}
