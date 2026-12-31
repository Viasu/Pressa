//! Safe external viewing/editing sessions with change detection, recovery backups,
//! and verified write-back into editable ZIP archives.
use crate::{
    Archive, RunOptions, Status, checkpoint, copy_checked, digest_hex, motw, transaction,
    zip_edit::{self, EditSummary, ZipChangeSet},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Configured external viewer and editor executables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalTools {
    pub editor: Option<PathBuf>,
    pub image_viewer: Option<PathBuf>,
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn app_data_root() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA")
            && !dir.is_empty()
        {
            return Ok(PathBuf::from(dir).join("PineZip"));
        }
        Ok(std::env::temp_dir().join("PineZip"))
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
            && !dir.is_empty()
        {
            return Ok(PathBuf::from(dir).join("pinezip"));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home).join(".config").join("pinezip"));
        }
        Ok(std::env::temp_dir().join("pinezip"))
    }
}

fn config_path() -> Result<PathBuf> {
    Ok(app_data_root()?.join("external-tools.json"))
}

impl ExternalTools {
    /// Load external tool configuration from the default per-user config file.
    pub fn load() -> Self {
        let Ok(path) = config_path() else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    /// Load external tool configuration from an explicit path.
    pub fn load_from(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            return Self::default();
        };
        let editor = val
            .get("editor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let image_viewer = val
            .get("image_viewer")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self {
            editor,
            image_viewer,
        }
    }

    /// Atomically persist external tool configuration to the default per-user config file.
    pub fn save(&self) -> Result<()> {
        let path = config_path()?;
        self.save_to(&path)
    }

    /// Atomically persist external tool configuration to an explicit path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .context("无法确定配置目录")?;
        fs::create_dir_all(parent)?;
        let payload = json!({
            "editor": self.editor.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "image_viewer": self.image_viewer.as_ref().map(|p| p.to_string_lossy().into_owned()),
        });
        let data = serde_json::to_vec_pretty(&payload)?;
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("random failed: {e}"))?;
        let tmp_path = parent.join(format!(".external-tools-{}.tmp", digest_hex(random)));
        let res = (|| -> Result<()> {
            let mut file = File::create_new(&tmp_path)?;
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            transaction::replace_file(&tmp_path, path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        res
    }

    /// Validate that `path` exists, is a regular file (not a symlink or reparse point),
    /// and return its canonicalized path.
    pub fn validate_executable(path: &Path) -> Result<PathBuf> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("无法访问外部程序: {}", path.display()))?;
        policy!(
            !is_symlink_or_reparse(&meta),
            "拒绝启动符号链接或重解析点程序: {}",
            path.display()
        );
        policy!(
            meta.is_file(),
            "外部程序路径不是常规文件: {}",
            path.display()
        );
        path.canonicalize()
            .with_context(|| format!("无法规范化外部程序路径: {}", path.display()))
    }

    /// Spawn `program` with `file` passed as a single separate argument (no shell).
    pub fn launch_external(program: &Path, file: &Path) -> Result<Child> {
        let exe = Self::validate_executable(program)?;
        Command::new(&exe)
            .arg(file)
            .spawn()
            .with_context(|| format!("无法启动外部程序: {}", exe.display()))
    }
}

/// Change-detection state for an active [`EditSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    Unchanged,
    Pending,
    ReadyToWriteBack { sha256: String },
}

/// Outcome of a successful [`EditSession::write_back`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteBackResult {
    pub summary: EditSummary,
    pub backup_path: PathBuf,
    pub new_file_sha256: String,
}

fn is_transient_io_error(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::NotFound {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(32 | 33)) {
        // ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
        return true;
    }
    false
}

fn sha256_file(path: &Path, cancel: &AtomicBool) -> Result<String> {
    sha256_reader(&File::open(path)?, cancel)
}

fn sha256_reader(mut file: &File, cancel: &AtomicBool) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 << 10];
    loop {
        checkpoint(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(digest_hex(hasher.finalize()))
}

fn create_session_dir(subdir: &str) -> Result<PathBuf> {
    let root = app_data_root()?.join(subdir);
    fs::create_dir_all(&root)?;
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("random failed: {e}"))?;
    let dir = root.join(format!("session-{}", digest_hex(random)));
    fs::create_dir(&dir)?;
    Ok(dir)
}

