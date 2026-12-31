//! Read-only parsers for disk and optical image formats:
//! UDF, HFS, IMG, VHD, DMG, ISZ, DAA, and WIM.
use super::{
    ExtArchive, ExtBuilder, base64_decode, be_u32, be_u64, decode_bzip2, decode_deflate_raw,
    decode_lzma_props, decode_zlib,
    fs::{self, BlockSource, FileBlockSource, SliceBlockSource},
    le_u16, le_u32, le_u64, read_file_bytes, sha1, utf16le_lossy_cstr,
};
use crate::{Format, Source, Status, checkpoint, index::Index};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

pub const WIM_MAGIC: &[u8] = b"MSWIM\0\0\0";
pub const WIM_MAGIC_WLP: &[u8] = b"WLPWM\0\0\0";
pub const ISZ_MAGIC: &[u8] = b"IsZ!";
pub const DAA_MAGIC: &[u8] = b"DAA\0";

pub(crate) fn try_open_magic(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    let len = source.length;
    if prefix.starts_with(WIM_MAGIC) || prefix.starts_with(WIM_MAGIC_WLP) {
        return open_wim(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.starts_with(ISZ_MAGIC) {
        return open_isz(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.starts_with(DAA_MAGIC) {
        return open_daa(file, len, mode, overrides, cancel).map(Some);
    }
    if prefix.starts_with(b"encrcdsa") {
        return Err(anyhow!("加密 DMG 映像暂不支持").context(Status::Password));
    }
    if len >= 512 {
        file.seek(SeekFrom::Start(len - 512))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let mut tail = [0u8; 512];
        file.read_exact(&mut tail)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        if &tail[0..4] == b"koly" && be_u32(&tail, 4) == 4 && be_u32(&tail, 8) == 512 {
            return open_dmg(file, len, &tail, mode, overrides, cancel).map(Some);
        }
        if &tail[0..8] == b"conectix" {
            return open_vhd(file, len, &tail, mode, overrides, cancel).map(Some);
        }
    }
    if len >= 2048 {
        file.seek(SeekFrom::Start(1024))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        let mut h = [0u8; 128];
        if file.read_exact(&mut h).is_ok()
            && ((matches!(&h[0..2], b"H+" | b"HX") && {
                let bs = be_u32(&h, 40);
                (512..=65536).contains(&bs) && bs.is_power_of_two()
            }) || (&h[0..2] == b"BD" && matches!(&h[124..126], b"H+" | b"HX")))
        {
            let mut dev = FileBlockSource::new(file, len);
            let mut builder = ExtBuilder::new(len, mode, overrides);
            fs::scan_hfs(&mut dev, &mut builder, cancel)?;
            return builder.finish(Format::Hfs).map(Some);
        }
    }
    Ok(None)
}

pub(crate) fn try_open_udf(
    file: &mut File,
    source: &Source,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    let mut dev = FileBlockSource::new(file, source.length);
    if fs::is_udf_volume(&mut dev) {
        let mut builder = ExtBuilder::new(source.length, mode, overrides);
        fs::scan_udf(&mut dev, &mut builder, cancel)?;
        return builder.finish(Format::Udf).map(Some);
    }
    Ok(None)
}

pub(crate) fn try_open_img(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    if source.length < 512 {
        return Ok(None);
    }
    let looks_img = fs::is_fat_bpb(prefix) || {
        let mut dev = FileBlockSource::new(file, source.length);
        !fs::parse_partitions(&mut dev).is_empty()
    };
    if !looks_img {
        return Ok(None);
    }
    let mut dev = FileBlockSource::new(file, source.length);
    let mut builder = ExtBuilder::new(source.length, mode, overrides);
    if fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)? {
        return builder.finish(Format::Img).map(Some);
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// VHD (Microsoft Virtual Hard Disk: Fixed & Dynamic)
// ---------------------------------------------------------------------------

fn vhd_footer_checksum(footer: &[u8]) -> bool {
    let stored = be_u32(footer, 64);
    let mut sum = 0u32;
    for (i, &b) in footer.iter().enumerate() {
        if (64..68).contains(&i) {
            continue;
        }
        sum = sum.wrapping_add(u32::from(b));
    }
    !sum == stored
}

struct DynamicVhd<'a> {
    file: &'a mut File,
    virtual_size: u64,
    block_size: u32,
    sectors_per_block: u32,
    bitmap_bytes: u64,
    bat: Vec<u32>,
}

impl BlockSource for DynamicVhd<'_> {
    fn len(&self) -> u64 {
        self.virtual_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        ensure!(
            offset.saturating_add(buf.len() as u64) <= self.virtual_size,
            anyhow!("VHD 读取越界").context(Status::Corrupt)
        );
        let mut done = 0usize;
        while done < buf.len() {
            let cur = offset + done as u64;
            let block_idx = (cur / u64::from(self.block_size)) as usize;
            let in_block = cur % u64::from(self.block_size);
            let take = (buf.len() - done).min((u64::from(self.block_size) - in_block) as usize);
            let entry = *self.bat.get(block_idx).unwrap_or(&u32::MAX);
            if entry == u32::MAX {
                buf[done..done + take].fill(0);
            } else {
                let sector_idx = (in_block / 512) as usize;
                let data_off = u64::from(entry) * 512 + self.bitmap_bytes + in_block;
                let _ = (sector_idx, self.sectors_per_block);
                self.file
                    .seek(SeekFrom::Start(data_off))
                    .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
                self.file
                    .read_exact(&mut buf[done..done + take])
                    .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
            }
            done += take;
        }
        Ok(())
    }
}

fn open_vhd(
    file: &mut File,
    length: u64,
    footer: &[u8; 512],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        vhd_footer_checksum(footer),
        anyhow!("VHD 页脚校验和无效").context(Status::Corrupt)
    );
    let data_offset = be_u64(footer, 16);
    let current_size = be_u64(footer, 48);
    let disk_type = be_u32(footer, 60);
    let mut builder = ExtBuilder::new(length, mode, overrides);
    match disk_type {
        2 => {
            // Fixed VHD
            let disk_len = current_size.min(length - 512);
            let mut dev = FileBlockSource::new(file, disk_len);
            ensure!(
                fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)?,
                anyhow!("VHD 映像内未识别到支持的文件系统").context(Status::Policy)
            );
        }
        3 => {
            // Dynamic VHD
            let hdr = read_file_bytes(file, data_offset, 1024)?;
            ensure!(
                &hdr[0..8] == b"cxsparse",
                anyhow!("无效动态 VHD 头签名").context(Status::Corrupt)
            );
            let table_offset = be_u64(&hdr, 16);
            let max_entries = be_u32(&hdr, 28) as usize;
            let block_size = be_u32(&hdr, 32);
            policy!(
                block_size >= 512 && block_size.is_power_of_two() && max_entries <= 1_000_000,
                "动态 VHD 参数超出上限"
            );
            let bat_raw = read_file_bytes(file, table_offset, (max_entries * 4) as u64)?;
            let bat: Vec<u32> = bat_raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| be_u32(c, 0))
                .collect();
            let sectors_per_block = block_size / 512;
            let bitmap_bytes = u64::from(sectors_per_block.div_ceil(8)).next_multiple_of(512);
            let mut dev = DynamicVhd {
                file,
                virtual_size: current_size,
                block_size,
                sectors_per_block,
                bitmap_bytes,
                bat,
            };
            ensure!(
                fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)?,
                anyhow!("动态 VHD 映像内未识别到支持的文件系统").context(Status::Policy)
            );
        }
        4 => {
            return Err(anyhow!("暂不支持差分 (Differencing) VHD 映像").context(Status::Policy));
        }
        t => {
            return Err(anyhow!("不支持的 VHD 磁盘类型: {t}").context(Status::Policy));
        }
    }
    builder.finish(Format::Vhd)
}

