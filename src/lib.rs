mod names;
mod progress;
pub use progress::Progress;
mod transaction;
pub use transaction::{ConflictPolicy, RunOptions, Scan, Scanner};
pub(crate) mod safe_fs;
pub mod scanner;
mod status;
pub use status::Status;

macro_rules! policy {
    ($condition:expr, $($message:tt)*) => {
        if !$condition {
            return Err(anyhow::anyhow!($($message)*).context(Status::Policy));
        }
    };
}
pub(crate) mod container;
#[cfg(windows)]
pub mod credentials;
pub mod edit_session;
#[cfg(windows)]
pub mod export;
pub(crate) mod ext;
mod extract_output;
pub mod motw;
pub mod pack_options;
mod positioned_zip;
pub mod repair;
#[cfg(windows)]
pub mod shell;
mod storage_media;
pub mod volumes;
mod zip_early_sync;
mod zip_preallocate;
pub(crate) fn digest_hex(hash: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in hash.as_ref() {
        write!(s, "{b:02x}").unwrap();
    }
    s
}
#[cfg(windows)]
mod cab_write;
mod format;
mod index;
pub(crate) mod iso_write;
#[cfg(windows)]
mod isolated;
#[cfg(windows)]
pub use isolated::recover_reader_profiles;
mod legacy_write;
pub(crate) mod lzh_write;
pub(crate) mod lzw;
pub mod native_volumes;
pub(crate) mod pkg;
mod pkg_write;
#[cfg(windows)]
mod rar_write;
mod seven;
pub mod sfx;
mod stream;
mod tar_links;
mod write_stream;
pub mod zip_edit;
mod zip_extract;
pub mod zip_mbcs;
pub(crate) mod zipx_write;
pub use format::{Capability, FORMATS, Format};
pub use zip_mbcs::ZipNameEncoding;
pub mod preview;
use anyhow::{Context, Result, ensure};
use encoding_rs::*;
pub use preview::Preview;
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime},
};
use zip::{ZipWriter, write::SimpleFileOptions};
pub const MODES: [&str; 6] = ["auto", "utf-8", "gbk", "big5", "shift_jis", "euc-kr"];
fn locale() -> usize {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLangID() -> u16;
        }
        // No arguments or pointers. Windows returns the current user's language.
        match unsafe { GetUserDefaultLangID() } {
            0x404 | 0xc04 | 0x1404 => 3,
            0x411 => 4,
            0x412 => 5,
            0x804 | 0x1004 => 2,
            _ => 0,
        }
    }
    #[cfg(not(windows))]
    {
        let l = std::env::var("LANG").unwrap_or_default();
        match l.get(..5) {
            Some("zh_TW" | "zh_HK") => 3,
            Some("ja_JP") => 4,
            Some("ko_KR") => 5,
            Some("zh_CN") => 2,
            _ => 0,
        }
    }
}
fn score_cjk_candidates(b: &[u8]) -> Vec<(i32, String, &'static str)> {
    let local = locale();
    let phrases = [
        "文件",
        "資料",
        "图片",
        "圖片",
        "测试",
        "測試",
        "档案",
        "下載",
        "下载",
        "压缩",
        "壓縮",
        "中文",
        "目录",
        "目錄",
        "한글",
        "한국",
        "テスト",
        "ﾃｽﾄ",
    ];
    let mut out = Vec::with_capacity(4);
    for (i, e) in [(2, GBK), (3, BIG5), (4, SHIFT_JIS), (5, EUC_KR)] {
        if let Some(s) = e.decode_without_bom_handling_and_without_replacement(b) {
            let score = s
                .chars()
                .map(|c| match c {
                    'ぁ'..='ヿ' if i == 4 => 5,
                    '가'..='힣' if i == 5 => 5,
                    'ぁ'..='ヿ' | '가'..='힣' => 2,
                    '一'..='鿿' => {
                        if "文件夹資料图圖片测试測試档案下载載压缩壓縮中文目录錄".contains(c)
                        {
                            4
                        } else {
                            1
                        }
                    }
                    '｡'..='ﾟ' if i == 4 => 1,
                    _ => 0,
                })
                .sum::<i32>()
                + 6 * phrases.iter().filter(|word| s.contains(**word)).count() as i32
                + i32::from(i == local);
            out.push((score, s.into_owned(), MODES[i]));
        }
    }
    out
}

pub(crate) fn infer_archive_prior<'a>(
    samples: impl IntoIterator<Item = &'a [u8]>,
) -> Option<&'static str> {
    let mut votes: HashMap<&'static str, usize> = HashMap::new();
    let mut total_votes = 0usize;
    for b in samples {
        if std::str::from_utf8(b).is_ok() {
            continue;
        }
        let mut candidates = score_cjk_candidates(b);
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        if let Some(top) = candidates.first() {
            let runner_up = candidates.get(1).map(|c| c.0);
            if top.0 >= 5 && runner_up.is_none_or(|second| top.0 - second >= 5) {
                *votes.entry(top.2).or_default() += 1;
                total_votes += 1;
            }
        }
    }
    if total_votes == 0 {
        return None;
    }
    votes
        .into_iter()
        .find(|(_, count)| count * 2 > total_votes)
        .map(|(enc, _)| enc)
}

pub(crate) fn decode_with_prior(
    b: &[u8],
    flag: bool,
    m: &str,
    prior: Option<&'static str>,
) -> Result<(String, &'static str)> {
    ensure!(MODES.contains(&m), "unknown encoding");
    if flag || m == "utf-8" || (m == "auto" && std::str::from_utf8(b).is_ok()) {
        return Ok((std::str::from_utf8(b)?.to_owned(), "utf-8"));
    }
    let mut best = None;
    for (mut score, s, enc) in score_cjk_candidates(b) {
        if m != "auto" && m != enc {
            continue;
        }
        if m == "auto" && prior == Some(enc) {
            score += 2;
        }
        if best.as_ref().is_none_or(|(v, _, _)| score > *v) {
            best = Some((score, s, enc));
        }
    }
    let (_, s, e) = best.context("cannot decode name")?;
    Ok((s, e))
}

fn decode(b: &[u8], flag: bool, m: &str) -> Result<(String, &'static str)> {
    decode_with_prior(b, flag, m, None)
}
fn safe(s: &str) -> Result<()> {
    policy!(s.split('/').count() <= 64, "too deep");
    for p in s.split('/') {
        let d = p.split('.').next().unwrap().trim_end().to_ascii_uppercase();
        policy!(
            !p.is_empty()
                && p.len() <= 255
                && !p.ends_with([' ', '.'])
                && !p.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
                && !p.chars().any(char::is_control)
                && !matches!(
                    d.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONOUT$" | "CONIN$"
                )
                && !["COM", "LPT"]
                    .iter()
                    .any(|q| d
                        .strip_prefix(q)
                        .is_some_and(|x| x.chars().count() == 1 && "0123456789¹²³".contains(x))),
            "unsafe path {s:?}"
        );
    }
    Ok(())
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryChecksum {
    pub index: usize,
    pub name: String,
    pub size: u64,
    pub dir: bool,
    pub crc32: u32,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub raw_name: Box<[u8]>,
    pub name: String,
    pub enc: &'static str,
    pub size: u64,
    pub dir: bool,
    pub crc: u32,
    pub zip_method: Option<u16>,
}
#[derive(Clone, Copy)]
pub struct ZipDetails {
    pub packed: u64,
    pub encrypted: bool,
    pub date: Option<(u16, u8, u8)>,
}
pub struct Archive {
    zip_details: std::sync::Arc<[ZipDetails]>,
    pub(crate) backend: format::Backend,
    pub(crate) source: Source,
    items: std::sync::Arc<[Entry]>,
    root: String,
    single: bool,
    total: u64,
    motw_unsupported: bool,
    last_output: Option<PathBuf>,
    volume_storage: Option<tempfile::TempDir>,
}

pub(crate) struct Source {
    pub(crate) path: PathBuf,
    pub(crate) handle: same_file::Handle,
    pub(crate) length: u64,
    pub(crate) modified: SystemTime,
}

impl Source {
    fn open_file(path: &Path) -> io::Result<File> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_SHARE_READ | FILE_SHARE_DELETE. Reject in-place writers.
            options.share_mode(0x1 | 0x4);
        }
        options.open(path)
    }

    pub(crate) fn check(&self) -> Result<()> {
        let current = same_file::Handle::from_path(&self.path).context("归档不可用，请重新打开")?;
        self.check_handle(&current)
    }

    fn check_handle(&self, current: &same_file::Handle) -> Result<()> {
        let meta = current.as_file().metadata()?;
        policy!(
            current == &self.handle
                && meta.len() == self.length
                && meta.modified()? == self.modified,
            "归档已更改，请重新打开"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("已取消")
    }
}
impl std::error::Error for Cancelled {}

fn checkpoint(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), Cancelled);
    Ok(())
}

#[derive(Clone, Copy)]
struct TaskControl<'a> {
    cancel: &'a AtomicBool,
    pause: Option<&'a AtomicBool>,
}

impl TaskControl<'_> {
    fn check(self) -> Result<()> {
        while self.pause.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            checkpoint(self.cancel)?;
            std::thread::sleep(std::time::Duration::from_millis(35));
        }
        checkpoint(self.cancel)
    }
}