fn extract_single_entry(
    archive: &mut Archive,
    entry_index: usize,
    dir: &Path,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<PathBuf> {
    let check = || checkpoint(cancel);
    check()?;
    archive.source.check()?;
    let items = archive.items().clone();
    let entry = items.get(entry_index).context("条目不存在")?;
    policy!(
        !entry.dir && !archive.is_link(entry_index),
        "不能打开目录或链接条目"
    );
    let leaf = Path::new(&entry.name)
        .file_name()
        .context("条目缺少有效文件名")?;
    crate::safe(leaf.to_str().context("条目文件名不是 UTF-8")?)?;
    let file_path = dir.join(leaf);
    let reserve = RunOptions::default().reserve_bytes;
    policy!(
        transaction::available(dir)?.saturating_sub(reserve) >= entry.size,
        "临时卷空间不足"
    );
    let zone = motw::read_zone(&archive.source.path)?;
    let mut buf = vec![0u8; 131072];
    let mut extracted = false;
    archive.backend.visit(
        &archive.source,
        &items,
        Some(entry_index),
        password,
        &check,
        |i, r| {
            check()?;
            let e = &items[i];
            if i != entry_index {
                return copy_checked(e, r, io::sink(), &mut buf, &check, |_| {});
            }
            copy_checked(
                e,
                r,
                File::create_new(&file_path)?,
                &mut buf,
                &check,
                |_| {},
            )?;
            extracted = true;
            Ok(())
        },
    )?;
    ensure!(extracted, Status::Corrupt);
    if let Some(zone) = &zone {
        let _ = motw::write_zone(&file_path, zone)?;
    }
    archive.source.check()?;
    Ok(file_path)
}

/// Temporary extraction of a single entry for external viewing without write-back.
pub struct ViewSession {
    dir: PathBuf,
    pub file_path: PathBuf,
}

impl ViewSession {
    /// Extract a single unencrypted file entry into a private session directory.
    pub fn open(archive: &mut Archive, entry_index: usize, cancel: &AtomicBool) -> Result<Self> {
        checkpoint(cancel)?;
        archive.source.check()?;
        policy!(
            !archive.has_session_password(),
            "加密文件不支持外部只读打开，请使用解压功能"
        );
        let entry = archive.items().get(entry_index).context("条目不存在")?;
        policy!(!entry.dir, "不能打开目录条目");
        policy!(
            entry.zip_method != Some(99),
            "加密文件不支持外部只读打开，请使用解压功能"
        );
        Self::open_with_password(archive, entry_index, cancel, None)
    }

    /// Stage an entry using the same archive unlock flow as an internal preview.
    pub fn open_with_password(
        archive: &mut Archive,
        entry_index: usize,
        cancel: &AtomicBool,
        password: Option<&[u8]>,
    ) -> Result<Self> {
        let dir = create_session_dir("EditSessions")?;
        match extract_single_entry(archive, entry_index, &dir, cancel, password) {
            Ok(file_path) => Ok(Self { dir, file_path }),
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                Err(err)
            }
        }
    }
}

impl Drop for ViewSession {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

type FileFingerprint = (u64, Option<SystemTime>, String);

/// Managed external-edit session for a single entry in an editable ZIP archive.
pub struct EditSession {
    session_dir: PathBuf,
    archive_path: PathBuf,
    entry_index: usize,
    entry_name: String,
    file_path: PathBuf,
    backup_dir: PathBuf,
    backup_path: Option<PathBuf>,
    last_written_sha256: String,
    last_archive_length: u64,
    last_archive_modified: SystemTime,
    last_archive_sha256: String,
    pending_fingerprint: Option<(FileFingerprint, Instant)>,
    writebacks: usize,
}

impl EditSession {
    /// Open an edit session by extracting `entry_index` to a private temp directory
    /// and recording baselines for both the extracted file and the original archive.
    pub fn open(archive: &mut Archive, entry_index: usize, cancel: &AtomicBool) -> Result<Self> {
        checkpoint(cancel)?;
        archive.source.check()?;
        policy!(
            !archive.is_volume_archive()
                && zip_edit::can_edit(&archive.source.path, archive.format(), archive.items()),
            "当前归档不支持外部编辑回写"
        );
        let entry = archive.items().get(entry_index).context("条目不存在")?;
        policy!(!entry.dir, "不能外部编辑目录条目");
        let entry_name = entry.name.clone();
        let archive_path = archive.source.path.clone();
        let archive_meta = fs::metadata(&archive_path)?;
        let last_archive_length = archive_meta.len();
        let last_archive_modified = archive_meta.modified()?;
        let last_archive_sha256 = sha256_file(&archive_path, cancel)?;

        let session_dir = create_session_dir("EditSessions")?;
        let file_path = match extract_single_entry(archive, entry_index, &session_dir, cancel, None)
        {
            Ok(p) => p,
            Err(err) => {
                let _ = fs::remove_dir_all(&session_dir);
                return Err(err);
            }
        };
        let last_written_sha256 = match sha256_file(&file_path, cancel) {
            Ok(h) => h,
            Err(err) => {
                let _ = fs::remove_dir_all(&session_dir);
                return Err(err);
            }
        };
        let backup_dir = app_data_root()?.join("EditBackups");

        Ok(Self {
            session_dir,
            archive_path,
            entry_index,
            entry_name,
            file_path,
            backup_dir,
            backup_path: None,
            last_written_sha256,
            last_archive_length,
            last_archive_modified,
            last_archive_sha256,
            pending_fingerprint: None,
            writebacks: 0,
        })
    }

