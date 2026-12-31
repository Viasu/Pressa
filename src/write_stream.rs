//! Streaming writers only receive a handle for a new temporary file.
use super::{
    Cancelled, Entry, Format, Status, TaskControl, checkpoint,
    index::{Index, MAX_FILE},
    safe,
    tar_links::{LinkKind, RawLink, TarLinks},
};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, GzBuilder, write::GzEncoder};
use std::{
    collections::{HashMap, hash_map::Entry as MapEntry},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

pub(crate) struct Input<'a> {
    file: File,
    left: u64,
    control: TaskControl<'a>,
}

impl<'a> Input<'a> {
    pub(crate) fn open(path: &Path, cancel: &'a AtomicBool) -> Result<Self> {
        Self::from_file(open_regular_file(path)?, cancel)
    }

    fn from_file(file: File, cancel: &'a AtomicBool) -> Result<Self> {
        let meta = file.metadata()?;
        policy!(
            meta.is_file() && meta.len() <= MAX_FILE,
            "只接受不超过 8 GiB 的普通文件"
        );
        Ok(Self {
            file,
            left: meta.len(),
            control: TaskControl {
                cancel,
                pause: None,
            },
        })
    }
}

impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.control.check().is_err() {
            return Err(io::Error::other(Cancelled));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            if self.file.read(&mut [0])? != 0 {
                return Err(io::Error::other("source grew while packing"));
            }
            return Ok(0);
        }
        let len = (self.left.min(buf.len() as u64)) as usize;
        let n = self.file.read(&mut buf[..len])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source shrank while packing",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[allow(dead_code)]
fn walk<'a>(
    base: &Path,
    cancel: &'a AtomicBool,
    add: impl FnMut(&walkdir::DirEntry, String, Option<Input<'a>>, u64) -> Result<()>,
) -> Result<()> {
    walk_many(&[base.to_path_buf()], &[], cancel, add)
}

pub(crate) fn walk_many<'a>(
    bases: &[PathBuf],
    exclude_patterns: &[String],
    cancel: &'a AtomicBool,
    mut add: impl FnMut(&walkdir::DirEntry, String, Option<Input<'a>>, u64) -> Result<()>,
) -> Result<()> {
    let mut index = Index::default();
    for base in bases {
        let parent = base.parent().context("cannot pack a filesystem root")?;
        let mut entries = walkdir::WalkDir::new(base).follow_links(false).into_iter();
        while let Some(item) = entries.next() {
            checkpoint(cancel)?;
            let item = item?;
            let name = item
                .path()
                .strip_prefix(parent)?
                .to_str()
                .context("non Unicode path")?
                .replace('\\', "/");
            if crate::pack_options::is_excluded(exclude_patterns, &name) {
                if item.file_type().is_dir() {
                    entries.skip_current_dir();
                }
                continue;
            }
            let dir = item.file_type().is_dir();
            policy!(dir || item.file_type().is_file(), "拒绝链接和特殊文件");
            let data = if dir {
                None
            } else {
                Some(Input::open(item.path(), cancel)?)
            };
            let size = data.as_ref().map_or(0, |r| r.left);
            index.push(Entry {
                raw_name: Box::default(),
                name: name.clone(),
                enc: "utf-8",
                size,
                dir,
                crc: 0,
                zip_method: None,
            })?;
            add(&item, name, data, size)?;
        }
    }
    index.check_parents()
}