// ---------------------------------------------------------------------------
// DMG (Apple UDIF `koly` + XML plist `blkx` / `mish`)
// ---------------------------------------------------------------------------

fn extract_blkx_mish_blobs(xml: &[u8]) -> Result<Vec<Vec<u8>>> {
    let text = String::from_utf8_lossy(xml);
    let mut blobs = Vec::new();
    let mut search = text.as_ref();
    while let Some(kpos) = search.find("<key>blkx</key>") {
        search = &search[kpos + "<key>blkx</key>".len()..];
        let Some(arr_end) = search.find("</array>") else {
            break;
        };
        let mut arr = &search[..arr_end];
        while let Some(dstart) = arr.find("<data>") {
            let after = &arr[dstart + 6..];
            let Some(dend) = after.find("</data>") else {
                break;
            };
            let decoded = base64_decode(&after.as_bytes()[..dend])?;
            if decoded.len() >= 204 && &decoded[0..4] == b"mish" {
                blobs.push(decoded);
            }
            arr = &after[dend + 7..];
        }
    }
    Ok(blobs)
}

fn open_dmg(
    file: &mut File,
    length: u64,
    koly: &[u8; 512],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    let data_fork_offset = be_u64(koly, 24);
    let xml_offset = be_u64(koly, 216);
    let xml_length = be_u64(koly, 224);
    ensure!(
        xml_offset.saturating_add(xml_length) <= length,
        anyhow!("DMG XML plist 越界").context(Status::Corrupt)
    );
    let xml = read_file_bytes(file, xml_offset, xml_length)?;
    let blobs = extract_blkx_mish_blobs(&xml)?;
    ensure!(
        !blobs.is_empty(),
        anyhow!("DMG 未找到 blkx/mish 块表").context(Status::Corrupt)
    );

    let mut raw_image = Vec::new();
    let limit = length.saturating_mul(2000).min(super::MAX_MEM_PAYLOAD);
    for mish in blobs {
        checkpoint(cancel)?;
        let count = be_u32(&mish, 200) as usize;
        let mut pos = 204usize;
        for _ in 0..count {
            checkpoint(cancel)?;
            if pos + 40 > mish.len() {
                break;
            }
            let entry_type = be_u32(&mish, pos);
            let sector_count = be_u64(&mish, pos + 16);
            let comp_off = be_u64(&mish, pos + 24);
            let comp_len = be_u64(&mish, pos + 32);
            pos += 40;
            let uncomp_len = sector_count.saturating_mul(512);
            match entry_type {
                0xFFFF_FFFF => break,
                0x7FFF_FFFE => continue,
                0x0000_0000 | 0x0000_0002 => {
                    policy!(
                        (raw_image.len() as u64).saturating_add(uncomp_len) <= limit,
                        "DMG 解压超出内存预算"
                    );
                    raw_image.resize(raw_image.len() + uncomp_len as usize, 0);
                }
                0x0000_0001 => {
                    let chunk = read_file_bytes(file, data_fork_offset + comp_off, comp_len)?;
                    policy!(
                        (raw_image.len() as u64).saturating_add(chunk.len() as u64) <= limit,
                        "DMG 解压超出内存预算"
                    );
                    raw_image.extend_from_slice(&chunk);
                }
                0x8000_0005 => {
                    let comp = read_file_bytes(file, data_fork_offset + comp_off, comp_len)?;
                    let dec = decode_zlib(&comp, limit)?;
                    policy!(
                        (raw_image.len() as u64).saturating_add(dec.len() as u64) <= limit,
                        "DMG 解压超出内存预算"
                    );
                    raw_image.extend_from_slice(&dec);
                }
                0x8000_0006 => {
                    let comp = read_file_bytes(file, data_fork_offset + comp_off, comp_len)?;
                    let dec = decode_bzip2(&comp, limit)?;
                    policy!(
                        (raw_image.len() as u64).saturating_add(dec.len() as u64) <= limit,
                        "DMG 解压超出内存预算"
                    );
                    raw_image.extend_from_slice(&dec);
                }
                0x8000_0008 => {
                    let comp = read_file_bytes(file, data_fork_offset + comp_off, comp_len)?;
                    ensure!(
                        comp.len() >= 13,
                        anyhow!("DMG LZMA 块过短").context(Status::Corrupt)
                    );
                    let dec = decode_lzma_props(&comp[..5], &comp[13..], uncomp_len, limit)?;
                    policy!(
                        (raw_image.len() as u64).saturating_add(dec.len() as u64) <= limit,
                        "DMG 解压超出内存预算"
                    );
                    raw_image.extend_from_slice(&dec);
                }
                other => {
                    return Err(
                        anyhow!("不支持的 DMG 块压缩类型: {other:#x}").context(Status::Policy)
                    );
                }
            }
        }
    }

    let mut dev = SliceBlockSource::new(raw_image);
    let mut builder = ExtBuilder::new(length, mode, overrides);
    ensure!(
        fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)?,
        anyhow!("DMG 映像内未识别到支持的文件系统").context(Status::Policy)
    );
    builder.finish(Format::Dmg)
}

