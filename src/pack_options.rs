//! Configurable archive packing options, truthful format capabilities, and config-driven packing.
use crate::{
    Format, Progress, Status, ZipNameEncoding, checkpoint, progress, safe, write_stream, zip_mbcs,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompressionPreset {
    Store,
    Fast,
    #[default]
    Balanced,
    High,
}

impl CompressionPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Store => "不压缩",
            Self::Fast => "极速",
            Self::Balanced => "平衡",
            Self::High => "高压缩",
        }
    }

    pub fn zip_level(self) -> i64 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::High => 9,
        }
    }

    pub fn lzma_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::High => 9,
        }
    }

    pub fn zstd_level(self) -> i32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Balanced => 3,
            Self::High => 19,
        }
    }

    pub fn gzip_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::High => 9,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WriteCapabilities {
    pub format: Format,
    pub single_file_only: bool,
    pub single_path_only: bool,
    pub supports_exclude_patterns: bool,
    pub supports_level: bool,
    pub supports_store: bool,
    pub supports_threads: bool,
    pub max_threads: usize,
    pub supports_solid: bool,
    pub supports_comment: bool,
    pub supports_encryption: bool,
    pub requires_password: bool,
    pub encrypts_filenames: bool,
    pub supports_mbcs: bool,
    pub supports_split: bool,
    pub method_label: &'static str,
    pub dict_note: &'static str,
}