#[allow(clippy::too_many_arguments)]
fn write_seven_config(
    out: &mut File,
    bases: &[PathBuf],
    threads: usize,
    level: u32,
    solid: bool,
    exclude_patterns: &[String],
    control: TaskControl<'_>,
    secret: Option<&[u8]>,
) -> Result<()> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader, encoder_options::Lzma2Options};
    let cancel = control.cancel;
    let mut writer = ArchiveWriter::new(out).context(Status::Io)?;
    let password = super::seven::password(secret)?;
    let lvl = level.clamp(0, 9);
    let lzma2 = if threads > 1 {
        Lzma2Options::from_level_mt(lvl, (threads as u32).clamp(1, 64), 0)
    } else {
        Lzma2Options::from_level(lvl)
    };
    if !password.is_empty() {
        use sevenz_rust2::encoder_options::AesEncoderOptions;
        writer.set_content_methods(vec![
            AesEncoderOptions::new(password.clone()).into(),
            lzma2.into(),
        ]);
        writer.set_encrypt_header(true);
    } else {
        writer.set_content_methods(vec![lzma2.into()]);
    }
    let mut entries = Vec::new();
    let mut inputs = Vec::new();
    let mut bytes = 0;
    const BLOCK_BYTES: u64 = 16 << 20;
    walk_many(bases, exclude_patterns, cancel, |_, name, data, size| {
        control.check()?;
        let mut data = data;
        if let Some(input) = &mut data {
            input.control = control;
        }
        let mut entry = if data.is_none() {
            ArchiveEntry::new_directory(&name)
        } else {
            ArchiveEntry::new_file(&name)
        };
        // Some readers use the DOS directory bit instead of the EmptyFile bitmap.
        entry.has_windows_attributes = true;
        entry.windows_attributes = if entry.is_directory { 0x10 } else { 0x20 };
        if size == 0 {
            writer
                .push_archive_entry(entry, None::<io::Empty>)
                .context(Status::Io)?;
        } else if !solid {
            writer
                .push_archive_entry(entry, Some(data.context("missing file")?))
                .context(Status::Io)?;
            control.check()?;
        } else {
            if !entries.is_empty() && (entries.len() == 32 || bytes + size > BLOCK_BYTES) {
                writer
                    .push_archive_entries(std::mem::take(&mut entries), std::mem::take(&mut inputs))
                    .context(Status::Io)?;
                bytes = 0;
                control.check()?;
            }
            entries.push(entry);
            inputs.push(SourceReader::new(data.context("missing file")?));
            bytes += size;
        }
        Ok(())
    })?;
    control.check()?;
    if !entries.is_empty() {
        writer
            .push_archive_entries(entries, inputs)
            .context(Status::Io)?;
    }
    control.check()?;
    // Check the finished header against the same reader policy before publication.
    let file = writer.finish()?;
    let length = file.metadata()?.len();
    std::io::Seek::rewind(file)?;
    let (archive, _) = super::seven::open(file, length, cancel, &password)?;
    if secret.is_some() {
        ensure!(
            archive
                .files
                .iter()
                .enumerate()
                .all(|(i, f)| f.size == 0 || archive.is_file_encrypted(i)),
            "7Z content encryption missing"
        );
        std::io::Seek::rewind(file)?;
        ensure!(
            matches!(
                sevenz_rust2::Archive::read(file, &sevenz_rust2::Password::empty()),
                Err(sevenz_rust2::Error::PasswordRequired)
            ),
            "7Z header encryption missing"
        );
    }
    Ok(())
}

pub(crate) fn write_tar_many(
    out: impl Write,
    bases: &[PathBuf],
    exclude_patterns: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    write_tar_entries(out, bases, exclude_patterns, cancel, true)
}

