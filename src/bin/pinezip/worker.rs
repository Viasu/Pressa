use super::tree::ArchiveTree;

#[cfg(windows)]
fn open_default_application(path: &std::path::Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::ERROR_NO_ASSOCIATION,
            System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            UI::{
                Shell::{
                    ASSOCF_INIT_IGNOREUNKNOWN, ASSOCF_NOFIXUPS, ASSOCSTR_PROGID, AssocQueryStringW,
                    SE_ERR_NOASSOC, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
                    ShellExecuteExW,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::{HRESULT, PCWSTR},
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
    }
    let _apartment = Apartment;
    let extension = path
        .extension()
        .context(crate::language::tr("文件没有扩展名，Windows 没有可用的默认应用"))?;
    let extension: Vec<u16> = std::iter::once(b'.' as u16)
        .chain(extension.encode_wide())
        .chain(std::iter::once(0))
        .collect();
    let mut association_size = 0;
    // Exclude the system's generic Open With handler from default association lookup.
    let association = unsafe {
        AssocQueryStringW(
            ASSOCF_INIT_IGNOREUNKNOWN | ASSOCF_NOFIXUPS,
            ASSOCSTR_PROGID,
            PCWSTR(extension.as_ptr()),
            PCWSTR::null(),
            None,
            &mut association_size,
        )
    };
    if association == HRESULT::from_win32(ERROR_NO_ASSOCIATION.0) || association_size == 0 {
        anyhow::bail!("{}", crate::language::tr("Windows 未为此文件类型设置默认应用"));
    }
    association.ok().context(crate::language::tr("无法查询 Windows 默认应用"))?;
    let path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut call = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(path.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    if let Err(error) = unsafe { ShellExecuteExW(&mut call) } {
        if error.code() == HRESULT::from_win32(ERROR_NO_ASSOCIATION.0)
            || call.hInstApp.0 as usize == SE_ERR_NOASSOC as usize
        {
            anyhow::bail!("{}", crate::language::tr("Windows 未为此文件类型设置默认应用"));
        }
        return Err(error).context(crate::language::tr("Windows 默认应用启动失败"));
    }
    Ok(())
}
use anyhow::{Context, Result};
use pinezip::{
    Archive, EntryChecksum, ExtractMode, Format, Preview, RunOptions,
    edit_session::{EditSession, ExternalTools, ViewSession, WriteBackResult},
    pack_options::{PackConfig, pack_with_config},
    pack_with_options,
    zip_edit::{EditSummary, ZipChangeSet},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::Instant,
};

pub enum Unlock {
    Typed(zeroize::Zeroizing<String>),
    #[cfg(windows)]
    Saved(PathBuf),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZipThreads {
    #[default]
    Auto,
    One,
    Two,
    Four,
    Eight,
}

impl ZipThreads {
    pub const OPTIONS: [Self; 5] = [Self::Auto, Self::One, Self::Two, Self::Four, Self::Eight];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::One => crate::language::tr("1 线程"),
            Self::Two => crate::language::tr("2 线程"),
            Self::Four => crate::language::tr("4 线程"),
            Self::Eight => crate::language::tr("8 线程"),
        }
    }

    pub fn resolve(self, available: usize, entries: usize) -> usize {
        let threads = match self {
            Self::Auto => available.clamp(1, 8),
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
            Self::Eight => 8,
        };
        threads.min(entries.max(1))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TaskPhase {
    Preparing,
    #[default]
    Running,
    Finishing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskState {
    #[default]
    Idle,
    Preparing,
    Running,
    Paused,
    Cancelling,
    Cancelled,
    Finishing,
    Succeeded,
    Partial,
    Failed,
}

#[derive(Clone, Debug)]
pub struct TaskSummary {
    pub state: TaskState,
    pub message: String,
    pub output_path: Option<PathBuf>,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub elapsed_secs: f64,
    pub avg_speed_bps: f64,
    pub skipped_count: usize,
    pub fail_count: usize,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ConflictPrompt {
    pub path: PathBuf,
    pub existing_bytes: u64,
    pub new_bytes: u64,
}

#[derive(Clone)]
pub struct Extraction {
    pub destination: PathBuf,
    pub zip_threads: ZipThreads,
    pub conflict: pinezip::ConflictPolicy,
    pub scan_required: bool,
    pub mode: ExtractMode,
    pub open_after: bool,
    pub exit_after: bool,
    pub delete_source_after: bool,
}

#[derive(Clone)]
#[allow(dead_code)]
pub enum Request {
    Open {
        path: PathBuf,
        mode: &'static str,
        overrides: HashMap<usize, String>,
    },
    Split(PathBuf, PathBuf, u64),
    Join(PathBuf, PathBuf),
    SplitNative(PathBuf, PathBuf, u64),
    JoinNative(PathBuf, PathBuf),
    Repair(PathBuf, PathBuf),
    #[cfg(windows)]
    Remember(PathBuf),
    #[cfg(windows)]
    Forget(PathBuf),
    #[cfg(windows)]
    BackupKey(PathBuf, PathBuf),
    #[cfg(windows)]
    RestoreKey(PathBuf, PathBuf),
    #[cfg(windows)]
    ShellSave(pinezip::shell::ShellConfig),
    #[cfg(windows)]
    ShellInstall(pinezip::shell::ShellConfig),
    #[cfg(windows)]
    ShellUninstall,
    #[cfg(windows)]
    ShellBatch(
        pinezip::shell::ShellCommand,
        Vec<PathBuf>,
        Vec<(PathBuf, String)>,
    ),
    #[cfg(windows)]
    Drag(usize),
    #[cfg(windows)]
    DragDirectory(String),
    #[cfg(windows)]
    ExtractItem(usize, PathBuf),
    Preview(Vec<usize>),
    PdfPage {
        index: usize,
        page: u32,
    },
    Thumbnail(usize),
    PrefetchPicture(usize),
    Run(Option<Extraction>),
    ExtractSelected {
        indices: Vec<usize>,
        extraction: Extraction,
    },
    Pack {
        input: PathBuf,
        output: PathBuf,
        name_encoding: pinezip::ZipNameEncoding,
    },
    PackConfigured(PackConfig),
    EditZip {
        path: PathBuf,
        changes: ZipChangeSet,
        mode: &'static str,
        overrides: HashMap<usize, String>,
    },
    Checksum(usize),
    StartExternalEdit {
        index: usize,
        program: PathBuf,
    },
    WriteBackSession {
        mode: &'static str,
        overrides: HashMap<usize, String>,
    },
    StartExternalView {
        index: usize,
        program: PathBuf,
    },
    #[cfg(windows)]
    OpenDefault {
        index: usize,
        scan_required: bool,
    },
}

impl Request {
    pub fn replaceable(&self) -> bool {
        matches!(
            self,
            Self::Preview(_)
                | Self::PdfPage { .. }
                | Self::Thumbnail(_)
                | Self::PrefetchPicture(_)
                | Self::Open { .. }
        )
    }
    pub fn can_pause(&self) -> bool {
        matches!(self, Self::Run(_) | Self::ExtractSelected { .. }) || {
            #[cfg(windows)]
            {
                matches!(self, Self::ShellBatch(..))
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Split(..) => crate::language::tr("正在分卷并生成清单…"),
            Self::Join(..) => crate::language::tr("正在校验并合并分卷…"),
            Self::SplitNative(..) => crate::language::tr("正在生成原生多盘分卷…"),
            Self::JoinNative(..) => crate::language::tr("正在校验并合并原生多盘分卷…"),
            Self::Repair(..) => crate::language::tr("正在检查 ZIP 并恢复可验证条目…"),
            #[cfg(windows)]
            Self::Remember(_) => crate::language::tr("正在验证归档并保存口令…"),
            #[cfg(windows)]
            Self::Forget(_) => crate::language::tr("正在撤销已保存的口令…"),
            #[cfg(windows)]
            Self::BackupKey(..) => crate::language::tr("正在导出加密凭据备份…"),
            #[cfg(windows)]
            Self::RestoreKey(..) => crate::language::tr("正在验证并从备份恢复凭据…"),
            #[cfg(windows)]
            Self::ShellSave(_) => crate::language::tr("正在保存菜单配置…"),
            #[cfg(windows)]
            Self::ShellInstall(_) => crate::language::tr("正在注册 Windows 右键菜单…"),
            #[cfg(windows)]
            Self::ShellUninstall => crate::language::tr("正在卸载 Windows 右键菜单…"),
            #[cfg(windows)]
            Self::ShellBatch(..) => crate::language::tr("正在执行右键菜单批处理…"),
            Self::Open { .. } => crate::language::tr("正在读取目录…"),
            #[cfg(windows)]
            Self::ExtractItem(..) => crate::language::tr("正在目标卷提取所选条目…"),
            #[cfg(windows)]
            Self::Drag(_) | Self::DragDirectory(_) => crate::language::tr("正在准备拖出，请按住鼠标左键…"),
            Self::Preview(_) => crate::language::tr("正在读取预览…"),
            Self::PdfPage { .. } => crate::language::tr("正在渲染 PDF 页面…"),
            Self::Thumbnail(_) => crate::language::tr("正在生成缩略图…"),
            Self::PrefetchPicture(_) => crate::language::tr("正在预读图片…"),
            Self::Run(None) => crate::language::tr("正在测试…"),
            Self::Run(Some(_)) => crate::language::tr("正在解压…"),
            Self::ExtractSelected { .. } => crate::language::tr("正在解压所选条目…"),
            Self::Pack { .. } => crate::language::tr("正在创建压缩包…"),
            Self::PackConfigured(_) => crate::language::tr("正在按配置创建压缩包…"),
            Self::EditZip { .. } => crate::language::tr("正在应用 ZIP 变更并校验…"),
            Self::Checksum(_) => crate::language::tr("正在计算校验和…"),
            Self::StartExternalEdit { .. } => crate::language::tr("正在启动外部编辑器…"),
            Self::WriteBackSession { .. } => crate::language::tr("正在回写外部编辑内容…"),
            Self::StartExternalView { .. } => crate::language::tr("正在启动外部看图器…"),
            #[cfg(windows)]
            Self::OpenDefault { .. } => crate::language::tr("正在准备交给 Windows 默认应用打开…"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProgressInfo {
    pub text: String,
    pub fraction: f32,
    pub current: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed_bps: f64,
    pub avg_speed_bps: f64,
    pub elapsed_secs: f64,
    pub eta_secs: Option<f64>,
    pub item_done: usize,
    pub item_total: usize,
    pub indeterminate: bool,
    pub active_threads: usize,
    pub configured_threads: usize,
    pub phase: TaskPhase,
}

#[cfg(windows)]
#[derive(Clone, Debug)]
pub struct ShellOutcome {
    pub summary: String,
    pub destination: Option<PathBuf>,
    pub fail_count: usize,
    pub skipped_count: usize,
    pub errors: Vec<String>,
    pub single_archive: Option<PathBuf>,
}

pub enum Completion {
    #[cfg(windows)]
    Drag(super::drag::Staged),
    #[cfg(windows)]
    ShellDone(ShellOutcome),
    Opened(Arc<ArchiveTree>),
    Edited {
        summary: EditSummary,
        refreshed_tree: Result<Arc<ArchiveTree>, String>,
        overrides: HashMap<usize, String>,
    },
    Checksum(EntryChecksum),
    ExternalEditStarted(Box<EditSession>),
    ExternalViewStarted(ViewSession),
    #[cfg(windows)]
    DefaultViewStarted(ViewSession),
    WrittenBack {
        session: Box<EditSession>,
        result: WriteBackResult,
        reopen_error: Option<String>,
    },
    WriteBackFailed {
        session: Box<EditSession>,
        error: String,
    },
    Preview(Preview),
    PrefetchedPicture(Preview),
    Thumbnail {
        index: usize,
        pixels: image::RgbaImage,
        original: [u32; 2],
    },
    ThumbnailFailed {
        index: usize,
        error: String,
    },
    Message(String),
    Report(PathBuf, serde_json::Value),
}

pub enum Event {
    Progress(ProgressInfo),
    Done(Option<Box<Archive>>, Result<Completion>),
}

pub(super) fn build_archive_tree(z: &Archive) -> Arc<ArchiveTree> {
    let fmt = z.format();
    let details = matches!(fmt, Format::Zip | Format::Zipx | Format::Sfx).then(|| z.zip_details());
    Arc::new(ArchiveTree::build(z.items().clone(), details, fmt))
}

pub(super) fn finish_writeback(
    archive: &mut Option<Box<Archive>>,
    session: Box<EditSession>,
    result: WriteBackResult,
    mode: &str,
    overrides: &HashMap<usize, String>,
) -> Completion {
    // Publication has completed. A late cancel cannot undo it or cancel the refresh.
    let reopen_error = match Archive::open_cancellable(
        session.archive_path(),
        mode,
        overrides,
        &AtomicBool::new(false),
    ) {
        Ok(reopened) => {
            *archive = Some(Box::new(reopened));
            None
        }
        Err(err) => Some(format!("{err:#}")),
    };
    Completion::WrittenBack {
        session,
        result,
        reopen_error,
    }
}

pub struct Job {
    pub rx: Receiver<Event>,
    pub replaceable: bool,
    pub thumbnail: bool,
    pub retry: Request,
    pub supplied: bool,
    pub used_saved: bool,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

impl Job {
    pub fn cancel(&self) {
        self.pause.store(false, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
    }
    pub fn cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn set_paused(&self, paused: bool) {
        self.pause.store(paused, Ordering::SeqCst);
    }
    pub fn is_paused(&self) -> bool {
        self.pause.load(Ordering::Relaxed)
    }
    pub fn can_pause(&self) -> bool {
        self.retry.can_pause()
    }

    pub fn start(
        request: Request,
        archive: Option<Box<Archive>>,
        password: Option<Unlock>,
    ) -> Self {
        Self::start_inner(request, archive, password, None)
    }

    pub fn start_writeback(
        request: Request,
        archive: Option<Box<Archive>>,
        session: Box<EditSession>,
    ) -> Self {
        Self::start_inner(request, archive, None, Some(session))
    }

    fn start_inner(
        request: Request,
        mut archive: Option<Box<Archive>>,
        password: Option<Unlock>,
        session: Option<Box<EditSession>>,
    ) -> Self {
        let retry = request.clone();
        let supplied = password.is_some();
        #[cfg(windows)]
        let used_saved = matches!(password, Some(Unlock::Saved(_)));
        #[cfg(not(windows))]
        let used_saved = false;
        let replaceable = request.replaceable();
        let thumbnail = matches!(request, Request::Thumbnail(_) | Request::PrefetchPicture(_));
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let pause_flag = pause.clone();
        let english_ui = crate::language::english();
        std::thread::spawn(move || {
            crate::language::set_english(english_ui);
            let job_start = Instant::now();
            let result = (|| -> Result<Completion> {
                #[cfg(windows)]
                let saved = if let Some(Unlock::Saved(path)) = &password {
                    let saved = pinezip::credentials::load(path, &flag)?;
                    if let Some(z) = &archive {
                        saved.check(z)?;
                    }
                    Some(saved)
                } else {
                    None
                };
                let secret = match &password {
                    Some(Unlock::Typed(p)) => Some(p.as_bytes()),
                    #[cfg(windows)]
                    Some(Unlock::Saved(_)) => {
                        saved.as_ref().map(pinezip::credentials::Saved::secret)
                    }
                    None => None,
                };
                match request {
                    Request::Split(src, out, bytes) => {
                        pinezip::volumes::split(&src, &out, bytes, &flag)?;
                        Ok(Completion::Message(crate::language::localized_format!("分卷完成 · {}", "Volumes created · {}", out.display())))
                    }
                    Request::Join(src, out) => {
                        pinezip::volumes::join(&src, &out, &flag)?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "合并校验通过 · {}", "Merged file verified · {}",
                            out.display()
                        )))
                    }
                    Request::SplitNative(src, out, bytes) => {
                        let set = pinezip::native_volumes::split_native(&src, &out, bytes, &flag)?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "原生分卷完成（{} 卷）· {}", "Native volumes created ({} volumes) · {}",
                            set.parts.len(),
                            out.display()
                        )))
                    }
                    Request::JoinNative(src, out) => {
                        pinezip::native_volumes::join_native(&src, &out, &flag)?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "原生分卷合并校验通过 · {}", "Merged native volumes verified · {}",
                            out.display()
                        )))
                    }
                    Request::Repair(src, out) => {
                        let report = pinezip::repair::repair(&src, &out, &flag)?;
                        Ok(Completion::Report(out, report))
                    }
                    #[cfg(windows)]
                    Request::Remember(path) => {
                        pinezip::credentials::save(&path, secret.context(crate::language::tr("需要输入口令"))?, &flag)?;
                        Ok(Completion::Message(
                            crate::language::tr("验证通过，口令已保存到 Windows 凭据管理器").into(),
                        ))
                    }
                    #[cfg(windows)]
                    Request::Forget(path) => {
                        pinezip::credentials::forget(&path, &flag)?;
                        Ok(Completion::Message(
                            crate::language::tr("已撤销保存的口令，当前已解锁的会话仍有效").into(),
                        ))
                    }
                    #[cfg(windows)]
                    Request::BackupKey(archive, backup) => {
                        pinezip::credentials::export_backup(
                            &archive,
                            &backup,
                            secret.context(crate::language::tr("需要输入备份口令"))?,
                            &flag,
                        )?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "凭据备份已导出 · {}", "Credential backup exported · {}",
                            backup.display()
                        )))
                    }
                    #[cfg(windows)]
                    Request::RestoreKey(archive, backup) => {
                        pinezip::credentials::restore_backup(
                            &archive,
                            &backup,
                            secret.context(crate::language::tr("需要输入备份口令"))?,
                            &flag,
                        )?;
                        Ok(Completion::Message(
                            crate::language::tr("验证通过，已从备份恢复口令到 Windows 凭据管理器").into(),
                        ))
                    }
                    #[cfg(windows)]
                    Request::ShellSave(config) => {
                        config.save()?;
                        Ok(Completion::Message(
                            crate::language::tr("已保存菜单配置，已注册的现代菜单将在下次加载时读取").into(),
                        ))
                    }
                    #[cfg(windows)]
                    Request::ShellInstall(config) => {
                        let exe = std::env::current_exe().context(crate::language::tr("无法确定当前程序路径"))?;
                        let registered_keys = pinezip::shell::install(&config, &exe)?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "已注册经典右键菜单（{registered_keys} 项注册表键）", "Classic context menu registered ({registered_keys} registry keys)",
                        )))
                    }
                    #[cfg(windows)]
                    Request::ShellUninstall => {
                        pinezip::shell::uninstall()?;
                        Ok(Completion::Message(crate::language::tr("已卸载经典右键菜单").into()))
                    }
                    #[cfg(windows)]
                    Request::ShellBatch(action, paths, skipped) => {
                        let results = pinezip::shell::dispatch_batch_with_progress(
                            action,
                            &paths,
                            &flag,
                            Some(&pause_flag),
                            |sp| {
                                let text = format!(
                                    "{} · {}/{} · {}",
                                    crate::language::shell_command(action),
                                    sp.item_index.min(sp.item_total),
                                    sp.item_total,
                                    sp.entry_name
                                );
                                let elapsed_secs = job_start.elapsed().as_secs_f64();
                                let avg_speed_bps = if elapsed_secs > 0.001 {
                                    sp.bytes as f64 / elapsed_secs
                                } else {
                                    sp.bytes_per_second
                                };
                                let info = ProgressInfo {
                                    text,
                                    fraction: sp.fraction,
                                    current: sp.entry_name.to_owned(),
                                    bytes_done: sp.bytes,
                                    bytes_total: sp.total,
                                    speed_bps: sp.bytes_per_second,
                                    avg_speed_bps,
                                    elapsed_secs,
                                    eta_secs: (sp.total > sp.bytes && sp.bytes_per_second > 1.0)
                                        .then_some(sp.eta_seconds),
                                    item_done: sp.item_index,
                                    item_total: sp.item_total,
                                    indeterminate: sp.total == 0,
                                    active_threads: 1,
                                    configured_threads: 1,
                                    phase: TaskPhase::Running,
                                };
                                if tx.send(Event::Progress(info)).is_err() {
                                    flag.store(true, Ordering::SeqCst);
                                }
                            },
                        )?;
                        let ok_count = results.iter().filter(|(_, r)| r.is_ok()).count();
                        let fail_count = results.iter().filter(|(_, r)| r.is_err()).count();
                        let mut errors = Vec::new();
                        for (p, r) in &results {
                            if let Err(e) = r {
                                errors.push(format!("{}: {e:#}", p.display()));
                            }
                        }
                        for (p, reason) in &skipped {
                            errors.push(crate::language::localized_format!("已跳过 {}: {reason}", "Skipped {}: {reason}", p.display()));
                        }
                        let mut summary = crate::language::localized_format!("{}完成：成功 {ok_count} 项", "{} complete: {ok_count} succeeded", crate::language::shell_command(action));
                        if fail_count > 0 {
                            summary.push_str(&crate::language::localized_format!("，失败 {fail_count} 项", ", {fail_count} failed"));
                        }
                        if !skipped.is_empty() {
                            summary.push_str(&crate::language::localized_format!("，跳过 {} 项", ", {} skipped", skipped.len()));
                        }
                        let destination = if action == pinezip::shell::ShellCommand::Test {
                            None
                        } else {
                            paths
                                .first()
                                .and_then(|p| p.parent())
                                .filter(|p| !p.as_os_str().is_empty())
                                .map(PathBuf::from)
                        };
                        let single_archive = (paths.len() == 1 && action.is_archive_action())
                            .then(|| paths[0].clone());
                        Ok(Completion::ShellDone(ShellOutcome {
                            summary,
                            destination,
                            fail_count,
                            skipped_count: skipped.len(),
                            errors,
                            single_archive,
                        }))
                    }
                    Request::Open {
                        path,
                        mode,
                        overrides,
                    } => {
                        let z =
                            Archive::open_with_7z_password(&path, mode, &overrides, &flag, secret)?;
                        #[cfg(windows)]
                        if let Some(binding) = saved {
                            binding.check(&z)?;
                        }
                        let tree = build_archive_tree(&z);
                        archive = Some(Box::new(z));
                        Ok(Completion::Opened(tree))
                    }
                    Request::Pack {
                        input,
                        output,
                        name_encoding,
                    } => {
                        let threads = std::thread::available_parallelism()?.get().min(16);
                        pack_with_options(
                            &output,
                            &input,
                            threads,
                            "",
                            name_encoding,
                            &flag,
                            secret,
                        )?;
                        Ok(Completion::Message(crate::language::localized_format!("已创建 {}", "Created {}", output.display())))
                    }
                    Request::PackConfigured(config) => {
                        let configured_threads = config.threads.max(1);
                        let out = pack_with_config(&config, &flag, secret, |p| {
                            let elapsed_secs = job_start.elapsed().as_secs_f64();
                            let avg_speed_bps = if elapsed_secs > 0.001 {
                                p.bytes as f64 / elapsed_secs
                            } else {
                                p.bytes_per_second
                            };
                            let fraction = if p.total == 0 {
                                0.0
                            } else {
                                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
                            };
                            let info = ProgressInfo {
                                text: format!("{} / {} B   {p}", p.bytes, p.total),
                                fraction,
                                current: p.name.to_owned(),
                                bytes_done: p.bytes,
                                bytes_total: p.total,
                                speed_bps: p.bytes_per_second,
                                avg_speed_bps,
                                elapsed_secs,
                                eta_secs: (p.total > p.bytes && p.bytes_per_second > 1.0)
                                    .then_some(p.eta_seconds),
                                item_done: p.index + 1,
                                item_total: 0,
                                indeterminate: p.total == 0,
                                active_threads: configured_threads,
                                configured_threads,
                                phase: TaskPhase::Running,
                            };
                            if tx.send(Event::Progress(info)).is_err() {
                                flag.store(true, Ordering::SeqCst);
                            }
                        })?;
                        Ok(Completion::Message(crate::language::localized_format!("已创建 {}", "Created {}", out.display())))
                    }
                    Request::EditZip {
                        path,
                        changes,
                        mode,
                        overrides,
                    } => {
                        let z = archive.take().context(crate::language::tr("请重新打开归档"))?;
                        let refreshed_overrides =
                            changes.remap_overrides(z.items().len(), &overrides);
                        let (kept, res) = pinezip::zip_edit::apply(
                            z,
                            &changes,
                            mode,
                            &overrides,
                            &flag,
                            &RunOptions::default(),
                        );
                        archive = kept;
                        let summary = res?;
                        // The source has been replaced. A late cancel only affects pending work.
                        let refreshed_tree = match Archive::open_cancellable(
                            &path,
                            mode,
                            &refreshed_overrides,
                            &AtomicBool::new(false),
                        ) {
                            Ok(reopened) => {
                                let tree = build_archive_tree(&reopened);
                                archive = Some(Box::new(reopened));
                                Ok(tree)
                            }
                            Err(error) => Err(format!("{error:#}")),
                        };
                        Ok(Completion::Edited {
                            summary,
                            refreshed_tree,
                            overrides: refreshed_overrides,
                        })
                    }
                    Request::Checksum(index) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let mut list = z.checksums(Some(index), &flag, secret)?;
                        let entry = list.pop().context(crate::language::tr("条目不存在"))?;
                        Ok(Completion::Checksum(entry))
                    }
                    Request::StartExternalEdit { index, program } => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let session = EditSession::open(z, index, &flag)?;
                        ExternalTools::launch_external(&program, session.file_path())?;
                        Ok(Completion::ExternalEditStarted(Box::new(session)))
                    }
                    Request::StartExternalView { index, program } => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let vs = ViewSession::open(z, index, &flag)?;
                        ExternalTools::launch_external(&program, &vs.file_path)?;
                        Ok(Completion::ExternalViewStarted(vs))
                    }
                    #[cfg(windows)]
                    Request::OpenDefault {
                        index,
                        scan_required,
                    } => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let view = ViewSession::open_with_password(z, index, &flag, secret)?;
                        if scan_required {
                            pinezip::scanner::default_scanner(
                                pinezip::scanner::DefenderScanner::DEFAULT_TIMEOUT,
                            )?
                            .scan(&view.file_path)
                            .context(crate::language::tr("Defender 扫描未通过"))?;
                        }
                        if flag.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(pinezip::Cancelled.into());
                        }
                        open_default_application(&view.file_path)?;
                        Ok(Completion::DefaultViewStarted(view))
                    }
                    Request::WriteBackSession { mode, overrides } => {
                        let mut session = session.context(crate::language::tr("编辑会话不存在"))?;
                        let Some(z) = archive.take() else {
                            return Ok(Completion::WriteBackFailed {
                                session,
                                error: crate::language::tr("请重新打开归档").into(),
                            });
                        };
                        let (kept, res) =
                            session.write_back(z, mode, &overrides, &flag, &RunOptions::default());
                        archive = kept;
                        match res {
                            Ok(result) => Ok(finish_writeback(
                                &mut archive,
                                session,
                                result,
                                mode,
                                &overrides,
                            )),
                            Err(e) => Ok(Completion::WriteBackFailed {
                                session,
                                error: format!("{e:#}"),
                            }),
                        }
                    }
                    #[cfg(windows)]
                    Request::ExtractItem(index, dest) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let target = z.extract_selected(index, &dest, &flag)?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "已提取到 {}", "Extracted to {}",
                            target.display()
                        )))
                    }
                    #[cfg(windows)]
                    Request::Drag(index) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        Ok(Completion::Drag(super::drag::prepare(z, index, &flag)?))
                    }
                    #[cfg(windows)]
                    Request::DragDirectory(path) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        Ok(Completion::Drag(super::drag::prepare_directory(
                            z, &path, &flag,
                        )?))
                    }
                    Request::Preview(path) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        Ok(Completion::Preview(
                            z.inspect_for_viewer(&path, 0, &flag, secret)?,
                        ))
                    }
                    Request::PdfPage { index, page } => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        Ok(Completion::Preview(z.inspect_for_viewer(
                            &[index],
                            page,
                            &flag,
                            secret,
                        )?))
                    }
                    Request::PrefetchPicture(index) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        Ok(Completion::PrefetchedPicture(z.inspect(&[index], &flag)?))
                    }
                    Request::Thumbnail(index) => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        match z.thumbnail(index, pinezip::preview::THUMBNAIL_MAX_SIDE, &flag) {
                            Ok((pixels, original)) => Ok(Completion::Thumbnail {
                                index,
                                pixels,
                                original,
                            }),
                            Err(e) if e.is::<pinezip::Cancelled>() => Err(e),
                            Err(e) => Ok(Completion::ThumbnailFailed {
                                index,
                                error: format!("{e:#}"),
                            }),
                        }
                    }
                    Request::ExtractSelected {
                        indices,
                        extraction,
                    } => {
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let item_total = indices.len();
                        // Fail closed for DirectHere, whose current core path
                        // does not implement mandatory scanning. Smart/Named
                        // selected extraction uses run_scope and honors Scan.
                        anyhow::ensure!(
                            !(extraction.scan_required
                                && extraction.mode == pinezip::ExtractMode::DirectHere),
                            "Mandatory scanning is not supported for DirectHere; choose Smart or NamedFolder"
                        );
                        let scan_provider = if extraction.scan_required {
                            Some(pinezip::scanner::default_scanner(
                                pinezip::scanner::DefenderScanner::DEFAULT_TIMEOUT,
                            )?)
                        } else {
                            None
                        };
                        let run_opts = RunOptions {
                            pause: Some(&pause_flag),
                            conflict: extraction.conflict,
                            scan: match &scan_provider {
                                Some(scanner) => pinezip::Scan::Required(Some(scanner.as_ref())),
                                None => pinezip::Scan::Off,
                            },
                            ..RunOptions::default()
                        };
                        let report = |p: pinezip::Progress<'_>| {
                            let elapsed_secs = job_start.elapsed().as_secs_f64();
                            let avg_speed_bps = if elapsed_secs > 0.001 {
                                p.bytes as f64 / elapsed_secs
                            } else {
                                p.bytes_per_second
                            };
                            let fraction = if p.total == 0 {
                                1.0
                            } else {
                                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
                            };
                            let info = ProgressInfo {
                                text: format!("{} / {} B   {p}", p.bytes, p.total),
                                fraction,
                                current: p.name.to_owned(),
                                bytes_done: p.bytes,
                                bytes_total: p.total,
                                speed_bps: p.bytes_per_second,
                                avg_speed_bps,
                                elapsed_secs,
                                eta_secs: (p.total > p.bytes && p.bytes_per_second > 1.0)
                                    .then_some(p.eta_seconds),
                                item_done: p.index + 1,
                                item_total,
                                indeterminate: p.total == 0,
                                active_threads: 1,
                                configured_threads: 1,
                                phase: TaskPhase::Running,
                            };
                            if tx.send(Event::Progress(info)).is_err() {
                                flag.store(true, Ordering::SeqCst);
                            }
                        };
                        let output = z.extract_many_with_mode(
                            &indices,
                            &extraction.destination,
                            extraction.mode,
                            &flag,
                            &run_opts,
                            secret,
                            None,
                            report,
                        )?;
                        Ok(Completion::Message(crate::language::localized_format!(
                            "已解压所选条目到 {}", "Extracted selected entries to {}",
                            output.display()
                        )))
                    }
                    Request::Run(extraction) => {
                        anyhow::ensure!(
                            !extraction
                                .as_ref()
                                .is_some_and(|request| request.scan_required
                                    && request.mode == pinezip::ExtractMode::DirectHere),
                            "Mandatory scanning is not supported for DirectHere; choose Smart or NamedFolder"
                        );
                        let z = archive.as_mut().context(crate::language::tr("请重新打开归档"))?;
                        let zip_threads = (z.format() == Format::Zip).then(|| {
                            let available =
                                std::thread::available_parallelism().map_or(1, |count| count.get());
                            extraction
                                .as_ref()
                                .map_or(ZipThreads::Auto, |request| request.zip_threads)
                                .resolve(available, z.items().len())
                        });
                        let item_total = z.items().len();
                        let scan_provider = if extraction.as_ref().is_some_and(|r| r.scan_required)
                        {
                            Some(pinezip::scanner::default_scanner(
                                pinezip::scanner::DefenderScanner::DEFAULT_TIMEOUT,
                            )?)
                        } else {
                            None
                        };
                        let run_opts = RunOptions {
                            pause: Some(&pause_flag),
                            conflict: extraction
                                .as_ref()
                                .map_or(pinezip::ConflictPolicy::Reject, |r| r.conflict),
                            scan: match &scan_provider {
                                Some(s) => pinezip::Scan::Required(Some(s.as_ref())),
                                None => pinezip::Scan::Off,
                            },
                            ..RunOptions::default()
                        };
                        let configured_threads = zip_threads.unwrap_or(1);
                        let report = |p: pinezip::Progress<'_>| {
                            let elapsed_secs = job_start.elapsed().as_secs_f64();
                            let avg_speed_bps = if elapsed_secs > 0.001 {
                                p.bytes as f64 / elapsed_secs
                            } else {
                                p.bytes_per_second
                            };
                            let fraction = if p.total == 0 {
                                1.0
                            } else {
                                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
                            };
                            let mut text = format!("{} / {} B   {p}", p.bytes, p.total);
                            if let Some(threads) = zip_threads {
                                text = crate::language::localized_format!("ZIP {threads} 线程 · {text}", "ZIP · {threads} threads · {text}");
                            }
                            let info = ProgressInfo {
                                text,
                                fraction,
                                current: p.name.to_owned(),
                                bytes_done: p.bytes,
                                bytes_total: p.total,
                                speed_bps: p.bytes_per_second,
                                avg_speed_bps,
                                elapsed_secs,
                                eta_secs: (p.total > p.bytes && p.bytes_per_second > 1.0)
                                    .then_some(p.eta_seconds),
                                item_done: p.index + 1,
                                item_total,
                                indeterminate: p.total == 0,
                                active_threads: configured_threads,
                                configured_threads,
                                phase: TaskPhase::Running,
                            };
                            if tx.send(Event::Progress(info)).is_err() {
                                flag.store(true, Ordering::SeqCst);
                            }
                        };
                        let output_path = if let Some(req) = extraction.as_ref() {
                            if req.mode == ExtractMode::Smart {
                                z.run_with_zip_threads(
                                    Some(req.destination.as_path()),
                                    &flag,
                                    &run_opts,
                                    secret,
                                    configured_threads,
                                    report,
                                )?;
                                Some(
                                    z.last_output()
                                        .map(PathBuf::from)
                                        .unwrap_or_else(|| req.destination.join(z.root())),
                                )
                            } else {
                                let out = z.extract_with_mode(
                                    &req.destination,
                                    req.mode,
                                    &flag,
                                    &run_opts,
                                    secret,
                                    configured_threads,
                                    None,
                                    report,
                                )?;
                                Some(out)
                            }
                        } else {
                            z.run_with_zip_threads(
                                None,
                                &flag,
                                &run_opts,
                                secret,
                                configured_threads,
                                report,
                            )?;
                            None
                        };
                        Ok(Completion::Message(match extraction {
                            Some(request) => {
                                let output = output_path
                                    .unwrap_or_else(|| request.destination.join(z.root()));
                                let mut msg = if let Some(threads) = zip_threads {
                                    crate::language::localized_format!("已解压到（ZIP {threads} 线程）{}", "Extracted to {} (ZIP · {threads} threads)", output.display())
                                } else {
                                    crate::language::localized_format!("已解压到 {}", "Extracted to {}", output.display())
                                };
                                if z.motw_unsupported() {
                                    msg.push_str(crate::language::tr(" · 提示：目标卷不支持数据流，未写入安全区域标记"));
                                }
                                if request.delete_source_after && !z.is_volume_archive() {
                                    // Safe source deletion only when caller explicitly opted in,
                                    // extraction succeeded with 0 skips/failures, and source != output.
                                    let src_path = z.source_path();
                                    if src_path != output.as_path() {
                                        if let Err(err) = std::fs::remove_file(src_path) {
                                            msg.push_str(&crate::language::localized_format!(" · 删除源包失败：{err}", " · Could not delete source archive: {err}"));
                                        } else {
                                            msg.push_str(crate::language::tr(" · 已删除源压缩包"));
                                        }
                                    }
                                }
                                msg
                            }
                            #[cfg(windows)]
                            None if z.format() == pinezip::Format::Iso => {
                                crate::language::tr("ISO 结构与复读检查通过 · 未验证原始镜像内容").into()
                            }
                            None if z.format() == pinezip::Format::Tar => {
                                crate::language::tr("TAR 结构与复读检查通过 · 原包不含文件内容校验码").into()
                            }
                            None => crate::language::tr("完整性测试通过").into(),
                        }))
                    }
                }
            })();
            let _ = tx.send(Event::Done(archive, result));
        });
        Self {
            rx,
            replaceable,
            thumbnail,
            retry,
            supplied,
            used_saved,
            cancel,
            pause,
        }
    }
}
