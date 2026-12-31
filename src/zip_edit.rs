//! Safe changeset-based ZIP editing and comment editing.
//!
//! Unchanged entries are copied as raw compressed streams without re-compression.
//! Renamed entries without a Unicode Path extra field (`0x7075`) are also raw-copied
//! via `raw_copy_file_rename`; renamed entries carrying `0x7075` are re-encoded with
//! the same compression method (Stored or Deflated) so no stale extra field remains.
use crate::{
    Archive, Entry, Format, RunOptions, Status, checkpoint,
    format::Backend,
    index::{Index, MAX_FILE},
    motw, safe, transaction,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

/// A filesystem path to add into a ZIP archive under `target_name`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZipAdd {
    pub source: PathBuf,
    pub target_name: String,
}

/// Pending edits to apply atomically to a ZIP archive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZipChangeSet {
    pub deletes: BTreeSet<usize>,
    pub renames: BTreeMap<usize, String>,
    pub replaces: BTreeMap<usize, PathBuf>,
    pub adds: Vec<ZipAdd>,
    pub comment: Option<String>,
}

/// Summary of an applied ZIP edit transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditSummary {
    pub copied_raw: usize,
    pub reencoded_renamed: usize,
    pub replaced: usize,
    pub deleted: usize,
    pub renamed: usize,
    pub added: usize,
    pub comment_updated: bool,
}

impl ZipChangeSet {
    pub fn is_empty(&self) -> bool {
        self.deletes.is_empty()
            && self.renames.is_empty()
            && self.replaces.is_empty()
            && self.adds.is_empty()
            && self.comment.is_none()
    }

    pub fn pending_count(&self) -> usize {
        self.deletes.len()
            + self.renames.len()
            + self.replaces.len()
            + self.adds.len()
            + usize::from(self.comment.is_some())
    }

    /// Move encoding overrides to the new indices of entries copied with their original names.
    pub fn remap_overrides(
        &self,
        entry_count: usize,
        overrides: &HashMap<usize, String>,
    ) -> HashMap<usize, String> {
        if overrides.is_empty() {
            return HashMap::new();
        }
        (0..entry_count)
            .filter(|index| !self.deletes.contains(index))
            .enumerate()
            .filter_map(|(new, old)| {
                if self.renames.contains_key(&old) || self.replaces.contains_key(&old) {
                    return None;
                }
                overrides.get(&old).map(|mode| (new, mode.clone()))
            })
            .collect()
    }

    /// Mark an entry (and its subtree if it is a directory) for deletion,
    /// clearing any pending renames and replaces on the deleted indices.
    pub fn mark_delete_entry(&mut self, items: &[Entry], index: usize) {
        let Some(entry) = items.get(index) else {
            return;
        };
        self.deletes.insert(index);
        self.renames.remove(&index);
        self.replaces.remove(&index);
        if entry.dir {
            let prefix = format!("{}/", entry.name);
            for (i, other) in items.iter().enumerate() {
                if other.name.starts_with(&prefix) {
                    self.deletes.insert(i);
                    self.renames.remove(&i);
                    self.replaces.remove(&i);
                }
            }
        }
    }

    /// Remove an entry (and its subtree if it is a directory) from the deletion set.
    pub fn unmark_delete_entry(&mut self, items: &[Entry], index: usize) {
        let Some(entry) = items.get(index) else {
            return;
        };
        self.deletes.remove(&index);
        if entry.dir {
            let prefix = format!("{}/", entry.name);
            for (i, other) in items.iter().enumerate() {
                if other.name.starts_with(&prefix) {
                    self.deletes.remove(&i);
                }
            }
        }
    }

