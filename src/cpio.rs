//! Pure-Rust CPIO reader supporting SVR4 newc (070701), SVR4 crc (070702), and POSIX odc (070707).
use super::super::{
    Status,
    index::{MAX_FILE, MAX_ITEMS},
};
use super::MAX_METADATA;
use anyhow::{Context, Result, ensure};
use std::io::{self, Read};

const MAGIC_NEWC: &[u8; 6] = b"070701";
const MAGIC_CRC: &[u8; 6] = b"070702";
const MAGIC_ODC: &[u8; 6] = b"070707";
const NEWC_HDR: usize = 110;
const ODC_HDR: usize = 76;
const MAX_NAME: usize = 65535;
const MAX_TRAILER_PAD: usize = 16 << 20;

pub fn cpio_signature(buf: &[u8]) -> bool {
    buf.starts_with(MAGIC_NEWC) || buf.starts_with(MAGIC_CRC) || buf.starts_with(MAGIC_ODC)
}

pub struct CpioMember {
    pub raw: Vec<u8>,
    pub size: u64,
    pub dir: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    Newc,
    Crc,
    Odc,
}

struct Header {
    variant: Variant,
    mode: u32,
    filesize: u64,
    namesize: usize,
    check: u32,
}

fn parse_hex_u32(slice: &[u8]) -> Result<u32> {
    let s = std::str::from_utf8(slice).context(Status::Corrupt)?;
    u32::from_str_radix(s, 16).context(Status::Corrupt)
}

fn parse_oct_u64(slice: &[u8]) -> Result<u64> {
    let s = std::str::from_utf8(slice).context(Status::Corrupt)?;
    u64::from_str_radix(s, 8).context(Status::Corrupt)
}

fn read_header(input: &mut dyn Read) -> Result<Header> {
    let mut magic = [0u8; 6];
    input.read_exact(&mut magic).context(Status::Corrupt)?;
    match &magic {
        MAGIC_NEWC | MAGIC_CRC => {
            let mut rest = [0u8; NEWC_HDR - 6];
            input.read_exact(&mut rest).context(Status::Corrupt)?;
            let mut buf = [0u8; NEWC_HDR];
            buf[..6].copy_from_slice(&magic);
            buf[6..].copy_from_slice(&rest);
            let mode = parse_hex_u32(&buf[14..22])?;
            let filesize = u64::from(parse_hex_u32(&buf[54..62])?);
            let namesize = parse_hex_u32(&buf[94..102])? as usize;
            let check = parse_hex_u32(&buf[102..110])?;
            let variant = if &magic == MAGIC_CRC {
                Variant::Crc
            } else {
                Variant::Newc
            };
            Ok(Header {
                variant,
                mode,
                filesize,
                namesize,
                check,
            })
        }
        MAGIC_ODC => {
            let mut rest = [0u8; ODC_HDR - 6];
            input.read_exact(&mut rest).context(Status::Corrupt)?;
            let mut buf = [0u8; ODC_HDR];
            buf[..6].copy_from_slice(&magic);
            buf[6..].copy_from_slice(&rest);
            let mode = parse_oct_u64(&buf[18..24])? as u32;
            let namesize = parse_oct_u64(&buf[59..65])? as usize;
            let filesize = parse_oct_u64(&buf[65..76])?;
            Ok(Header {
                variant: Variant::Odc,
                mode,
                filesize,
                namesize,
                check: 0,
            })
        }
        _ => Err(anyhow::anyhow!("invalid CPIO magic").context(Status::Corrupt)),
    }
}

fn skip_pad(input: &mut dyn Read, count: usize) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let mut pad = [0u8; 4];
    input
        .read_exact(&mut pad[..count])
        .context(Status::Corrupt)?;
    Ok(())
}

struct CrcReader<'a> {
    inner: &'a mut dyn Read,
    remaining: u64,
    sum: u32,
    expected: u32,
    check_crc: bool,
    verified: bool,
}

