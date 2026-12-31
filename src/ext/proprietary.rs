//! Read-only parsers for proprietary/solid archive formats: ALZ, EGG, and ZPAQ.
use super::{
    ExtArchive, ExtBuilder, decode_bzip2, decode_deflate_raw, decode_lzma_props, decode_zlib,
    le_u16, le_u32, le_u64, read_file_bytes, sha1,
};
use crate::{Format, Source, Status, checkpoint, index::Index};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

pub const ALZ_MAGIC: &[u8] = b"ALZ\x01";
const BLZ_MAGIC: &[u8] = b"BLZ\x01";
const CLZ_MAGIC: &[u8] = b"CLZ\x01";
const CLZ_ALT_MAGIC: &[u8] = b"CLZ\x02";
const ELZ_MAGIC: &[u8] = b"ELZ\x01";

pub const EGG_MAGIC: &[u8] = b"EGGA";
const EGG_FILE_HEADER: u32 = 0x0A85_90E3;
const EGG_BLOCK_HEADER: u32 = 0x02B5_0C13;
const EGG_END_HEADER: u32 = 0x08E2_8222;
const EGG_ENCRYPT_HEADER: u32 = 0x08D1_470F;
const EGG_WINDOWS_FILE_INFO: u32 = 0x2C86_950B;
const EGG_POSIX_FILE_INFO: u32 = 0x1EE9_22E5;
const EGG_FILENAME_HEADER: u32 = 0x0A85_91AC;
const EGG_COMMENT_HEADER: u32 = 0x04C6_3672;
const EGG_SPLIT_HEADER: u32 = 0x24F5_A262;
const EGG_SOLID_HEADER: u32 = 0x24E5_A060;

pub const ZPAQ_MAGIC: &[u8] = b"zPQ";
const ZPAQ_LOCATOR: &[u8] = b"\x37\x6b\x53\x74\xa0\x31\x83\xd3\x8c\xb2\x28\xb0\xd3";