impl Format {
    pub fn write_capabilities(self) -> WriteCapabilities {
        let base = WriteCapabilities {
            format: self,
            single_file_only: self.capability().single_file,
            single_path_only: false,
            supports_exclude_patterns: !self.capability().single_file,
            supports_level: false,
            supports_store: false,
            supports_threads: false,
            max_threads: 1,
            supports_solid: false,
            supports_comment: false,
            supports_encryption: false,
            requires_password: false,
            encrypts_filenames: false,
            supports_mbcs: false,
            supports_split: false,
            method_label: "只读",
            dict_note: "不支持写入",
        };
        match self {
            Self::Zip => WriteCapabilities {
                supports_level: true,
                supports_store: true,
                supports_threads: true,
                max_threads: 64,
                supports_comment: true,
                supports_encryption: true,
                supports_mbcs: true,
                supports_split: true,
                method_label: "Store / Deflate",
                dict_note: "32 KiB 滑动窗口",
                ..base
            },
            Self::SevenZip => WriteCapabilities {
                supports_level: true,
                supports_threads: true,
                max_threads: 64,
                supports_solid: true,
                supports_encryption: true,
                encrypts_filenames: true,
                supports_split: true,
                method_label: "LZMA2",
                dict_note: "按等级自动选择字典",
                ..base
            },
            Self::TarGz => WriteCapabilities {
                supports_level: true,
                supports_store: true,
                supports_solid: true,
                supports_split: true,
                method_label: "TAR + Gzip",
                dict_note: "32 KiB 滑动窗口",
                ..base
            },
            Self::Gzip => WriteCapabilities {
                single_file_only: true,
                supports_level: true,
                supports_store: true,
                supports_split: true,
                method_label: "Gzip",
                dict_note: "32 KiB 滑动窗口",
                ..base
            },
            Self::TarZstd => WriteCapabilities {
                supports_level: true,
                supports_solid: true,
                supports_split: true,
                method_label: "TAR + Zstd",
                dict_note: "Zstd 1–19 级",
                ..base
            },
            Self::Zstd => WriteCapabilities {
                single_file_only: true,
                supports_level: true,
                supports_split: true,
                method_label: "Zstd",
                dict_note: "Zstd 1–19 级",
                ..base
            },
            Self::TarXz => WriteCapabilities {
                supports_level: true,
                supports_solid: true,
                supports_split: true,
                method_label: "TAR + XZ (LZMA2)",
                dict_note: "LZMA 预设 0–9",
                ..base
            },
            Self::Xz => WriteCapabilities {
                single_file_only: true,
                supports_level: true,
                supports_split: true,
                method_label: "XZ (LZMA2)",
                dict_note: "LZMA 预设 0–9",
                ..base
            },
            Self::TarLz => WriteCapabilities {
                supports_level: true,
                supports_solid: true,
                supports_split: true,
                method_label: "TAR + LZIP (LZMA)",
                dict_note: "LZMA 预设 0–9",
                ..base
            },
            Self::Lz => WriteCapabilities {
                single_file_only: true,
                supports_level: true,
                supports_split: true,
                method_label: "LZIP (LZMA)",
                dict_note: "LZMA 预设 0–9",
                ..base
            },
            Self::Tar => WriteCapabilities {
                supports_store: true,
                supports_split: true,
                method_label: "Store (TAR)",
                dict_note: "仅归档不压缩",
                ..base
            },
            Self::TarPze => WriteCapabilities {
                supports_store: true,
                supports_encryption: true,
                requires_password: true,
                encrypts_filenames: true,
                supports_split: true,
                method_label: "TAR + PZE (AES)",
                dict_note: "容器整体加密",
                ..base
            },
            Self::TarGzPze => WriteCapabilities {
                supports_level: true,
                supports_store: true,
                supports_solid: true,
                supports_encryption: true,
                requires_password: true,
                encrypts_filenames: true,
                supports_split: true,
                method_label: "TAR + Gzip + PZE (AES)",
                dict_note: "先压缩后整体加密",
                ..base
            },
            Self::Zipx => WriteCapabilities {
                single_path_only: true,
                supports_exclude_patterns: false,
                supports_threads: true,
                max_threads: 64,
                supports_comment: true,
                supports_split: true,
                method_label: "XZ (Method 95)",
                dict_note: "固定预设",
                ..base
            },
            Self::Sfx => WriteCapabilities {
                single_path_only: true,
                supports_exclude_patterns: false,
                supports_threads: true,
                max_threads: 64,
                supports_comment: true,
                supports_encryption: true,
                method_label: "SFX + Deflate",
                dict_note: "内嵌自解压模板",
                ..base
            },
            Self::Lha => WriteCapabilities {
                single_path_only: true,
                supports_exclude_patterns: false,
                supports_split: true,
                method_label: "-lh7- (LZSS + Huffman)",
                dict_note: "64 KiB 字典",
                ..base
            },
            #[cfg(windows)]
            Self::Iso => WriteCapabilities {
                single_path_only: true,
                supports_exclude_patterns: false,
                supports_store: true,
                method_label: "ISO 9660 + Joliet",
                dict_note: "仅镜像存储不压缩",
                ..base
            },
            #[cfg(windows)]
            Self::Rar | Self::Rar4 => WriteCapabilities {
                supports_store: true,
                method_label: "RAR Store",
                dict_note: "单卷存储",
                ..base
            },
            #[cfg(windows)]
            Self::Bz2 | Self::TarBz2 => WriteCapabilities {
                method_label: "Bzip2",
                dict_note: "固定等级 6",
                ..base
            },
            #[cfg(windows)]
            Self::Lz4 | Self::TarLz4 => WriteCapabilities {
                method_label: "LZ4 Frame",
                dict_note: "内容校验和",
                ..base
            },
            #[cfg(windows)]
            Self::Cab => WriteCapabilities {
                method_label: "MSZIP",
                dict_note: "单柜，无法保存空目录",
                ..base
            },
            Self::Deb => WriteCapabilities {
                method_label: "DEB 2.0",
                dict_note: "Gzip 载荷，自动生成包元数据",
                ..base
            },
            Self::Rpm => WriteCapabilities {
                method_label: "RPM v4",
                dict_note: "Gzip 载荷，自动生成包元数据",
                ..base
            },
            Self::Cpio | Self::CpioGz | Self::CpioXz | Self::CpioLz | Self::CpioZstd => {
                WriteCapabilities {
                    method_label: "CPIO newc",
                    dict_note: "仅普通文件与目录",
                    ..base
                }
            }
            Self::Z | Self::TarZ => WriteCapabilities {
                method_label: "Unix compress (LZW)",
                dict_note: "9–16 位变宽字典",
                ..base
            },
            Self::Uue => WriteCapabilities {
                method_label: "UUEncode",
                dict_note: "单文件文本编码",
                ..base
            },
            _ => base,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PackConfig {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub format: Format,
    pub preset: CompressionPreset,
    pub level_override: Option<u32>,
    pub threads: usize,
    pub solid: bool,
    pub comment: String,
    pub name_encoding: ZipNameEncoding,
    pub exclude_patterns: Vec<String>,
    pub split_bytes: Option<u64>,
    pub split_native: bool,
    pub overwrite_existing: bool,
}

impl PackConfig {
    pub fn effective_zip_level(&self) -> i64 {
        match self.level_override {
            Some(l) => i64::from(l.min(9)),
            None => self.preset.zip_level(),
        }
    }

    pub fn effective_lzma_level(&self) -> u32 {
        match self.level_override {
            Some(l) => l.clamp(0, 9),
            None => self.preset.lzma_level(),
        }
    }

    pub fn effective_gzip_level(&self) -> u32 {
        match self.level_override {
            Some(l) => l.min(9),
            None => self.preset.gzip_level(),
        }
    }

    pub fn effective_zstd_level(&self) -> i32 {
        match self.level_override {
            Some(l) => (l as i32).clamp(1, 19),
            None => self.preset.zstd_level().max(1),
        }
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn is_excluded(patterns: &[String], rel_path: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let normalized = rel_path.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    patterns.iter().any(|raw| {
        let pat = raw.trim().trim_start_matches("./");
        if pat.is_empty() {
            return false;
        }
        if glob_match(pat, &normalized) || glob_match(pat, base) {
            return true;
        }
        if pat.contains('/') {
            let sub = format!("*/{pat}");
            if glob_match(&sub, &normalized) {
                return true;
            }
        }
        false
    })
}

pub fn pack_with_config(
    config: &PackConfig,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
    mut progress: impl FnMut(Progress<'_>),
) -> Result<PathBuf> {
    checkpoint(cancel)?;
    ensure!(
        !config.inputs.is_empty(),
        anyhow::anyhow!("未指定输入路径").context(Status::Input)
    );
    let format = config.format;
    let caps = format.write_capabilities();
    ensure!(
        !format.read_only(),
        anyhow::anyhow!("只读格式不支持打包").context(Status::Input)
    );
    ensure!(
        caps.supports_exclude_patterns || config.exclude_patterns.is_empty(),
        anyhow::anyhow!("当前格式不支持排除规则").context(Status::Input)
    );
    let threads = config.threads.clamp(1, caps.max_threads.max(1));
    ensure!((1..=64).contains(&threads), "threads must be 1..64");

    if !caps.supports_mbcs {
        ensure!(
            config.name_encoding == ZipNameEncoding::Utf8,
            anyhow::anyhow!("--name-encoding 仅用于创建 ZIP").context(Status::Input)
        );
    }
    if !caps.supports_comment {
        ensure!(
            config.comment.is_empty(),
            anyhow::anyhow!("当前格式不支持注释").context(Status::Input)
        );
    }
    if let Some(secret) = password {
        ensure!(
            caps.supports_encryption && !secret.is_empty(),
            anyhow::anyhow!("当前格式不支持加密或口令为空").context(Status::Input)
        );
    } else if caps.requires_password {
        return Err(anyhow::anyhow!("此加密容器需要口令").context(Status::Password));
    }

    let mut bases = Vec::with_capacity(config.inputs.len());
    for input in &config.inputs {
        checkpoint(cancel)?;
        policy!(
            !input.symlink_metadata()?.is_symlink(),
            "拒绝链接源目录或文件"
        );
        bases.push(input.canonicalize()?);
    }

    if caps.single_file_only {
        ensure!(
            bases.len() == 1 && bases[0].is_file(),
            anyhow::anyhow!("单文件压缩格式仅接受一个普通文件").context(Status::Input)
        );
    }
    if caps.single_path_only {
        ensure!(
            bases.len() == 1,
            anyhow::anyhow!("当前格式只接受一个文件或文件夹").context(Status::Input)
        );
    }

    let parent = config
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    for base in &bases {
        policy!(!parent.starts_with(base), "输出路径不能位于源目录内");
    }
    if config.output.try_exists()? {
        policy!(
            config.overwrite_existing,
            "目标已存在：{}",
            config.output.display()
        );
        for base in &bases {
            policy!(
                !same_file::is_same_file(base, &config.output)?,
                "输出文件不能与输入路径指向同一文件"
            );
        }
    }

    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    let start = Instant::now();
    let mut meter = progress::Meter::new(start);

    match format {
        Format::Zip => {
            write_zip_configured(
                tmp.as_file_mut(),
                &parent,
                &bases,
                config,
                threads,
                cancel,
                password,
                &mut meter,
                &mut progress,
            )?;
        }
        Format::Zipx => {
            ensure!(bases.len() == 1, "ZIPX 当前仅支持单个输入路径");
            crate::zipx_write::write_zipx(
                tmp.as_file_mut(),
                &bases[0],
                threads,
                &config.comment,
                cancel,
            )?;
        }
        Format::Sfx => {
            ensure!(bases.len() == 1, "SFX 当前仅支持单个输入路径");
            crate::sfx::write_sfx(
                tmp.as_file_mut(),
                &bases[0],
                threads,
                &config.comment,
                cancel,
                password,
            )?;
        }
        Format::Lha => {
            ensure!(bases.len() == 1, "LHA 当前仅支持单个输入路径");
            crate::lzh_write::write_lzh(tmp.as_file_mut(), &bases[0], cancel)?;
        }
        #[cfg(windows)]
        Format::Iso => {
            ensure!(bases.len() == 1, "ISO 当前仅支持单个输入路径");
            crate::iso_write::write_iso_joliet(tmp.as_file_mut(), &bases[0], cancel)?;
        }
        _ => {
            let level = match format {
                Format::TarGz | Format::Gzip | Format::TarGzPze => {
                    Some(config.effective_gzip_level())
                }
                Format::TarZstd | Format::Zstd => Some(config.effective_zstd_level() as u32),
                Format::SevenZip | Format::TarXz | Format::Xz | Format::TarLz | Format::Lz => {
                    Some(config.effective_lzma_level())
                }
                _ => None,
            };
            write_stream::write_with_config(
                tmp.as_file_mut(),
                &parent,
                &bases,
                format,
                threads,
                level,
                config.solid,
                &config.exclude_patterns,
                crate::TaskControl {
                    cancel,
                    pause: None,
                },
                password,
            )?;
        }
    }

    checkpoint(cancel)?;
    tmp.as_file().sync_all()?;
    checkpoint(cancel)?;

    if let Some(split_bytes) = config.split_bytes.filter(|&b| b > 0) {
        let split_dir = config.output.with_file_name(format!(
            "{}.parts",
            config
                .output
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("archive")
        ));
        let ext = config
            .output
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin");
        let staged_dir = tempfile::tempdir_in(&parent)?;
        let staged_file = staged_dir.path().join(format!("archive.{ext}"));
        tmp.persist_noclobber(&staged_file)?;
        if config.split_native && matches!(format, Format::Zip | Format::SevenZip) {
            let set =
                crate::native_volumes::split_native(&staged_file, &split_dir, split_bytes, cancel)?;
            return Ok(set.parts.into_iter().next().unwrap_or(split_dir));
        }
        crate::volumes::split(&staged_file, &split_dir, split_bytes, cancel)?;
        return Ok(split_dir);
    }

    if config.overwrite_existing {
        tmp.persist(&config.output)?;
    } else {
        tmp.persist_noclobber(&config.output)?;
    }
    Ok(config.output.clone())
}

#[allow(clippy::too_many_arguments)]
fn write_zip_configured(
    out: &mut File,
    parent: &Path,
    bases: &[PathBuf],
    config: &PackConfig,
    threads: usize,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
    meter: &mut progress::Meter,
    progress: &mut impl FnMut(Progress<'_>),
) -> Result<()> {
    let zip_level = config.effective_zip_level();
    let method = if zip_level == 0 {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    let level_opt = if zip_level == 0 {
        None
    } else {
        Some(zip_level)
    };

    let mut total_bytes = 0u64;
    let mut planned: Vec<(walkdir::DirEntry, PathBuf)> = Vec::new();
    for base in bases {
        let source_parent = base.parent().context("root")?;
        for entry in walkdir::WalkDir::new(base).follow_links(false) {
            checkpoint(cancel)?;
            let entry = entry?;
            let rel = entry
                .path()
                .strip_prefix(source_parent)?
                .to_str()
                .context("non Unicode")?
                .replace('\\', "/");
            if is_excluded(&config.exclude_patterns, &rel) {
                continue;
            }
            safe(&rel)?;
            if entry.file_type().is_file() {
                total_bytes = total_bytes.saturating_add(entry.metadata()?.len());
            } else {
                policy!(entry.file_type().is_dir(), "special file");
            }
            planned.push((entry, source_parent.to_path_buf()));
        }
    }

    let mut w = ZipWriter::new(io::BufWriter::with_capacity(256 * 1024, out));
    w.set_comment(config.comment.as_str())?;
    let mut has_file = false;
    let mut done_bytes = 0u64;

    let write_one = |writer: &mut ZipWriter<io::BufWriter<&mut File>>,
                     entry: &walkdir::DirEntry,
                     source_parent: &Path,
                     idx: usize,
                     done: &mut u64,
                     meter: &mut progress::Meter,
                     progress: &mut dyn FnMut(Progress<'_>)|
     -> Result<bool> {
        let is_file = write_zip_entry_configured(
            writer,
            entry,
            source_parent,
            config.name_encoding,
            method,
            level_opt,
            cancel,
            password,
            |n, name| {
                *done = done.saturating_add(n as u64);
                if let Some(ev) = meter.update(Instant::now(), idx, name, *done, total_bytes) {
                    progress(ev);
                }
            },
        )?;
        Ok(is_file)
    };

    if threads == 1 || planned.len() <= 1 {
        for (idx, (entry, source_parent)) in planned.iter().enumerate() {
            has_file |= write_one(
                &mut w,
                entry,
                source_parent,
                idx,
                &mut done_bytes,
                meter,
                progress,
            )?;
        }
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()?;
        let window = threads * 2;
        let spool_limit = (64 * 1024 * 1024 / window).clamp(512 * 1024, 8 * 1024 * 1024);
        let name_encoding = config.name_encoding;
        let mut iter = planned.into_iter().enumerate();
        pool.in_place_scope(|scope| -> Result<()> {
            let mut pending = std::collections::VecDeque::with_capacity(window);
            let mut exhausted = false;
            loop {
                checkpoint(cancel)?;
                while pending.len() < window && !exhausted {
                    let Some((idx, (entry, source_parent))) = iter.next() else {
                        exhausted = true;
                        break;
                    };
                    let size = if entry.file_type().is_file() {
                        entry.metadata().map_or(0, |m| m.len())
                    } else {
                        0
                    };
                    let rel_name = entry
                        .path()
                        .strip_prefix(&source_parent)
                        .ok()
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .replace('\\', "/");
                    has_file |= entry.file_type().is_file();
                    let (tx, rx) = std::sync::mpsc::channel();
                    pending.push_back((idx, size, rel_name, rx));
                    scope.spawn(move |_| {
                        let result = (|| -> Result<_> {
                            let mut part =
                                ZipWriter::new(tempfile::spooled_tempfile_in(spool_limit, parent));
                            write_zip_entry_configured(
                                &mut part,
                                &entry,
                                &source_parent,
                                name_encoding,
                                method,
                                level_opt,
                                cancel,
                                password,
                                |_, _| {},
                            )?;
                            Ok(part.finish_into_readable()?)
                        })();
                        let _ = tx.send(result);
                    });
                }
                let Some((idx, size, rel_name, rx)) = pending.pop_front() else {
                    break;
                };
                let part = rx.recv().context("ZIP worker disconnected")??;
                checkpoint(cancel)?;
                w.merge_archive(part)?;
                done_bytes = done_bytes.saturating_add(size);
                if let Some(ev) =
                    meter.update(Instant::now(), idx, &rel_name, done_bytes, total_bytes)
                {
                    progress(ev);
                }
            }
            Ok(())
        })?;
    }

    ensure!(password.is_none() || has_file, "no files to encrypt");
    let file = w.finish()?.into_inner().map_err(|err| err.into_error())?;
    if config.name_encoding != ZipNameEncoding::Utf8 {
        zip_mbcs::clear_utf8_flags_in_zip(file)?;
    }
    if let Some(ev) = meter.update(Instant::now(), 0, "", total_bytes, total_bytes) {
        progress(ev);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_zip_entry_configured(
    writer: &mut ZipWriter<impl Write + io::Seek>,
    entry: &walkdir::DirEntry,
    source_parent: &Path,
    name_encoding: ZipNameEncoding,
    method: CompressionMethod,
    level: Option<i64>,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
    mut on_bytes: impl FnMut(usize, &str),
) -> Result<bool> {
    checkpoint(cancel)?;
    let name = entry
        .path()
        .strip_prefix(source_parent)?
        .to_str()
        .context("non Unicode")?
        .replace('\\', "/");
    safe(&name)?;
    let options = SimpleFileOptions::default();
    if entry.file_type().is_dir() {
        if name_encoding == ZipNameEncoding::Utf8 {
            writer.add_directory(format!("{name}/"), options)?;
        } else {
            let mut raw_dir = zip_mbcs::encode_zip_name(&name, name_encoding)?;
            raw_dir.push(b'/');
            writer.start_file_with_options(
                options
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755)
                    .name(&raw_dir),
            )?;
        }
        return Ok(false);
    }
    policy!(entry.file_type().is_file(), "special file");
    let mut input = File::open(entry.path())?;
    let mut options = options.compression_method(method).compression_level(level);
    if let Some(secret) = password {
        options = options.with_aes_encryption_bytes(zip::AesMode::Aes256, secret);
    }
    options = options.large_file(input.metadata()?.len() >= 0xffff_ffff);
    if name_encoding == ZipNameEncoding::Utf8 {
        writer.start_file(&name, options)?;
    } else {
        let raw_file = zip_mbcs::encode_zip_name(&name, name_encoding)?;
        writer.start_file_with_options(options.name(&raw_file))?;
    }
    let mut buf = [0u8; 64 << 10];
    loop {
        checkpoint(cancel)?;
        let count = input.read(&mut buf)?;
        if count == 0 {
            return Ok(true);
        }
        writer.write_all(&buf[..count])?;
        on_bytes(count, &name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn presets_and_capabilities() {
        assert_eq!(CompressionPreset::Store.label(), "不压缩");
        assert_eq!(CompressionPreset::Balanced.zip_level(), 6);
        assert_eq!(CompressionPreset::High.zstd_level(), 19);
        let zip_caps = Format::Zip.write_capabilities();
        assert!(zip_caps.supports_level && zip_caps.supports_store && zip_caps.supports_comment);
        assert!(!zip_caps.supports_solid && !zip_caps.encrypts_filenames);
        let sz_caps = Format::SevenZip.write_capabilities();
        assert!(sz_caps.supports_solid && sz_caps.encrypts_filenames && !sz_caps.supports_comment);
        assert!(Format::TarPze.write_capabilities().requires_password);
    }

    #[test]
    fn exclude_glob_matching() {
        let pats = vec![
            "*.tmp".into(),
            "node_modules/*".into(),
            "secret?.txt".into(),
        ];
        assert!(is_excluded(&pats, "dir/cache.tmp"));
        assert!(is_excluded(&pats, "app/node_modules/a.js"));
        assert!(is_excluded(&pats, "secret1.txt"));
        assert!(!is_excluded(&pats, "dir/keep.txt"));
    }

    #[test]
    fn pack_with_config_zip_store_and_exclude_and_overwrite() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir_all(&src)?;
        fs::write(src.join("keep.txt"), b"hello world")?;
        fs::write(src.join("skip.tmp"), b"ignored")?;
        let out = dir.path().join("out.zip");
        let cfg = PackConfig {
            inputs: vec![src],
            output: out.clone(),
            format: Format::Zip,
            preset: CompressionPreset::Store,
            level_override: None,
            threads: 2,
            solid: false,
            comment: "test comment".into(),
            name_encoding: ZipNameEncoding::Utf8,
            exclude_patterns: vec!["*.tmp".into()],
            split_bytes: None,
            split_native: false,
            overwrite_existing: false,
        };
        let cancel = AtomicBool::new(false);
        let mut saw_progress = false;
        let written = pack_with_config(&cfg, &cancel, None, |_| saw_progress = true)?;
        assert_eq!(written, out);
        assert!(saw_progress);
        let z = crate::Archive::open(&out, "auto")?;
        assert!(z.items().iter().any(|e| e.name.ends_with("keep.txt")));
        assert!(!z.items().iter().any(|e| e.name.ends_with("skip.tmp")));
        drop(z);
        assert!(pack_with_config(&cfg, &cancel, None, |_| {}).is_err());
        let mut overwrite_cfg = cfg.clone();
        overwrite_cfg.overwrite_existing = true;
        pack_with_config(&overwrite_cfg, &cancel, None, |_| {})?;
        Ok(())
    }
}