impl Read for CrcReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            if self.check_crc && !self.verified {
                self.verified = true;
                if self.sum != self.expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CPIO CRC mismatch",
                    ));
                }
            }
            return Ok(0);
        }
        let max = self.remaining.min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated CPIO member",
            ));
        }
        if self.check_crc {
            for &b in &buf[..n] {
                self.sum = self.sum.wrapping_add(u32::from(b));
            }
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

pub fn walk_cpio(
    input: &mut dyn Read,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(CpioMember, &mut dyn Read) -> Result<bool>,
) -> Result<()> {
    let mut count = 0usize;
    let mut overhead = 0u64;
    loop {
        check()?;
        let hdr = read_header(input)?;
        ensure!(
            hdr.namesize > 0 && hdr.namesize <= MAX_NAME,
            anyhow::anyhow!("invalid CPIO namesize").context(Status::Corrupt)
        );
        policy!(hdr.filesize <= MAX_FILE, "CPIO member size limit");
        let hdr_len = if hdr.variant == Variant::Odc {
            ODC_HDR
        } else {
            NEWC_HDR
        };
        let name_pad = if hdr.variant == Variant::Odc {
            0
        } else {
            (4 - (hdr_len + hdr.namesize) % 4) % 4
        };
        let data_pad = if hdr.variant == Variant::Odc {
            0
        } else {
            ((4 - (hdr.filesize % 4)) % 4) as usize
        };
        overhead = overhead
            .saturating_add(hdr_len as u64)
            .saturating_add(hdr.namesize as u64)
            .saturating_add(name_pad as u64)
            .saturating_add(data_pad as u64);
        policy!(overhead <= MAX_METADATA, "CPIO metadata size limit");

        let mut name_buf = vec![0u8; hdr.namesize];
        input.read_exact(&mut name_buf).context(Status::Corrupt)?;
        ensure!(
            name_buf.last() == Some(&0),
            anyhow::anyhow!("CPIO name missing NUL terminator").context(Status::Corrupt)
        );
        name_buf.pop();
        ensure!(
            !name_buf.contains(&0),
            anyhow::anyhow!("CPIO name contains internal NUL").context(Status::Corrupt)
        );
        skip_pad(input, name_pad)?;

        if name_buf == b"TRAILER!!!" {
            ensure!(
                hdr.filesize == 0,
                anyhow::anyhow!("CPIO TRAILER has non-zero size").context(Status::Corrupt)
            );
            let mut tail = [0u8; 32 << 10];
            let mut total = 0usize;
            loop {
                check()?;
                let n = input.read(&mut tail).context(Status::Corrupt)?;
                if n == 0 {
                    break;
                }
                ensure!(
                    tail[..n].iter().all(|&b| b == 0),
                    anyhow::anyhow!("unexpected CPIO trailer data").context(Status::Corrupt)
                );
                total += n;
                policy!(total <= MAX_TRAILER_PAD, "excessive CPIO trailer padding");
            }
            return Ok(());
        }

        let file_type = hdr.mode & 0o170000;
        let dir = match file_type {
            0o100000 => false,
            0o040000 => true,
            _ => {
                return Err(anyhow::anyhow!("CPIO 仅支持普通文件和目录，拒绝链接与设备")
                    .context(Status::Policy));
            }
        };

        count += 1;
        policy!(count <= MAX_ITEMS, "CPIO entry limit");

        if dir && matches!(&name_buf[..], b"." | b"./") && hdr.filesize == 0 {
            continue;
        }

        let mut reader = CrcReader {
            inner: &mut *input,
            remaining: hdr.filesize,
            sum: 0,
            expected: hdr.check,
            check_crc: hdr.variant == Variant::Crc,
            verified: false,
        };
        let keep_going = accept(
            CpioMember {
                raw: name_buf,
                size: hdr.filesize,
                dir,
            },
            &mut reader,
        )?;
        if !keep_going {
            return Ok(());
        }
        // Ensure CRC is verified even if caller stopped reading right at member EOF.
        if reader.check_crc && !reader.verified && reader.remaining == 0 {
            ensure!(
                reader.sum == reader.expected,
                anyhow::anyhow!("CPIO CRC mismatch").context(Status::Corrupt)
            );
        }
        ensure!(
            reader.remaining == 0,
            anyhow::anyhow!("CPIO member not fully consumed").context(Status::Corrupt)
        );
        skip_pad(input, data_pad)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_newc(
        magic: &[u8; 6],
        entries: &[(&str, u32, &[u8])],
        crc_override: Option<u32>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, mode, data) in entries {
            let namesize = name.len() + 1;
            let sum = crc_override.unwrap_or_else(|| {
                data.iter()
                    .fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)))
            });
            let hdr = format!(
                "{}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
                std::str::from_utf8(magic).unwrap(),
                1u32,
                mode,
                0u32,
                0u32,
                1u32,
                0u32,
                data.len() as u32,
                0u32,
                0u32,
                0u32,
                0u32,
                namesize as u32,
                if magic == MAGIC_CRC { sum } else { 0u32 },
            );
            assert_eq!(hdr.len(), NEWC_HDR);
            out.extend_from_slice(hdr.as_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            let name_pad = (4 - (NEWC_HDR + namesize) % 4) % 4;
            out.resize(out.len() + name_pad, 0);
            out.extend_from_slice(data);
            let data_pad = (4 - (data.len() % 4)) % 4;
            out.resize(out.len() + data_pad, 0);
        }
        out
    }

    fn build_odc(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, mode, data) in entries {
            let namesize = name.len() + 1;
            let hdr = format!(
                "070707{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:011o}{:06o}{:011o}",
                0u32,
                1u32,
                mode,
                0u32,
                0u32,
                1u32,
                0u32,
                0u32,
                namesize as u64,
                data.len() as u64
            );
            assert_eq!(hdr.len(), ODC_HDR);
            out.extend_from_slice(hdr.as_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn parses_newc_and_ignores_root_dot() {
        let data = build_newc(
            MAGIC_NEWC,
            &[
                (".", 0o040755, b""),
                ("dir", 0o040755, b""),
                ("dir/hello.txt", 0o100644, b"hello cpio"),
                ("TRAILER!!!", 0, b""),
            ],
            None,
        );
        assert!(cpio_signature(&data));
        let mut cursor = Cursor::new(data);
        let mut seen = Vec::new();
        walk_cpio(&mut cursor, &|| Ok(()), |m, r| {
            let mut body = Vec::new();
            r.read_to_end(&mut body)?;
            seen.push((String::from_utf8(m.raw).unwrap(), m.dir, body));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![
                ("dir".into(), true, vec![]),
                ("dir/hello.txt".into(), false, b"hello cpio".to_vec()),
            ]
        );
    }

    #[test]
    fn crc_valid_and_invalid() {
        let ok = build_newc(
            MAGIC_CRC,
            &[("a.txt", 0o100644, b"abc123"), ("TRAILER!!!", 0, b"")],
            None,
        );
        let mut cursor = Cursor::new(ok);
        walk_cpio(&mut cursor, &|| Ok(()), |_, r| {
            let mut body = Vec::new();
            r.read_to_end(&mut body)?;
            assert_eq!(body, b"abc123");
            Ok(true)
        })
        .unwrap();

        let bad = build_newc(
            MAGIC_CRC,
            &[("a.txt", 0o100644, b"abc123"), ("TRAILER!!!", 0, b"")],
            Some(0xDEADBEEF),
        );
        let mut cursor = Cursor::new(bad);
        let err = walk_cpio(&mut cursor, &|| Ok(()), |_, r| {
            let mut body = Vec::new();
            r.read_to_end(&mut body)?;
            Ok(true)
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "CPIO CRC mismatch");
    }

    #[test]
    fn parses_odc() {
        let data = build_odc(&[("note.txt", 0o100644, b"odc body"), ("TRAILER!!!", 0, b"")]);
        assert!(cpio_signature(&data));
        let mut cursor = Cursor::new(data);
        let mut seen = Vec::new();
        walk_cpio(&mut cursor, &|| Ok(()), |m, r| {
            let mut body = Vec::new();
            r.read_to_end(&mut body)?;
            seen.push((String::from_utf8(m.raw).unwrap(), body));
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, vec![("note.txt".into(), b"odc body".to_vec())]);
    }

    #[test]
    fn rejects_truncated_and_symlink() {
        let trunc = build_newc(MAGIC_NEWC, &[("a.txt", 0o100644, b"hi")], None);
        let mut cursor = Cursor::new(trunc);
        let err = walk_cpio(&mut cursor, &|| Ok(()), |_, r| {
            let mut body = Vec::new();
            r.read_to_end(&mut body)?;
            Ok(true)
        })
        .unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);

        let sym = build_newc(
            MAGIC_NEWC,
            &[("link", 0o120777, b"target"), ("TRAILER!!!", 0, b"")],
            None,
        );
        let mut cursor = Cursor::new(sym);
        let err = walk_cpio(&mut cursor, &|| Ok(()), |_, _| Ok(true)).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
    }
}
