//! Single-volume RAR4 and RAR5 containers with stored file data.
//!
//! Header layouts: <https://sources.debian.org/src/rar/2:4.0.b3-1/technote.txt/>
//! and <https://www.rarlab.com/technote.htm>.

use crate::{Status, write_stream::walk_many};
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::UNIX_EPOCH,
};

const DOS_EPOCH: u64 = 315_532_800;
const DIRECTORY: u32 = 0x10;
const ARCHIVE: u32 = 0x20;

fn dos_timestamp(seconds: Option<u64>) -> u32 {
    let seconds = seconds.unwrap_or(DOS_EPOCH).saturating_sub(DOS_EPOCH);
    let mut days = seconds / 86_400;
    for year in 1980..=2107 {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let year_days = 365 + u64::from(leap);
        if days >= year_days {
            days -= year_days;
            continue;
        }
        let month_days = [
            31,
            28 + u64::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        for (month, length) in month_days.into_iter().enumerate() {
            if days < length {
                let hour = (seconds / 3600 % 24) as u32;
                let minute = (seconds / 60 % 60) as u32;
                let two_seconds = (seconds % 60 / 2) as u32;
                return (year - 1980) << 25
                    | ((month as u32 + 1) << 21)
                    | ((days as u32 + 1) << 16)
                    | (hour << 11)
                    | (minute << 5)
                    | two_seconds;
            }
            days -= length;
        }
    }
    // The latest representable DOS date and time: 2107-12-31 23:59:58.
    (127 << 25) | (12 << 21) | (31 << 16) | (23 << 11) | (59 << 5) | 29
}

fn vint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn header4(kind: u8, flags: u16, body: &[u8]) -> Result<Vec<u8>> {
    let len = u16::try_from(7 + body.len()).context("RAR4 文件头过长")?;
    let mut header = Vec::with_capacity(usize::from(len));
    header.extend_from_slice(&[0, 0, kind]);
    header.extend_from_slice(&flags.to_le_bytes());
    header.extend_from_slice(&len.to_le_bytes());
    header.extend_from_slice(body);
    Ok(header)
}

fn header5(body: &[u8]) -> Vec<u8> {
    let mut header = Vec::with_capacity(7 + body.len());
    header.extend_from_slice(&[0; 4]);
    vint(&mut header, body.len() as u64);
    header.extend_from_slice(body);
    header
}

fn write_header(out: &mut File, mut header: Vec<u8>, checksum_bytes: usize) -> Result<()> {
    let checksum = crc32fast::hash(&header[checksum_bytes..]).to_le_bytes();
    header[..checksum_bytes].copy_from_slice(&checksum[..checksum_bytes]);
    out.write_all(&header)?;
    Ok(())
}

fn file_header4(
    name: &str,
    size: u64,
    directory: bool,
    modified: Option<u64>,
) -> Result<(Vec<u8>, usize)> {
    let name = name.replace('/', "\\");
    let name_len = u16::try_from(name.len()).context("RAR4 文件名过长")?;
    let large = size > i32::MAX as u64;
    let attr = if directory { DIRECTORY } else { ARCHIVE };
    let mut flags = 0x8000 | 0x0200; // File data and a UTF-8 name without an ANSI prefix.
    if large {
        flags |= 0x0100;
    }
    if directory {
        flags |= 0x00e0;
    }
    let mut body = Vec::with_capacity(33 + name.len());
    body.extend_from_slice(&(size as u32).to_le_bytes()); // Packed size.
    body.extend_from_slice(&(size as u32).to_le_bytes()); // Unpacked size.
    body.push(2); // Windows attribute semantics and path separator.
    let checksum_offset = 7 + body.len();
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&dos_timestamp(modified).to_le_bytes());
    body.extend_from_slice(&[29, 0x30]); // Unpack version 2.9, store.
    body.extend_from_slice(&name_len.to_le_bytes());
    body.extend_from_slice(&attr.to_le_bytes());
    if large {
        let high = ((size >> 32) as u32).to_le_bytes();
        body.extend_from_slice(&high);
        body.extend_from_slice(&high);
    }
    body.extend_from_slice(name.as_bytes());
    Ok((header4(0x74, flags, &body)?, checksum_offset))
}

fn file_header5(name: &str, size: u64, directory: bool, modified: Option<u64>) -> (Vec<u8>, usize) {
    let modified = modified.and_then(|seconds| u32::try_from(seconds).ok());
    let mut body = Vec::with_capacity(36 + name.len());
    body.extend_from_slice(&[2, 2]); // File header with a data size field.
    vint(&mut body, size); // Packed size.
    body.push(4 | u8::from(directory) | if modified.is_some() { 2 } else { 0 });
    vint(&mut body, size); // Unpacked size.
    vint(
        &mut body,
        u64::from(if directory { DIRECTORY } else { ARCHIVE }),
    );
    if let Some(modified) = modified {
        body.extend_from_slice(&modified.to_le_bytes());
    }
    let checksum_offset = body.len();
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&[0, 0]); // Store with version 0, Windows attributes.
    vint(&mut body, name.len() as u64);
    body.extend_from_slice(name.as_bytes());
    let header = header5(&body);
    let checksum_offset = header.len() - body.len() + checksum_offset;
    (header, checksum_offset)
}

pub(crate) fn write_rar(
    out: &mut File,
    bases: &[PathBuf],
    rar4: bool,
    exclude: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    let checksum_bytes = if rar4 { 2 } else { 4 };
    if rar4 {
        out.write_all(b"Rar!\x1a\x07\x00")?;
        write_header(out, header4(0x73, 0, &[0; 6])?, checksum_bytes)?;
    } else {
        out.write_all(b"Rar!\x1a\x07\x01\x00")?;
        write_header(out, header5(&[1, 0, 0]), checksum_bytes)?;
    }

    let mut buffer = vec![0; 64 * 1024];
    walk_many(bases, exclude, cancel, |item, name, data, size| {
        // Bounds for the UTF-8 path buffer in libarchive's RAR5 reader.
        policy!(rar4 || name.len() < 8192, "RAR5 文件名超过 8191 字节");
        let modified = item
            .metadata()?
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_secs());
        let directory = data.is_none();
        let (mut header, checksum_offset) = if rar4 {
            file_header4(&name, size, directory, modified)?
        } else {
            file_header5(&name, size, directory, modified)
        };
        if let Some(mut input) = data {
            // Stream the source once. The output is a seekable, unpublished temporary file.
            let header_start = out.stream_position()?;
            out.seek_relative(header.len() as i64)?;
            let mut hasher = crc32fast::Hasher::new();
            loop {
                let read = input.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                let chunk = &buffer[..read];
                hasher.update(chunk);
                out.write_all(chunk)?;
            }
            header[checksum_offset..checksum_offset + 4]
                .copy_from_slice(&hasher.finalize().to_le_bytes());
            let end = out.stream_position()?;
            out.seek(SeekFrom::Start(header_start))?;
            write_header(out, header, checksum_bytes)?;
            out.seek(SeekFrom::Start(end))?;
        } else {
            write_header(out, header, checksum_bytes)?;
        }
        Ok(())
    })?;
    let end = if rar4 {
        header4(0x7b, 0x4000, &[])?
    } else {
        header5(&[5, 0, 0])
    };
    write_header(out, end, checksum_bytes)
}