    /// Stage a rename for an entry (and its subtree if it is a directory).
    /// Normalizes `\` to `/`, trims trailing `/`, and validates path safety.
    pub fn set_rename_entry(
        &mut self,
        items: &[Entry],
        index: usize,
        new_name: &str,
    ) -> Result<()> {
        let entry = items.get(index).context("条目不存在")?;
        policy!(
            !self.deletes.contains(&index),
            "条目已标记删除，不能同时重命名"
        );
        let normalized = normalize_target_name(new_name)?;
        if normalized == entry.name {
            self.renames.remove(&index);
            if entry.dir {
                let prefix = format!("{}/", entry.name);
                for (i, other) in items.iter().enumerate() {
                    if other.name.starts_with(&prefix) {
                        self.renames.remove(&i);
                    }
                }
            }
            return Ok(());
        }
        let mut updates = vec![(index, normalized.clone())];
        if entry.dir {
            let prefix = format!("{}/", entry.name);
            for (i, other) in items.iter().enumerate() {
                if let Some(rest) = other.name.strip_prefix(&prefix) {
                    if self.deletes.contains(&i) {
                        continue;
                    }
                    let child_target = format!("{normalized}/{rest}");
                    safe(&child_target)?;
                    updates.push((i, child_target));
                }
            }
        }
        for (i, target) in updates {
            self.renames.insert(i, target);
        }
        Ok(())
    }

    /// Queue a local file to replace the contents of an existing file entry.
    pub fn set_replace_entry(
        &mut self,
        items: &[Entry],
        index: usize,
        source: PathBuf,
    ) -> Result<()> {
        let entry = items.get(index).context("条目不存在")?;
        policy!(!entry.dir, "不能替换目录条目");
        policy!(
            !self.deletes.contains(&index),
            "条目已标记删除，不能同时替换"
        );
        self.replaces.insert(index, source);
        Ok(())
    }

    /// Queue a local file or directory to be added at `target_name`.
    pub fn add_path(&mut self, source: PathBuf, target_name: impl Into<String>) -> Result<()> {
        let target_name = normalize_target_name(&target_name.into())?;
        self.adds.push(ZipAdd {
            source,
            target_name,
        });
        Ok(())
    }
}

fn normalize_target_name(raw: &str) -> Result<String> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    safe(trimmed)?;
    Ok(trimmed.to_owned())
}

/// Returns `true` for signed ZIP container formats (`.apk`, `.jar`, `.xpi`) or
/// any archive containing a JAR signature file under `META-INF/`.
pub fn is_signed_zip(path: &Path, items: &[Entry]) -> bool {
    if let Some(ext) = path.extension().and_then(|s| s.to_str())
        && (ext.eq_ignore_ascii_case("apk")
            || ext.eq_ignore_ascii_case("jar")
            || ext.eq_ignore_ascii_case("xpi"))
    {
        return true;
    }
    items.iter().any(|e| {
        let upper = e.name.replace('\\', "/").to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("META-INF/")
            && !rest.contains('/')
        {
            return rest.ends_with(".SF")
                || rest.ends_with(".RSA")
                || rest.ends_with(".DSA")
                || rest.ends_with(".EC");
        }
        false
    })
}

/// Returns `true` iff this archive can be safely edited in-place via `apply`.
pub fn can_edit(path: &Path, format: Format, items: &[Entry]) -> bool {
    format == Format::Zip
        && !is_signed_zip(path, items)
        && !items
            .iter()
            .any(|e| e.zip_method == Some(99) || !matches!(e.zip_method, Some(0 | 8)))
}

fn has_unicode_path_extra(mut extra: &[u8]) -> bool {
    while extra.len() >= 4 {
        let id = u16::from_le_bytes([extra[0], extra[1]]);
        let len = u16::from_le_bytes([extra[2], extra[3]]) as usize;
        if id == 0x7075 {
            return true;
        }
        let Some(rest) = extra.get(4 + len..) else {
            break;
        };
        extra = rest;
    }
    false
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

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct StagedAdd {
    source: PathBuf,
    target_name: String,
    dir: bool,
    size: u64,
}

struct PreparedEdit {
    guard: TempFileGuard,
    tmp_path: PathBuf,
    summary: EditSummary,
}

fn temp_edit_path(parent: &Path) -> Result<PathBuf> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("random failed: {e}"))?;
    let name = format!(".pinezip-edit-{}.tmp", crate::digest_hex(random));
    Ok(parent.join(name))
}

