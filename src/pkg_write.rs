//! Unsigned Debian and RPM packages containing a filesystem payload.

use crate::{
    Status, checkpoint, digest_hex,
    legacy_write::{write_newc_header, write_newc_padding},
    pkg::{AR_MAGIC, RPM_MAGIC},
    write_stream::{walk_many, write_tar_many},
};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::UNIX_EPOCH,
};

const VERSION: &str = "1.0";
const RELEASE: &str = "1";
const SUMMARY: &str = "Filesystem payload created by Pressa";

fn package_name(bases: &[PathBuf]) -> Result<String> {
    let base = bases.first().context("缺少包输入路径")?;
    let root = base
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut name = String::from("pinezip-");
    let mut needs_separator = false;
    for byte in root.bytes() {
        if byte.is_ascii_alphanumeric() {
            if needs_separator {
                name.push('-');
            }
            name.push(byte.to_ascii_lowercase() as char);
            needs_separator = false;
            if name.len() >= 50 {
                break;
            }
        } else {
            needs_separator = name.len() > "pinezip-".len();
        }
    }
    if name == "pinezip-" {
        name.push_str("payload");
    }
    Ok(name)
}

fn ar_header(out: &mut File, name: &str, size: u64) -> Result<()> {
    ensure!(name.is_ascii() && name.len() <= 15, "无效的 DEB 成员名");
    policy!(size < 10_000_000_000, "DEB 成员超过 ar 长度字段上限");
    writeln!(
        out,
        "{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`",
        0, 0, 0, "100644"
    )?;
    Ok(())
}

fn ar_padding(out: &mut File, size: u64) -> Result<()> {
    if !size.is_multiple_of(2) {
        out.write_all(b"\n")?;
    }
    Ok(())
}

pub(crate) fn write_deb(
    out: &mut File,
    bases: &[PathBuf],
    exclude: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    let name = package_name(bases)?;
    let control = format!(
        "Package: {name}\nVersion: {VERSION}-{RELEASE}\nArchitecture: all\nSection: misc\nPriority: optional\nMaintainer: Pressa <pinezip@localhost>\nDescription: {SUMMARY}\n"
    );
    let mut control_tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(control.len() as u64);
    header.set_entry_type(tar::EntryType::Regular);
    control_tar.append_data(&mut header, "control", control.as_bytes())?;
    let control_member = control_tar.into_inner()?.finish()?;

    out.write_all(AR_MAGIC)?;
    ar_header(out, "debian-binary", 4)?;
    out.write_all(b"2.0\n")?;
    ar_header(out, "control.tar.gz", control_member.len() as u64)?;
    out.write_all(&control_member)?;
    ar_padding(out, control_member.len() as u64)?;

    let header_start = out.stream_position()?;
    ar_header(out, "data.tar.gz", 0)?;
    let data_start = out.stream_position()?;
    let mut encoder = GzEncoder::new(&mut *out, Compression::default());
    write_tar_many(&mut encoder, bases, exclude, cancel)?;
    encoder.finish()?;
    checkpoint(cancel)?;
    let data_end = out.stream_position()?;
    let data_len = data_end - data_start;
    out.seek(SeekFrom::Start(header_start))?;
    ar_header(out, "data.tar.gz", data_len)?;
    out.seek(SeekFrom::Start(data_end))?;
    ar_padding(out, data_len)
}

struct DigestWriter<W> {
    inner: W,
    digest: Sha256,
    len: u64,
}

impl<W> DigestWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
            len: 0,
        }
    }
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.digest.update(&bytes[..count]);
        self.len += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct RpmFile {
    name: String,
    size: u32,
    mode: u16,
    mtime: u32,
    inode: u32,
    digest: String,
}