fn write_tar_entries(
    out: impl Write,
    bases: &[PathBuf],
    exclude_patterns: &[String],
    cancel: &AtomicBool,
    preserve_links: bool,
) -> Result<()> {
    let mut index = Index::default();
    let mut links = Vec::new();
    let mut first_links: HashMap<_, String> = HashMap::new();
    let mut tar = tar::Builder::new(out);
    let mut link_headers = Vec::new();
    for base in bases {
        let parent = base.parent().context("cannot pack a filesystem root")?;
        let mut entries = walkdir::WalkDir::new(base).follow_links(false).into_iter();
        while let Some(item) = entries.next() {
            checkpoint(cancel)?;
            let item = item?;
            let name = item
                .path()
                .strip_prefix(parent)?
                .to_str()
                .context("non Unicode path")?
                .replace('\\', "/");
            if crate::pack_options::is_excluded(exclude_patterns, &name) {
                if item.file_type().is_dir() {
                    entries.skip_current_dir();
                }
                continue;
            }
            let meta = fs::symlink_metadata(item.path())?;
            let mut data = None;
            let mut link = None;
            if meta.is_symlink() {
                policy!(preserve_links, "此 TAR 包装格式不支持符号链接");
                policy!(item.file_type().is_symlink(), "TAR 源路径已改变");
                let target = fs::read_link(item.path())?;
                let target = target.to_str().context("non Unicode TAR link")?;
                #[cfg(windows)]
                let target = target.replace('\\', "/");
                link = Some((LinkKind::Symbolic, target.to_string()));
            } else {
                super::safe_fs::ensure_no_reparse_point(item.path())?;
                policy!(meta.is_dir() || meta.is_file(), "TAR 拒绝特殊文件");
                if meta.is_file() {
                    let file = open_regular_file(item.path())?;
                    if preserve_links && let Some(id) = hard_link_id(&file)? {
                        match first_links.entry(id) {
                            MapEntry::Occupied(first) => {
                                link = Some((LinkKind::Hard, first.get().clone()))
                            }
                            MapEntry::Vacant(first) => {
                                first.insert(name.clone());
                            }
                        }
                    }
                    if link.is_none() {
                        data = Some(Input::from_file(file, cancel)?);
                    }
                }
            }
            let i = index.items.len();
            let dir = meta.is_dir();
            let size = data.as_ref().map_or(0, |input| input.left);
            index.push(Entry {
                raw_name: Box::default(),
                name: name.clone(),
                enc: "utf-8",
                size,
                dir,
                crc: 0,
                zip_method: None,
            })?;
            let mut header = tar::Header::new_gnu();
            header.set_mode(if dir { 0o755 } else { 0o644 });
            header.set_size(size);
            header.set_mtime(
                meta.modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );
            if let Some((kind, target)) = link {
                header.set_entry_type(match kind {
                    LinkKind::Symbolic => tar::EntryType::Symlink,
                    LinkKind::Hard => tar::EntryType::Link,
                });
                links.push((
                    i,
                    RawLink {
                        kind,
                        target: target.as_bytes().to_vec(),
                        utf8: true,
                    },
                    target,
                ));
                link_headers.push((i, header));
            } else if let Some(input) = data {
                header.set_entry_type(tar::EntryType::Regular);
                tar.append_data(&mut header, &name, input)?;
            } else {
                header.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut header, format!("{name}/"), io::empty())?;
            }
        }
    }
    index.check_parents()?;
    let links = TarLinks::plan(&index.items, links)?;
    for (i, mut header) in link_headers {
        checkpoint(cancel)?;
        let name = &index.items[i].name;
        let (_, target) = links
            .tar_target(i, name)
            .context("missing planned TAR link")?;
        tar.append_link(&mut header, name, target)?;
    }
    tar.finish()?;
    Ok(())
}

#[cfg(windows)]
fn open_regular_file(path: &Path) -> Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    policy!(
        meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "归档源文件必须是普通文件"
    );
    Ok(file)
}

#[cfg(unix)]
fn open_regular_file(path: &Path) -> Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    policy!(file.metadata()?.is_file(), "归档源文件必须是普通文件");
    Ok(file)
}

#[cfg(windows)]
fn hard_link_id(file: &File) -> Result<Option<(u32, u32, u32)>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(
        (info.nNumberOfLinks > 1 && (info.nFileIndexHigh != 0 || info.nFileIndexLow != 0))
            .then_some((
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            )),
    )
}

#[cfg(unix)]
fn hard_link_id(file: &File) -> Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.nlink() > 1).then_some((meta.dev(), meta.ino())))
}