/// Apply `changes` atomically to `archive`.
///
/// On any error before replacing the source file on disk, returns `(Some(archive), Err(err))`
/// so the caller retains the untouched live `Archive` handle. On success, returns
/// `(None, Ok(summary))` after replacing the archive in place.
pub fn apply(
    archive: Box<Archive>,
    changes: &ZipChangeSet,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
    options: &RunOptions<'_>,
) -> (Option<Box<Archive>>, Result<EditSummary>) {
    let (archive, result) =
        apply_with_prepared(archive, changes, mode, overrides, cancel, options, |_| {
            Ok(())
        });
    (archive, result.map(|(summary, ())| summary))
}

/// Read any additional state from the validated temporary archive before publication.
pub(crate) fn apply_with_prepared<T>(
    mut archive: Box<Archive>,
    changes: &ZipChangeSet,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
    options: &RunOptions<'_>,
    inspect: impl FnOnce(&Path) -> Result<T>,
) -> (Option<Box<Archive>>, Result<(EditSummary, T)>) {
    let start = Instant::now();
    match apply_inner(&mut archive, changes, mode, overrides, cancel, options) {
        Ok(prepared) => {
            let inspected = match inspect(&prepared.tmp_path) {
                Ok(state) => state,
                Err(err) => return (Some(archive), Err(err)),
            };
            let source_path = archive.source.path.clone();
            let ready_to_commit = archive.source.check().and_then(|()| {
                checkpoint(cancel)?;
                policy!(
                    !options
                        .timeout
                        .is_some_and(|limit| start.elapsed() >= limit),
                    "task timed out"
                );
                Ok(())
            });
            if let Err(err) = ready_to_commit {
                return (Some(archive), Err(err));
            }
            // Release ZipArchive<File> and same_file::Handle before replacing on Windows.
            drop(archive);
            if let Err(err) = transaction::replace_file(&prepared.tmp_path, &source_path) {
                return (None, Err(err.into()));
            }
            prepared.guard.disarm();
            (None, Ok((prepared.summary, inspected)))
        }
        Err(err) => (Some(archive), Err(err)),
    }
}