enum RunScope<'a> {
    Full(usize),
    Selected(&'a [usize]),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExtractMode {
    #[default]
    Smart,
    DirectHere,
    NamedFolder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryConflictAction {
    Replace,
    Skip,
    KeepBoth,
    Cancel,
}

impl Archive {
    pub fn is_volume_archive(&self) -> bool {
        self.volume_storage.is_some()
    }

    pub fn source_path(&self) -> &Path {
        &self.source.path
    }

    pub fn items(&self) -> &std::sync::Arc<[Entry]> {
        &self.items
    }
    pub fn is_link(&self, index: usize) -> bool {
        self.backend
            .tar_links()
            .is_some_and(|links| links.contains(index))
    }
    pub fn format(&self) -> Format {
        self.backend.format()
    }
    pub fn has_7z_password(&self) -> bool {
        matches!(&self.backend,format::Backend::Seven(_,key) if !key.is_empty())
    }
    pub fn has_session_password(&self) -> bool {
        matches!(&self.backend, format::Backend::Seven(_, key) if !key.is_empty())
            || matches!(&self.backend, format::Backend::Container(..))
    }
    #[cfg(windows)]
    pub fn stage_drag(
        &mut self,
        index: usize,
        cancel: &AtomicBool,
    ) -> Result<(export::Stage, PathBuf)> {
        self.stage_in(index, cancel, &std::env::temp_dir())
    }

    /// Stage precisely one archive directory subtree, including an implicit ZIP
    /// directory with no central-directory record. Never accepts the whole archive
    /// root; the same guarded staging path as indexed native drag is used.
    #[cfg(windows)]
    pub fn stage_drag_directory(
        &mut self,
        directory: &str,
        cancel: &AtomicBool,
    ) -> Result<(export::Stage, PathBuf)> {
        safe(directory)?;
        self.stage_scope(directory, true, None, cancel, &std::env::temp_dir())
    }

    #[cfg(windows)]
    pub fn extract_selected(
        &mut self,
        index: usize,
        parent: &Path,
        cancel: &AtomicBool,
    ) -> Result<PathBuf> {
        checkpoint(cancel)?;
        let parent = parent.canonicalize()?;
        let e = self.items.get(index).context("条目不存在")?;
        let target = parent.join(Path::new(&e.name).file_name().context("没有文件名")?);
        policy!(!target.try_exists()?, "目标已存在：{}", target.display());
        let (_stage, item) = self.stage_in(index, cancel, &parent)?;
        checkpoint(cancel)?;
        transaction::publish(&item, &target)?;
        Ok(target)
    }

    #[cfg(windows)]
    fn stage_in(
        &mut self,
        index: usize,
        cancel: &AtomicBool,
        destination: &Path,
    ) -> Result<(export::Stage, PathBuf)> {
        let entry = self.items.get(index).context("条目不存在")?;
        let selected = entry.name.clone();
        let directory = entry.dir;
        self.stage_scope(&selected, directory, Some(index), cancel, destination)
    }

    #[cfg(windows)]
    fn stage_scope(
        &mut self,
        selected_name: &str,
        directory: bool,
        index: Option<usize>,
        cancel: &AtomicBool,
        destination: &Path,
    ) -> Result<(export::Stage, PathBuf)> {
        let check = || checkpoint(cancel);
        check()?;
        self.source.check()?;
        safe(selected_name.trim_end_matches('/'))?;
        let selected = Path::new(selected_name);
        let parent = selected.parent().context("无效条目路径")?;
        let includes = |i: usize| {
            index == Some(i) || (directory && Path::new(&self.items[i].name).starts_with(selected))
        };
        let mut total = 0u64;
        let mut remaining = 0usize;
        ensure!(!self.has_session_password(), "加密文件请使用解压功能");
        for (i, e) in self.items.iter().enumerate() {
            if includes(i) {
                policy!(!self.is_link(i), "链接条目请使用整包解压");
                ensure!(
                    e.zip_method != Some(99)
                        && !self.zip_details.get(i).is_some_and(|d| d.encrypted),
                    "加密文件请使用解压功能"
                );
                // A malformed archive must not let a same-name regular file
                // stand in for the requested directory.
                if directory && Path::new(&e.name) == selected {
                    policy!(e.dir, "归档目录与文件同名");
                }
                total = total.checked_add(e.size).context("暂存尺寸溢出")?;
                remaining += 1;
            }
        }
        ensure!(remaining > 0, "归档目录或条目不存在");
        let zone = motw::read_zone(&self.source.path)?;
        let dir = export::Stage::new(destination)?;
        let path = dir.path().join(selected.file_name().context("没有文件名")?);
        let reserve = RunOptions::default().reserve_bytes;
        policy!(
            transaction::available(&dir.path())?.saturating_sub(reserve) >= total,
            "临时卷空间不足"
        );
        let mut buf = vec![0; 131072];
        let mut accept = |i: usize, r: &mut dyn Read| -> Result<()> {
            check()?;
            let e = &self.items[i];
            // Solid archives must consume preceding members even outside the subtree.
            if !includes(i) {
                return copy_checked(e, r, io::sink(), &mut buf, &check, |_| {});
            }
            let rel = Path::new(&e.name).strip_prefix(parent)?;
            if e.dir {
                safe_fs::create_dir_all_safe(&dir.path(), rel)?;
                copy_checked(e, r, io::sink(), &mut buf, &check, |_| {})?;
            } else {
                let dst = dir.path().join(rel);
                copy_checked(
                    e,
                    r,
                    safe_fs::create_file_safe(&dir.path(), rel)?,
                    &mut buf,
                    &check,
                    |_| {},
                )?;
                if let Some(zone) = &zone {
                    policy!(motw::write_zone(&dst, zone)?, "暂存卷无法保留安全区域标记");
                }
            }
            remaining = remaining.checked_sub(1).context(Status::Corrupt)?;
            Ok(())
        };
        if directory && self.format() == Format::Zip {
            for i in (0..self.items.len()).filter(|&i| includes(i)) {
                self.backend.visit(
                    &self.source,
                    &self.items,
                    Some(i),
                    None,
                    &check,
                    &mut accept,
                )?;
            }
        } else {
            self.backend.visit(
                &self.source,
                &self.items,
                if directory { None } else { index },
                None,
                &check,
                accept,
            )?;
        }
        ensure!(remaining == 0, Status::Corrupt);
        self.source.check()?;
        policy!(
            transaction::available(&dir.path())? >= reserve,
            "临时卷空间不足"
        );
        check()?;
        Ok((dir, path))
    }
    pub fn motw_unsupported(&self) -> bool {
        self.motw_unsupported
    }
    pub fn zip_details(&self) -> std::sync::Arc<[ZipDetails]> {
        self.zip_details.clone()
    }
    pub fn last_output(&self) -> Option<&Path> {
        self.last_output.as_deref()
    }
    pub fn checksums(
        &mut self,
        only: Option<usize>,
        cancel: &AtomicBool,
        password: Option<&[u8]>,
    ) -> Result<Vec<EntryChecksum>> {
        struct DualHasher {
            crc: crc32fast::Hasher,
            sha: sha2::Sha256,
        }
        impl DualHasher {
            fn new() -> Self {
                use sha2::Digest;
                Self {
                    crc: crc32fast::Hasher::new(),
                    sha: sha2::Sha256::new(),
                }
            }
            fn finish(self) -> (u32, String) {
                use sha2::Digest;
                (self.crc.finalize(), digest_hex(self.sha.finalize()))
            }
        }
        impl Write for DualHasher {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                use sha2::Digest;
                self.crc.update(buf);
                self.sha.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let check = || checkpoint(cancel);
        check()?;
        if let Some(idx) = only {
            ensure!(idx < self.items.len(), "条目不存在");
            policy!(!self.is_link(idx), "链接条目没有独立可校验的内容");
        }
        if let Some(secret) = password {
            ensure!(
                !secret.is_empty()
                    && self.format() == Format::Zip
                    && self.items.iter().any(|e| e.zip_method == Some(99)),
                "expected an AES ZIP and a nonempty password"
            );
        }
        self.source.check()?;
        let mut results = Vec::new();
        let mut buf = vec![0; 131072];
        let items = &self.items;
        let links = self.backend.tar_links().cloned();
        self.backend
            .visit(&self.source, items, only, password, &check, |i, r| {
                check()?;
                let e = &items[i];
                if only.is_some_and(|want| want != i)
                    || links.as_ref().is_some_and(|links| links.contains(i))
                {
                    return copy_checked(e, r, io::sink(), &mut buf, &check, |_| {});
                }
                if e.dir {
                    copy_checked(e, r, io::sink(), &mut buf, &check, |_| {})?;
                    results.push(EntryChecksum {
                        index: i,
                        name: e.name.clone(),
                        size: 0,
                        dir: true,
                        crc32: 0,
                        sha256: String::new(),
                    });
                } else {
                    let mut hasher = DualHasher::new();
                    copy_checked(e, r, &mut hasher, &mut buf, &check, |_| {})?;
                    let (crc32, sha256) = hasher.finish();
                    results.push(EntryChecksum {
                        index: i,
                        name: e.name.clone(),
                        size: e.size,
                        dir: false,
                        crc32,
                        sha256,
                    });
                }
                Ok(())
            })?;
        self.source.check()?;
        if only.is_some() {
            ensure!(!results.is_empty(), Status::Corrupt);
        }
        Ok(results)
    }
    pub fn root(&self) -> &str {
        &self.root
    }
    pub fn comment(&self) -> String {
        let format::Backend::Zip(zip) = &self.backend else {
            return String::new();
        };
        String::from_utf8_lossy(zip.comment())
            .escape_debug()
            .to_string()
    }
    pub fn open(path: &Path, m: &str) -> Result<Self> {
        Self::open_with(path, m, &HashMap::new())
    }
    pub fn open_with(path: &Path, m: &str, overrides: &HashMap<usize, String>) -> Result<Self> {
        Self::open_cancellable(path, m, overrides, &AtomicBool::new(false))
    }
    pub fn open_cancellable(
        path: &Path,
        m: &str,
        overrides: &HashMap<usize, String>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_with_7z_password(path, m, overrides, cancel, None)
    }
    /// A 7Z password is scoped to this open archive, including previews and solid blocks.
    pub fn open_with_7z_password(
        path: &Path,
        m: &str,
        overrides: &HashMap<usize, String>,
        cancel: &AtomicBool,
        secret: Option<&[u8]>,
    ) -> Result<Self> {
        checkpoint(cancel)?;
        ensure!(MODES.contains(&m), "unknown encoding");
        let volumes = native_volumes::prepare_open(path, cancel)?;
        let (volume_storage, prepared) = match volumes {
            Some((storage, path)) => (Some(storage), Some(path)),
            None => (None, None),
        };
        let path = prepared.as_deref().unwrap_or(path);
        let mut f = Source::open_file(path)?;
        let meta = f.metadata()?;
        let source = Source {
            path: std::path::absolute(path)?,
            handle: same_file::Handle::from_file(f.try_clone()?)?,
            length: meta.len(),
            modified: meta.modified()?,
        };
        ensure!(
            overrides.values().all(|v| MODES.contains(&v.as_str())),
            "unknown encoding"
        );
        let (backend, index) =
            format::Backend::open(&mut f, &source, m, overrides, cancel, secret)?;
        let items = index.items;
        let total = index.total;
        checkpoint(cancel)?;
        let first = items
            .first()
            .map(|e| e.name.split('/').next().unwrap())
            .unwrap_or("");
        let single = !items.is_empty()
            && items
                .iter()
                .all(|e| e.name.starts_with(&format!("{first}/")) || e.dir && e.name == first);
        let root = if single {
            first
        } else {
            let stem = path
                .file_stem()
                .and_then(|v| v.to_str())
                .context("invalid stem")?;
            if (backend.format() == Format::TarGz
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
                || backend.format() == Format::TarXz
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("xz"))
                || backend.format() == Format::TarLz
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lz"))
                || backend.format() == Format::TarZstd
                    && path.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("zst") || ext.eq_ignore_ascii_case("zstd")
                    })
                || backend.format() == Format::TarZ
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("z"))
                || backend.format() == Format::TarBz
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("bz"))
                || backend.format() == Format::TarLzma
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lzma"))
                || {
                    #[cfg(windows)]
                    {
                        (backend.format() == Format::Bz2
                            && path
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("bz2")))
                            || (backend.format() == Format::TarLz4
                                && path
                                    .extension()
                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lz4")))
                    }
                    #[cfg(not(windows))]
                    {
                        false
                    }
                })
                && let Some((base, ext)) = stem.rsplit_once('.')
                && ext.eq_ignore_ascii_case("tar")
                && !base.is_empty()
            {
                base
            } else if (backend.format() == Format::CpioGz
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
                || backend.format() == Format::CpioXz
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("xz"))
                || backend.format() == Format::CpioLz
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lz"))
                || backend.format() == Format::CpioZstd
                    && path.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("zst") || ext.eq_ignore_ascii_case("zstd")
                    }))
                && let Some((base, ext)) = stem.rsplit_once('.')
                && ext.eq_ignore_ascii_case("cpio")
                && !base.is_empty()
            {
                base
            } else if matches!(backend.format(), Format::TarPze | Format::TarGzPze)
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("pze"))
            {
                if let Some((base, ext)) = stem.rsplit_once('.')
                    && ext.eq_ignore_ascii_case("gz")
                    && let Some((inner, tar_ext)) = base.rsplit_once('.')
                    && tar_ext.eq_ignore_ascii_case("tar")
                    && !inner.is_empty()
                {
                    inner
                } else if let Some((base, ext)) = stem.rsplit_once('.')
                    && (ext.eq_ignore_ascii_case("tgz") || ext.eq_ignore_ascii_case("tar"))
                    && !base.is_empty()
                {
                    base
                } else {
                    stem
                }
            } else {
                stem
            }
        }
        .to_owned();
        safe(&root)?;
        source.check()?;
        Ok(Self {
            source,
            backend,
            items: items.into(),
            root,
            single,
            total,
            motw_unsupported: false,
            last_output: None,
            zip_details: index.zip_details.into(),
            volume_storage,
        })
    }
    pub fn run(&mut self, dest: Option<&Path>, report: impl FnMut(String)) -> Result<()> {
        self.run_cancellable(dest, &AtomicBool::new(false), report)
    }
    pub fn run_cancellable(
        &mut self,
        dest: Option<&Path>,
        cancel: &AtomicBool,
        mut report: impl FnMut(String),
    ) -> Result<()> {
        self.run_with(dest, cancel, &RunOptions::default(), |p| {
            report(p.to_string())
        })
    }
    pub fn run_with(
        &mut self,
        dest: Option<&Path>,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        report: impl FnMut(Progress<'_>),
    ) -> Result<()> {
        self.run_with_password(dest, cancel, options, None, report)
    }
    pub fn run_with_password(
        &mut self,
        dest: Option<&Path>,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        report: impl FnMut(Progress<'_>),
    ) -> Result<()> {
        self.run_with_zip_threads(dest, cancel, options, password, 1, report)
    }

    /// Use multiple independent readers when testing or extracting a ZIP.
    pub fn run_with_zip_threads(
        &mut self,
        dest: Option<&Path>,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        threads: usize,
        report: impl FnMut(Progress<'_>),
    ) -> Result<()> {
        self.run_scope(
            dest,
            cancel,
            options,
            password,
            RunScope::Full(threads),
            report,
        )
    }

    /// Publish selected entries together under the same root as full extraction.
    /// A selected directory includes its descendants. No implicit link targets.
    pub fn extract_many(
        &mut self,
        indices: &[usize],
        dest: &Path,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        report: impl FnMut(Progress<'_>),
    ) -> Result<()> {
        self.run_scope(
            Some(dest),
            cancel,
            options,
            password,
            RunScope::Selected(indices),
            report,
        )
    }

    fn archive_stem(&self) -> String {
        let path = &self.source.path;
        let Some(stem) = path.file_stem().and_then(|v| v.to_str()) else {
            return self.root.clone();
        };
        let lower = stem.to_ascii_lowercase();
        for suffix in [".tar", ".cpio"] {
            if let Some(base) = lower.strip_suffix(suffix)
                && !base.is_empty()
            {
                return stem[..base.len()].to_owned();
            }
        }
        if matches!(self.format(), Format::TarPze | Format::TarGzPze)
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pze"))
        {
            for suffix in [".tar.gz", ".tgz", ".tar"] {
                if let Some(base) = lower.strip_suffix(suffix)
                    && !base.is_empty()
                {
                    return stem[..base.len()].to_owned();
                }
            }
        }
        stem.to_owned()
    }

    pub fn planned_output_path(&self, dest: &Path, mode: ExtractMode) -> PathBuf {
        match mode {
            ExtractMode::Smart => dest.join(&self.root),
            ExtractMode::DirectHere => dest.to_path_buf(),
            ExtractMode::NamedFolder => dest.join(self.archive_stem()),
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn extract_with_mode(
        &mut self,
        dest: &Path,
        mode: ExtractMode,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        threads: usize,
        conflict_fn: Option<&mut dyn FnMut(&Path, u64, u64) -> EntryConflictAction>,
        report: impl FnMut(Progress<'_>),
    ) -> Result<PathBuf> {
        self.extract_scope_with_mode(
            dest,
            mode,
            cancel,
            options,
            password,
            RunScope::Full(threads),
            conflict_fn,
            report,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn extract_many_with_mode(
        &mut self,
        indices: &[usize],
        dest: &Path,
        mode: ExtractMode,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        conflict_fn: Option<&mut dyn FnMut(&Path, u64, u64) -> EntryConflictAction>,
        report: impl FnMut(Progress<'_>),
    ) -> Result<PathBuf> {
        self.extract_scope_with_mode(
            dest,
            mode,
            cancel,
            options,
            password,
            RunScope::Selected(indices),
            conflict_fn,
            report,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn extract_scope_with_mode(
        &mut self,
        dest: &Path,
        mode: ExtractMode,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        scope: RunScope<'_>,
        conflict_fn: Option<&mut dyn FnMut(&Path, u64, u64) -> EntryConflictAction>,
        mut report: impl FnMut(Progress<'_>),
    ) -> Result<PathBuf> {
        match mode {
            ExtractMode::Smart => {
                self.run_scope(Some(dest), cancel, options, password, scope, report)?;
                Ok(self
                    .last_output
                    .clone()
                    .unwrap_or_else(|| dest.join(&self.root)))
            }
            ExtractMode::NamedFolder => {
                let stem = self.archive_stem();
                safe(&stem)?;
                let target_dir = dest.canonicalize()?.join(&stem);
                let saved_root = std::mem::replace(&mut self.root, stem);
                let saved_single = std::mem::replace(&mut self.single, false);
                let res = self.run_scope(Some(dest), cancel, options, password, scope, report);
                self.root = saved_root;
                self.single = saved_single;
                res?;
                Ok(self.last_output.clone().unwrap_or(target_dir))
            }
            ExtractMode::DirectHere => {
                let (selection, total) = match scope {
                    RunScope::Full(_) => (None, self.total),
                    RunScope::Selected(indices) => {
                        ensure!(!indices.is_empty(), "请选择文件");
                        let mut chosen = vec![false; self.items.len()];
                        let mut dirs = std::collections::HashSet::new();
                        for &i in indices {
                            checkpoint(cancel)?;
                            let entry = self.items.get(i).context("条目不存在")?;
                            chosen[i] = true;
                            if entry.dir {
                                dirs.insert(Path::new(&entry.name));
                            }
                        }
                        let mut total = 0u64;
                        for (i, entry) in self.items.iter().enumerate() {
                            checkpoint(cancel)?;
                            if !dirs.is_empty()
                                && Path::new(&entry.name).ancestors().any(|p| dirs.contains(p))
                            {
                                chosen[i] = true;
                            }
                            if chosen[i] {
                                policy!(!self.is_link(i), "链接条目请使用整包解压");
                                total = total.checked_add(entry.size).context(Status::Corrupt)?;
                            }
                        }
                        (Some(chosen), total)
                    }
                };
                if let Some(secret) = password {
                    ensure!(
                        !secret.is_empty()
                            && self.format() == Format::Zip
                            && self.items.iter().any(|e| e.zip_method == Some(99)),
                        "expected an AES ZIP and a nonempty password"
                    );
                }
                let start = Instant::now();
                let control = TaskControl {
                    cancel,
                    pause: options.pause,
                };
                let check = || control.check();
                check()?;
                self.source.check()?;
                let parent = dest.canonicalize()?;
                let source_zone = motw::read_zone(&self.source.path)?;
                let mut motw_unsupported = false;
                let mut meter = progress::Meter::new(start);
                let mut done = 0u64;
                let mut buf = vec![0u8; 131072];
                let items = &self.items;
                let source_handle = &self.source.handle;
                let source_path = &self.source.path;
                let default_conflict = options.conflict;
                let mut conflict_fn = conflict_fn;

                let mut remaining = selection
                    .as_ref()
                    .map_or(0, |flags| flags.iter().filter(|&&v| v).count());

                let mut accept = |i: usize, r: &mut dyn Read| -> Result<()> {
                    if let Some(flags) = &selection {
                        if !flags[i] {
                            return copy_checked(
                                &items[i],
                                r,
                                io::sink(),
                                &mut buf,
                                &check,
                                |_| {},
                            );
                        }
                        remaining = remaining.checked_sub(1).context(Status::Corrupt)?;
                    }
                    let e = &items[i];
                    check()?;
                    let rel = Path::new(&e.name);
                    if e.dir {
                        safe_fs::create_dir_all_safe(&parent, rel)?;
                        return copy_checked(e, r, io::sink(), &mut buf, &check, |_| {});
                    }
                    let target = parent.join(rel);
                    // Guard against self-overwrite of the source archive.
                    if target == *source_path {
                        return Err(anyhow::anyhow!("拒绝覆盖源归档文件：{}", target.display())
                            .context(Status::Policy));
                    }
                    if let Ok(h) = same_file::Handle::from_path(&target)
                        && h == *source_handle
                    {
                        return Err(anyhow::anyhow!("拒绝覆盖源归档文件：{}", target.display())
                            .context(Status::Policy));
                    }
                    let action = if target.try_exists()? {
                        let existing_size = std::fs::metadata(&target).map_or(0, |m| m.len());
                        let action = if let Some(cb) = conflict_fn.as_deref_mut() {
                            cb(&target, existing_size, e.size)
                        } else {
                            match default_conflict {
                                ConflictPolicy::Reject => {
                                    return Err(anyhow::anyhow!(
                                        "target exists: {}",
                                        target.display()
                                    )
                                    .context(Status::Policy));
                                }
                                ConflictPolicy::AutoRename => EntryConflictAction::KeepBoth,
                            }
                        };
                        match action {
                            EntryConflictAction::Cancel => return Err(Cancelled.into()),
                            EntryConflictAction::Skip => {
                                return copy_checked(e, r, io::sink(), &mut buf, &check, |n| {
                                    done += n as u64;
                                    if let Some(ev) =
                                        meter.update(Instant::now(), i, &e.name, done, total)
                                    {
                                        report(ev);
                                    }
                                });
                            }
                            EntryConflictAction::Replace | EntryConflictAction::KeepBoth => {
                                Some(action)
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(dir) = target.parent()
                        && let Ok(rel_dir) = dir.strip_prefix(&parent)
                        && !rel_dir.as_os_str().is_empty()
                    {
                        safe_fs::create_dir_all_safe(&parent, rel_dir)?;
                    }
                    let tmp_dir = target.parent().unwrap_or(&parent);
                    let mut tmp = tempfile::NamedTempFile::new_in(tmp_dir)?;
                    copy_checked(e, r, tmp.as_file_mut(), &mut buf, &check, |n| {
                        done += n as u64;
                        if let Some(ev) = meter.update(Instant::now(), i, &e.name, done, total) {
                            report(ev);
                        }
                    })?;
                    tmp.as_file().sync_all()?;
                    if let Some(zone) = &source_zone
                        && !motw_unsupported
                        && !motw::write_zone(tmp.path(), zone)?
                    {
                        motw_unsupported = true;
                    }
                    check()?;
                    // A file appearing during decoding never grants permission to replace it.
                    if action == Some(EntryConflictAction::Replace) {
                        tmp.persist(&target)?;
                    } else if action == Some(EntryConflictAction::KeepBoth) {
                        persist_numbered_sibling(tmp, &target, control)?;
                    } else if let Err(err) = tmp.persist_noclobber(&target) {
                        if !transaction::is_conflict_error(&err.error, &target) {
                            return Err(err.error.into());
                        }
                        policy!(
                            default_conflict == ConflictPolicy::AutoRename,
                            "target exists: {}",
                            target.display()
                        );
                        persist_numbered_sibling(err.file, &target, control)?;
                    }
                    Ok(())
                };

                if let Some(flags) = &selection
                    && matches!(self.backend, format::Backend::Zip(_))
                {
                    for (i, &include) in flags.iter().enumerate() {
                        if include {
                            self.backend.visit(
                                &self.source,
                                items,
                                Some(i),
                                password,
                                &check,
                                &mut accept,
                            )?;
                        }
                    }
                } else {
                    self.backend
                        .visit(&self.source, items, None, password, &check, accept)?;
                }
                ensure!(remaining == 0, Status::Corrupt);
                self.source.check()?;
                self.motw_unsupported = motw_unsupported;
                self.last_output = Some(parent.clone());
                Ok(parent)
            }
        }
    }

    fn run_scope(
        &mut self,
        dest: Option<&Path>,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
        password: Option<&[u8]>,
        scope: RunScope<'_>,
        mut report: impl FnMut(Progress<'_>),
    ) -> Result<()> {
        let (threads, selection, total) = match scope {
            RunScope::Full(threads) => (threads, None, self.total),
            RunScope::Selected(indices) => {
                ensure!(!indices.is_empty(), "请选择文件");
                let mut chosen = vec![false; self.items.len()];
                let mut dirs = std::collections::HashSet::new();
                for &i in indices {
                    checkpoint(cancel)?;
                    let entry = self.items.get(i).context("条目不存在")?;
                    chosen[i] = true;
                    if entry.dir {
                        dirs.insert(Path::new(&entry.name));
                    }
                }
                let mut total = 0u64;
                for (i, entry) in self.items.iter().enumerate() {
                    checkpoint(cancel)?;
                    if !dirs.is_empty()
                        && Path::new(&entry.name).ancestors().any(|p| dirs.contains(p))
                    {
                        chosen[i] = true;
                    }
                    if chosen[i] {
                        policy!(!self.is_link(i), "链接条目请使用整包解压");
                        total = total.checked_add(entry.size).context(Status::Corrupt)?;
                    }
                }
                (1, Some(chosen), total)
            }
        };
        ensure!((1..=64).contains(&threads), "threads must be 1..64");
        ensure!(
            threads == 1 || self.format() == Format::Zip,
            "并行测试和解压仅支持 ZIP"
        );
        if let Some(secret) = password {
            ensure!(
                !secret.is_empty()
                    && self.format() == Format::Zip
                    && self.items.iter().any(|e| e.zip_method == Some(99)),
                "expected an AES ZIP and a nonempty password"
            );
        }
        let start = Instant::now();
        let timeout = options.timeout;
        let pause = options.pause;
        let check = || -> Result<()> {
            loop {
                checkpoint(cancel)?;
                policy!(
                    !timeout.is_some_and(|limit| start.elapsed() >= limit),
                    "task timed out"
                );
                if pause.is_some_and(|p| p.load(Ordering::Relaxed)) {
                    std::thread::sleep(std::time::Duration::from_millis(35));
                    continue;
                }
                return Ok(());
            }
        };
        check()?;
        self.source.check()?;
        let scanner = match options.scan {
            Scan::Off => None,
            Scan::Required(provider) => Some(
                provider
                    .context("scanner unavailable")
                    .context(Status::Policy)?,
            ),
        };
        if let Some(scanner) = scanner {
            scanner.scan(&self.source.path).context(Status::Policy)?;
            check()?;
            self.source.check()?;
        }
        self.motw_unsupported = false;
        self.last_output = None;
        let source_zone = if dest.is_some() {
            motw::read_zone(&self.source.path)?
        } else {
            None
        };
        let mut motw_unsupported = false;
        let parent = dest.map(Path::canonicalize).transpose()?;
        if let Some(p) = &parent {
            if options.conflict == ConflictPolicy::Reject {
                let target = p.join(&self.root);
                policy!(!target.try_exists()?, "target exists: {}", target.display());
            }
            let free = transaction::available(p)?;
            policy!(
                free.checked_sub(total)
                    .is_some_and(|left| left >= options.reserve_bytes),
                "insufficient disk space: {free} available, {} output, {} reserve",
                total,
                options.reserve_bytes
            );
        }
        let tmp = parent.as_ref().map(|p| ExtractStage::new(p)).transpose()?;
        let mut meter = progress::Meter::new(start);
        let items = &self.items;
        let links = self.backend.tar_links().cloned();
        let mut progress = |i: usize, done| {
            if let Some(event) = meter.update(Instant::now(), i, &items[i].name, done, total) {
                report(event);
            }
        };
        let mut finish_file = |path: &Path| -> Result<()> {
            if let Some(zone) = &source_zone
                && !motw_unsupported
                && !motw::write_zone(path, zone)?
            {
                motw_unsupported = true;
            }
            if let Some(scanner) = scanner {
                check()?;
                scanner.scan(path).context(Status::Policy)?;
            }
            Ok(())
        };
        let zip_extracting = dest.is_some() && self.format() == Format::Zip;
        // EXP-EXTRACT-01: bounded 1 MiB output buffering enabled by default;
        // other candidates stay opt-in via environment overrides.
        let buffered = zip_extracting
            && !matches!(
                std::env::var("PINEZIP_EXP_EXTRACT_BUFFER").as_deref(),
                Ok("off")
            );
        let media = if zip_extracting {
            storage_media::classify(&self.source.path)
        } else {
            storage_media::Media::Unknown
        };
        let hdd_serial = zip_extracting
            && media == storage_media::Media::Rotational
            && matches!(std::env::var("PINEZIP_EXP_HDD_SERIAL").as_deref(), Ok("on"));
        let preallocate = zip_extracting
            && match std::env::var("PINEZIP_EXP_EXTRACT_PREALLOC").as_deref() {
                Ok("on") => true,
                Ok("auto") => parent.as_ref().is_some_and(|p| {
                    storage_media::classify(p) == storage_media::Media::Rotational
                }),
                _ => false,
            };
        let positioned = zip_extracting
            && matches!(
                std::env::var("PINEZIP_EXP_EXTRACT_POSITIONAL").as_deref(),
                Ok("on")
            );
        let largest_first = zip_extracting
            && matches!(
                std::env::var("PINEZIP_EXP_EXTRACT_LARGEST").as_deref(),
                Ok("on")
            );
        let threads = if hdd_serial {
            1
        } else {
            threads.min(items.len())
        };
        if zip_extracting
            && matches!(
                std::env::var("PINEZIP_EXP_EXTRACT_TRACE").as_deref(),
                Ok("1")
            )
        {
            eprintln!(
                "PINEZIP_EXTRACT_EXPERIMENT source={media:?} threads={threads} buffered={buffered} preallocate={preallocate} positioned={positioned} largest_first={largest_first}"
            );
        }
        if threads > 1
            && let format::Backend::Zip(zip) = &self.backend
        {
            let paths = zip_extract::run(
                self,
                zip,
                tmp.as_ref().map(ExtractStage::path),
                threads,
                password,
                buffered,
                preallocate,
                positioned,
                largest_first,
                &check,
                progress,
            )?;
            if source_zone.is_some() || scanner.is_some() {
                for (entry, path) in items.iter().zip(paths) {
                    check()?;
                    if !entry.dir {
                        finish_file(&path)?;
                    }
                }
            }
        } else {
            let mut done = 0;
            let mut buf = vec![0; 131072];
            let single = self.single;
            let mut remaining = selection
                .as_ref()
                .map_or(0, |flags| flags.iter().filter(|&&v| v).count());
            let mut accept = |i: usize, r: &mut dyn Read| -> Result<()> {
                if let Some(flags) = &selection {
                    if !flags[i] {
                        // Sequential/solid archives still need to consume the stream.
                        return copy_checked(&items[i], r, io::sink(), &mut buf, &check, |_| {});
                    }
                    remaining = remaining.checked_sub(1).context(Status::Corrupt)?;
                }
                let e = &items[i];
                check()?;
                let mut staged_file = None;
                let mut out: Box<dyn Write> = Box::new(io::sink());
                if let Some(t) = &tmp
                    && !links.as_ref().is_some_and(|links| links.contains(i))
                {
                    let rel = staged_rel(e, single);
                    if e.dir {
                        safe_fs::create_dir_all_safe(t.path(), rel)?;
                    } else {
                        let file = safe_fs::create_file_safe(t.path(), rel)?;
                        out = if zip_extracting {
                            extract_output::staged_output(file, e.size, buffered, preallocate)?
                        } else {
                            Box::new(file)
                        };
                        staged_file = Some(staged_path(t.path(), e, single));
                    }
                }
                copy_checked(e, r, &mut out, &mut buf, &check, |n| {
                    done += n as u64;
                    progress(i, done);
                })?;
                if staged_file.is_some() {
                    check()?;
                    out.flush()?;
                    check()?;
                }
                drop(out);
                if let Some(path) = staged_file {
                    finish_file(&path)?;
                }
                Ok(())
            };
            if let Some(flags) = &selection
                && matches!(self.backend, format::Backend::Zip(_))
            {
                for (i, &include) in flags.iter().enumerate() {
                    if include {
                        self.backend.visit(
                            &self.source,
                            items,
                            Some(i),
                            password,
                            &check,
                            &mut accept,
                        )?;
                    }
                }
            } else {
                self.backend
                    .visit(&self.source, items, None, password, &check, accept)?;
            }
            ensure!(remaining == 0, Status::Corrupt);
        }
        if total == 0
            && let Some(i) =
                (0..items.len()).rfind(|&i| selection.as_ref().is_none_or(|flags| flags[i]))
            && let Some(event) = meter.update(Instant::now(), i, &items[i].name, 0, 0)
        {
            report(event);
        }
        self.source.check()?;
        check()?;
        if let (Some(t), Some(parent)) = (tmp, parent) {
            if selection.is_none()
                && let Some(links) = &links
            {
                links.materialize(t.path(), items, self.single, &check)?;
            }
            if options.conflict == ConflictPolicy::Reject {
                let target = parent.join(&self.root);
                policy!(!target.try_exists()?, "target exists");
            }
            check()?;
            policy!(
                transaction::available(t.path())? >= options.reserve_bytes,
                "disk reserve exhausted"
            );
            check()?;
            let published = t.publish(&parent, &self.root, options.conflict)?;
            self.last_output = Some(published);
        }
        self.motw_unsupported = motw_unsupported;
        Ok(())
    }
}

enum ExtractStage {
    #[cfg(windows)]
    Leased(export::Stage, PathBuf),
    Temp(tempfile::TempDir),
}

impl ExtractStage {
    fn new(parent: &Path) -> Result<Self> {
        #[cfg(windows)]
        if std::env::var_os("LOCALAPPDATA").is_some() {
            let stage = export::Stage::new(parent)?;
            let path = stage.path();
            return Ok(Self::Leased(stage, path));
        }
        Ok(Self::Temp(
            tempfile::Builder::new()
                .prefix(".pinezip-")
                .tempdir_in(parent)?,
        ))
    }

    fn path(&self) -> &Path {
        match self {
            #[cfg(windows)]
            Self::Leased(_, path) => path.as_path(),
            Self::Temp(dir) => dir.path(),
        }
    }

    fn publish(self, parent: &Path, root: &str, policy: ConflictPolicy) -> Result<PathBuf> {
        match self {
            #[cfg(windows)]
            Self::Leased(stage, _) => stage.publish_with_policy(parent, root, policy),
            Self::Temp(dir) => {
                let published = transaction::publish_with_policy(dir.path(), parent, root, policy)?;
                // The published directory is now owned by the caller.
                let _ = dir.keep();
                Ok(published)
            }
        }
    }
}

fn staged_rel(entry: &Entry, single: bool) -> &Path {
    if single {
        match entry.name.split_once('/') {
            Some((_, relative)) => Path::new(relative),
            None => Path::new(""),
        }
    } else {
        Path::new(&entry.name)
    }
}

fn staged_path(stage: &Path, entry: &Entry, single: bool) -> PathBuf {
    let rel = staged_rel(entry, single);
    if rel.as_os_str().is_empty() {
        stage.to_owned()
    } else {
        stage.join(rel)
    }
}
pub fn pack(to: &Path, src: &Path) -> Result<()> {
    pack_with(
        to,
        src,
        std::thread::available_parallelism()?.get().min(16),
        "",
    )
}
pub fn pack_with(to: &Path, src: &Path, threads: usize, comment: &str) -> Result<()> {
    pack_cancellable(to, src, threads, comment, &AtomicBool::new(false))
}
pub fn pack_cancellable(
    to: &Path,
    src: &Path,
    threads: usize,
    comment: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    pack_with_password(to, src, threads, comment, cancel, None)
}
pub fn pack_with_password(
    to: &Path,
    src: &Path,
    threads: usize,
    comment: &str,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<()> {
    pack_with_options(
        to,
        src,
        threads,
        comment,
        ZipNameEncoding::Utf8,
        cancel,
        password,
    )
}

pub fn pack_with_options(
    to: &Path,
    src: &Path,
    threads: usize,
    comment: &str,
    name_encoding: ZipNameEncoding,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<()> {
    pack_controlled(
        to,
        src,
        threads,
        comment,
        name_encoding,
        TaskControl {
            cancel,
            pause: None,
        },
        password,
    )
}

fn pack_controlled(
    to: &Path,
    src: &Path,
    threads: usize,
    comment: &str,
    name_encoding: ZipNameEncoding,
    control: TaskControl<'_>,
    password: Option<&[u8]>,
) -> Result<()> {
    let cancel = control.cancel;
    control.check()?;
    ensure!((1..=64).contains(&threads), "threads must be 1..64");
    let format = Format::for_output(to)?;
    if format != Format::Zip {
        ensure!(
            name_encoding == ZipNameEncoding::Utf8,
            anyhow::anyhow!("--name-encoding 仅用于创建 ZIP").context(Status::Input)
        );
    }
    if let Some(secret) = password {
        ensure!(
            format.supports_encryption() && !secret.is_empty(),
            anyhow::anyhow!(
                "encryption requires ZIP, 7Z, TAR.PZE or TAR.GZ.PZE and a nonempty password"
            )
            .context(Status::Input)
        );
    } else if format.requires_password() {
        return Err(anyhow::anyhow!("此加密容器需要口令").context(Status::Password));
    }
    policy!(
        !src.symlink_metadata()?.is_symlink(),
        "拒绝链接源目录或文件"
    );
    let base = src.canonicalize()?;
    let parent = to
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    policy!(
        !parent.starts_with(&base) && !to.try_exists()?,
        "invalid output or already exists"
    );
    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    if format == Format::Zipx {
        zipx_write::write_zipx(tmp.as_file_mut(), &base, threads, comment, cancel)?;
        control.check()?;
        tmp.as_file().sync_all()?;
        control.check()?;
        tmp.persist_noclobber(to)?;
        return Ok(());
    }
    if format == Format::Sfx {
        sfx::write_sfx(tmp.as_file_mut(), &base, threads, comment, cancel, password)?;
        control.check()?;
        tmp.as_file().sync_all()?;
        control.check()?;
        tmp.persist_noclobber(to)?;
        return Ok(());
    }
    if format != Format::Zip {
        ensure!(comment.is_empty(), "只有 ZIP 支持注释");
        let result = write_stream::write_with_config(
            tmp.as_file_mut(),
            &parent,
            std::slice::from_ref(&base),
            format,
            threads,
            None,
            true,
            &[],
            control,
            password,
        );
        control.check()?;
        result?;
        tmp.as_file().sync_all()?;
        control.check()?;
        tmp.persist_noclobber(to)?;
        return Ok(());
    }
    // EXP-ZIP-SYNC-02 adaptive HDD output policy (SSD/unknown stay baseline).
    let auto_sync_policy = match std::env::var("PINEZIP_EXP_ZIP_POLICY") {
        Ok(value) if value == "off" => false,
        Ok(value) if value == "auto" => true,
        Err(std::env::VarError::NotPresent) => true,
        _ => anyhow::bail!("invalid PINEZIP_EXP_ZIP_POLICY; use auto or off"),
    };
    let dest_media = if auto_sync_policy {
        storage_media::classify(&parent)
    } else {
        storage_media::Media::Unknown
    };
    let effective_threads = if base.is_file() { 1 } else { threads };
    let (default_buffer, default_reserve) = zip_sync_defaults(dest_media, effective_threads);
    let buffer_kib = zip_experiment_value(
        "PINEZIP_EXP_ZIP_BUFFER_KIB",
        default_buffer,
        &[256, 1024, 4096],
    )?;
    let reserve_mib = zip_experiment_value(
        "PINEZIP_EXP_ZIP_PREALLOC_MIB",
        default_reserve,
        &[0, 16, 32, 64],
    )?;
    let early_mib = zip_experiment_value("PINEZIP_EXP_ZIP_SYNC_MIB", 0, &[0, 8, 16, 32, 64])?;
    let sync_trace = std::env::var_os("PINEZIP_EXP_ZIP_SYNC_TRACE").is_some_and(|v| v == "1");
    let reserve_start = Instant::now();
    let reserved = if reserve_mib != 0 {
        zip_preallocate::reserve_archive(tmp.as_file(), reserve_mib * 1024 * 1024)?
    } else {
        false
    };
    let reserve_ms = reserve_start.elapsed().as_secs_f64() * 1000.0;
    let mut early_sync = if early_mib != 0 {
        Some(zip_early_sync::EarlySync::new(
            tmp.as_file(),
            early_mib * 1024 * 1024,
        )?)
    } else {
        None
    };
    let pipeline_start = Instant::now();
    let mut w = ZipWriter::new(io::BufWriter::with_capacity(
        (buffer_kib * 1024) as usize,
        tmp.as_file_mut(),
    ));
    w.set_comment(comment)?;
    let mut has_file = false;
    let source_parent = base.parent().context("root")?;
    let entries = walkdir::WalkDir::new(&base).follow_links(false);
    if threads == 1 || base.is_file() {
        for entry in entries {
            let entry = entry?;
            has_file |= entry.file_type().is_file();
            write_zip_entry_impl(
                &mut w,
                &entry,
                source_parent,
                name_encoding,
                control,
                password,
                None,
            )?;
            if let Some(sync) = &mut early_sync {
                sync.maybe_schedule()?;
            }
        }
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()?;
        // Limit outstanding parts by count and memory. Start the next compression
        // as soon as the oldest part has been merged; do not wait at a batch barrier.
        let window = threads * 2;
        let spool_limit = (64 * 1024 * 1024 / window).clamp(512 * 1024, 8 * 1024 * 1024);
        // EXP-HDD-01: separate the read stage for rotational source volumes.
        let src_media = storage_media::classify(&base);
        let prefetch = match std::env::var("PINEZIP_HDD_PREFETCH").as_deref() {
            Ok("on") => true,
            Ok("off") => false,
            Ok("auto") | Err(std::env::VarError::NotPresent) => {
                src_media == storage_media::Media::Rotational
            }
            _ => false,
        };
        let prefetch_limit = (64 * 1024 * 1024 / window).min(8 * 1024 * 1024);
        if matches!(std::env::var("PINEZIP_HDD_TRACE").as_deref(), Ok("1")) {
            eprintln!(
                "PINEZIP_HDD_EXPERIMENT media={src_media:?} prefetch={prefetch} limit_bytes={prefetch_limit}"
            );
        }
        let parent = &parent;
        let mut entries = entries.into_iter();
        pool.in_place_scope(|scope| -> Result<()> {
            let mut pending = std::collections::VecDeque::with_capacity(window);
            let mut exhausted = false;
            let mut deferred_large = None;
            loop {
                control.check()?;
                while pending.len() < window && !exhausted {
                    // A large entry cannot fit the bounded prefetch buffer. Drain earlier
                    // entries, stream the large file on the coordinator, then resume.
                    if let Some(entry) = deferred_large.take() {
                        if !pending.is_empty() {
                            deferred_large = Some(entry);
                            break;
                        }
                        write_zip_entry_impl(
                            &mut w,
                            &entry,
                            source_parent,
                            name_encoding,
                            control,
                            password,
                            None,
                        )?;
                        if let Some(sync) = &mut early_sync {
                            sync.maybe_schedule()?;
                        }
                        continue;
                    }
                    let Some(entry) = entries.next() else {
                        exhausted = true;
                        break;
                    };
                    let entry = entry?;
                    has_file |= entry.file_type().is_file();
                    let prefetched = if prefetch && entry.file_type().is_file() {
                        match prefetch_zip_entry(&entry, source_parent, prefetch_limit, control)? {
                            Some(bytes) => Some(bytes),
                            None => {
                                deferred_large = Some(entry);
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    let (tx, rx) = std::sync::mpsc::channel();
                    pending.push_back(rx);
                    scope.spawn(move |_| {
                        let result = (|| -> Result<_> {
                            let mut part =
                                ZipWriter::new(tempfile::spooled_tempfile_in(spool_limit, parent));
                            write_zip_entry_impl(
                                &mut part,
                                &entry,
                                source_parent,
                                name_encoding,
                                control,
                                password,
                                prefetched,
                            )?;
                            Ok(part.finish_into_readable()?)
                        })();
                        let _ = tx.send(result);
                    });
                }
                let Some(rx) = pending.pop_front() else {
                    break;
                };
                let part = rx.recv().context("ZIP worker disconnected")??;
                control.check()?;
                w.merge_archive(part)?;
                if let Some(sync) = &mut early_sync {
                    sync.maybe_schedule()?;
                }
            }
            Ok(())
        })?;
    }
    ensure!(password.is_none() || has_file, "no files to encrypt");
    let file = w.finish()?.into_inner().map_err(|err| err.into_error())?;
    if name_encoding != ZipNameEncoding::Utf8 {
        zip_mbcs::clear_utf8_flags_in_zip(file)?;
    }
    let pipeline_ms = pipeline_start.elapsed().as_secs_f64() * 1000.0;
    let join_start = Instant::now();
    if let Some(sync) = &mut early_sync {
        sync.finish()?;
    }
    let join_ms = join_start.elapsed().as_secs_f64() * 1000.0;
    drop(early_sync);
    control.check()?;
    let final_sync_start = Instant::now();
    file.sync_all()?;
    let final_sync_ms = final_sync_start.elapsed().as_secs_f64() * 1000.0;
    control.check()?;
    tmp.persist_noclobber(to)?;
    if sync_trace {
        eprintln!(
            "PINEZIP_ZIP_SYNC_EXPERIMENT media={dest_media:?} effective_threads={effective_threads} auto={auto_sync_policy} buffer_kib={buffer_kib} reserve_mib={reserve_mib} reserved={reserved} early_mib={early_mib} reserve_ms={reserve_ms:.3} pipeline_ms={pipeline_ms:.3} join_ms={join_ms:.3} final_sync_ms={final_sync_ms:.3}"
        );
    }
    Ok(())
}

fn zip_sync_defaults(media: storage_media::Media, effective_threads: usize) -> (u64, u64) {
    match (media, effective_threads) {
        (storage_media::Media::Rotational, 1) => (4096, 0),
        (storage_media::Media::Rotational, 4) => (256, 64),
        _ => (256, 0),
    }
}

#[cfg(test)]
#[test]
fn zip_sync_adaptive_defaults_are_conservative() {
    use storage_media::Media;
    assert_eq!(zip_sync_defaults(Media::Rotational, 1), (4096, 0));
    assert_eq!(zip_sync_defaults(Media::Rotational, 4), (256, 64));
    for n in [2, 3, 5, 8, 16, 64] {
        assert_eq!(zip_sync_defaults(Media::Rotational, n), (256, 0));
    }
    for medium in [Media::NonRotational, Media::Unknown] {
        for n in [1, 4, 8] {
            assert_eq!(zip_sync_defaults(medium, n), (256, 0));
        }
    }
}

fn zip_experiment_value(key: &str, default: u64, allowed: &[u64]) -> Result<u64> {
    let value = match std::env::var(key) {
        Ok(value) => value
            .parse::<u64>()
            .context("invalid ZIP experiment setting")?,
        Err(std::env::VarError::NotPresent) => default,
        Err(err) => return Err(err.into()),
    };
    ensure!(
        allowed.contains(&value),
        "unsupported ZIP experiment setting {key}={value}"
    );
    Ok(value)
}

// Bounded source read. If the entry is large (or grew during the read),
// use the ordered streaming fallback. No file data is written here.
fn prefetch_zip_entry(
    entry: &walkdir::DirEntry,
    source_parent: &Path,
    limit: usize,
    control: TaskControl<'_>,
) -> Result<Option<Vec<u8>>> {
    control.check()?;
    policy!(entry.file_type().is_file(), "special file");
    let name = entry
        .path()
        .strip_prefix(source_parent)?
        .to_str()
        .context("non Unicode")?
        .replace('\\', "/");
    safe(&name)?;
    let mut input = File::open(entry.path())?;
    let len = input.metadata()?.len();
    if len > limit as u64 {
        return Ok(None);
    }
    let mut bytes = vec![0u8; len as usize];
    let mut offset = 0;
    while offset < bytes.len() {
        control.check()?;
        let end = (offset + (64 << 10)).min(bytes.len());
        let count = input.read(&mut bytes[offset..end])?;
        if count == 0 {
            break;
        }
        offset += count;
    }
    control.check()?;
    if offset != bytes.len() {
        return Ok(None);
    }
    let mut extra = [0u8; 1];
    if input.read(&mut extra)? != 0 {
        return Ok(None);
    }
    Ok(Some(bytes))
}

pub(crate) fn write_zip_entry(
    writer: &mut ZipWriter<impl Write + io::Seek>,
    entry: &walkdir::DirEntry,
    source_parent: &Path,
    name_encoding: ZipNameEncoding,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<()> {
    write_zip_entry_impl(
        writer,
        entry,
        source_parent,
        name_encoding,
        TaskControl {
            cancel,
            pause: None,
        },
        password,
        None,
    )
}

fn write_zip_entry_impl(
    writer: &mut ZipWriter<impl Write + io::Seek>,
    entry: &walkdir::DirEntry,
    source_parent: &Path,
    name_encoding: ZipNameEncoding,
    control: TaskControl<'_>,
    password: Option<&[u8]>,
    prefetched: Option<Vec<u8>>,
) -> Result<()> {
    control.check()?;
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
                    .compression_method(zip::CompressionMethod::Stored)
                    .unix_permissions(0o755)
                    .name(&raw_dir),
            )?;
        }
        return Ok(());
    }
    policy!(entry.file_type().is_file(), "special file");
    let (mut input, len): (Box<dyn Read>, u64) = match prefetched {
        Some(bytes) => {
            let len = bytes.len() as u64;
            (Box::new(io::Cursor::new(bytes)), len)
        }
        None => {
            let file = File::open(entry.path())?;
            let len = file.metadata()?.len();
            (Box::new(file), len)
        }
    };
    let options = match password {
        Some(secret) => options.with_aes_encryption_bytes(zip::AesMode::Aes256, secret),
        None => options,
    };
    let options = options.large_file(len >= 0xffff_ffff);
    if name_encoding == ZipNameEncoding::Utf8 {
        writer.start_file(name, options)?;
    } else {
        let raw_file = zip_mbcs::encode_zip_name(&name, name_encoding)?;
        writer.start_file_with_options(options.name(&raw_file))?;
    }
    let mut buf = [0u8; 64 << 10];
    loop {
        control.check()?;
        let count = input.read(&mut buf)?;
        if count == 0 {
            return Ok(());
        }
        writer.write_all(&buf[..count])?;
    }
}

fn copy_checked(
    e: &Entry,
    r: &mut dyn Read,
    mut out: impl Write,
    buf: &mut [u8],
    check: &dyn Fn() -> Result<()>,
    mut advance: impl FnMut(usize),
) -> Result<()> {
    let mut crc = e.zip_method.is_none().then(crc32fast::Hasher::new);
    let mut count = 0;
    loop {
        check()?;
        let n = r.read(buf).map_err(|e| {
            let kind = Status::read_error(&e);
            anyhow::Error::new(e).context(kind)
        })?;
        if n == 0 {
            break;
        }
        count += n as u64;
        ensure!(
            count <= e.size,
            anyhow::anyhow!("size exceeded").context(Status::Corrupt)
        );
        if let Some(hash) = &mut crc {
            hash.update(&buf[..n]);
        }
        out.write_all(&buf[..n])?;
        advance(n);
    }
    ensure!(
        count == e.size,
        anyhow::anyhow!("short entry").context(Status::Corrupt)
    );
    ensure!(
        crc.is_none_or(|hash| hash.finalize() == e.crc),
        anyhow::anyhow!("entry CRC changed").context(Status::Corrupt)
    );
    out.flush()?;
    Ok(())
}

fn persist_numbered_sibling(
    mut tmp: tempfile::NamedTempFile,
    target: &Path,
    control: TaskControl<'_>,
) -> Result<()> {
    let parent = target.parent().context("missing parent")?;
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid file stem")?;
    let ext = target.extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        control.check()?;
        let name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(name);
        match tmp.persist_noclobber(&candidate) {
            Ok(_) => return Ok(()),
            Err(err) if transaction::is_conflict_error(&err.error, &candidate) => tmp = err.file,
            Err(err) => return Err(err.error.into()),
        }
    }
    anyhow::bail!("无法为重名文件生成唯一名称")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn fixture(names: &[&str]) -> Result<(tempfile::TempDir, PathBuf)> {
        let t = tempfile::tempdir()?;
        let p = t.path().join("包.zip");
        let mut w = ZipWriter::new(File::create(&p)?);
        for n in names {
            w.start_file(
                *n,
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )?;
            w.write_all(b"sample")?
        }
        w.finish()?;
        Ok((t, p))
    }
    #[test]
    fn paths() {
        for p in [
            "../bad", "/a", "C:/a", "a:stream", "NUL.txt", "a/COM1", "a/..", "a.", "dir//x", "x\\y",
        ] {
            assert!(safe(p).is_err(), "{p}")
        }
    }
    #[test]
    fn codecs() -> Result<()> {
        for (e, m, s) in [
            (GBK, "gbk", "图片"),
            (BIG5, "big5", "測試"),
            (SHIFT_JIS, "shift_jis", "テスト"),
            (EUC_KR, "euc-kr", "한글"),
        ] {
            let (v, _, _) = e.encode(s);
            assert_eq!(decode(&v, false, m)?.0, s);
            assert_eq!(decode(s.as_bytes(), true, m)?.0, s)
        }
        assert!(decode(&[255], true, "auto").is_err());
        Ok(())
    }
    #[test]
    fn flat() -> Result<()> {
        let (t, p) = fixture(&["a", "b"])?;
        let mut z = Archive::open(&p, "auto")?;
        assert_eq!(z.root, "包");
        z.run(None, |_| {})?;
        assert!(!t.path().join("包").exists());
        z.run(Some(t.path()), |_| {})?;
        assert_eq!(fs::read(t.path().join("包/a"))?, b"sample");
        assert!(z.run(Some(t.path()), |_| {}).is_err());
        Ok(())
    }
    #[test]
    fn extract_many_preserves_selection_and_conflict_policy() -> Result<()> {
        let (t, p) = fixture(&["组合/a/file", "组合/skip", "组合/b/file"])?;
        let mut z = Archive::open(&p, "auto")?;
        let cancel = AtomicBool::new(false);
        let mut options = RunOptions::default();
        let run = |z: &mut Archive, ids: &[usize], opts: &RunOptions<'_>| {
            z.extract_many(ids, t.path(), &cancel, opts, None, |p| {
                assert_eq!(p.total, 12)
            })
        };
        let root = t.path().join("组合");
        for bad in [&[][..], &[0, 3]] {
            assert!(run(&mut z, bad, &options).is_err());
            assert!(!root.exists());
        }
        run(&mut z, &[2, 0, 2], &options)?;
        for name in ["a/file", "b/file"] {
            assert_eq!(fs::read(root.join(name))?, b"sample");
        }
        assert!(!root.join("skip").exists());
        assert!(run(&mut z, &[0, 2], &options).is_err());
        options.conflict = ConflictPolicy::AutoRename;
        run(&mut z, &[0, 2], &options)?;
        let other = z.last_output().unwrap();
        assert_ne!(other, root);
        assert!(!other.join("skip").exists());
        assert_eq!(fs::read(other.join("a/file"))?, b"sample");
        Ok(())
    }
    #[test]
    fn extract_many_rolls_back_corruption() -> Result<()> {
        let (t, p) = fixture(&["good", "bad", "ignored"])?;
        let mut bytes = fs::read(&p)?;
        let last = bytes
            .windows(6)
            .enumerate()
            .filter(|(_, b)| *b == b"sample")
            .nth(1)
            .unwrap()
            .0;
        bytes[last] ^= 1;
        fs::write(&p, bytes)?;
        let mut z = Archive::open(&p, "auto")?;
        let cancel = AtomicBool::new(false);
        assert!(
            z.extract_many(
                &[0, 1],
                t.path(),
                &cancel,
                &RunOptions::default(),
                None,
                |_| {}
            )
            .is_err()
        );
        assert!(!t.path().join("包").exists());
        z.extract_many(
            &[0, 2],
            t.path(),
            &cancel,
            &RunOptions::default(),
            None,
            |_| {},
        )?;
        assert!(!t.path().join("包/bad").exists());
        Ok(())
    }
    #[test]
    fn tree() -> Result<()> {
        let (t, p) = fixture(&["中文/图.jpg", "中文/b"])?;
        let mut z = Archive::open(&p, "auto")?;
        assert_eq!(z.preview(0)?, b"sample");
        z.run(Some(t.path()), |_| {})?;
        assert!(t.path().join("中文/图.jpg").is_file());
        Ok(())
    }
    #[test]
    fn conflict() -> Result<()> {
        for names in [["A", "a"], ["a", "a/b"], ["ok", "../bad"]] {
            let (_t, p) = fixture(&names)?;
            assert!(Archive::open(&p, "auto").is_err())
        }
        Ok(())
    }
    #[test]
    fn corrupt() -> Result<()> {
        let (t, p) = fixture(&["a"])?;
        let mut b = fs::read(&p)?;
        let i = b.windows(6).position(|s| s == b"sample").unwrap();
        b[i] ^= 1;
        fs::write(&p, b)?;
        let mut z = Archive::open(&p, "auto")?;
        assert!(z.run(Some(t.path()), |_| {}).is_err());
        assert!(!t.path().join("包").exists());
        Ok(())
    }
    #[test]
    fn roundtrip() -> Result<()> {
        let t = tempfile::tempdir()?;
        let d = t.path().join("源码");
        fs::create_dir_all(d.join("空"))?;
        fs::write(d.join("说明.txt"), "简体中文")?;
        let p = t.path().join("a.zip");
        pack(&p, &d)?;
        let mut z = Archive::open(&p, "auto")?;
        let out = tempfile::tempdir()?;
        z.run(Some(out.path()), |_| {})?;
        assert_eq!(
            fs::read_to_string(out.path().join("源码/说明.txt"))?,
            "简体中文"
        );
        assert!(out.path().join("源码/空").is_dir());
        Ok(())
    }

    #[test]
    fn direct_here_preserves_files_created_during_extraction() -> Result<()> {
        let (dir, path) = fixture(&["a.txt"])?;
        let mut archive = Archive::open(&path, "auto")?;
        let cancel = AtomicBool::new(false);
        for (name, conflict, existing) in [
            ("reject", ConflictPolicy::Reject, false),
            ("rename", ConflictPolicy::AutoRename, false),
            ("keep-both", ConflictPolicy::AutoRename, true),
        ] {
            let out = dir.path().join(name);
            fs::create_dir(&out)?;
            let target = out.join("a.txt");
            let first = out.join("a (1).txt");
            if existing {
                fs::write(&target, b"original")?;
            }
            let competing_path = if existing { &first } else { &target };
            let options = RunOptions {
                conflict,
                ..RunOptions::default()
            };
            let mut created = false;
            let result = archive.extract_with_mode(
                &out,
                ExtractMode::DirectHere,
                &cancel,
                &options,
                None,
                1,
                None,
                |_| {
                    if !created {
                        // Synchronize with a real writer after conflict resolution, before publish.
                        std::thread::scope(|scope| {
                            scope.spawn(|| {
                                File::create_new(competing_path)
                                    .unwrap()
                                    .write_all(b"other writer")
                                    .unwrap();
                            });
                        });
                        created = true;
                    }
                },
            );
            assert!(created);
            assert_eq!(fs::read(competing_path)?, b"other writer");
            if conflict == ConflictPolicy::Reject {
                assert_eq!(Status::classify(&result.unwrap_err()), Status::Policy);
                assert_eq!(fs::read_dir(&out)?.count(), 1);
            } else {
                result?;
                if existing {
                    assert_eq!(fs::read(target)?, b"original");
                    assert_eq!(fs::read(out.join("a (2).txt"))?, b"sample");
                } else {
                    assert_eq!(fs::read(first)?, b"sample");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn direct_here_explicit_replace_updates_existing_file() -> Result<()> {
        let (dir, path) = fixture(&["a.txt"])?;
        let mut archive = Archive::open(&path, "auto")?;
        let target = dir.path().join("a.txt");
        fs::write(&target, b"existing")?;
        archive.extract_with_mode(
            dir.path(),
            ExtractMode::DirectHere,
            &AtomicBool::new(false),
            &RunOptions::default(),
            None,
            1,
            Some(&mut |_, _, _| EntryConflictAction::Replace),
            |_| {},
        )?;
        assert_eq!(fs::read(target)?, b"sample");
        Ok(())
    }

    #[test]
    fn extract_mode_direct_here_and_named_folder() -> Result<()> {
        let (t, p) = fixture(&["a.txt", "b.txt"])?;
        let mut z = Archive::open(&p, "auto")?;
        let cancel = AtomicBool::new(false);
        let opts = RunOptions::default();

        // NamedFolder forces archive stem directory
        let named_dest = t.path().join("named_out");
        fs::create_dir_all(&named_dest)?;
        let out_named = z.extract_with_mode(
            &named_dest,
            ExtractMode::NamedFolder,
            &cancel,
            &opts,
            None,
            1,
            None,
            |_| {},
        )?;
        assert_eq!(
            out_named.canonicalize()?,
            named_dest.join("包").canonicalize()?
        );
        assert_eq!(fs::read(out_named.join("a.txt"))?, b"sample");

        // DirectHere with KeepBoth and Skip
        let direct_dest = t.path().join("direct_out");
        fs::create_dir_all(&direct_dest)?;
        fs::write(direct_dest.join("a.txt"), b"existing")?;
        let mut calls = 0usize;
        let mut cb = |_path: &Path, _existing: u64, _new: u64| {
            calls += 1;
            if calls == 1 {
                EntryConflictAction::KeepBoth
            } else {
                EntryConflictAction::Skip
            }
        };
        z.extract_with_mode(
            &direct_dest,
            ExtractMode::DirectHere,
            &cancel,
            &opts,
            None,
            1,
            Some(&mut cb),
            |_| {},
        )?;
        assert_eq!(fs::read(direct_dest.join("a.txt"))?, b"existing");
        assert_eq!(fs::read(direct_dest.join("a (1).txt"))?, b"sample");
        assert_eq!(fs::read(direct_dest.join("b.txt"))?, b"sample");
        Ok(())
    }
}