// ---------------------------------------------------------------------------
// ISZ (UltraISO compressed ISO)
// ---------------------------------------------------------------------------

const ISZ_OBF_KEY: [u8; 4] = [0xB6, 0x8C, 0xA5, 0xDE];

fn open_isz(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 64,
        anyhow!("ISZ 文件过短").context(Status::Corrupt)
    );
    let hdr = read_file_bytes(file, 0, 64)?;
    ensure!(
        &hdr[0..4] == ISZ_MAGIC,
        anyhow!("无效 ISZ 签名").context(Status::Corrupt)
    );
    let has_password = hdr[11];
    ensure!(
        has_password == 0,
        anyhow!("加密 ISZ 映像暂不支持").context(Status::Password)
    );
    let chunk_size = le_u32(&hdr, 12) as usize;
    let total_size = le_u64(&hdr, 16);
    let chunk_table_off = le_u64(&hdr, 24);
    let num_chunks = le_u32(&hdr, 32) as usize;
    let is_obf = hdr[36] != 0;
    let seg_off = le_u64(&hdr, 40);
    policy!(seg_off == 0, "暂不支持分卷 ISZ 映像");

    let mut raw_iso = Vec::new();
    let limit = super::MAX_MEM_PAYLOAD;
    if chunk_table_off == 0 || num_chunks == 0 {
        // Unchunked run starting at 64
        let data = read_file_bytes(file, 64, total_size.min(length - 64))?;
        raw_iso.extend_from_slice(&data);
    } else {
        policy!(
            chunk_size > 0 && num_chunks <= 100_000,
            "ISZ 块表参数超出上限"
        );
        let mut table = read_file_bytes(file, chunk_table_off, (num_chunks * 16) as u64)?;
        if is_obf {
            for (i, b) in table.iter_mut().enumerate() {
                *b ^= ISZ_OBF_KEY[i & 3];
            }
        }
        for i in 0..num_chunks {
            checkpoint(cancel)?;
            let ent = &table[i * 16..(i + 1) * 16];
            let comp_len = le_u32(ent, 0) as u64;
            let uncomp_len = le_u32(ent, 4) as usize;
            let kind = ent[8];
            let mut off_b = [0u8; 8];
            off_b[..7].copy_from_slice(&ent[9..16]);
            let data_off = u64::from_le_bytes(off_b);
            policy!(
                (raw_iso.len() as u64).saturating_add(uncomp_len as u64) <= limit,
                "ISZ 解压超出内存预算"
            );
            match kind {
                0 => raw_iso.resize(raw_iso.len() + uncomp_len, 0),
                1 => {
                    let chunk = read_file_bytes(file, data_off, comp_len)?;
                    raw_iso.extend_from_slice(&chunk);
                }
                2 => {
                    let comp = read_file_bytes(file, data_off, comp_len)?;
                    let dec = decode_zlib(&comp, limit)?;
                    raw_iso.extend_from_slice(&dec);
                }
                3 => {
                    let mut comp = read_file_bytes(file, data_off, comp_len)?;
                    if !comp.starts_with(b"BZh") {
                        let mut full = Vec::with_capacity(comp.len() + 3);
                        full.extend_from_slice(b"BZh");
                        full.extend_from_slice(&comp);
                        comp = full;
                    }
                    let dec = decode_bzip2(&comp, limit)?;
                    raw_iso.extend_from_slice(&dec);
                }
                other => {
                    return Err(anyhow!("不支持的 ISZ 块压缩类型: {other}").context(Status::Policy));
                }
            }
        }
    }

    let mut dev = SliceBlockSource::new(raw_iso);
    let mut builder = ExtBuilder::new(length, mode, overrides);
    ensure!(
        fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)?,
        anyhow!("ISZ 映像内未识别到支持的文件系统").context(Status::Policy)
    );
    builder.finish(Format::Isz)
}

