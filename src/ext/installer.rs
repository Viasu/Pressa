//! Read-only parsers for installer packages: MSI (MS-CFB + embedded CAB) and NSIS.
//! Strictly never executes any installer bytecode, PE code, or scripts.
use super::{
    ExtArchive, ExtBuilder, decode_bzip2, decode_deflate_raw, decode_lzma_props, le_u16, le_u32,
    le_u64, read_file_bytes,
};
use crate::{Format, Source, Status, checkpoint, index::Index};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

pub const CFB_MAGIC: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const NSIS_SIG: &[u8] = b"\xef\xbe\xad\xdeNullsoftInst";

// ---------------------------------------------------------------------------
// MSI (Microsoft Compound File Binary + 6-bit name decode + embedded CAB)
// ---------------------------------------------------------------------------

const MSI_CHARS: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz._";

fn decode_msi_name(utf16_bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(utf16_bytes.len() / 2);
    for ch in utf16_bytes.as_chunks::<2>().0 {
        let u = u16::from_le_bytes([ch[0], ch[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let mut out = String::new();
    for u in units {
        if (0x3800..0x4800).contains(&u) {
            let v = u - 0x3800;
            out.push(MSI_CHARS[(v & 0x3F) as usize] as char);
            out.push(MSI_CHARS[((v >> 6) & 0x3F) as usize] as char);
        } else if (0x4800..0x4840).contains(&u) {
            out.push(MSI_CHARS[(u - 0x4800) as usize] as char);
        } else if u == 0x4840 {
            // Table prefix marker
        } else if let Some(c) = char::from_u32(u32::from(u)) {
            out.push(c);
        }
    }
    out
}

fn cfb_sector_offset(sector: u32, sector_size: usize) -> u64 {
    (u64::from(sector) + 1) * (sector_size as u64)
}

fn read_fat_chain(
    file: &mut File,
    fat: &[u32],
    start: u32,
    sector_size: usize,
    max_len: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max_len.min(64 << 10));
    let mut seen = HashSet::new();
    let mut cur = start;
    while cur < 0xFFFF_FFFA && out.len() < max_len {
        if !seen.insert(cur) {
            return Err(anyhow!("CFB FAT 链存在循环").context(Status::Corrupt));
        }
        let off = cfb_sector_offset(cur, sector_size);
        let take = (max_len - out.len()).min(sector_size);
        let chunk = read_file_bytes(file, off, take as u64)?;
        out.extend_from_slice(&chunk);
        cur = *fat.get(cur as usize).unwrap_or(&0xFFFF_FFFE);
    }
    Ok(out)
}

fn read_minifat_chain(
    mini_stream: &[u8],
    minifat: &[u32],
    start: u32,
    size: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size);
    let mut seen = HashSet::new();
    let mut cur = start;
    while cur < 0xFFFF_FFFA && out.len() < size {
        if !seen.insert(cur) {
            return Err(anyhow!("CFB MiniFAT 链存在循环").context(Status::Corrupt));
        }
        let off = (cur as usize) * 64;
        let take = (size - out.len()).min(64);
        ensure!(
            off + take <= mini_stream.len(),
            anyhow!("CFB MiniStream 读取越界").context(Status::Corrupt)
        );
        out.extend_from_slice(&mini_stream[off..off + take]);
        cur = *minifat.get(cur as usize).unwrap_or(&0xFFFF_FFFE);
    }
    Ok(out)
}

pub(crate) fn try_open_msi(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    if !prefix.starts_with(CFB_MAGIC) {
        return Ok(None);
    }
    let len = source.length;
    ensure!(
        len >= 512,
        anyhow!("MSI/CFB 文件过短").context(Status::Corrupt)
    );
    let hdr = read_file_bytes(file, 0, 512)?;
    let major = le_u16(&hdr, 26);
    let sec_shift = le_u16(&hdr, 30);
    policy!(
        matches!(major, 3 | 4) && matches!(sec_shift, 9 | 12),
        "不支持的 CFB 版本或扇区大小"
    );
    let sector_size = 1usize << sec_shift;
    let num_fat_sectors = le_u32(&hdr, 44) as usize;
    let first_dir_sector = le_u32(&hdr, 48);
    let mini_cutoff = le_u32(&hdr, 56) as usize;
    let first_minifat = le_u32(&hdr, 60);
    let num_minifat = le_u32(&hdr, 64) as usize;
    let first_difat = le_u32(&hdr, 68);
    let num_difat = le_u32(&hdr, 72) as usize;

    // Build DIFAT list (109 entries in header + optional chained DIFAT sectors)
    let mut fat_sectors = Vec::with_capacity(num_fat_sectors.min(4096));
    for i in 0..109 {
        let s = le_u32(&hdr, 76 + i * 4);
        if s < 0xFFFF_FFFC {
            fat_sectors.push(s);
        }
    }
    let mut difat_cur = first_difat;
    let mut seen_difat = HashSet::new();
    for _ in 0..num_difat {
        if difat_cur >= 0xFFFF_FFFA || !seen_difat.insert(difat_cur) {
            break;
        }
        let sec = read_file_bytes(
            file,
            cfb_sector_offset(difat_cur, sector_size),
            sector_size as u64,
        )?;
        let entries = sector_size / 4 - 1;
        for i in 0..entries {
            let s = le_u32(&sec, i * 4);
            if s < 0xFFFF_FFFC {
                fat_sectors.push(s);
            }
        }
        difat_cur = le_u32(&sec, entries * 4);
    }

    // Build FAT table
    let mut fat = Vec::with_capacity(fat_sectors.len() * (sector_size / 4));
    for s in fat_sectors.into_iter().take(num_fat_sectors) {
        let sec = read_file_bytes(file, cfb_sector_offset(s, sector_size), sector_size as u64)?;
        for c in sec.as_chunks::<4>().0 {
            fat.push(le_u32(c, 0));
        }
    }

    // Read directory stream
    let dir_bytes = read_fat_chain(file, &fat, first_dir_sector, sector_size, 16 << 20)?;
    let mut minifat = Vec::new();
    if first_minifat < 0xFFFF_FFFA && num_minifat > 0 {
        let mf_bytes = read_fat_chain(
            file,
            &fat,
            first_minifat,
            sector_size,
            num_minifat * sector_size,
        )?;
        for c in mf_bytes.as_chunks::<4>().0 {
            minifat.push(le_u32(c, 0));
        }
    }

    // Root entry holds the mini stream
    let mini_stream = if dir_bytes.len() >= 128 {
        let root_start = le_u32(&dir_bytes, 116);
        let root_size = le_u64(&dir_bytes, 120) as usize;
        if root_start < 0xFFFF_FFFA && root_size > 0 {
            read_fat_chain(file, &fat, root_start, sector_size, root_size.min(16 << 20))?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let mut builder = ExtBuilder::new(len, mode, overrides);
    let mut stream_count = 0usize;
    for ent in dir_bytes.as_chunks::<128>().0.iter().skip(1) {
        checkpoint(cancel)?;
        let obj_type = ent[66];
        if obj_type != 2 {
            continue; // only regular streams
        }
        let name_len = usize::from(le_u16(ent, 64)).min(64);
        let name = decode_msi_name(&ent[..name_len]);
        if name.is_empty() {
            continue;
        }
        let start_sec = le_u32(ent, 116);
        let size = if major == 3 {
            u64::from(le_u32(ent, 120))
        } else {
            le_u64(ent, 120)
        } as usize;
        policy!(size as u64 <= builder.limit, "MSI 流大小超限");
        let data = if size == 0 {
            Vec::new()
        } else if size < mini_cutoff && !mini_stream.is_empty() {
            read_minifat_chain(&mini_stream, &minifat, start_sec, size)?
        } else {
            read_fat_chain(file, &fat, start_sec, sector_size, size)?
        };
        stream_count += 1;

        // If stream is an embedded CAB, unpack its files read-only
        if data.starts_with(b"MSCF\0\0\0\0") {
            let cab_files = extract_embedded_cab(&data, builder.limit, cancel)?;
            for (cname, cdata) in cab_files {
                builder.push_bytes(cname.into_bytes(), true, false, cdata, None)?;
            }
        } else {
            // Expose regular CFB/MSI metadata stream safely (skip table names with invalid chars)
            let safe_name: String = name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            if !safe_name.is_empty() && !safe_name.ends_with('.') {
                builder.push_bytes(safe_name.into_bytes(), true, false, data, None)?;
            }
        }
    }
    ensure!(
        stream_count > 0 || !builder.index.items.is_empty(),
        anyhow!("MSI/CFB 内未找到可用数据流").context(Status::Corrupt)
    );
    builder.finish(Format::Msi).map(Some)
}

/// Minimal pure-Rust CAB reader for MSI-embedded cabinets (`TYPE_NONE` and `TYPE_MSZIP`).
fn extract_embedded_cab(
    cab: &[u8],
    limit: u64,
    cancel: &AtomicBool,
) -> Result<Vec<(String, Vec<u8>)>> {
    ensure!(
        cab.len() >= 36 && &cab[0..8] == b"MSCF\0\0\0\0",
        anyhow!("无效 CAB 签名").context(Status::Corrupt)
    );
    let coff_files = le_u32(cab, 16) as usize;
    let c_folders = usize::from(le_u16(cab, 26));
    let c_files = usize::from(le_u16(cab, 28));
    let flags = le_u16(cab, 30);
    let mut pos = 36usize;
    if (flags & 0x0004) != 0 {
        ensure!(
            pos + 4 <= cab.len(),
            anyhow!("CAB 保留头截断").context(Status::Corrupt)
        );
        let cb_cfheader = usize::from(le_u16(cab, pos));
        pos += 4 + cb_cfheader;
    }

    // Parse CFFOLDER entries
    let mut folders = Vec::with_capacity(c_folders);
    for _ in 0..c_folders {
        ensure!(
            pos + 8 <= cab.len(),
            anyhow!("CAB CFFOLDER 截断").context(Status::Corrupt)
        );
        let coff_cab_start = le_u32(cab, pos) as usize;
        let c_cfdata = usize::from(le_u16(cab, pos + 4));
        let type_compress = le_u16(cab, pos + 6);
        folders.push((coff_cab_start, c_cfdata, type_compress));
        pos += 8;
    }

    // Decompress each folder into a contiguous byte stream
    let mut folder_data: Vec<Vec<u8>> = Vec::with_capacity(folders.len());
    for (data_start, c_cfdata, type_compress) in folders {
        let mut dpos = data_start;
        let mut out = Vec::new();
        for _ in 0..c_cfdata {
            checkpoint(cancel)?;
            ensure!(
                dpos + 8 <= cab.len(),
                anyhow!("CAB CFDATA 截断").context(Status::Corrupt)
            );
            let cb_data = usize::from(le_u16(cab, dpos + 4));
            let cb_uncomp = usize::from(le_u16(cab, dpos + 6));
            dpos += 8;
            ensure!(
                dpos + cb_data <= cab.len(),
                anyhow!("CAB 数据块越界").context(Status::Corrupt)
            );
            let chunk = &cab[dpos..dpos + cb_data];
            dpos += cb_data;
            let method = type_compress & 0x000F;
            let dec = match method {
                0 => chunk.to_vec(),
                1 => {
                    ensure!(
                        chunk.len() >= 2 && &chunk[0..2] == b"CK",
                        anyhow!("无效 MSZIP 块签名").context(Status::Corrupt)
                    );
                    decode_deflate_raw(&chunk[2..], limit)?
                }
                m => {
                    return Err(
                        anyhow!("MSI 内嵌 CAB 压缩方法暂不支持: {m}").context(Status::Policy)
                    );
                }
            };
            ensure!(
                dec.len() == cb_uncomp,
                anyhow!("CAB 解压块长度不匹配").context(Status::Corrupt)
            );
            policy!(
                (out.len() as u64).saturating_add(dec.len() as u64) <= limit,
                "MSI 内嵌 CAB 解压超出限制"
            );
            out.extend_from_slice(&dec);
        }
        folder_data.push(out);
    }

    // Parse CFFILE entries
    let mut fpos = coff_files;
    let mut files = Vec::with_capacity(c_files);
    for _ in 0..c_files {
        checkpoint(cancel)?;
        ensure!(
            fpos + 16 <= cab.len(),
            anyhow!("CAB CFFILE 截断").context(Status::Corrupt)
        );
        let cb_file = le_u32(cab, fpos) as usize;
        let uoff = le_u32(cab, fpos + 4) as usize;
        let i_folder = usize::from(le_u16(cab, fpos + 8));
        fpos += 16;
        let name_end = cab[fpos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| anyhow!("CAB 文件名缺少结束符").context(Status::Corrupt))?;
        let name = String::from_utf8_lossy(&cab[fpos..fpos + name_end]).into_owned();
        fpos += name_end + 1;
        let fdata = folder_data
            .get(i_folder)
            .ok_or_else(|| anyhow!("CAB 文件夹索引越界").context(Status::Corrupt))?;
        ensure!(
            uoff.saturating_add(cb_file) <= fdata.len(),
            anyhow!("CAB 文件内容越界").context(Status::Corrupt)
        );
        files.push((name, fdata[uoff..uoff + cb_file].to_vec()));
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// NSIS (Nullsoft Scriptable Install System)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum NsisCodec {
    Zlib,
    Bzip2,
    Lzma,
}

fn find_nsis_header(file: &mut File, length: u64) -> Result<Option<u64>> {
    let limit = length.min(4 << 20);
    let mut off = 0u64;
    let mut buf = [0u8; 28];
    while off + 28 <= limit {
        file.seek(SeekFrom::Start(off))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if file.read_exact(&mut buf).is_err() {
            break;
        }
        if &buf[4..20] == NSIS_SIG {
            return Ok(Some(off));
        }
        off += 512;
    }
    Ok(None)
}

fn decode_nsis_block(data: &[u8], codec: NsisCodec, limit: u64) -> Result<Vec<u8>> {
    match codec {
        NsisCodec::Zlib => decode_deflate_raw(data, limit),
        NsisCodec::Bzip2 => decode_bzip2(data, limit),
        NsisCodec::Lzma => {
            ensure!(
                data.len() >= 5,
                anyhow!("NSIS LZMA 缺少属性头").context(Status::Corrupt)
            );
            decode_lzma_props(&data[..5], &data[5..], u64::MAX, limit)
        }
    }
}

fn read_nsis_string(strings: &[u8], offset: u32) -> String {
    let start = offset as usize;
    if start >= strings.len() {
        return String::new();
    }
    let end = strings[start..]
        .iter()
        .position(|&b| b == 0)
        .map_or(strings.len(), |i| start + i);
    // Filter NSIS internal control prefix bytes (0x01..0x04 followed by arg)
    let raw = &strings[start..end];
    let mut out = String::new();
    let mut i = 0;
    while i < raw.len() {
        if matches!(raw[i], 0x01..=0x04) && i + 2 < raw.len() {
            i += 3;
            continue;
        }
        out.push(raw[i] as char);
        i += 1;
    }
    out
}

pub(crate) fn try_open_nsis(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    if !prefix.starts_with(b"MZ") && !prefix.get(4..20).is_some_and(|s| s == NSIS_SIG) {
        return Ok(None);
    }
    let Some(hdr_off) = find_nsis_header(file, source.length)? else {
        return Ok(None);
    };
    let fh = read_file_bytes(file, hdr_off, 28)?;
    let _flags = le_u32(&fh, 0);
    let _header_size = le_u32(&fh, 20) as usize;
    let archive_size = le_u32(&fh, 24) as u64;
    let payload_off = hdr_off + 28;
    let payload_end = hdr_off.saturating_add(archive_size).min(source.length);
    ensure!(
        payload_end > payload_off,
        anyhow!("NSIS 载荷越界").context(Status::Corrupt)
    );

    let payload = read_file_bytes(file, payload_off, payload_end - payload_off)?;
    let limit = super::MAX_MEM_PAYLOAD;

    // Try non-solid first (u32 len with bit 31 = compressed), then solid
    let mut builder = ExtBuilder::new(source.length, mode, overrides);
    let (header_bytes, datablock_base, is_solid, codec) = if payload.len() >= 4 {
        let word = le_u32(&payload, 0);
        let compressed = (word & 0x8000_0000) != 0;
        let blen = (word & 0x7FFF_FFFF) as usize;
        if blen > 0 && 4 + blen <= payload.len() {
            let raw = &payload[4..4 + blen];
            if !compressed {
                (raw.to_vec(), 4 + blen, false, NsisCodec::Zlib)
            } else if let Ok(d) = decode_nsis_block(raw, NsisCodec::Zlib, limit) {
                (d, 4 + blen, false, NsisCodec::Zlib)
            } else if let Ok(d) = decode_nsis_block(raw, NsisCodec::Bzip2, limit) {
                (d, 4 + blen, false, NsisCodec::Bzip2)
            } else if let Ok(d) = decode_nsis_block(raw, NsisCodec::Lzma, limit) {
                (d, 4 + blen, false, NsisCodec::Lzma)
            } else {
                // Fallback: try solid stream over entire payload
                let solid = decode_nsis_block(&payload, NsisCodec::Zlib, limit)
                    .map(|d| (d, NsisCodec::Zlib))
                    .or_else(|_| {
                        decode_nsis_block(&payload, NsisCodec::Bzip2, limit)
                            .map(|d| (d, NsisCodec::Bzip2))
                    })
                    .or_else(|_| {
                        decode_nsis_block(&payload, NsisCodec::Lzma, limit)
                            .map(|d| (d, NsisCodec::Lzma))
                    })?;
                (solid.0, 0, true, solid.1)
            }
        } else {
            return Err(anyhow!("NSIS 头块长度无效").context(Status::Corrupt));
        }
    } else {
        return Err(anyhow!("NSIS 载荷过短").context(Status::Corrupt));
    };

    // Parse common header blocks (BH_ENTRIES = 2, BH_STRINGS = 3)
    ensure!(
        header_bytes.len() >= 36,
        anyhow!("NSIS 解压头过短").context(Status::Corrupt)
    );
    let entries_off = le_u32(&header_bytes, 4 + 2 * 8) as usize;
    let entries_num = le_u32(&header_bytes, 4 + 2 * 8 + 4) as usize;
    let strings_off = le_u32(&header_bytes, 4 + 3 * 8) as usize;

    let (hdr_slice, data_slice) = if is_solid {
        // In solid mode, header length is stored at offset 0 of the decompressed stream
        let hlen = le_u32(&header_bytes, 0) as usize;
        if 4 + hlen <= header_bytes.len() {
            (&header_bytes[4..4 + hlen], &header_bytes[4 + hlen..])
        } else {
            (header_bytes.as_slice(), &[][..])
        }
    } else {
        (header_bytes.as_slice(), &payload[datablock_base..])
    };
    let strings = hdr_slice.get(strings_off..).unwrap_or(&[]);

    let mut cur_dir = String::new();
    for i in 0..entries_num.min(100_000) {
        checkpoint(cancel)?;
        let eoff = entries_off + i * 28;
        if eoff + 28 > hdr_slice.len() {
            break;
        }
        let op = le_u32(hdr_slice, eoff);
        match op {
            11 => {
                // EW_CREATEDIR: parm0 = string offset
                let name = read_nsis_string(strings, le_u32(hdr_slice, eoff + 4));
                let cleaned = name
                    .trim_start_matches("$INSTDIR")
                    .trim_start_matches(['\\', '/'])
                    .to_owned();
                cur_dir = cleaned.clone();
                if !cleaned.is_empty() {
                    let _ = builder.push_dir(cleaned.into_bytes(), true);
                }
            }
            20 => {
                // EW_EXTRACTFILE: parm1 = filename string off, parm2 = datablock offset
                let fname = read_nsis_string(strings, le_u32(hdr_slice, eoff + 8));
                let db_off = le_u32(hdr_slice, eoff + 12) as usize;
                let fname = fname.trim_start_matches(['\\', '/']).to_owned();
                if fname.is_empty() || db_off + 4 > data_slice.len() {
                    continue;
                }
                let word = le_u32(data_slice, db_off);
                let comp = (word & 0x8000_0000) != 0;
                let dlen = (word & 0x7FFF_FFFF) as usize;
                if db_off + 4 + dlen > data_slice.len() {
                    continue;
                }
                let raw = &data_slice[db_off + 4..db_off + 4 + dlen];
                let data = if comp {
                    decode_nsis_block(raw, codec, builder.limit)?
                } else {
                    raw.to_vec()
                };
                let full = if cur_dir.is_empty() {
                    fname
                } else {
                    format!("{cur_dir}/{fname}")
                };
                builder.push_bytes(full.into_bytes(), true, false, data, None)?;
            }
            _ => {}
        }
    }
    builder.finish(Format::Nsis).map(Some)
}
