//! Streaming writers for SVR4 newc, Unix compress, and UUEncode.
use crate::{Cancelled, Status, checkpoint, lzw::Z_MAGIC, write_stream::walk_many};
use anyhow::{Result, bail};
use std::{
    collections::HashMap,
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::UNIX_EPOCH,
};

const NEWC_HEADER_LEN: usize = 110;
const NEWC_TRAILER: &str = "TRAILER!!!";
const NEWC_NAME_LIMIT: usize = 65_535;
const NEWC_METADATA_LIMIT: usize = 128 << 20;

pub(crate) fn write_newc_header(
    out: &mut impl Write,
    name: &str,
    inode: u32,
    mode: u32,
    mtime: u32,
    size: u32,
) -> Result<()> {
    let name_len = name.len() + 1;
    policy!(
        name_len <= NEWC_NAME_LIMIT && !name.contains('\0'),
        "CPIO 文件名过长或包含空字符"
    );
    let fields = [
        inode,
        mode,
        0, // uid
        0, // gid
        1, // nlink: store each entry independently
        mtime,
        size,
        0, // devmajor
        0, // devminor
        0, // rdevmajor
        0, // rdevminor
        name_len as u32,
        0, // checksum: newc variant
    ];
    out.write_all(b"070701")?;
    for field in fields {
        write!(out, "{field:08x}")?;
    }
    out.write_all(name.as_bytes())?;
    out.write_all(&[0])?;
    out.write_all(&[0; 3][..padding(NEWC_HEADER_LEN + name_len)])?;
    Ok(())
}

fn padding(length: usize) -> usize {
    length.next_multiple_of(4) - length
}

pub(crate) fn write_newc_padding(out: &mut impl Write, size: u32) -> Result<()> {
    out.write_all(&[0; 3][..padding((size % 4) as usize)])?;
    Ok(())
}

pub(crate) fn write_cpio(
    out: impl Write,
    bases: &[PathBuf],
    exclude: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    let mut out = BufWriter::new(out);
    let mut inode = 0;
    let mut metadata_size = (NEWC_HEADER_LEN + NEWC_TRAILER.len() + 1).next_multiple_of(4);
    walk_many(bases, exclude, cancel, |entry, name, data, size| {
        let name = if name == NEWC_TRAILER {
            "./TRAILER!!!"
        } else {
            &name
        };
        let size = u32::try_from(size).map_err(|_| {
            anyhow::anyhow!("CPIO newc 的单文件大小须小于 4 GiB").context(Status::Policy)
        })?;
        metadata_size +=
            (NEWC_HEADER_LEN + name.len() + 1).next_multiple_of(4) + padding((size % 4) as usize);
        policy!(
            metadata_size <= NEWC_METADATA_LIMIT,
            "CPIO 元数据超过大小上限"
        );

        let metadata = entry.metadata()?;
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| u32::try_from(duration.as_secs()).ok())
            .unwrap_or(0);
        let mode = if data.is_some() { 0o100644 } else { 0o040755 };
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            (mode & 0o170000) | (metadata.permissions().mode() & 0o777)
        };
        inode += 1;
        write_newc_header(&mut out, name, inode, mode, mtime, size)?;
        if let Some(mut input) = data {
            io::copy(&mut input, &mut out)?;
            write_newc_padding(&mut out, size)?;
        }
        Ok(())
    })?;
    checkpoint(cancel)?;
    write_newc_header(&mut out, NEWC_TRAILER, 0, 0, 0, 0)?;
    out.flush()?;
    Ok(())
}

const Z_INITIAL_BITS: usize = 9;
const Z_MAX_BITS: usize = 16;
const Z_FIRST_PHRASE: usize = 257;

struct ZWriter<'a, W: Write> {
    out: BufWriter<W>,
    cancel: &'a AtomicBool,
    phrases: HashMap<(u16, u8), u16>,
    next_code: usize,
    pending: Option<u16>,
    code_bits: usize,
    group: [u8; Z_MAX_BITS],
    group_bits: usize,
}

impl<W: Write> ZWriter<'_, W> {
    fn write_group(&mut self, count: usize) -> io::Result<()> {
        if self.group_bits != 0 {
            self.out.write_all(&self.group[..count])?;
            self.group.fill(0);
            self.group_bits = 0;
        }
        Ok(())
    }

    fn emit(&mut self, code: u16) -> io::Result<()> {
        // The encoder is one phrase ahead of the decoder. Widen only after
        // emitting the last code whose addition fills the old-width table.
        if self.code_bits < Z_MAX_BITS && self.next_code > (1 << self.code_bits) {
            self.write_group(self.code_bits)?;
            self.code_bits += 1;
        }
        let byte = self.group_bits / 8;
        let shift = self.group_bits % 8;
        let bits = (u32::from(code) << shift).to_le_bytes();
        let count = (shift + self.code_bits).div_ceil(8);
        for (dest, source) in self.group[byte..byte + count].iter_mut().zip(bits) {
            *dest |= source;
        }
        self.group_bits += self.code_bits;
        if self.group_bits == self.code_bits * 8 {
            self.write_group(self.code_bits)?;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if let Some(code) = self.pending {
            self.emit(code)?;
        }
        self.write_group(self.group_bits.div_ceil(8))?;
        self.out.flush()
    }
}