pub(crate) fn try_open(
    file: &mut File,
    source: &Source,
    prefix: &[u8],
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Option<(ExtArchive, Index)>> {
    if prefix.starts_with(ALZ_MAGIC) {
        return open_alz(file, source.length, mode, overrides, cancel).map(Some);
    }
    if prefix.starts_with(EGG_MAGIC) {
        return open_egg(file, source.length, mode, overrides, cancel).map(Some);
    }
    if prefix.starts_with(ZPAQ_MAGIC) || prefix.starts_with(ZPAQ_LOCATOR) {
        return open_zpaq(file, source.length, mode, overrides, cancel).map(Some);
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// ALZ (ESTsoft ALZip legacy format)
// ---------------------------------------------------------------------------

fn read_var_u64(file: &mut File, width: usize) -> Result<u64> {
    let mut buf = [0u8; 8];
    file.read_exact(&mut buf[..width]).context_corrupt()?;
    Ok(u64::from_le_bytes(buf))
}

trait CorruptExt<T> {
    fn context_corrupt(self) -> Result<T>;
}
impl<T, E: std::error::Error + Send + Sync + 'static> CorruptExt<T> for std::result::Result<T, E> {
    fn context_corrupt(self) -> Result<T> {
        self.map_err(|e| anyhow!(e).context(Status::Corrupt))
    }
}

fn open_alz(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 12,
        anyhow!("ALZ 文件过短").context(Status::Corrupt)
    );
    file.seek(SeekFrom::Start(0)).context_corrupt()?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).context_corrupt()?;
    ensure!(
        &hdr[..4] == ALZ_MAGIC,
        anyhow!("无效 ALZ 签名").context(Status::Corrupt)
    );
    policy!(hdr[7] == 0, "暂不支持多卷 ALZ 分卷文件");

    let mut builder = ExtBuilder::new(length, mode, overrides);
    let mut saw_end = false;
    loop {
        checkpoint(cancel)?;
        let pos = file.stream_position().context_corrupt()?;
        if pos + 4 > length {
            break;
        }
        let mut sig = [0u8; 4];
        file.read_exact(&mut sig).context_corrupt()?;
        if sig == CLZ_MAGIC || sig == CLZ_ALT_MAGIC || sig == ELZ_MAGIC {
            saw_end = true;
            break;
        }
        ensure!(
            sig == BLZ_MAGIC,
            anyhow!("无效 ALZ 记录头签名").context(Status::Corrupt)
        );
        let mut meta = [0u8; 9];
        file.read_exact(&mut meta).context_corrupt()?;
        let name_len = usize::from(le_u16(&meta, 0));
        let attr = meta[2];
        let flags = meta[7];
        let size_width = usize::from(flags >> 4);
        ensure!(
            size_width == 0 || matches!(size_width, 1 | 2 | 4 | 8),
            anyhow!("无效 ALZ 长度字段宽度").context(Status::Corrupt)
        );
        ensure!(
            flags & 0x01 == 0,
            anyhow!("加密 ALZ 条目暂不支持").context(Status::Password)
        );

        let (method, crc_expected, comp_size, uncomp_size) = if size_width > 0 {
            let mut m = [0u8; 6];
            file.read_exact(&mut m).context_corrupt()?;
            let method = m[0];
            let crc = le_u32(&m, 2);
            let comp = read_var_u64(file, size_width)?;
            let uncomp = read_var_u64(file, size_width)?;
            (method, Some(crc), comp, uncomp)
        } else {
            (0u8, None, 0u64, 0u64)
        };

        let mut raw_name = vec![0u8; name_len];
        file.read_exact(&mut raw_name).context_corrupt()?;
        let is_dir = (attr & 0x10) != 0 || raw_name.ends_with(b"/") || raw_name.ends_with(b"\\");

        let data_pos = file.stream_position().context_corrupt()?;
        ensure!(
            data_pos.saturating_add(comp_size) <= length,
            anyhow!("ALZ 条目数据截断").context(Status::Corrupt)
        );
        let data = match method {
            0 => read_file_bytes(file, data_pos, comp_size)?,
            2 => {
                let comp = read_file_bytes(file, data_pos, comp_size)?;
                decode_deflate_raw(&comp, builder.limit)?
            }
            1 => return Err(anyhow!("ALZ 私有变体 Bzip2 压缩暂不支持").context(Status::Policy)),
            _ => {
                return Err(anyhow!("不支持的 ALZ 压缩方法: {method}").context(Status::Policy));
            }
        };
        if !is_dir && size_width > 0 {
            ensure!(
                data.len() as u64 == uncomp_size,
                anyhow!("ALZ 条目解压长度不匹配").context(Status::Corrupt)
            );
        }
        builder.push_bytes(raw_name, false, is_dir, data, crc_expected)?;
    }
    ensure!(
        saw_end,
        anyhow!("ALZ 缺少结束标记").context(Status::Corrupt)
    );
    builder.finish(Format::Alz)
}

// ---------------------------------------------------------------------------
// EGG (ESTsoft ALZip modern format)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct EggBlock {
    method: u8,
    uncomp_size: u32,
    comp_size: u32,
    crc: u32,
    data_offset: u64,
}

struct EggFile {
    raw_name: Vec<u8>,
    utf8: bool,
    dir: bool,
    expected_size: u64,
    blocks: Vec<EggBlock>,
}

fn read_egg_extra(file: &mut File, length: u64) -> Result<(bool, bool)> {
    let mut is_solid = false;
    let mut is_split = false;
    loop {
        let pos = file.stream_position().context_corrupt()?;
        if pos + 4 > length {
            return Err(anyhow!("EGG 头截断").context(Status::Corrupt));
        }
        let mut buf = [0u8; 4];
        file.read_exact(&mut buf).context_corrupt()?;
        let sig = le_u32(&buf, 0);
        if sig == EGG_END_HEADER {
            break;
        }
        let mut flags_buf = [0u8; 1];
        file.read_exact(&mut flags_buf).context_corrupt()?;
        let size_len = if (flags_buf[0] & 0x01) != 0 { 4 } else { 2 };
        let mut sbuf = [0u8; 4];
        file.read_exact(&mut sbuf[..size_len]).context_corrupt()?;
        let size = if size_len == 4 {
            le_u32(&sbuf, 0) as u64
        } else {
            u64::from(le_u16(&sbuf, 0))
        };
        let next = file
            .stream_position()
            .context_corrupt()?
            .saturating_add(size);
        ensure!(
            next <= length,
            anyhow!("EGG 扩展头越界").context(Status::Corrupt)
        );
        match sig {
            EGG_SPLIT_HEADER => is_split = true,
            EGG_SOLID_HEADER => is_solid = true,
            EGG_ENCRYPT_HEADER => {
                return Err(anyhow!("加密 EGG 归档暂不支持").context(Status::Password));
            }
            _ => {}
        }
        file.seek(SeekFrom::Start(next)).context_corrupt()?;
    }
    Ok((is_solid, is_split))
}