#[allow(clippy::too_many_arguments)]
pub fn write_with_config(
    out: &mut File,
    staging_dir: &Path,
    bases: &[PathBuf],
    format: Format,
    threads: usize,
    level: Option<u32>,
    solid: bool,
    exclude_patterns: &[String],
    control: TaskControl<'_>,
    secret: Option<&[u8]>,
) -> Result<()> {
    let cancel = control.cancel;
    let gz_comp = match level {
        Some(l) => Compression::new(l.min(9)),
        None => Compression::default(),
    };
    let xz_preset = level.unwrap_or(3).min(9);
    let zstd_lvl = level.map(|l| (l as i32).clamp(1, 19)).unwrap_or(3);
    match format {
        Format::SevenZip => write_seven_config(
            out,
            bases,
            threads,
            level.unwrap_or(6),
            solid,
            exclude_patterns,
            control,
            secret,
        )?,
        Format::Tar => write_tar_many(out, bases, exclude_patterns, cancel)?,
        Format::TarGz => {
            let mut writer = GzEncoder::new(out, gz_comp);
            write_tar_many(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::TarXz => {
            let mut writer =
                lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(xz_preset))?;
            write_tar_many(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::TarLz => {
            let mut writer =
                lzma_rust2::LzipWriter::new(out, lzma_rust2::LzipOptions::with_preset(xz_preset));
            write_tar_many(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::TarZstd => {
            let mut writer = zstd::stream::write::Encoder::new(out, zstd_lvl)?;
            writer.include_checksum(true)?;
            write_tar_many(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::TarPze | Format::TarGzPze => {
            let secret = secret
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("此加密容器需要口令").context(Status::Password))?;
            let kind = if format == Format::TarGzPze { 2 } else { 1 };
            let mut enc = super::container::EncryptWriter::new(
                &mut *out,
                super::container::PZE_MAGIC,
                kind,
                secret,
                cancel,
            )?;
            if format == Format::TarGzPze {
                let mut gz = GzEncoder::new(&mut enc, gz_comp);
                write_tar_many(&mut gz, bases, exclude_patterns, cancel)?;
                gz.finish()?;
            } else {
                write_tar_many(&mut enc, bases, exclude_patterns, cancel)?;
            }
            enc.finish()?;
            let length = out.metadata()?.len();
            std::io::Seek::rewind(out)?;
            let _ = super::container::open_pze(out, length, cancel, Some(secret))?;
        }
        Format::Gzip => {
            ensure!(bases.len() == 1 && bases[0].is_file(), "GZ 只接受单个文件");
            let base = &bases[0];
            let name = base
                .file_name()
                .and_then(|n| n.to_str())
                .context("non Unicode name")?;
            safe(name)?;
            let mut reader = Input::open(base, cancel)?;
            let mut writer = GzBuilder::new()
                .filename(name.as_bytes())
                .write(out, gz_comp);
            io::copy(&mut reader, &mut writer)?;
            writer.finish()?;
        }
        Format::Xz => {
            ensure!(bases.len() == 1 && bases[0].is_file(), "XZ 只接受单个文件");
            let base = &bases[0];
            let name = base
                .file_name()
                .and_then(|n| n.to_str())
                .context("non Unicode name")?;
            safe(name)?;
            let mut reader = Input::open(base, cancel)?;
            let mut writer =
                lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(xz_preset))?;
            io::copy(&mut reader, &mut writer)?;
            writer.finish()?;
        }
        Format::Lz => {
            ensure!(
                bases.len() == 1 && bases[0].is_file(),
                "LZIP 只接受单个文件"
            );
            let base = &bases[0];
            let name = base
                .file_name()
                .and_then(|n| n.to_str())
                .context("non Unicode name")?;
            safe(name)?;
            let mut reader = Input::open(base, cancel)?;
            let mut writer =
                lzma_rust2::LzipWriter::new(out, lzma_rust2::LzipOptions::with_preset(xz_preset));
            io::copy(&mut reader, &mut writer)?;
            writer.finish()?;
        }
        Format::Zstd => {
            ensure!(
                bases.len() == 1 && bases[0].is_file(),
                "ZSTD 只接受单个文件"
            );
            let base = &bases[0];
            let name = base
                .file_name()
                .and_then(|n| n.to_str())
                .context("non Unicode name")?;
            safe(name)?;
            let mut reader = Input::open(base, cancel)?;
            let mut writer = zstd::stream::write::Encoder::new(out, zstd_lvl)?;
            writer.include_checksum(true)?;
            io::copy(&mut reader, &mut writer)?;
            writer.finish()?;
        }
        Format::Cpio => super::legacy_write::write_cpio(out, bases, exclude_patterns, cancel)?,
        Format::CpioGz => {
            let mut writer = GzEncoder::new(out, gz_comp);
            super::legacy_write::write_cpio(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::CpioXz => {
            let mut writer =
                lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(xz_preset))?;
            super::legacy_write::write_cpio(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::CpioLz => {
            let mut writer =
                lzma_rust2::LzipWriter::new(out, lzma_rust2::LzipOptions::with_preset(xz_preset));
            super::legacy_write::write_cpio(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::CpioZstd => {
            let mut writer = zstd::stream::write::Encoder::new(out, zstd_lvl)?;
            writer.include_checksum(true)?;
            super::legacy_write::write_cpio(&mut writer, bases, exclude_patterns, cancel)?;
            writer.finish()?;
        }
        Format::TarZ => super::legacy_write::write_z(out, cancel, |writer| {
            write_tar_many(writer, bases, exclude_patterns, cancel)
        })?,
        Format::Z => {
            let mut input = open_raw_input(format, bases, cancel)?;
            super::legacy_write::write_z(out, cancel, |writer| {
                io::copy(&mut input, writer)?;
                Ok(())
            })?;
        }
        Format::Uue => {
            ensure!(bases.len() == 1, "UUE 只接受单个文件");
            super::legacy_write::write_uue(out, &bases[0], cancel)?;
        }
        Format::Deb => super::pkg_write::write_deb(out, bases, exclude_patterns, cancel)?,
        Format::Rpm => {
            super::pkg_write::write_rpm(out, staging_dir, bases, exclude_patterns, cancel)?
        }
        Format::Lha => {
            ensure!(bases.len() == 1, "LHA 只接受单个输入路径");
            super::lzh_write::write_lzh(out, &bases[0], cancel)?
        }
        #[cfg(windows)]
        Format::Iso => {
            ensure!(bases.len() == 1, "ISO 只接受单个输入路径");
            super::iso_write::write_iso_joliet(out, &bases[0], cancel)?
        }
        #[cfg(windows)]
        Format::Rar | Format::Rar4 => {
            super::rar_write::write_rar(
                out,
                bases,
                format == Format::Rar4,
                exclude_patterns,
                cancel,
            )?;
        }
        #[cfg(windows)]
        Format::Bz2 | Format::TarBz2 => {
            let mut writer = bzip2::write::BzEncoder::new(
                out,
                bzip2::Compression::new(level.unwrap_or(6).clamp(1, 9)),
            );
            if format == Format::TarBz2 {
                write_tar_entries(&mut writer, bases, exclude_patterns, cancel, false)?;
            } else {
                io::copy(&mut open_raw_input(format, bases, cancel)?, &mut writer)?;
            }
            writer.finish()?;
        }
        #[cfg(windows)]
        Format::Lz4 | Format::TarLz4 => {
            use lz4_flex::frame::{FrameEncoder, FrameInfo};
            let info = FrameInfo::new().content_checksum(true);
            let mut writer = FrameEncoder::with_frame_info(info, out);
            if format == Format::TarLz4 {
                write_tar_entries(&mut writer, bases, exclude_patterns, cancel, false)?;
            } else {
                io::copy(&mut open_raw_input(format, bases, cancel)?, &mut writer)?;
            }
            writer.finish()?;
        }
        #[cfg(windows)]
        Format::Cab => super::cab_write::write_cab(out, bases, exclude_patterns, cancel)?,
        Format::Zip | Format::Zipx | Format::Sfx => {
            unreachable!("ZIP/ZIPX/SFX use dedicated writers")
        }
        _ => anyhow::bail!(
            anyhow::anyhow!("{} 仅支持只读打开", format.capability().name).context(Status::Policy)
        ),
    }
    Ok(())
}

fn open_raw_input<'a>(
    format: Format,
    bases: &[PathBuf],
    cancel: &'a AtomicBool,
) -> Result<Input<'a>> {
    ensure!(
        bases.len() == 1 && bases[0].is_file(),
        "{} 只接受单个文件",
        format.capability().name
    );
    let name = bases[0]
        .file_name()
        .and_then(|n| n.to_str())
        .context("non Unicode name")?;
    safe(name)?;
    Input::open(&bases[0], cancel)
}
