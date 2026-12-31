use crate::Status;
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};

pub const AR_MAGIC: &[u8] = b"!<arch>\n";
pub const RPM_MAGIC: &[u8] = b"\xed\xab\xee\xdb";

const AR_HEADER_LEN: u64 = 60;
const AR_MAX_MEMBERS: usize = 1024;
const RPM_LEAD_LEN: u64 = 96;
const RPM_HEADER_MAGIC: [u8; 4] = [0x8e, 0xad, 0xe8, 0x01];
const RPM_MAX_NINDEX: u64 = 65_536;
const RPM_MAX_HSIZE: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadCompression {
    None,
    Gzip,
    Xz,
    Lzip,
    Zstd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadSlice {
    pub compression: PayloadCompression,
    pub offset: u64,
    pub size: u64,
}

pub fn ar_signature(buf: &[u8]) -> bool {
    buf.starts_with(AR_MAGIC)
}

pub fn rpm_signature(buf: &[u8]) -> bool {
    buf.starts_with(RPM_MAGIC)
}

/// Locate `data.tar*` inside a Debian `.deb` (`ar`) package without touching `control.tar*`.
pub fn deb_data_payload(file: &mut File, length: u64, cancel: &AtomicBool) -> Result<PayloadSlice> {
    if length < AR_MAGIC.len() as u64 {
        return Err(anyhow!("deb 文件过短").context(Status::Corrupt));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).context(Status::Corrupt)?;
    if magic != *AR_MAGIC {
        return Err(anyhow!("无效的 ar 签名").context(Status::Corrupt));
    }

    let mut offset = AR_MAGIC.len() as u64;
    let mut members = 0usize;
    let mut has_debian_binary = false;
    let mut found: Option<PayloadSlice> = None;
    let mut header = [0u8; AR_HEADER_LEN as usize];

    while offset < length {
        ensure!(!cancel.load(Ordering::Relaxed), crate::Cancelled);
        members += 1;
        if members > AR_MAX_MEMBERS {
            return Err(anyhow!("deb 成员数量超过上限").context(Status::Policy));
        }
        if length - offset < AR_HEADER_LEN {
            return Err(anyhow!("deb 成员头截断").context(Status::Corrupt));
        }
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut header).context(Status::Corrupt)?;
        if &header[58..60] != b"`\n" {
            return Err(anyhow!("deb 成员头结束符无效").context(Status::Corrupt));
        }
        let raw_name = std::str::from_utf8(&header[..16])
            .context("deb 成员名编码无效")
            .context(Status::Corrupt)?;
        let name = raw_name.trim_end_matches(' ').trim_end_matches('/');
        let size_text = std::str::from_utf8(&header[48..58])
            .context("deb 成员长度编码无效")
            .context(Status::Corrupt)?
            .trim();
        let size: u64 = size_text
            .parse()
            .context("deb 成员长度无效")
            .context(Status::Corrupt)?;
        let data_offset = offset
            .checked_add(AR_HEADER_LEN)
            .context("deb 偏移溢出")
            .context(Status::Corrupt)?;
        let data_end = data_offset
            .checked_add(size)
            .context("deb 成员越界")
            .context(Status::Corrupt)?;
        if data_end > length {
            return Err(anyhow!("deb 成员数据截断").context(Status::Corrupt));
        }

        if name == "debian-binary" {
            has_debian_binary = true;
        } else if name.starts_with("control.tar") {
            // Strictly ignore package control metadata and scripts.
        } else if let Some(compression) = match name {
            "data.tar" => Some(PayloadCompression::None),
            "data.tar.gz" => Some(PayloadCompression::Gzip),
            "data.tar.xz" => Some(PayloadCompression::Xz),
            "data.tar.lz" => Some(PayloadCompression::Lzip),
            "data.tar.zst" => Some(PayloadCompression::Zstd),
            _ if name.starts_with("data.tar.") => {
                return Err(anyhow!("不支持的 deb 数据包压缩格式: {name}").context(Status::Policy));
            }
            _ => None,
        } {
            if found.is_some() {
                return Err(anyhow!("deb 包含多个 data.tar 载荷").context(Status::Corrupt));
            }
            found = Some(PayloadSlice {
                compression,
                offset: data_offset,
                size,
            });
        }

        let pad = size & 1;
        offset = data_end
            .checked_add(pad)
            .context("deb 偏移溢出")
            .context(Status::Corrupt)?;
    }

    if !has_debian_binary {
        return Err(anyhow!("缺少 debian-binary 成员").context(Status::Policy));
    }
    found.ok_or_else(|| anyhow!("未找到 deb data.tar 载荷").context(Status::Policy))
}