impl<W: Write> Write for ZWriter<'_, W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other(Cancelled));
        }
        let input = &input[..input.len().min(64 << 10)];
        for &byte in input {
            let Some(previous) = self.pending else {
                self.pending = Some(u16::from(byte));
                continue;
            };
            if let Some(&code) = self.phrases.get(&(previous, byte)) {
                self.pending = Some(code);
                continue;
            }

            self.emit(previous)?;
            if self.next_code < (1 << Z_MAX_BITS) {
                self.phrases.insert((previous, byte), self.next_code as u16);
                self.next_code += 1;
            }
            self.pending = Some(u16::from(byte));
        }
        Ok(input.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // A partial code group can only be written at EOF or a width change.
        self.out.flush()
    }
}

pub(crate) fn write_z(
    out: impl Write,
    cancel: &AtomicBool,
    encode_input: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    checkpoint(cancel)?;
    let mut out = BufWriter::new(out);
    out.write_all(Z_MAGIC)?;
    out.write_all(&[0x80 | Z_MAX_BITS as u8])?; // Block mode reserves the CLEAR code.
    let mut writer = ZWriter {
        out,
        cancel,
        phrases: HashMap::new(),
        next_code: Z_FIRST_PHRASE,
        pending: None,
        code_bits: Z_INITIAL_BITS,
        group: [0; Z_MAX_BITS],
        group_bits: 0,
    };
    encode_input(&mut writer)?;
    checkpoint(cancel)?;
    writer.finish()?;
    Ok(())
}

fn uu_char(value: u8) -> u8 {
    if value == 0 { b'`' } else { value + 32 }
}

pub(crate) fn write_uue(out: impl Write, base: &Path, cancel: &AtomicBool) -> Result<()> {
    let mut out = BufWriter::new(out);
    walk_many(&[base.to_path_buf()], &[], cancel, |_, name, data, _| {
        let Some(input) = data else {
            bail!("UUE 只接受单个普通文件");
        };
        policy!(!name.contains('/'), "UUE 文件名不能包含目录");
        writeln!(out, "begin 644 {name}")?;

        let mut input = BufReader::new(input);
        let mut bytes = [0; 45];
        let mut line = [0; 62];
        loop {
            let mut count = 0;
            while count < bytes.len() {
                let read = input.read(&mut bytes[count..])?;
                if read == 0 {
                    break;
                }
                count += read;
            }
            if count == 0 {
                break;
            }
            line[0] = uu_char(count as u8);
            let mut pos = 1;
            for chunk in bytes[..count].chunks(3) {
                let a = chunk[0];
                let b = chunk.get(1).copied().unwrap_or(0);
                let c = chunk.get(2).copied().unwrap_or(0);
                line[pos..pos + 4].copy_from_slice(&[
                    uu_char(a >> 2),
                    uu_char(((a & 3) << 4) | (b >> 4)),
                    uu_char(((b & 15) << 2) | (c >> 6)),
                    uu_char(c & 63),
                ]);
                pos += 4;
            }
            line[pos] = b'\n';
            out.write_all(&line[..=pos])?;
        }
        out.write_all(b"`\nend\n")?;
        Ok(())
    })?;
    checkpoint(cancel)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lzw::ZReader, stream::uue};

    #[test]
    fn unix_compress_roundtrips_across_width_transitions_and_full_dictionary() -> Result<()> {
        let mut state = 0x5a40_18c3u32;
        let data: Vec<u8> = (0..160_000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        let mut compressed = Vec::new();
        write_z(&mut compressed, &AtomicBool::new(false), |out| {
            for bytes in data.chunks(81) {
                out.write_all(bytes)?;
            }
            Ok(())
        })?;
        let mut actual = Vec::new();
        ZReader::new(compressed.as_slice())?.read_to_end(&mut actual)?;
        assert_eq!(actual, data);
        Ok(())
    }

    #[test]
    fn uuencode_preserves_partial_line_and_filename() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("样本.bin");
        let bytes: Vec<u8> = (0..92).collect();
        std::fs::write(&source, &bytes)?;
        let mut encoded = Vec::new();
        write_uue(&mut encoded, &source, &AtomicBool::new(false))?;
        let header = uue::parse_header(&encoded).expect("encoded UUE header");
        assert_eq!(header.raw_name, "样本.bin".as_bytes());
        let mut actual = Vec::new();
        uue::UueReader::new(&encoded[header.body_offset..]).read_to_end(&mut actual)?;
        assert_eq!(actual, bytes);
        Ok(())
    }
}