// ---------------------------------------------------------------------------
// DAA (PowerISO Direct Access Archive v1.0)
// ---------------------------------------------------------------------------

fn decode_daa_chunk_len(b: &[u8]) -> usize {
    // Non-standard 3-byte order: [MSB, LSB, MID]
    (usize::from(b[0]) << 16) | (usize::from(b[2]) << 8) | usize::from(b[1])
}

fn open_daa(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 0x64,
        anyhow!("DAA 文件过短").context(Status::Corrupt)
    );
    let hdr = read_file_bytes(file, 0, 0x64)?;
    ensure!(
        &hdr[0..4] == DAA_MAGIC,
        anyhow!("无效 DAA 签名").context(Status::Corrupt)
    );
    let version = le_u32(&hdr, 0x52);
    policy!(version == 0x100, "暂不支持此 DAA 版本: {version:#x}");
    let flags = le_u16(&hdr, 0x48);
    ensure!(
        flags & 0x01 == 0,
        anyhow!("加密 DAA 映像暂不支持").context(Status::Password)
    );
    let table_off = le_u32(&hdr, 0x4C) as u64;
    let total_size = le_u64(&hdr, 0x56);
    let data_off = le_u32(&hdr, 0x5E) as u64;
    let chunk_size = 65_536usize;
    let num_chunks = if total_size == 0 {
        0
    } else {
        total_size.div_ceil(chunk_size as u64) as usize
    };
    ensure!(
        table_off.saturating_add((num_chunks * 3) as u64) <= length,
        anyhow!("DAA 块表越界").context(Status::Corrupt)
    );
    let table = read_file_bytes(file, table_off, (num_chunks * 3) as u64)?;
    let mut raw_iso = Vec::new();
    let mut cur_off = data_off;
    let limit = super::MAX_MEM_PAYLOAD;
    for i in 0..num_chunks {
        checkpoint(cancel)?;
        let clen = decode_daa_chunk_len(&table[i * 3..i * 3 + 3]);
        ensure!(
            cur_off.saturating_add(clen as u64) <= length,
            anyhow!("DAA 数据块截断").context(Status::Corrupt)
        );
        let comp = read_file_bytes(file, cur_off, clen as u64)?;
        cur_off += clen as u64;
        let dec = decode_zlib(&comp, limit).or_else(|_| decode_deflate_raw(&comp, limit))?;
        policy!(
            (raw_iso.len() as u64).saturating_add(dec.len() as u64) <= limit,
            "DAA 解压超出内存预算"
        );
        raw_iso.extend_from_slice(&dec);
    }
    raw_iso.truncate(total_size as usize);

    let mut dev = SliceBlockSource::new(raw_iso);
    let mut builder = ExtBuilder::new(length, mode, overrides);
    ensure!(
        fs::open_partitioned_or_fs(&mut dev, &mut builder, cancel)?,
        anyhow!("DAA 映像内未识别到支持的文件系统").context(Status::Policy)
    );
    builder.finish(Format::Daa)
}