fn advance_rpm_header(file: &mut File, offset: u64, length: u64, align_8: bool) -> Result<u64> {
    if length.checked_sub(offset).is_none_or(|rem| rem < 16) {
        return Err(anyhow!("RPM 头截断").context(Status::Corrupt));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut intro = [0u8; 16];
    file.read_exact(&mut intro).context(Status::Corrupt)?;
    if intro[..4] != RPM_HEADER_MAGIC || intro[4..8] != [0, 0, 0, 0] {
        return Err(anyhow!("无效的 RPM 头签名").context(Status::Corrupt));
    }
    let nindex = u64::from(u32::from_be_bytes([
        intro[8], intro[9], intro[10], intro[11],
    ]));
    let hsize = u64::from(u32::from_be_bytes([
        intro[12], intro[13], intro[14], intro[15],
    ]));
    if nindex > RPM_MAX_NINDEX || hsize > RPM_MAX_HSIZE {
        return Err(anyhow!("RPM 头尺寸超出限制").context(Status::Policy));
    }
    let raw_len = 16u64
        .checked_add(nindex.checked_mul(16).context(Status::Corrupt)?)
        .and_then(|v| v.checked_add(hsize))
        .context(Status::Corrupt)?;
    let mut next = offset
        .checked_add(raw_len)
        .context("RPM 偏移溢出")
        .context(Status::Corrupt)?;
    if next > length {
        return Err(anyhow!("RPM 头数据截断").context(Status::Corrupt));
    }
    if align_8 {
        let pad = (8 - (raw_len % 8)) % 8;
        next = next
            .checked_add(pad)
            .context("RPM 对齐偏移溢出")
            .context(Status::Corrupt)?;
    }
    Ok(next)
}

/// Locate the payload byte offset inside an RPM v3+ package without executing scripts.
pub fn rpm_payload_offset(file: &mut File, length: u64) -> Result<u64> {
    if length < RPM_LEAD_LEN {
        return Err(anyhow!("RPM 文件过短").context(Status::Corrupt));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut lead = [0u8; RPM_LEAD_LEN as usize];
    file.read_exact(&mut lead).context(Status::Corrupt)?;
    if lead[..4] != *RPM_MAGIC {
        return Err(anyhow!("无效的 RPM 签名").context(Status::Corrupt));
    }
    if lead[4] < 3 {
        return Err(anyhow!("不支持的 RPM 版本: {}", lead[4]).context(Status::Policy));
    }
    let main_offset = advance_rpm_header(file, RPM_LEAD_LEN, length, true)?;
    let payload_offset = advance_rpm_header(file, main_offset, length, false)?;
    if payload_offset >= length {
        return Err(anyhow!("RPM 缺少载荷数据").context(Status::Corrupt));
    }
    Ok(payload_offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
        let mut hdr = [b' '; 60];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        let size_s = format!("{}", data.len());
        hdr[48..48 + size_s.len()].copy_from_slice(size_s.as_bytes());
        hdr[58] = b'`';
        hdr[59] = b'\n';
        out.extend_from_slice(&hdr);
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }

    fn make_temp(bytes: &[u8]) -> Result<(File, u64)> {
        let mut f = tempfile::tempfile()?;
        f.write_all(bytes)?;
        f.rewind()?;
        Ok((f, bytes.len() as u64))
    }

    #[test]
    fn deb_locates_gzip_and_xz_payloads_and_ignores_control() -> Result<()> {
        let mut deb = AR_MAGIC.to_vec();
        write_ar_member(&mut deb, "debian-binary", b"2.0\n");
        write_ar_member(&mut deb, "control.tar.gz", b"ignored-control");
        let expected_data = b"fake-gzip-payload";
        write_ar_member(&mut deb, "data.tar.gz/", expected_data);
        let (mut f, len) = make_temp(&deb)?;
        let slice = deb_data_payload(&mut f, len, &AtomicBool::new(false))?;
        assert_eq!(slice.compression, PayloadCompression::Gzip);
        assert_eq!(slice.size, expected_data.len() as u64);
        f.seek(SeekFrom::Start(slice.offset))?;
        let mut read_back = vec![0u8; slice.size as usize];
        f.read_exact(&mut read_back)?;
        assert_eq!(read_back, expected_data);

        let mut deb_xz = AR_MAGIC.to_vec();
        write_ar_member(&mut deb_xz, "debian-binary", b"2.0\n");
        write_ar_member(&mut deb_xz, "data.tar.xz", b"xz-data");
        let (mut f, len) = make_temp(&deb_xz)?;
        let slice = deb_data_payload(&mut f, len, &AtomicBool::new(false))?;
        assert_eq!(slice.compression, PayloadCompression::Xz);
        assert_eq!(slice.size, 7);
        Ok(())
    }

    #[test]
    fn deb_rejects_unsupported_compression_and_missing_marker() -> Result<()> {
        let mut deb_unsupported = AR_MAGIC.to_vec();
        write_ar_member(&mut deb_unsupported, "debian-binary", b"2.0\n");
        write_ar_member(&mut deb_unsupported, "data.tar.bz2", b"BZh9");
        let (mut f, len) = make_temp(&deb_unsupported)?;
        let err = deb_data_payload(&mut f, len, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);

        let mut no_marker = AR_MAGIC.to_vec();
        write_ar_member(&mut no_marker, "data.tar.gz", b"gz");
        let (mut f, len) = make_temp(&no_marker)?;
        let err = deb_data_payload(&mut f, len, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    fn write_rpm_header(out: &mut Vec<u8>, nindex: u32, hsize: u32, align_8: bool) {
        out.extend_from_slice(&RPM_HEADER_MAGIC);
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&nindex.to_be_bytes());
        out.extend_from_slice(&hsize.to_be_bytes());
        out.resize(out.len() + nindex as usize * 16 + hsize as usize, 0xaa);
        if align_8 {
            let raw_len = 16 + nindex as usize * 16 + hsize as usize;
            let pad = (8 - (raw_len % 8)) % 8;
            out.resize(out.len() + pad, 0);
        }
    }

    #[test]
    fn rpm_locates_payload_offset_and_rejects_truncated() -> Result<()> {
        let mut rpm = vec![0u8; RPM_LEAD_LEN as usize];
        rpm[..4].copy_from_slice(RPM_MAGIC);
        rpm[4] = 3; // major version 3
        // Unaligned signature header (16 + 16 + 3 = 35 -> padded to 40)
        write_rpm_header(&mut rpm, 1, 3, true);
        // Main header (NOT padded after)
        write_rpm_header(&mut rpm, 2, 5, false);
        let expected_offset = rpm.len() as u64;
        rpm.extend_from_slice(b"payload-bytes");

        let (mut f, len) = make_temp(&rpm)?;
        assert!(rpm_signature(&rpm));
        assert_eq!(rpm_payload_offset(&mut f, len)?, expected_offset);

        // Truncated right before payload
        let (mut f, len) = make_temp(&rpm[..expected_offset as usize])?;
        let err = rpm_payload_offset(&mut f, len).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);

        // Truncated lead
        let (mut f, len) = make_temp(&rpm[..10])?;
        let err = rpm_payload_offset(&mut f, len).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);
        Ok(())
    }
}