    pub fn archive_path(&self) -> &Path {
        &self.archive_path
    }

    pub fn entry_index(&self) -> usize {
        self.entry_index
    }

    pub fn entry_name(&self) -> &str {
        &self.entry_name
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn backup_path(&self) -> Option<&Path> {
        self.backup_path.as_deref()
    }

    pub fn writebacks(&self) -> usize {
        self.writebacks
    }

    /// Poll the extracted file for changes, supporting both in-place saves and
    /// atomic temp-rename replacements.
    pub fn poll_change(&mut self, debounce: Duration) -> Result<SessionState> {
        let meta = match fs::symlink_metadata(&self.file_path) {
            Ok(m) => m,
            Err(e) if is_transient_io_error(&e) => {
                self.pending_fingerprint = None;
                return Ok(SessionState::Pending);
            }
            Err(e) => return Err(e.into()),
        };
        policy!(
            !is_symlink_or_reparse(&meta),
            "会话文件被替换为符号链接或重解析点"
        );
        policy!(meta.is_file(), "会话文件不是常规文件");
        let len = meta.len();
        let modified = meta.modified().ok();
        let sha256 = match sha256_file(&self.file_path, &AtomicBool::new(false)) {
            Ok(h) => h,
            Err(e) => {
                if let Some(io_err) = e.downcast_ref::<io::Error>()
                    && (is_transient_io_error(io_err)
                        || io_err.kind() == ErrorKind::PermissionDenied)
                {
                    return Ok(SessionState::Pending);
                }
                return Err(e);
            }
        };
        if sha256 == self.last_written_sha256 {
            self.pending_fingerprint = None;
            return Ok(SessionState::Unchanged);
        }
        let fp = (len, modified, sha256);
        match &self.pending_fingerprint {
            Some((prev, first_seen)) if prev == &fp => {
                if first_seen.elapsed() >= debounce {
                    Ok(SessionState::ReadyToWriteBack { sha256: fp.2 })
                } else {
                    Ok(SessionState::Pending)
                }
            }
            _ => {
                self.pending_fingerprint = Some((fp, Instant::now()));
                Ok(SessionState::Pending)
            }
        }
    }

    fn ensure_backup(&mut self, cancel: &AtomicBool) -> Result<PathBuf> {
        if let Some(existing) = &self.backup_path {
            return Ok(existing.clone());
        }
        fs::create_dir_all(&self.backup_dir)?;
        let stem = self
            .archive_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("archive");
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("random failed: {e}"))?;
        let backup_target = self.backup_dir.join(format!(
            "{stem}-{unix_secs}-{}.backup.zip",
            digest_hex(random)
        ));

        let mut tmp = tempfile::NamedTempFile::new_in(&self.backup_dir)?;
        let mut src = File::open(&self.archive_path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 << 10];
        loop {
            checkpoint(cancel)?;
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tmp.as_file_mut().write_all(&buf[..n])?;
        }
        tmp.as_file().sync_all()?;
        let backup_sha = digest_hex(hasher.finalize());
        policy!(
            backup_sha == self.last_archive_sha256,
            "原归档在创建备份期间发生变化，已中止回写"
        );
        tmp.persist_noclobber(&backup_target)?;
        self.backup_path = Some(backup_target.clone());
        Ok(backup_target)
    }