fn apply_inner(
    archive: &mut Archive,
    changes: &ZipChangeSet,
    mode: &str,
    overrides: &HashMap<usize, String>,
    cancel: &AtomicBool,
    options: &RunOptions<'_>,
) -> Result<PreparedEdit> {
    let start = Instant::now();
    let check = || -> Result<()> {
        checkpoint(cancel)?;
        policy!(
            !options
                .timeout
                .is_some_and(|limit| start.elapsed() >= limit),
            "task timed out"
        );
        Ok(())
    };
    check()?;
    policy!(!changes.is_empty(), "没有待应用的变更");
    policy!(archive.format() == Format::Zip, "仅支持编辑 ZIP 归档");
    policy!(
        !archive.is_volume_archive(),
        "分卷归档只读，合并为独立 ZIP 后可编辑"
    );
    policy!(
        !is_signed_zip(&archive.source.path, archive.items()),
        "不支持编辑已签名的 ZIP/APK/JAR/XPI 归档"
    );
    let src_meta = fs::symlink_metadata(&archive.source.path)?;
    policy!(
        !is_symlink_or_reparse(&src_meta),
        "拒绝编辑符号链接或重解析点归档"
    );
    archive.source.check()?;
    if let Some(comment) = &changes.comment {
        policy!(
            comment.len() <= u16::MAX as usize,
            "ZIP 注释超过 {} 字节",
            u16::MAX
        );
    }

    let items = archive.items().clone();
    for &idx in &changes.deletes {
        policy!(idx < items.len(), "删除索引越界: {idx}");
    }
    for (&idx, target) in &changes.renames {
        policy!(idx < items.len(), "重命名索引越界: {idx}");
        policy!(
            !changes.deletes.contains(&idx),
            "条目 {idx} 不能同时删除和重命名"
        );
        safe(target)?;
    }

    // Validate replacement sources before creating any temp file.
    let mut staged_replaces = BTreeMap::new();
    let mut added_bytes = 0u64;
    for (&idx, src) in &changes.replaces {
        check()?;
        policy!(idx < items.len(), "替换索引越界: {idx}");
        policy!(
            !changes.deletes.contains(&idx),
            "条目 {idx} 不能同时删除和替换"
        );
        policy!(!items[idx].dir, "不能替换目录条目: {idx}");
        let meta = fs::symlink_metadata(src)
            .with_context(|| format!("无法读取待替换文件: {}", src.display()))?;
        policy!(
            !is_symlink_or_reparse(&meta),
            "拒绝使用符号链接或重解析点替换: {}",
            src.display()
        );
        policy!(meta.is_file(), "拒绝使用特殊文件替换: {}", src.display());
        if let Ok(handle) = same_file::Handle::from_path(src) {
            policy!(handle != archive.source.handle, "拒绝使用归档自身替换条目");
        }
        let size = meta.len();
        policy!(size <= MAX_FILE, "待替换文件超过大小限制: {size}");
        added_bytes = added_bytes.saturating_add(size);
        staged_replaces.insert(idx, (src.clone(), size));
    }

    // Verify all existing entries use supported unencrypted methods.
    for (i, entry) in items.iter().enumerate() {
        check()?;
        policy!(entry.zip_method != Some(99), "不支持编辑加密 ZIP 条目 {i}");
        policy!(
            matches!(entry.zip_method, Some(0 | 8)),
            "不支持编辑 ZIP 压缩方法 {:?}",
            entry.zip_method
        );
    }

    // Walk and validate added paths, checking for symlinks, reparse points, and self-addition.
    let mut staged_adds = Vec::new();
    for add in &changes.adds {
        check()?;
        let base_target = normalize_target_name(&add.target_name)?;
        let root_meta = fs::symlink_metadata(&add.source)
            .with_context(|| format!("无法读取待添加路径: {}", add.source.display()))?;
        policy!(
            !is_symlink_or_reparse(&root_meta),
            "拒绝添加符号链接或重解析点: {}",
            add.source.display()
        );
        let root_canon = add.source.canonicalize()?;
        for item in walkdir::WalkDir::new(&root_canon).follow_links(false) {
            check()?;
            let entry = item?;
            let meta = fs::symlink_metadata(entry.path())?;
            policy!(
                !is_symlink_or_reparse(&meta),
                "拒绝添加符号链接或重解析点: {}",
                entry.path().display()
            );
            if let Ok(handle) = same_file::Handle::from_path(entry.path()) {
                policy!(
                    handle != archive.source.handle,
                    "拒绝将归档自身添加到归档中"
                );
            }
            let rel = entry.path().strip_prefix(&root_canon)?;
            let target_name = if rel.as_os_str().is_empty() {
                base_target.clone()
            } else {
                let rel_str = rel.to_str().context("待添加路径包含非 Unicode 字符")?;
                let combined = format!("{base_target}/{}", rel_str.replace('\\', "/"));
                normalize_target_name(&combined)?
            };
            if meta.is_dir() {
                staged_adds.push(StagedAdd {
                    source: entry.path().to_path_buf(),
                    target_name,
                    dir: true,
                    size: 0,
                });
            } else {
                policy!(
                    meta.is_file(),
                    "拒绝添加特殊文件: {}",
                    entry.path().display()
                );
                let size = meta.len();
                policy!(size <= MAX_FILE, "待添加文件超过大小限制: {size}");
                added_bytes = added_bytes.saturating_add(size);
                staged_adds.push(StagedAdd {
                    source: entry.path().to_path_buf(),
                    target_name,
                    dir: false,
                    size,
                });
            }
        }
    }

    // Pre-validate the full resulting archive index before creating any temp file.
    let mut index = Index::default();
    for (i, entry) in items.iter().enumerate() {
        check()?;
        if changes.deletes.contains(&i) {
            continue;
        }
        let mut simulated = entry.clone();
        if let Some(new_name) = changes.renames.get(&i) {
            simulated.name = new_name.clone();
        }
        if let Some((_, size)) = staged_replaces.get(&i) {
            simulated.size = *size;
        }
        index.push(simulated)?;
    }
    for add in &staged_adds {
        check()?;
        index.push(Entry {
            raw_name: add.target_name.as_bytes().to_vec().into_boxed_slice(),
            name: add.target_name.clone(),
            enc: "utf-8",
            size: add.size,
            dir: add.dir,
            crc: 0,
            zip_method: Some(if add.dir { 0 } else { 8 }),
        })?;
    }
    index.check_parents()?;

    let parent = archive
        .source
        .path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("无法确定归档所在目录")?;
    let free = transaction::available(parent)?;
    let required = archive.source.length.saturating_add(added_bytes);
    policy!(
        free.checked_sub(required)
            .is_some_and(|left| left >= options.reserve_bytes),
        "insufficient disk space: {free} available, {required} required, {} reserve",
        options.reserve_bytes
    );

    // Check encrypted flag via raw entries before creating temp file.
    let Backend::Zip(zip) = &mut archive.backend else {
        return Err(anyhow::anyhow!("仅支持编辑 ZIP 归档").context(Status::Policy));
    };
    ensure!(zip.len() == items.len(), Status::Corrupt);
    for i in 0..items.len() {
        check()?;
        let raw = zip.by_index_raw(i)?;
        policy!(!raw.encrypted(), "不支持编辑加密 ZIP 条目 {i}");
        policy!(!raw.is_symlink(), "不支持编辑包含符号链接的 ZIP 条目 {i}");
    }

    let tmp_path = temp_edit_path(parent)?;
    let guard = TempFileGuard::new(tmp_path.clone());
    let tmp_file = File::create_new(&tmp_path)?;
    let mut writer = ZipWriter::new(tmp_file);

    match &changes.comment {
        Some(comment) => writer.set_comment(comment.as_str())?,
        None => {
            let raw_comment = zip.comment().to_vec().into_boxed_slice();
            writer.set_raw_comment(raw_comment)?;
        }
    }

    let mut summary = EditSummary {
        copied_raw: 0,
        reencoded_renamed: 0,
        replaced: 0,
        deleted: 0,
        renamed: 0,
        added: 0,
        comment_updated: changes.comment.is_some(),
    };

    for (i, entry) in items.iter().enumerate() {
        check()?;
        if changes.deletes.contains(&i) {
            summary.deleted += 1;
            continue;
        }
        if let Some((replace_src, replace_size)) = staged_replaces.get(&i) {
            let raw = zip.by_index_raw(i)?;
            let method = match raw.compression() {
                CompressionMethod::Stored => CompressionMethod::Stored,
                CompressionMethod::Deflated => CompressionMethod::Deflated,
                other => {
                    return Err(
                        anyhow::anyhow!("不支持的 ZIP 压缩方法 {other:?}").context(Status::Policy)
                    );
                }
            };
            drop(raw);
            let target = match changes.renames.get(&i) {
                Some(new_name) => {
                    summary.renamed += 1;
                    new_name.as_str()
                }
                None => entry.name.as_str(),
            };
            let opts = SimpleFileOptions::default()
                .compression_method(method)
                .large_file(*replace_size >= 0xffff_ffff);
            let mut input = File::open(replace_src)?;
            writer.start_file(target, opts)?;
            let mut buf = [0u8; 64 << 10];
            loop {
                check()?;
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
            }
            summary.replaced += 1;
        } else if let Some(new_name) = changes.renames.get(&i) {
            let target = if entry.dir {
                format!("{new_name}/")
            } else {
                new_name.clone()
            };
            let raw = zip.by_index_raw(i)?;
            let has_0x7075 = raw
                .extra_data()
                .as_deref()
                .is_some_and(has_unicode_path_extra);
            if !has_0x7075 {
                writer.raw_copy_file_rename(raw, &target)?;
                summary.copied_raw += 1;
            } else {
                let method = match raw.compression() {
                    CompressionMethod::Stored => CompressionMethod::Stored,
                    CompressionMethod::Deflated => CompressionMethod::Deflated,
                    other => {
                        return Err(anyhow::anyhow!("不支持的 ZIP 压缩方法 {other:?}")
                            .context(Status::Policy));
                    }
                };
                drop(raw);
                let opts = SimpleFileOptions::default().compression_method(method);
                if entry.dir {
                    writer.add_directory(&target, opts)?;
                } else {
                    let mut src = zip.by_index(i)?;
                    writer.start_file(&target, opts.large_file(entry.size >= 0xffff_ffff))?;
                    let mut buf = [0u8; 64 << 10];
                    loop {
                        check()?;
                        let n = src.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        writer.write_all(&buf[..n])?;
                    }
                }
                summary.reencoded_renamed += 1;
            }
            summary.renamed += 1;
        } else {
            let raw = zip.by_index_raw(i)?;
            writer.raw_copy_file(raw)?;
            summary.copied_raw += 1;
        }
    }

    for add in &staged_adds {
        check()?;
        let opts = SimpleFileOptions::default();
        if add.dir {
            writer.add_directory(format!("{}/", add.target_name), opts)?;
        } else {
            let mut input = File::open(&add.source)?;
            writer.start_file(&add.target_name, opts.large_file(add.size >= 0xffff_ffff))?;
            let mut buf = [0u8; 64 << 10];
            loop {
                check()?;
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
            }
        }
        summary.added += 1;
    }

    let tmp_file = writer.finish()?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    check()?;

    // Verify the rewritten archive before replacing the original.
    let verify_opts = RunOptions {
        reserve_bytes: options.reserve_bytes,
        timeout: options.timeout,
        scan: crate::Scan::Off,
        pause: options.pause,
        conflict: crate::ConflictPolicy::Reject,
    };
    let rewritten_overrides = changes.remap_overrides(items.len(), overrides);
    let mut verified = Archive::open_cancellable(&tmp_path, mode, &rewritten_overrides, cancel)?;
    verified.run_with(None, cancel, &verify_opts, |_| {})?;
    drop(verified);
    check()?;

    // Preserve NTFS Mark-of-the-Web if present on the source archive.
    if let Some(zone) = motw::read_zone(&archive.source.path)? {
        let _ = motw::write_zone(&tmp_path, &zone)?;
    }

    Ok(PreparedEdit {
        guard,
        tmp_path,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn cancellation_after_preparation_leaves_original_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("note.txt");
        let path = dir.path().join("notes.zip");
        fs::write(&file, b"before")?;
        crate::pack(&path, &file)?;
        let original = fs::read(&path)?;
        let archive = Box::new(Archive::open(&path, "auto")?);
        let changes = ZipChangeSet {
            comment: Some("new comment".into()),
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);

        let (archive, result) = apply_with_prepared(
            archive,
            &changes,
            "auto",
            &HashMap::new(),
            &cancel,
            &RunOptions::default(),
            |prepared| {
                assert!(prepared.is_file());
                cancel.store(true, Ordering::SeqCst);
                Ok(())
            },
        );

        assert!(result.unwrap_err().is::<crate::Cancelled>());
        assert!(archive.is_some());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }
}