fn decode_egg_block(file: &mut File, block: &EggBlock, limit: u64) -> Result<Vec<u8>> {
    let comp = read_file_bytes(file, block.data_offset, u64::from(block.comp_size))?;
    let data = match block.method {
        0 => comp,
        1 => decode_deflate_raw(&comp, limit).or_else(|_| decode_zlib(&comp, limit))?,
        2 => decode_bzip2(&comp, limit)?,
        3 => return Err(anyhow!("EGG AZO 压缩暂不支持").context(Status::Policy)),
        4 => {
            ensure!(
                comp.len() >= 5,
                anyhow!("EGG LZMA 缺少属性头").context(Status::Corrupt)
            );
            decode_lzma_props(&comp[..5], &comp[5..], u64::from(block.uncomp_size), limit)?
        }
        m => return Err(anyhow!("不支持的 EGG 压缩方法: {m}").context(Status::Policy)),
    };
    ensure!(
        data.len() == block.uncomp_size as usize,
        anyhow!("EGG 块解压长度不匹配").context(Status::Corrupt)
    );
    ensure!(
        crc32fast::hash(&data) == block.crc,
        anyhow!("EGG 块 CRC32 校验失败").context(Status::Corrupt)
    );
    Ok(data)
}

fn open_egg(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    ensure!(
        length >= 18,
        anyhow!("EGG 文件过短").context(Status::Corrupt)
    );
    file.seek(SeekFrom::Start(0)).context_corrupt()?;
    let mut hdr = [0u8; 14];
    file.read_exact(&mut hdr).context_corrupt()?;
    ensure!(
        &hdr[..4] == EGG_MAGIC,
        anyhow!("无效 EGG 签名").context(Status::Corrupt)
    );
    let (is_solid, is_split) = read_egg_extra(file, length)?;
    policy!(!is_split, "暂不支持分卷 EGG 归档");

    let mut files: Vec<EggFile> = Vec::new();
    let mut solid_blocks: Vec<EggBlock> = Vec::new();
    let mut saw_end = false;

    loop {
        checkpoint(cancel)?;
        let pos = file.stream_position().context_corrupt()?;
        if pos + 4 > length {
            break;
        }
        let mut sbuf = [0u8; 4];
        file.read_exact(&mut sbuf).context_corrupt()?;
        let sig = le_u32(&sbuf, 0);
        match sig {
            EGG_END_HEADER => {
                saw_end = true;
                break;
            }
            EGG_FILE_HEADER => {
                let mut fbuf = [0u8; 12];
                file.read_exact(&mut fbuf).context_corrupt()?;
                let expected_size = le_u64(&fbuf, 4);
                let mut raw_name = Vec::new();
                let mut utf8 = true;
                let mut dir = false;
                loop {
                    let mut xsig_b = [0u8; 4];
                    file.read_exact(&mut xsig_b).context_corrupt()?;
                    let xsig = le_u32(&xsig_b, 0);
                    if xsig == EGG_END_HEADER {
                        break;
                    }
                    let mut xflags = [0u8; 1];
                    file.read_exact(&mut xflags).context_corrupt()?;
                    let size_len = if (xflags[0] & 0x01) != 0 { 4 } else { 2 };
                    let mut xs = [0u8; 4];
                    file.read_exact(&mut xs[..size_len]).context_corrupt()?;
                    let xsize = if size_len == 4 {
                        le_u32(&xs, 0) as usize
                    } else {
                        usize::from(le_u16(&xs, 0))
                    };
                    let mut xdata = vec![0u8; xsize];
                    file.read_exact(&mut xdata).context_corrupt()?;
                    match xsig {
                        EGG_FILENAME_HEADER if !xdata.is_empty() => {
                            let nflags = xdata[0];
                            utf8 = (nflags & 0x08) == 0;
                            let mut start = 1;
                            if (nflags & 0x04) != 0 && xdata.len() >= 3 {
                                start = 3;
                            }
                            if (nflags & 0x02) != 0 && xdata.len() >= start + 4 {
                                start += 4;
                            }
                            raw_name = xdata[start..].to_vec();
                        }
                        EGG_WINDOWS_FILE_INFO if xdata.len() >= 9 => {
                            dir = (xdata[8] & 0x90) != 0;
                        }
                        EGG_POSIX_FILE_INFO if xdata.len() >= 4 => {
                            let mode_val = le_u32(&xdata, 0);
                            dir = (mode_val & 0xF000) == 0x4000;
                        }
                        EGG_ENCRYPT_HEADER => {
                            return Err(anyhow!("加密 EGG 文件暂不支持").context(Status::Password));
                        }
                        EGG_COMMENT_HEADER => {}
                        _ => {}
                    }
                }
                if !dir && raw_name.ends_with(b"/") {
                    dir = true;
                }
                files.push(EggFile {
                    raw_name,
                    utf8,
                    dir,
                    expected_size,
                    blocks: Vec::new(),
                });
            }
            EGG_BLOCK_HEADER => {
                let mut bh = [0u8; 14];
                file.read_exact(&mut bh).context_corrupt()?;
                let method = bh[0];
                let uncomp_size = le_u32(&bh, 2);
                let comp_size = le_u32(&bh, 6);
                let crc = le_u32(&bh, 10);
                // Read block extra headers until EGG_END_HEADER
                let _ = read_egg_extra(file, length)?;
                let data_offset = file.stream_position().context_corrupt()?;
                ensure!(
                    data_offset.saturating_add(u64::from(comp_size)) <= length,
                    anyhow!("EGG 块数据截断").context(Status::Corrupt)
                );
                file.seek(SeekFrom::Start(data_offset + u64::from(comp_size)))
                    .context_corrupt()?;
                let blk = EggBlock {
                    method,
                    uncomp_size,
                    comp_size,
                    crc,
                    data_offset,
                };
                if is_solid {
                    solid_blocks.push(blk);
                } else {
                    let target = files
                        .last_mut()
                        .ok_or_else(|| anyhow!("EGG 块缺少所属文件头").context(Status::Corrupt))?;
                    target.blocks.push(blk);
                }
            }
            _ => {
                return Err(anyhow!("无效 EGG 头签名").context(Status::Corrupt));
            }
        }
    }
    ensure!(
        saw_end || !files.is_empty(),
        anyhow!("EGG 缺少结束头").context(Status::Corrupt)
    );

    let mut builder = ExtBuilder::new(length, mode, overrides);
    if is_solid {
        let mut solid_buf = Vec::new();
        for blk in &solid_blocks {
            checkpoint(cancel)?;
            solid_buf.extend_from_slice(&decode_egg_block(file, blk, builder.limit)?);
            policy!(solid_buf.len() as u64 <= builder.limit, "EGG 固实流超限");
        }
        let mut cursor = 0usize;
        for f in files {
            if f.dir {
                builder.push_dir(f.raw_name, f.utf8)?;
            } else {
                let end = cursor
                    .checked_add(f.expected_size as usize)
                    .ok_or_else(|| anyhow!("EGG 固实文件偏移溢出").context(Status::Corrupt))?;
                ensure!(
                    end <= solid_buf.len(),
                    anyhow!("EGG 固实流数据不足").context(Status::Corrupt)
                );
                builder.push_bytes(
                    f.raw_name,
                    f.utf8,
                    false,
                    solid_buf[cursor..end].to_vec(),
                    None,
                )?;
                cursor = end;
            }
        }
    } else {
        for f in files {
            checkpoint(cancel)?;
            if f.dir {
                builder.push_dir(f.raw_name, f.utf8)?;
            } else {
                let mut data = Vec::new();
                for blk in &f.blocks {
                    data.extend_from_slice(&decode_egg_block(file, blk, builder.limit)?);
                }
                ensure!(
                    data.len() as u64 == f.expected_size,
                    anyhow!("EGG 文件解压大小不匹配").context(Status::Corrupt)
                );
                builder.push_bytes(f.raw_name, f.utf8, false, data, None)?;
            }
        }
    }
    builder.finish(Format::Egg)
}