    /// Safely write the edited file back into `archive`.
    ///
    /// Aborts with [`Status::Policy`] if the original archive has been modified externally
    /// since the session opened or since the previous write-back. Creates a verified
    /// recovery backup before the first write-back and retains it across saves.
    pub fn write_back(
        &mut self,
        archive: Box<Archive>,
        mode: &str,
        overrides: &HashMap<usize, String>,
        cancel: &AtomicBool,
        options: &RunOptions<'_>,
    ) -> (Option<Box<Archive>>, Result<WriteBackResult>) {
        if let Err(err) = archive.source.check() {
            return (Some(archive), Err(err));
        }
        let baseline_ok = (|| -> Result<bool> {
            let meta = fs::metadata(&self.archive_path)?;
            if meta.len() != self.last_archive_length
                || meta.modified()? != self.last_archive_modified
            {
                return Ok(false);
            }
            let current_sha = sha256_file(&self.archive_path, cancel)?;
            Ok(current_sha == self.last_archive_sha256)
        })();
        match baseline_ok {
            Ok(true) => {}
            Ok(false) => {
                return (
                    Some(archive),
                    Err(anyhow::anyhow!("原归档已被外部修改，已中止回写以保护原包")
                        .context(Status::Policy)),
                );
            }
            Err(err) => return (Some(archive), Err(err)),
        }

        let new_file_sha256 = match sha256_file(&self.file_path, cancel) {
            Ok(h) => h,
            Err(err) => return (Some(archive), Err(err)),
        };

        let backup_path = match self.ensure_backup(cancel) {
            Ok(p) => p,
            Err(err) => return (Some(archive), Err(err)),
        };

        let mut changes = ZipChangeSet::default();
        if let Err(err) =
            changes.set_replace_entry(archive.items(), self.entry_index, self.file_path.clone())
        {
            return (Some(archive), Err(err));
        }

        let (returned, apply_res) = zip_edit::apply_with_prepared(
            archive,
            &changes,
            mode,
            overrides,
            cancel,
            options,
            |prepared| {
                let meta = fs::metadata(prepared)?;
                let sha256 = sha256_file(prepared, cancel)?;
                Ok((meta.len(), meta.modified()?, sha256))
            },
        );
        let (summary, (length, modified, sha256)) = match apply_res {
            Ok(prepared) => prepared,
            Err(err) => return (returned, Err(err)),
        };

        self.last_archive_length = length;
        self.last_archive_modified = modified;
        self.last_archive_sha256 = sha256;
        self.last_written_sha256 = new_file_sha256.clone();
        self.pending_fingerprint = None;
        self.writebacks += 1;

        (
            returned,
            Ok(WriteBackResult {
                summary,
                backup_path,
                new_file_sha256,
            }),
        )
    }
}

impl EditSession {
    /// Remove only the exact working copy already committed to the archive.
    /// A changed, missing or busy file may be part of an editor's atomic save.
    fn cleanup_synced_copy(&self) -> Result<()> {
        #[cfg(windows)]
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        #[cfg(windows)]
        use windows_sys::Win32::{
            Foundation::GENERIC_READ,
            Storage::FileSystem::{
                DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FileDispositionInfo,
                SetFileInformationByHandle,
            },
        };

        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        options
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let meta = fs::symlink_metadata(&self.file_path)?;
        ensure!(meta.is_file() && !is_symlink_or_reparse(&meta));
        let file = options.open(&self.file_path)?;
        ensure!(!is_symlink_or_reparse(&file.metadata()?));
        ensure!(sha256_reader(&file, &AtomicBool::new(false))? == self.last_written_sha256);
        #[cfg(windows)]
        {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: mark the same exclusive handle we hashed, while info is live.
            let ok = unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of_val(&info) as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        #[cfg(not(windows))]
        {
            ensure!(
                same_file::Handle::from_file(file.try_clone()?)?
                    == same_file::Handle::from_path(&self.file_path)?
            );
            fs::remove_file(&self.file_path)?;
        }
        drop(file);
        // Never recursively delete other files the editor may still be saving.
        fs::remove_dir(&self.session_dir)?;
        Ok(())
    }
}

impl Drop for EditSession {
    fn drop(&mut self) {
        let _ = self.cleanup_synced_copy();
    }
}