// ---------------------------------------------------------------------------
// WIM (Microsoft Windows Imaging Format: Uncompressed + XPRESS LZ77)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct WimResource {
    size_flags: u64,
    offset: u64,
    uncomp_size: u64,
    hash: [u8; 20],
}

impl WimResource {
    fn comp_size(&self) -> u64 {
        self.size_flags & 0x00FF_FFFF_FFFF_FFFF
    }
    fn flags(&self) -> u8 {
        ((self.size_flags >> 56) & 0xFF) as u8
    }
    fn is_compressed(&self) -> bool {
        (self.flags() & 0x04) != 0
    }
    fn is_metadata(&self) -> bool {
        (self.flags() & 0x02) != 0
    }
}

fn decode_xpress_lz77(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut pos = 0usize;
    let mut flags = 0u32;
    let mut flag_bits = 0u32;
    let mut nibble_buf: Option<usize> = None;

    while out.len() < expected_len {
        if flag_bits == 0 {
            ensure!(
                pos + 4 <= input.len(),
                anyhow!("XPRESS 标志位截断").context(Status::Corrupt)
            );
            flags = le_u32(input, pos);
            pos += 4;
            flag_bits = 32;
        }
        flag_bits -= 1;
        if (flags & (1 << flag_bits)) == 0 {
            ensure!(
                pos < input.len(),
                anyhow!("XPRESS 字面量截断").context(Status::Corrupt)
            );
            out.push(input[pos]);
            pos += 1;
        } else {
            ensure!(
                pos + 2 <= input.len(),
                anyhow!("XPRESS 匹配对截断").context(Status::Corrupt)
            );
            let pair = le_u16(input, pos);
            pos += 2;
            let dist = usize::from(pair >> 3) + 1;
            let mut len = usize::from(pair & 0x07);
            if len == 7 {
                let nib = if let Some(n) = nibble_buf.take() {
                    n
                } else {
                    ensure!(
                        pos < input.len(),
                        anyhow!("XPRESS 半字节长度截断").context(Status::Corrupt)
                    );
                    let b = input[pos];
                    pos += 1;
                    nibble_buf = Some(usize::from(b >> 4));
                    usize::from(b & 0x0F)
                };
                len = nib + 7;
                if len == 22 {
                    ensure!(
                        pos < input.len(),
                        anyhow!("XPRESS 扩展长度截断").context(Status::Corrupt)
                    );
                    len = usize::from(input[pos]) + 22;
                    pos += 1;
                    if len == 277 {
                        ensure!(
                            pos + 2 <= input.len(),
                            anyhow!("XPRESS 16 位长度截断").context(Status::Corrupt)
                        );
                        len = usize::from(le_u16(input, pos));
                        pos += 2;
                    }
                }
            }
            len += 3;
            ensure!(
                dist <= out.len(),
                anyhow!("XPRESS 回溯距离越界").context(Status::Corrupt)
            );
            for _ in 0..len {
                if out.len() >= expected_len {
                    break;
                }
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
    Ok(out)
}

fn read_wim_resource(
    file: &mut File,
    res: &WimResource,
    header_flags: u32,
    chunk_size: usize,
) -> Result<Vec<u8>> {
    if !res.is_compressed() || res.comp_size() == res.uncomp_size {
        let data = read_file_bytes(file, res.offset, res.uncomp_size)?;
        if res.hash.iter().any(|&b| b != 0) {
            ensure!(
                sha1(&data) == res.hash,
                anyhow!("WIM 资源 SHA-1 校验失败").context(Status::Corrupt)
            );
        }
        return Ok(data);
    }
    let is_xpress = (header_flags & 0x0002_0000) != 0;
    policy!(is_xpress, "WIM 仅支持未压缩与 XPRESS 压缩资源");

    let uncomp = res.uncomp_size as usize;
    let num_chunks = uncomp.div_ceil(chunk_size);
    let offset_size = if uncomp > u32::MAX as usize { 8 } else { 4 };
    let table_len = num_chunks.saturating_sub(1) * offset_size;
    let table_raw = read_file_bytes(file, res.offset, table_len as u64)?;
    let mut chunk_offsets = Vec::with_capacity(num_chunks + 1);
    chunk_offsets.push(0u64);
    for i in 0..num_chunks.saturating_sub(1) {
        let off = if offset_size == 8 {
            le_u64(&table_raw, i * 8)
        } else {
            u64::from(le_u32(&table_raw, i * 4))
        };
        chunk_offsets.push(off);
    }
    chunk_offsets.push(res.comp_size() - table_len as u64);

    let data_base = res.offset + table_len as u64;
    let mut out = Vec::with_capacity(uncomp.min(64 << 10));
    for i in 0..num_chunks {
        let start = chunk_offsets[i];
        let end = chunk_offsets[i + 1];
        let comp_len = end
            .checked_sub(start)
            .ok_or_else(|| anyhow!("WIM 块偏移倒序").context(Status::Corrupt))?;
        let expect_chunk = chunk_size.min(uncomp - out.len());
        let raw_chunk = read_file_bytes(file, data_base + start, comp_len)?;
        if comp_len as usize == expect_chunk {
            out.extend_from_slice(&raw_chunk);
        } else {
            out.extend_from_slice(&decode_xpress_lz77(&raw_chunk, expect_chunk)?);
        }
    }
    if res.hash.iter().any(|&b| b != 0) {
        ensure!(
            sha1(&out) == res.hash,
            anyhow!("WIM 资源 SHA-1 校验失败").context(Status::Corrupt)
        );
    }
    Ok(out)
}

fn open_wim(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 208,
        anyhow!("WIM 文件过短").context(Status::Corrupt)
    );
    let hdr = read_file_bytes(file, 0, 208)?;
    policy!(
        &hdr[0..8] == WIM_MAGIC,
        "暂不支持 WLPWM/LZMS 格式的 WIM 映像"
    );
    let header_size = le_u32(&hdr, 8);
    ensure!(
        header_size >= 208,
        anyhow!("WIM 头大小无效").context(Status::Corrupt)
    );
    let flags = le_u32(&hdr, 16);
    let chunk_size = le_u32(&hdr, 20) as usize;
    let chunk_size = if chunk_size == 0 { 32768 } else { chunk_size };
    let total_parts = le_u16(&hdr, 42);
    policy!(total_parts <= 1, "暂不支持多卷 WIM 映像");

    // rhOffsetTable at offset 48 (24 bytes: size_flags 8, offset 8, uncomp_size 8)
    let lookup_res = WimResource {
        size_flags: le_u64(&hdr, 48),
        offset: le_u64(&hdr, 56),
        uncomp_size: le_u64(&hdr, 64),
        hash: [0u8; 20],
    };
    let lookup_data = read_wim_resource(file, &lookup_res, flags, chunk_size)?;
    let mut resources: HashMap<[u8; 20], WimResource> = HashMap::new();
    let mut meta_res: Option<WimResource> = None;
    for ent in lookup_data.as_chunks::<50>().0 {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&ent[30..50]);
        let r = WimResource {
            size_flags: le_u64(ent, 0),
            offset: le_u64(ent, 8),
            uncomp_size: le_u64(ent, 16),
            hash,
        };
        if r.is_metadata() && meta_res.is_none() {
            meta_res = Some(r);
        } else {
            resources.insert(hash, r);
        }
    }
    let meta = meta_res.ok_or_else(|| anyhow!("WIM 缺少元数据资源").context(Status::Corrupt))?;
    let meta_bytes = read_wim_resource(file, &meta, flags, chunk_size)?;
    ensure!(
        meta_bytes.len() >= 8,
        anyhow!("WIM 元数据过短").context(Status::Corrupt)
    );
    let sec_total_len = le_u32(&meta_bytes, 0) as usize;
    let dir_start = sec_total_len.next_multiple_of(8);

    let mut builder = ExtBuilder::new(length, mode, overrides);
    walk_wim_dir(
        file,
        &meta_bytes,
        dir_start,
        "",
        flags,
        chunk_size,
        &resources,
        &mut builder,
        cancel,
    )?;
    builder.finish(Format::Wim)
}

#[allow(clippy::too_many_arguments)]
fn walk_wim_dir(
    file: &mut File,
    meta: &[u8],
    offset: usize,
    prefix: &str,
    header_flags: u32,
    chunk_size: usize,
    resources: &HashMap<[u8; 20], WimResource>,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut pos = offset;
    while pos + 8 <= meta.len() {
        checkpoint(cancel)?;
        let len = le_u64(meta, pos) as usize;
        if len == 0 {
            break;
        }
        ensure!(
            pos + len <= meta.len() && len >= 102,
            anyhow!("WIM DIRENTRY 越界").context(Status::Corrupt)
        );
        let ent = &meta[pos..pos + len];
        pos += len;
        let attrs = le_u32(ent, 8);
        policy!((attrs & 0x0400) == 0, "WIM 拒绝重解析点/符号链接");
        let subdir_offset = le_u64(ent, 16) as usize;
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&ent[64..84]);
        let fname_len = usize::from(le_u16(ent, 100));
        ensure!(
            102 + fname_len <= ent.len(),
            anyhow!("WIM 文件名越界").context(Status::Corrupt)
        );
        let name = utf16le_lossy_cstr(&ent[102..102 + fname_len]);
        let is_dir = (attrs & 0x10) != 0;
        let full = if prefix.is_empty() {
            name.clone()
        } else if name.is_empty() {
            prefix.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            if !full.is_empty() {
                builder.push_dir(full.as_bytes().to_vec(), true)?;
            }
            if subdir_offset > 0 {
                walk_wim_dir(
                    file,
                    meta,
                    subdir_offset,
                    &full,
                    header_flags,
                    chunk_size,
                    resources,
                    builder,
                    cancel,
                )?;
            }
        } else if let Some(res) = resources.get(&hash) {
            let data = read_wim_resource(file, res, header_flags, chunk_size)?;
            builder.push_bytes(full.into_bytes(), true, false, data, None)?;
        } else if hash.iter().all(|&b| b == 0) {
            builder.push_bytes(full.into_bytes(), true, false, Vec::new(), None)?;
        } else {
            return Err(anyhow!("WIM 引用的文件资源缺失").context(Status::Corrupt));
        }
    }
    Ok(())
}