enum RpmValue<'a> {
    U16(Vec<u16>),
    U32(Vec<u32>),
    U64(u64),
    String(&'a str),
    Strings(Vec<&'a str>),
    Localized(&'a str),
}

fn rpm_index(bytes: &mut Vec<u8>, tag: u32, kind: u32, offset: i32, count: u32) {
    bytes.extend_from_slice(&tag.to_be_bytes());
    bytes.extend_from_slice(&kind.to_be_bytes());
    bytes.extend_from_slice(&offset.to_be_bytes());
    bytes.extend_from_slice(&count.to_be_bytes());
}

fn rpm_header(region: u32, mut values: Vec<(u32, RpmValue<'_>)>) -> Result<Vec<u8>> {
    const REGION_TYPE: u32 = 7;
    const INDEX_SIZE: usize = 16;
    const MAX_DATA_LEN: usize = 16 << 20; // Match the reader's header limit.
    let count = values.len() + 1;
    let mut index = Vec::new();
    let mut data = Vec::new();
    values.sort_unstable_by_key(|(tag, _)| *tag);
    for (tag, value) in values {
        let align = match &value {
            RpmValue::U16(_) => 2,
            RpmValue::U32(_) => 4,
            RpmValue::U64(_) => 8,
            _ => 1,
        };
        data.resize(data.len().next_multiple_of(align), 0);
        let offset = i32::try_from(data.len())?;
        let (kind, items) = match value {
            RpmValue::U16(numbers) => {
                data.extend(numbers.iter().flat_map(|number| number.to_be_bytes()));
                (3, numbers.len())
            }
            RpmValue::U32(numbers) => {
                data.extend(numbers.iter().flat_map(|number| number.to_be_bytes()));
                (4, numbers.len())
            }
            RpmValue::U64(number) => {
                data.extend_from_slice(&number.to_be_bytes());
                (5, 1)
            }
            RpmValue::String(string) | RpmValue::Localized(string) => {
                data.extend_from_slice(string.as_bytes());
                data.push(0);
                (
                    if matches!(value, RpmValue::Localized(_)) {
                        9
                    } else {
                        6
                    },
                    1,
                )
            }
            RpmValue::Strings(strings) => {
                for string in &strings {
                    data.extend_from_slice(string.as_bytes());
                    data.push(0);
                }
                (8, strings.len())
            }
        };
        rpm_index(&mut index, tag, kind, offset, u32::try_from(items)?);
        policy!(
            data.len() <= MAX_DATA_LEN - INDEX_SIZE,
            "RPM 包头超过 16 MiB"
        );
    }
    let trailer_offset = i32::try_from(data.len())?;
    let region_len = i32::try_from(index.len() + INDEX_SIZE)?;
    rpm_index(
        &mut data,
        region,
        REGION_TYPE,
        -region_len,
        INDEX_SIZE as u32,
    );
    let mut header = Vec::new();
    header.extend_from_slice(b"\x8e\xad\xe8\x01\0\0\0\0");
    header.extend_from_slice(&u32::try_from(count)?.to_be_bytes());
    header.extend_from_slice(&u32::try_from(data.len())?.to_be_bytes());
    rpm_index(
        &mut header,
        region,
        REGION_TYPE,
        trailer_offset,
        INDEX_SIZE as u32,
    );
    header.extend_from_slice(&index);
    header.extend_from_slice(&data);
    Ok(header)
}

fn rpm_main_header(
    name: &str,
    files: &[RpmFile],
    payload_digest: &str,
    cpio_digest: &str,
) -> Result<Vec<u8>> {
    use RpmValue::{Localized, String, Strings, U16, U32, U64};
    let evr = format!("{VERSION}-{RELEASE}");
    let installed_size: u64 = files.iter().map(|file| u64::from(file.size)).sum();
    let mut tags = vec![
        (100, Strings(vec!["C"])),             // HEADERI18NTABLE
        (1000, String(name)),                  // NAME
        (1001, String(VERSION)),               // VERSION
        (1002, String(RELEASE)),               // RELEASE
        (1004, Localized(SUMMARY)),            // SUMMARY
        (1005, Localized(SUMMARY)),            // DESCRIPTION
        (1006, U32(vec![0])),                  // BUILDTIME
        (1014, String("Unspecified")),         // LICENSE
        (1016, Localized("Unspecified")),      // GROUP
        (1021, String("linux")),               // OS
        (1022, String("noarch")),              // ARCH
        (1044, String("(none)")),              // SOURCERPM: binary package
        (1047, Strings(vec![name])),           // PROVIDENAME
        (1112, U32(vec![8])),                  // PROVIDEFLAGS (RPMSENSE_EQUAL)
        (1113, Strings(vec![&evr])),           // PROVIDEVERSION
        (1124, String("cpio")),                // PAYLOADFORMAT
        (1125, String("gzip")),                // PAYLOADCOMPRESSOR
        (1126, String("6")),                   // PAYLOADFLAGS
        (5062, String("utf-8")),               // ENCODING
        (5092, Strings(vec![payload_digest])), // PAYLOADSHA256
        (5093, U32(vec![8])),                  // PAYLOADSHA256ALGO
        (5097, Strings(vec![cpio_digest])),    // PAYLOADSHA256ALT
    ];
    tags.push(match u32::try_from(installed_size) {
        Ok(size) => (1009, U32(vec![size])),   // SIZE
        Err(_) => (5009, U64(installed_size)), // LONGSIZE
    });
    if !files.is_empty() {
        const REQUIRE_RPMLIB: u32 = (1 << 24) | (1 << 3) | (1 << 1);
        tags.extend([
            (1048, U32(vec![REQUIRE_RPMLIB; 3])), // REQUIREFLAGS
            (
                1049,
                Strings(vec![
                    "rpmlib(CompressedFileNames)",
                    "rpmlib(FileDigests)",
                    "rpmlib(PayloadFilesHavePrefix)",
                ]),
            ), // REQUIRENAME
            (1050, Strings(vec!["3.0.4-1", "4.6.0-1", "4.0-1"])), // REQUIREVERSION
        ]);
        let mut directories = Vec::new();
        let mut directory_index = HashMap::new();
        let mut names = Vec::new();
        let mut indexes = Vec::new();
        for file in files {
            let split = file.name.rfind('/').context("RPM 路径缺少目录")? + 1;
            let (directory, basename) = file.name.split_at(split);
            let index = *directory_index.entry(directory).or_insert_with(|| {
                let index = directories.len() as u32;
                directories.push(directory);
                index
            });
            names.push(basename);
            indexes.push(index);
        }
        let count = files.len();
        tags.extend([
            (1028, U32(files.iter().map(|file| file.size).collect())), // FILESIZES
            (1030, U16(files.iter().map(|file| file.mode).collect())), // FILEMODES
            (1033, U16(vec![0; count])),                               // FILERDEVS
            (1034, U32(files.iter().map(|file| file.mtime).collect())), // FILEMTIMES
            (
                1035,
                Strings(files.iter().map(|file| file.digest.as_str()).collect()),
            ),
            (1036, Strings(vec![""; count])),     // FILELINKTOS
            (1037, U32(vec![0; count])),          // FILEFLAGS
            (1039, Strings(vec!["root"; count])), // FILEUSERNAME
            (1040, Strings(vec!["root"; count])), // FILEGROUPNAME
            (1045, U32(vec![u32::MAX; count])),   // FILEVERIFYFLAGS
            (1095, U32(vec![1; count])),          // FILEDEVICES
            (1096, U32(files.iter().map(|file| file.inode).collect())), // FILEINODES
            (1097, Strings(vec![""; count])),     // FILELANGS
            (1116, U32(indexes)),                 // DIRINDEXES
            (1117, Strings(names)),               // BASENAMES
            (1118, Strings(directories)),         // DIRNAMES
            (5011, U32(vec![8])),                 // FILEDIGESTALGO (SHA-256)
        ]);
    }
    rpm_header(63, tags)
}

pub(crate) fn write_rpm(
    out: &mut File,
    staging_dir: &Path,
    bases: &[PathBuf],
    exclude: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    let name = package_name(bases)?;
    let payload_file = tempfile::tempfile_in(staging_dir)?;
    let gzip = GzEncoder::new(DigestWriter::new(payload_file), Compression::default());
    let mut cpio = DigestWriter::new(gzip);
    let mut files = Vec::new();
    walk_many(bases, exclude, cancel, |item, path, input, size| {
        // rpm's cpio reader caps the NUL-terminated ./-prefixed name at 4096 bytes.
        policy!(path.len() + 3 <= 4096, "RPM 载荷文件名过长");
        let size = u32::try_from(size).context("RPM 的 newc 载荷仅支持小于 4 GiB 的单个文件")?;
        let inode = u32::try_from(files.len() + 1)?;
        let mtime = item
            .metadata()?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mtime = u32::try_from(mtime).unwrap_or(u32::MAX);
        let mode = if input.is_some() { 0o100644 } else { 0o040755 };
        write_newc_header(&mut cpio, &format!("./{path}"), inode, mode, mtime, size)?;
        let digest = if let Some(mut input) = input {
            let mut writer = DigestWriter::new(&mut cpio);
            io::copy(&mut input, &mut writer)?;
            digest_hex(writer.digest.finalize())
        } else {
            String::new()
        };
        write_newc_padding(&mut cpio, size)?;
        files.push(RpmFile {
            name: format!("/{path}"),
            size,
            mode: mode as u16,
            mtime,
            inode,
            digest,
        });
        Ok(())
    })?;
    ensure!(!files.is_empty(), "RPM 至少需要一个载荷条目");
    write_newc_header(&mut cpio, "TRAILER!!!", 0, 0, 0, 0)?;
    let cpio_len = cpio.len;
    let cpio_digest = digest_hex(cpio.digest.finalize());
    let payload = cpio.inner.finish()?;
    let payload_len = payload.len;
    let payload_digest = digest_hex(payload.digest.finalize());
    files.sort_unstable_by(|left, right| left.name.cmp(&right.name));

    let header = rpm_main_header(&name, &files, &payload_digest, &cpio_digest)?;
    let header_digest = digest_hex(Sha256::digest(&header));
    let size = payload_len + header.len() as u64;
    let signature = rpm_header(
        62,
        vec![
            (272, RpmValue::String(&header_digest)), // SHA256HEADER
            match u32::try_from(size) {
                Ok(size) => (1000, RpmValue::U32(vec![size])), // SIGSIZE
                Err(_) => (270, RpmValue::U64(size)),          // LONGSIGSIZE
            },
            match u32::try_from(cpio_len) {
                Ok(size) => (1007, RpmValue::U32(vec![size])), // PAYLOADSIZE
                Err(_) => (271, RpmValue::U64(cpio_len)),      // LONGARCHIVESIZE
            },
        ],
    )?;

    let mut lead = [0; 96];
    lead[..4].copy_from_slice(RPM_MAGIC);
    lead[4] = 3; // RPM v4 uses lead version 3.0.
    let label = format!("{name}-{VERSION}-{RELEASE}");
    lead[10..10 + label.len()].copy_from_slice(label.as_bytes());
    lead[78] = 0;
    lead[79] = 5; // RPMSIGTYPE_HEADERSIG
    out.write_all(&lead)?;
    out.write_all(&signature)?;
    out.write_all(&[0; 8][..(8 - signature.len() % 8) % 8])?;
    out.write_all(&header)?;
    let mut payload_file = payload.inner;
    payload_file.rewind()?;
    let mut block = [0; 64 << 10];
    loop {
        checkpoint(cancel)?;
        let count = payload_file.read(&mut block)?;
        if count == 0 {
            break;
        }
        out.write_all(&block[..count])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Archive, Format};
    use std::{fs, slice};

    #[test]
    fn packages_roundtrip_payload_and_exclude_members() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("demo");
        fs::create_dir(&source)?;
        fs::write(source.join("中文.txt"), b"Linux package payload")?;
        fs::write(source.join("excluded.txt"), b"only at source")?;
        let bases = slice::from_ref(&source);
        let exclude = ["excluded.txt".to_string()];
        let cancel = AtomicBool::new(false);
        for (extension, format) in [("deb", Format::Deb), ("rpm", Format::Rpm)] {
            let path = temp.path().join(format!("out.{extension}"));
            let mut out = File::create_new(&path)?;
            match format {
                Format::Deb => write_deb(&mut out, bases, &exclude, &cancel)?,
                Format::Rpm => write_rpm(&mut out, temp.path(), bases, &exclude, &cancel)?,
                _ => unreachable!(),
            }
            drop(out);
            let mut archive = Archive::open(&path, "auto")?;
            assert_eq!(archive.format(), format);
            assert_eq!(archive.items().len(), 2);
            let file = archive
                .items()
                .iter()
                .position(|entry| entry.name == "demo/中文.txt")
                .context("missing payload file")?;
            assert_eq!(archive.preview(file)?, b"Linux package payload");
        }
        Ok(())
    }
}