// ---------------------------------------------------------------------------
// ZPAQ (Journaling/Streaming format, level 1/2 stored blocks)
// ---------------------------------------------------------------------------

fn read_cstr_bounded(file: &mut File, limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        file.read_exact(&mut b).context_corrupt()?;
        if b[0] == 0 {
            break;
        }
        policy!(out.len() < limit, "ZPAQ 字符串超长");
        out.push(b[0]);
    }
    Ok(out)
}

fn open_zpaq(
    file: &mut File,
    length: u64,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<(ExtArchive, Index)> {
    let mut builder = ExtBuilder::new(length, mode, overrides);
    file.seek(SeekFrom::Start(0)).context_corrupt()?;
    let mut blocks = 0usize;

    while file.stream_position().context_corrupt()? < length {
        checkpoint(cancel)?;
        let pos = file.stream_position().context_corrupt()?;
        let rem = length - pos;
        if rem < 5 {
            break;
        }
        let mut tag = [0u8; 13];
        let want = rem.min(13) as usize;
        file.read_exact(&mut tag[..want]).context_corrupt()?;
        let hdr_start = if want >= 13 && tag == *ZPAQ_LOCATOR {
            pos + 13
        } else if tag[..3] == *ZPAQ_MAGIC {
            pos
        } else {
            return Err(anyhow!("无效 ZPAQ 块签名").context(Status::Corrupt));
        };
        file.seek(SeekFrom::Start(hdr_start)).context_corrupt()?;
        let mut hdr = [0u8; 5];
        file.read_exact(&mut hdr).context_corrupt()?;
        ensure!(
            &hdr[..3] == ZPAQ_MAGIC && matches!(hdr[3], 1 | 2) && hdr[4] == 1,
            anyhow!("不支持的 ZPAQ 版本或头").context(Status::Policy)
        );
        let mut hsize_b = [0u8; 2];
        file.read_exact(&mut hsize_b).context_corrupt()?;
        let hsize = usize::from(le_u16(&hsize_b, 0));
        ensure!(
            hsize >= 5,
            anyhow!("ZPAQ 块头过短").context(Status::Corrupt)
        );
        let mut hcomp = vec![0u8; hsize];
        file.read_exact(&mut hcomp).context_corrupt()?;
        let num_components = hcomp[4];
        policy!(
            num_components == 0,
            "ZPAQ ZPAQL 上下文混合压缩块暂不支持，仅支持无压缩存储块"
        );
        blocks += 1;

        loop {
            checkpoint(cancel)?;
            let mut marker = [0u8; 1];
            file.read_exact(&mut marker).context_corrupt()?;
            if marker[0] == 0xFF {
                break;
            }
            ensure!(
                marker[0] == 0x01,
                anyhow!("无效 ZPAQ 段标记").context(Status::Corrupt)
            );
            let raw_name = read_cstr_bounded(file, 4096)?;
            let _comment = read_cstr_bounded(file, 65536)?;
            let mut sep = [0u8; 1];
            file.read_exact(&mut sep).context_corrupt()?;
            ensure!(
                sep[0] == 0x00,
                anyhow!("ZPAQ 段头缺少结束符").context(Status::Corrupt)
            );

            let mut data = Vec::new();
            loop {
                checkpoint(cancel)?;
                let mut clen_b = [0u8; 2];
                file.read_exact(&mut clen_b).context_corrupt()?;
                let clen = usize::from(le_u16(&clen_b, 0));
                if clen == 0 {
                    break;
                }
                let next = (data.len() as u64).saturating_add(clen as u64);
                policy!(next <= builder.limit, "ZPAQ 段数据超限");
                let old = data.len();
                data.resize(old + clen, 0);
                file.read_exact(&mut data[old..]).context_corrupt()?;
            }
            let mut end_m = [0u8; 1];
            file.read_exact(&mut end_m).context_corrupt()?;
            match end_m[0] {
                0xFE => {
                    let mut exp = [0u8; 20];
                    file.read_exact(&mut exp).context_corrupt()?;
                    let actual = sha1(&data);
                    ensure!(
                        actual == exp,
                        anyhow!("ZPAQ SHA-1 校验失败").context(Status::Corrupt)
                    );
                }
                0xFD => {}
                _ => return Err(anyhow!("无效 ZPAQ 段结束校验标记").context(Status::Corrupt)),
            }
            builder.push_bytes(raw_name, true, false, data, None)?;
        }
    }
    ensure!(
        blocks > 0,
        anyhow!("未找到 ZPAQ 数据块").context(Status::Corrupt)
    );
    builder.finish(Format::Zpaq)
}
