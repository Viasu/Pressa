//! Native workspace controller. The worker owns an archive while using it.
//! An Open runs separately so a failed replacement never discards the old one.
use crate::{
    tree::ArchiveTree,
    worker::{
        self, Completion, Event, Job, ProgressInfo, Request, ShellOutcome, TaskPhase, TaskState,
        TaskSummary, Unlock,
    },
};
use pinezip::{
    Archive, Cancelled, Entry, EntryChecksum, Format, MODES, Preview, Status, ZipDetails,
    edit_session::{EditSession, SessionState, ViewSession},
    zip_edit::{self, ZipChangeSet},
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_THUMBS: usize = 64;
const MAX_PICTURE_CACHE_BYTES: usize = 384 << 20;
type Thumb = Result<(image::RgbaImage, [u32; 2]), String>;

type UnlockDialog = Box<dyn FnMut(&Path, Option<&str>) -> Option<Unlock>>;

pub struct Engine {
    // Keep the retry decision in the worker controller, independently of the native dialog.
    pub(crate) ask_unlock: UnlockDialog,
    pub archive: Option<Box<Archive>>,
    pub path: PathBuf,
    pub list: Arc<[Entry]>,
    pub tree: Arc<ArchiveTree>,
    pub format: Option<Format>,
    pub zip_details: Arc<[ZipDetails]>,
    pub comment: String,
    pub status: String,
    pub mode: usize,
    pub overrides: HashMap<usize, String>,
    pub revision: u64,
    pub edits: ZipChangeSet,
    pub progress: Option<ProgressInfo>,
    pub summary: Option<TaskSummary>,
    pub task_state: TaskState,
    pub preview: Option<Preview>,
    pub preview_path: Vec<usize>,
    pub thumbs: HashMap<usize, Thumb>,
    pub checksum: Option<EntryChecksum>,
    pub report: Option<(PathBuf, serde_json::Value)>,
    pub shell: Option<ShellOutcome>,
    pub active_edit: Option<Box<EditSession>>,
    pub retained_edit: Option<PathBuf>,
    pub exit_requested: bool,
    pub scan_required: bool,
    job: Option<Job>,
    pending: Option<(Request, Option<Unlock>)>,
    view_sessions: Vec<ViewSession>,
    default_view_sessions: Vec<ViewSession>,
    edit_poll: Option<Instant>,
    thumb_order: VecDeque<usize>,
    picture_cache: HashMap<usize, Option<Preview>>,
    picture_neighbors: Vec<usize>,
    prefetch_after: Option<Instant>,
    closing: bool,
}

fn empty_tree() -> Arc<ArchiveTree> {
    Arc::new(ArchiveTree::build(Arc::default(), None, Format::Zip))
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            ask_unlock: Box::new(unlock),
            archive: None,
            path: PathBuf::new(),
            list: Arc::default(),
            tree: empty_tree(),
            format: None,
            zip_details: Arc::default(),
            comment: String::new(),
            status: crate::language::tr("就绪").into(),
            mode: 0,
            overrides: HashMap::new(),
            revision: 0,
            edits: ZipChangeSet::default(),
            progress: None,
            summary: None,
            task_state: TaskState::Idle,
            preview: None,
            preview_path: Vec::new(),
            thumbs: HashMap::new(),
            checksum: None,
            report: None,
            shell: None,
            active_edit: None,
            retained_edit: None,
            exit_requested: false,
            scan_required: false,
            job: None,
            pending: None,
            view_sessions: Vec::new(),
            default_view_sessions: Vec::new(),
            edit_poll: None,
            thumb_order: VecDeque::new(),
            picture_cache: HashMap::new(),
            picture_neighbors: Vec::new(),
            prefetch_after: None,
            closing: false,
        }
    }
}

fn password(label: &str, confirm: bool) -> Option<Unlock> {
    let mut hint = label.to_owned();
    loop {
        let text = Zeroizing::new(crate::prompt(&hint, "", true)?);
        if text.is_empty() || text.len() > 1024 || text.contains(['\0', '\n', '\r']) {
            hint = crate::language::tr("请输入 1–1024 字节的单行口令").into();
            continue;
        }
        if confirm && Zeroizing::new(crate::prompt(crate::language::tr("请再次输入备份口令"), "", true)?) != text
        {
            hint = crate::language::tr("两次口令不一致，请重新输入").into();
            continue;
        }
        return Some(Unlock::Typed(text));
    }
}

fn unlock(path: &Path, failure: Option<&str>) -> Option<Unlock> {
    if failure.is_none() {
        match crate::input::message(
            crate::language::tr("解锁归档"),
            crate::language::tr("尝试使用此归档保存在 Windows 凭据管理器中的口令？"),
            &[(1, crate::language::tr("使用凭据")), (3, crate::language::tr("手动输入")), (2, crate::language::tr("取消"))],
        ) {
            1 => return Some(Unlock::Saved(path.to_owned())),
            3 => {}
            _ => return None,
        }
    }
    password(failure.unwrap_or(crate::language::tr("请输入归档口令")), false)
}

impl Engine {
    fn attach(&mut self, archive: Box<Archive>, tree: Arc<ArchiveTree>) {
        self.path = archive.source_path().to_owned();
        self.list = archive.items().clone();
        self.format = Some(archive.format());
        self.zip_details = archive.zip_details();
        self.comment = archive.comment();
        self.tree = tree;
        self.status = crate::language::localized_format!(
            "{} 项 · {}", "{} entries · {}",
            self.list.len(),
            archive.format().capability().name
        );
        self.archive = Some(archive);
        self.reset_content();
    }
    fn reset_content(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.preview = None;
        self.preview_path.clear();
        self.checksum = None;
        self.thumb_order.clear();
        self.thumbs.clear();
        self.plan_picture_prefetch(Vec::new());
        self.edits = ZipChangeSet::default();
    }
    fn invalidate(&mut self) {
        self.archive = None;
        self.format = None;
        self.list = Arc::default();
        self.tree = empty_tree();
        self.comment.clear();
        self.zip_details = Arc::default();
        self.reset_content();
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub fn refresh_status_language(&mut self) {
        // Only refresh the live status. Completed task reports keep their details.
        self.status = match self.task_state {
            TaskState::Preparing | TaskState::Running => self.job.as_ref().map_or_else(
                || crate::language::task_state(self.task_state).to_owned(),
                |job| job.retry.label().to_owned(),
            ),
            TaskState::Idle | TaskState::Succeeded if self.format.is_some() => {
                let format = self.format.unwrap().capability().name;
                crate::language::localized_format!(
                    "{} 项 · {}",
                    "{} entries · {}",
                    self.list.len(),
                    format,
                )
            }
            state => crate::language::task_state(state).to_owned(),
        };
    }
    pub fn can_start_file_request(&self) -> bool {
        !self.closing
            && self.job.as_ref().is_none_or(|job| {
                job.replaceable
                    && self
                        .pending
                        .as_ref()
                        .is_none_or(|(request, _)| request.replaceable())
            })
    }
    pub fn prefetching_picture(&self) -> bool {
        self.pending.is_none()
            && self
                .job
                .as_ref()
                .is_some_and(|job| matches!(job.retry, Request::PrefetchPicture(_)))
    }
    pub fn plan_picture_prefetch(&mut self, neighbors: Vec<usize>) {
        if self.picture_neighbors == neighbors {
            return;
        }
        self.picture_cache
            .retain(|index, _| neighbors.contains(index));
        if let Some(job) = &self.job
            && matches!(job.retry, Request::PrefetchPicture(index) if !neighbors.contains(&index))
            && self.pending.is_none()
        {
            job.cancel();
        }
        self.picture_neighbors = neighbors;
        self.prefetch_after = self
            .next_picture_prefetch()
            .map(|_| Instant::now() + Duration::from_millis(250));
    }
    fn next_picture_prefetch(&self) -> Option<usize> {
        self.picture_neighbors
            .iter()
            .copied()
            .find(|index| !self.picture_cache.contains_key(index))
    }
    pub fn picture_prefetch_pending(&self) -> bool {
        self.prefetch_after.is_some()
    }
    pub fn prefetch_picture_when_idle(&mut self) {
        if self.busy()
            || !self
                .prefetch_after
                .is_some_and(|after| Instant::now() >= after)
        {
            return;
        }
        if let Some(index) = self.next_picture_prefetch()
            && self.archive.is_some()
        {
            self.start(Request::PrefetchPicture(index));
        } else {
            self.prefetch_after = None;
        }
    }
    fn cache_picture(&mut self, index: usize, picture: Option<Preview>) {
        if !self.picture_neighbors.contains(&index) {
            return;
        }
        let bytes = |value: &Preview| match value {
            Preview::Picture { pixels, .. } => pixels.as_raw().len(),
            _ => 0,
        };
        let used: usize = self
            .picture_cache
            .values()
            .filter_map(Option::as_ref)
            .map(bytes)
            .sum();
        let picture = picture.filter(|value| {
            matches!(value, Preview::Picture { .. })
                && used + bytes(value) <= MAX_PICTURE_CACHE_BYTES
        });
        if picture.is_some() && std::env::var_os("PINEZIP_PREVIEW_TIMINGS").is_some() {
            eprintln!("PINEZIP_PREFETCH ready index={index}");
        }
        self.picture_cache.insert(index, picture);
    }
    pub fn can_pause(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|j| j.can_pause() && !j.cancelling())
    }
    pub fn paused(&self) -> bool {
        self.job.as_ref().is_some_and(Job::is_paused)
    }
    pub fn pause(&mut self) {
        if let Some(j) = &self.job
            && self.can_pause()
        {
            j.set_paused(!j.is_paused());
            self.task_state = if j.is_paused() {
                TaskState::Paused
            } else {
                TaskState::Running
            };
            self.status = if j.is_paused() {
                crate::language::tr("已请求暂停").into()
            } else {
                j.retry.label().into()
            };
        }
    }
    pub fn cancel(&mut self) {
        self.pending = None;
        if let Some(j) = &self.job {
            j.cancel();
            self.status = crate::language::tr("正在取消…").into();
            self.task_state = TaskState::Cancelling;
        }
    }
    pub fn close(&mut self) -> bool {
        self.exit_requested = false;
        if !self.may_switch() {
            return false;
        }
        if self.busy() {
            self.closing = true;
            self.cancel();
            return false;
        }
        self.end_edit();
        self.view_sessions.clear();
        true
    }

    pub fn clear_archive(&mut self) {
        let default_view_sessions = std::mem::take(&mut self.default_view_sessions);
        *self = Self {
            default_view_sessions,
            ..Self::default()
        };
    }

    fn may_switch(&mut self) -> bool {
        if self.job.as_ref().is_some_and(|j| {
            matches!(
                j.retry,
                Request::WriteBackSession { .. } | Request::StartExternalEdit { .. }
            )
        }) {
            self.status = crate::language::tr("外部编辑任务进行中，请稍候").into();
            return false;
        }
        if !self.edits.is_empty() {
            self.status = crate::language::tr("请先应用或放弃待保存的 ZIP 修改").into();
            return false;
        }
        if let Some(s) = self.active_edit.as_mut()
            && !matches!(
                s.poll_change(Duration::from_millis(600)),
                Ok(SessionState::Unchanged)
            )
        {
            self.status = crate::language::localized_format!(
                "请等待外部编辑回写，或结束会话保留副本：{}", "Wait for external changes to be written back, or end the session to keep a copy: {}",
                s.file_path().display()
            );
            return false;
        }
        true
    }

    pub fn end_edit(&mut self) {
        if let Some(session) = self.active_edit.take() {
            let path = session.file_path().to_owned();
            drop(session);
            self.edit_poll = None;
            if path.try_exists().unwrap_or(true) {
                self.status = crate::language::localized_format!("已保留编辑副本：{}", "Edited copy retained at {}", path.display());
                self.retained_edit = Some(path);
            } else {
                self.status = crate::language::tr("已结束外部编辑").into();
            }
        }
    }
    pub fn write_back(&mut self) {
        if !self.busy() {
            self.check_edit(true);
        }
    }
    fn check_edit(&mut self, manual: bool) -> bool {
        let Some(s) = self.active_edit.as_mut() else {
            return false;
        };
        if !manual && self.edit_poll.is_none_or(|when| when > Instant::now()) {
            return false;
        }
        self.edit_poll = Some(Instant::now() + Duration::from_millis(250));
        match s.poll_change(if manual {
            Duration::ZERO
        } else {
            Duration::from_millis(600)
        }) {
            Ok(SessionState::ReadyToWriteBack { .. }) => {
                if self.archive.is_none() || !self.edits.is_empty() {
                    self.status = crate::language::tr("自动回写已停止，请保留编辑副本并核对归档").into();
                    self.edit_poll = None;
                } else {
                    let req = Request::WriteBackSession {
                        mode: self.encoding(),
                        overrides: self.overrides.clone(),
                    };
                    self.status = req.label().into();
                    self.task_state = TaskState::Running;
                    self.progress = None;
                    self.job = Some(Job::start_writeback(
                        req,
                        self.archive.take(),
                        self.active_edit.take().unwrap(),
                    ));
                }
                true
            }
            Ok(state) if manual => {
                self.status = if state == SessionState::Unchanged {
                    crate::language::tr("外部文件未变化")
                } else {
                    crate::language::tr("等待外部文件保存完成…")
                }
                .into();
                true
            }
            Ok(_) => false,
            Err(e) => {
                self.status = crate::language::localized_format!("监控外部文件失败：{e:#}", "Could not monitor the external file: {e:#}");
                self.edit_poll = None;
                true
            }
        }
    }
    fn encoding(&self) -> &'static str {
        MODES.get(self.mode).copied().unwrap_or("auto")
    }
    pub fn open(&mut self, path: PathBuf) {
        self.start(Request::Open {
            path,
            mode: "auto",
            overrides: HashMap::new(),
        })
    }
    pub fn reload(&mut self) {
        self.start(Request::Open {
            path: self.path.clone(),
            mode: self.encoding(),
            overrides: self.overrides.clone(),
        })
    }
    pub fn zip_editable(&self) -> bool {
        self.active_edit.is_none()
            && self.archive.as_ref().is_some_and(|z| {
                !z.is_volume_archive() && zip_edit::can_edit(&self.path, z.format(), &self.list)
            })
    }
    pub fn commit_edits(&mut self) {
        if !self.edits.is_empty() {
            self.start(Request::EditZip {
                path: self.path.clone(),
                mode: self.encoding(),
                changes: self.edits.clone(),
                overrides: self.overrides.clone(),
            })
        }
    }
    pub fn thumbnail(&mut self, index: usize) {
        if !self.busy() && index < self.list.len() && !self.thumbs.contains_key(&index) {
            self.start(Request::Thumbnail(index));
        }
    }
    pub fn touch_thumbnail(&mut self, index: usize) {
        if let Some(pos) = self.thumb_order.iter().position(|key| *key == index) {
            self.thumb_order.remove(pos);
            self.thumb_order.push_back(index);
        }
    }
    fn cache_thumb(&mut self, index: usize, value: Thumb) {
        if !self.thumbs.contains_key(&index) {
            if self.thumb_order.len() >= MAX_THUMBS
                && let Some(old) = self.thumb_order.pop_front()
            {
                self.thumbs.remove(&old);
            }
            self.thumb_order.push_back(index);
        }
        self.thumbs.insert(index, value);
    }
    pub fn start(&mut self, req: Request) {
        self.start_unlocked(req, None)
    }
    pub fn preview_pending(&self, path: &[usize]) -> bool {
        let request = if let Some((request, _)) = &self.pending {
            Some(request)
        } else {
            self.job
                .as_ref()
                .filter(|job| !job.cancelling())
                .map(|job| &job.retry)
        };
        matches!(request, Some(Request::Preview(indices)) if indices == path)
    }
    pub fn start_unlocked(&mut self, mut req: Request, mut secret: Option<Unlock>) {
        if self.closing {
            return;
        }
        if let Some(job) = &self.job {
            if self.can_start_file_request() {
                if !matches!((&job.retry, &req),
                    (Request::PrefetchPicture(index), Request::Preview(path)) if path.as_slice() == [*index])
                {
                    job.cancel();
                }
                self.pending = Some((req, secret));
            }
            return;
        }
        match &mut req {
            Request::Open { .. } => {
                if !self.may_switch() {
                    return;
                }
                self.end_edit();
            }
            Request::EditZip { path, .. } if path != &self.path || !self.zip_editable() => {
                self.status = crate::language::tr("当前归档不可编辑，或有活动编辑会话").into();
                return;
            }
            Request::StartExternalEdit { .. }
                if self.active_edit.is_some() || !self.edits.is_empty() =>
            {
                self.status = crate::language::tr("请先结束当前会话或处理 ZIP 修改").into();
                return;
            }
            Request::WriteBackSession { .. } => {
                self.write_back();
                return;
            }
            Request::Run(Some(ex)) | Request::ExtractSelected { extraction: ex, .. } => {
                if ex.delete_source_after && (self.active_edit.is_some() || !self.edits.is_empty())
                {
                    self.status = crate::language::tr("存在待保存修改或外部编辑会话，不能删除源包").into();
                    return;
                }
                ex.scan_required |= self.scan_required;
            }
            Request::Drag(_) | Request::DragDirectory(_) | Request::ExtractItem(..)
                if self.scan_required =>
            {
                self.status = crate::language::tr("已启用强制 Defender 扫描，请通过解压对话框操作").into();
                return;
            }
            Request::Preview(path) => {
                if let [index] = path.as_slice()
                    && self.picture_cache.get(index).is_some_and(Option::is_some)
                {
                    if self
                        .archive
                        .as_ref()
                        .is_some_and(|archive| archive.validate_preview_source().is_ok())
                        && let Some(Some(picture)) = self.picture_cache.remove(index)
                    {
                        let Preview::Picture { original, .. } = &picture else {
                            unreachable!()
                        };
                        self.status = crate::language::localized_format!("图片 · {} × {}", "Image · {} × {}", original[0], original[1]);
                        self.preview = Some(picture);
                        self.preview_path.clone_from(path);
                        self.task_state = TaskState::Succeeded;
                        self.progress = None;
                        if std::env::var_os("PINEZIP_PREVIEW_TIMINGS").is_some() {
                            eprintln!("PINEZIP_PREFETCH hit index={index}");
                        }
                        return;
                    }
                    self.picture_cache.clear();
                }
                self.preview = None;
                self.preview_path.clear();
            }
            Request::PdfPage { .. } => {
                self.preview = None;
                self.preview_path.clear();
            }
            Request::Checksum(_) => self.checksum = None,
            Request::Repair(..) => self.report = None,
            Request::ShellBatch(..) => self.shell = None,
            _ => {}
        }
        if secret.is_none() {
            let prompt = match &req {
                Request::Remember(_) => Some((crate::language::tr("验证并保存归档口令"), false)),
                Request::BackupKey(..) => Some((crate::language::tr("请输入凭据备份口令"), true)),
                Request::RestoreKey(..) => Some((crate::language::tr("请输入凭据备份口令"), false)),
                _ => None,
            };
            if let Some((label, confirm)) = prompt {
                secret = password(label, confirm);
                if secret.is_none() {
                    self.status = crate::language::tr("已取消口令操作").into();
                    return;
                }
            } else if self.needs_secret(&req) {
                secret = (self.ask_unlock)(&self.path, None);
                if secret.is_none() {
                    self.status = crate::language::tr("已取消解锁").into();
                    return;
                }
            }
        }
        if !matches!(req, Request::Thumbnail(_) | Request::PrefetchPicture(_)) {
            self.status = req.label().into();
            self.progress = None;
            self.task_state = TaskState::Preparing;
            if !req.replaceable() {
                self.summary = None;
            }
        }
        let archive = if matches!(req, Request::Open { .. }) {
            None
        } else {
            self.archive.take()
        };
        self.job = Some(Job::start(req, archive, secret));
    }
    fn needs_secret(&self, req: &Request) -> bool {
        let aes = |i: &usize| self.list.get(*i).is_some_and(|e| e.zip_method == Some(99));
        match req {
            Request::Preview(path) => path.first().is_some_and(aes),
            Request::PdfPage { index, .. } => aes(index),
            Request::OpenDefault { index, .. } => aes(index),
            Request::Checksum(i) => aes(i),
            Request::Run(_) => self.list.iter().any(|e| e.zip_method == Some(99)),
            Request::ExtractSelected { indices, .. } => indices.iter().any(aes),
            _ => false,
        }
    }

    /// Drain bursts without starving Win32 dispatch or redrawing per progress event.
    pub fn poll(&mut self) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        if let Some(job) = &self.job
            && matches!(job.retry, Request::Drag(_) | Request::DragDirectory(_))
            && !job.cancelling()
            && unsafe { GetAsyncKeyState(VK_LBUTTON.0.into()) } >= 0
        {
            job.cancel();
        }
        let mut dirty = false;
        for _ in 0..512 {
            let Some(job) = &self.job else { break };
            match job.rx.try_recv() {
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !matches!(job.retry, Request::Open { .. }) {
                        self.invalidate();
                    }
                    self.job = None;
                    self.pending = None;
                    self.progress = None;
                    self.status = crate::language::tr("后台任务异常退出，请重新打开归档").into();
                    self.task_state = TaskState::Failed;
                    dirty = true;
                    break;
                }
                Ok(Event::Progress(info)) => {
                    self.task_state = if job.cancelling() {
                        TaskState::Cancelling
                    } else if job.is_paused() {
                        TaskState::Paused
                    } else {
                        self.status = info.text.clone();
                        match info.phase {
                            TaskPhase::Preparing => TaskState::Preparing,
                            TaskPhase::Running => TaskState::Running,
                            TaskPhase::Finishing => TaskState::Finishing,
                        }
                    };
                    self.progress = Some(info);
                    dirty = true;
                }
                Ok(Event::Done(archive, result)) => {
                    let finished = self.job.take().expect("active worker");
                    // Open owns a separate handle. A cancelled or failed replacement
                    // must never replace the currently displayed archive.
                    let opening = matches!(finished.retry, Request::Open { .. });
                    let opened = if opening {
                        archive
                    } else {
                        self.archive = archive;
                        None
                    };
                    if let Request::PrefetchPicture(index) = finished.retry {
                        if !finished.cancelling() {
                            let picture = match result {
                                Ok(Completion::PrefetchedPicture(picture)) => Some(picture),
                                _ => None,
                            };
                            self.cache_picture(index, picture);
                        }
                        if let Some((req, password)) = self.pending.take() {
                            self.start_unlocked(req, password);
                        }
                        dirty = true;
                        break;
                    }
                    if let Some((req, password)) = self.pending.take() {
                        self.start_unlocked(req, password);
                        return true;
                    }
                    if finished.replaceable && finished.cancelling() {
                        if !finished.thumbnail {
                            self.task_state = TaskState::Cancelled;
                            self.status = crate::language::tr("已取消").into();
                        }
                    } else {
                        match result {
                            Ok(completion) => self.complete(finished, opened, completion),
                            Err(error) => self.failed(finished, error),
                        }
                    }
                    dirty = true;
                    break;
                }
            }
        }
        if !self.busy() {
            if self.closing {
                self.closing = false;
                self.exit_requested = true;
                dirty = true;
            } else if !self.exit_requested {
                dirty |= self.check_edit(false);
            }
        }
        dirty
    }

    fn summarize(&mut self, output_path: Option<PathBuf>, skipped_count: usize, fail_count: usize) {
        let p = self.progress.as_ref();
        self.summary = Some(TaskSummary {
            state: self.task_state,
            message: self.status.clone(),
            output_path,
            bytes_done: p.map_or(0, |p| p.bytes_done),
            bytes_total: p.map_or(0, |p| p.bytes_total),
            elapsed_secs: p.map_or(0., |p| p.elapsed_secs),
            avg_speed_bps: p.map_or(0., |p| p.avg_speed_bps),
            skipped_count,
            fail_count,
        });
    }

    fn complete(&mut self, finished: Job, opened: Option<Box<Archive>>, completion: Completion) {
        let mut output = None;
        let mut skipped = 0;
        let mut failed = 0;
        if !finished.thumbnail {
            self.task_state = TaskState::Succeeded;
        }
        match completion {
            Completion::Opened(tree) => {
                if let (
                    Some(z),
                    Request::Open {
                        mode, overrides, ..
                    },
                ) = (opened, finished.retry)
                {
                    self.mode = MODES.iter().position(|s| *s == mode).unwrap_or(0);
                    self.overrides = overrides;
                    self.view_sessions.clear();
                    self.attach(z, tree);
                } else {
                    self.task_state = TaskState::Failed;
                    self.status = crate::language::tr("打开归档未返回有效句柄").into();
                }
            }
            Completion::Edited {
                summary,
                refreshed_tree,
                overrides,
            } => {
                self.overrides = overrides;
                output = Some(self.path.clone());
                let refresh = match (refreshed_tree, self.archive.take()) {
                    (Ok(tree), Some(z)) => {
                        self.attach(z, tree);
                        crate::language::localized_format!("{} 项", "{} entries", self.list.len())
                    }
                    (result, _) => {
                        self.invalidate();
                        crate::language::localized_format!(
                            "无法重新打开归档：{}", "Could not reopen the archive: {}",
                            result.err().unwrap_or_else(|| crate::language::tr("缺少句柄").into())
                        )
                    }
                };
                self.status = crate::language::localized_format!(
                    "已应用 ZIP 修改 · 添加 {}，重命名 {}，删除 {}，替换 {}{} · {refresh}", "ZIP changes applied · {} added, {} renamed, {} deleted, {} replaced{} · {refresh}",
                    summary.added,
                    summary.renamed,
                    summary.deleted,
                    summary.replaced,
                    if summary.comment_updated {
                        crate::language::tr("，更新注释")
                    } else {
                        ""
                    }
                );
            }
            Completion::Preview(p) => {
                match finished.retry {
                    Request::Preview(path) => self.preview_path = path,
                    Request::PdfPage { index, .. } => self.preview_path = vec![index],
                    _ => {}
                }
                self.status = match &p {
                    Preview::Picture { original, .. } => {
                        crate::language::localized_format!("图片 · {} × {}", "Image · {} × {}", original[0], original[1])
                    }
                    Preview::Binary { total_bytes, .. } => crate::language::localized_format!("二进制 · {total_bytes} B", "Binary · {total_bytes} B"),
                    Preview::Directory(d) => crate::language::localized_format!("嵌套归档 · {} 项", "Nested archive · {} entries", d.entries.len()),
                    Preview::Text(s) => crate::language::localized_format!("文本预览 · {} B", "Text preview · {} B", s.len()),
                    Preview::PdfPage { page, count, .. } => {
                        crate::language::localized_format!("PDF · 第 {} / {} 页", "PDF · Page {} of {}", page + 1, count)
                    }
                    Preview::Notice(message) => crate::language::tr(message).to_owned(),
                };
                self.preview = Some(p);
            }
            Completion::PrefetchedPicture(_) => {}
            Completion::Thumbnail {
                index,
                pixels,
                original,
            } => self.cache_thumb(index, Ok((pixels, original))),
            Completion::ThumbnailFailed { index, error } => self.cache_thumb(index, Err(error)),
            Completion::Checksum(c) => {
                self.status = crate::language::localized_format!("校验和 · {}", "Checksums · {}", c.name);
                self.checksum = Some(c);
            }
            Completion::Report(path, report) => {
                self.status = crate::language::localized_format!("已创建修复包 {}", "Repaired archive created at {}", path.display());
                output = Some(path.clone());
                self.report = Some((path, report));
            }
            Completion::ExternalEditStarted(session) => {
                self.status = crate::language::localized_format!("正在监控外部编辑：{}", "Watching for external changes to {}", session.entry_name());
                self.active_edit = Some(session);
                self.edit_poll = Some(Instant::now());
            }
            Completion::ExternalViewStarted(session) => {
                self.status = crate::language::tr("已用外部看图器打开预览").into();
                self.view_sessions.push(session);
            }
            Completion::DefaultViewStarted(session) => {
                self.status = crate::language::localized_format!(
                    "已交给 Windows 默认应用打开 · {}", "Opened with the Windows default app · {}",
                    session
                        .file_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                );
                self.default_view_sessions.push(session);
            }
            Completion::WrittenBack {
                session,
                result,
                reopen_error,
            } => {
                if let Some(z) = self.archive.take() {
                    let tree = worker::build_archive_tree(&z);
                    self.attach(z, tree);
                } else {
                    self.invalidate();
                }
                self.status = crate::language::localized_format!(
                    "外部编辑已回写 · 恢复副本：{}", "External changes saved to the archive · Recovery copy: {}",
                    result.backup_path.display()
                );
                output = Some(result.backup_path);
                if let Some(error) = reopen_error {
                    self.status
                        .push_str(&crate::language::localized_format!(" · 归档无法重新打开：{error}", " · Could not reopen the archive: {error}"));
                }
                self.active_edit = Some(session);
                self.edit_poll = Some(Instant::now());
            }
            Completion::WriteBackFailed { session, error } => {
                self.task_state = TaskState::Failed;
                failed = 1;
                self.status = crate::language::localized_format!("回写失败，可手动重试或结束会话保留编辑副本 · {error}", "Could not save changes to the archive. Retry manually or end the session to keep the edited copy · {error}");
                self.active_edit = Some(session);
                self.edit_poll = None;
                if self.archive.is_none() {
                    self.invalidate();
                }
            }
            Completion::ShellDone(outcome) => {
                self.status = outcome.summary.clone();
                output = outcome.destination.clone();
                failed = outcome.fail_count;
                skipped = outcome.skipped_count;
                if failed > 0 || skipped > 0 || !outcome.errors.is_empty() {
                    self.task_state = if output.is_some() {
                        TaskState::Partial
                    } else {
                        TaskState::Failed
                    };
                }
                self.shell = Some(outcome);
            }
            Completion::Drag(staged) => {
                if finished.cancelling() {
                    self.task_state = TaskState::Cancelled;
                    self.status = crate::language::tr("已取消拖出").into();
                } else {
                    self.status = match staged.drag() {
                        Ok(s) => s.into(),
                        Err(e) => {
                            self.task_state = TaskState::Failed;
                            failed = 1;
                            crate::language::localized_format!("拖出失败 · {e:#}", "Drag to extract failed · {e:#}")
                        }
                    }
                }
            }
            Completion::Message(msg) => {
                self.status = msg;
                match finished.retry {
                    Request::Run(Some(ex)) | Request::ExtractSelected { extraction: ex, .. } => {
                        if ex.open_after
                            && ex.destination.is_dir()
                            && let Err(error) = std::process::Command::new("explorer.exe")
                                .arg(&ex.destination)
                                .spawn()
                        {
                            self.status.push_str(&crate::language::localized_format!(" · 打开目录失败：{error}", " · Could not open the folder: {error}"));
                        }
                        if ex.delete_source_after && matches!(self.path.try_exists(), Ok(false)) {
                            self.invalidate();
                        }
                        output = Some(ex.destination);
                        self.exit_requested = ex.exit_after;
                    }
                    Request::Pack { output: path, .. }
                    | Request::Join(_, path)
                    | Request::JoinNative(_, path)
                    | Request::Split(_, path, _)
                    | Request::SplitNative(_, path, _)
                    | Request::BackupKey(_, path)
                    | Request::ExtractItem(_, path) => output = Some(path),
                    Request::PackConfigured(config) => output = Some(config.output),
                    _ => {}
                }
            }
        }
        if !finished.replaceable {
            self.summarize(output, skipped, failed);
        }
    }

    fn failed(&mut self, finished: Job, error: anyhow::Error) {
        let status = Status::classify(&error);
        let cancelled = error.is::<Cancelled>() || status == Status::Cancelled;
        if let Request::Thumbnail(index) = finished.retry {
            if !cancelled {
                self.cache_thumb(index, Err(format!("{error:#}")));
            }
            return;
        }
        let password = status == Status::Password;
        let corrupt = status == Status::Corrupt;
        let opening = matches!(finished.retry, Request::Open { .. });
        let reads = matches!(
            finished.retry,
            Request::Preview(_)
                | Request::PdfPage { .. }
                | Request::OpenDefault { .. }
                | Request::Checksum(_)
                | Request::Run(_)
                | Request::ExtractSelected { .. }
        );
        let saved_failed =
            finished.used_saved && (password || status == Status::Io || (corrupt && opening));
        let encrypted_open = if let Request::Open { path, .. } = &finished.retry {
            Format::probe_encrypted(path).is_some_and(|kind| {
                password || (kind == Format::SevenZip && finished.supplied && corrupt)
            })
        } else {
            false
        };
        let reopen = reads
            && (password || corrupt)
            && self.archive.as_ref().is_some_and(|z| z.has_7z_password());
        if !self.closing
            && !cancelled
            && (saved_failed || encrypted_open || reopen || (reads && password))
        {
            let path = match &finished.retry {
                Request::Open { path, .. } => path,
                _ => &self.path,
            };
            let reason = if saved_failed {
                Some(crate::language::tr("已保存的口令不可用，请手动输入"))
            } else if finished.supplied || reopen {
                Some(crate::language::tr("口令不匹配或归档已损坏，请重新输入"))
            } else {
                None
            };
            if let Some(secret) = (self.ask_unlock)(path, reason) {
                let retry = if reopen {
                    Request::Open {
                        path: self.path.clone(),
                        mode: self.encoding(),
                        overrides: self.overrides.clone(),
                    }
                } else {
                    finished.retry
                };
                self.start_unlocked(retry, Some(secret));
                return;
            }
            self.task_state = TaskState::Cancelled;
            self.status = crate::language::tr("已取消解锁").into();
        } else if cancelled {
            self.task_state = TaskState::Cancelled;
            self.status = crate::language::tr("已取消").into();
        } else {
            self.task_state = TaskState::Failed;
            self.status = if matches!(finished.retry, Request::OpenDefault { .. }) {
                crate::language::localized_format!("打开文件失败 · {error:#}", "Could not open the file · {error:#}")
            } else {
                crate::language::localized_format!("失败 · {error:#}", "Failed · {error:#}")
            };
        }
        if self.task_state == TaskState::Failed {
            let path = match &finished.retry {
                Request::Preview(path) => Some(path.clone()),
                Request::PdfPage { index, .. } => Some(vec![*index]),
                _ => None,
            };
            if let Some(path) = path {
                self.preview_path = path;
                self.preview = Some(Preview::Notice(crate::language::localized_format!("预览失败 · {error:#}", "Preview failed · {error:#}")));
            }
        }
        if !finished.replaceable {
            self.summarize(None, 0, usize::from(self.task_state == TaskState::Failed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sample;
    use std::{fs, sync::atomic::AtomicBool};

    fn idle(e: &mut Engine) {
        let start = Instant::now();
        while e.busy() {
            assert!(start.elapsed() < Duration::from_secs(30), "{}", e.status);
            e.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn sample_engine(dir: &Path) -> anyhow::Result<Engine> {
        let path = dir.join("样本.zip");
        fs::write(
            &path,
            sample(&[("one.txt", b"first"), ("two.txt", b"second")])?,
        )?;
        let mut e = Engine::default();
        e.open(path);
        idle(&mut e);
        assert_eq!(e.list.len(), 2, "{}", e.status);
        Ok(e)
    }

    #[test]
    fn newest_preview_and_archive_win_without_stale_content() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        let original = e.path.clone();
        e.start(Request::Preview(vec![0]));
        e.start(Request::Preview(vec![1]));
        idle(&mut e);
        assert_eq!(e.preview_path, [1]);
        assert!(matches!(&e.preview,Some(Preview::Text(s)) if s=="second"));
        e.open(tmp.path().join("missing.zip"));
        idle(&mut e);
        assert_eq!(e.task_state, TaskState::Failed);
        assert_eq!(e.path, original);
        assert_eq!(e.list.len(), 2);
        let next = tmp.path().join("next.zip");
        fs::write(&next, sample(&[("last.txt", b"replacement")])?)?;
        e.open(original);
        e.open(next.clone());
        idle(&mut e);
        assert_eq!(e.path, next);
        assert_eq!(e.list.len(), 1);
        assert!(e.preview.is_none() && e.preview_path.is_empty());
        e.start(Request::Checksum(0));
        idle(&mut e);
        assert_eq!(e.checksum.as_ref().unwrap().name, "last.txt");
        Ok(())
    }

    #[test]
    fn zip_edit_conflict_preserves_original_and_allows_discard() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        let before = fs::read(&e.path)?;
        e.edits.set_rename_entry(&e.list, 0, "two.txt")?;
        assert!(!e.close());
        e.commit_edits();
        idle(&mut e);
        assert_eq!(e.task_state, TaskState::Failed);
        assert_eq!(fs::read(&e.path)?, before);
        assert!(!e.edits.is_empty());
        e.edits = ZipChangeSet::default();
        assert!(e.close());
        Ok(())
    }

    #[test]
    fn zip_edit_rename_delete_comment_and_apply_reloads_archive() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        e.edits.mark_delete_entry(&e.list, 0);
        e.edits.set_rename_entry(&e.list, 1, "after.txt")?;
        e.edits.comment = Some("archive comment".into());
        let original_revision = e.revision;
        e.commit_edits();
        idle(&mut e);
        assert_eq!(e.task_state, TaskState::Succeeded, "{}", e.status);
        assert!(e.edits.is_empty() && e.revision != original_revision);
        assert_eq!(e.list.len(), 1);
        assert_eq!(e.list[0].name, "after.txt");
        assert_eq!(e.comment, "archive comment");
        e.start(Request::Preview(vec![0]));
        idle(&mut e);
        assert!(matches!(&e.preview,Some(Preview::Text(s)) if s=="second"));
        Ok(())
    }

    #[test]
    fn zip_edit_reports_committed_changes_even_if_reopen_fails() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        e.edits.set_rename_entry(&e.list, 0, "after.txt")?;
        // The UI rejects mismatched paths. Inject the missing refresh path at
        // the worker boundary to exercise the post-publication failure.
        e.job = Some(Job::start(
            Request::EditZip {
                path: tmp.path().join("missing.zip"),
                changes: e.edits.clone(),
                mode: "auto",
                overrides: HashMap::new(),
            },
            e.archive.take(),
            None,
        ));
        idle(&mut e);
        assert_eq!(e.task_state, TaskState::Succeeded, "{}", e.status);
        assert!(e.status.contains("无法重新打开"));
        assert!(e.edits.is_empty() && e.archive.is_none() && e.list.is_empty());
        assert_eq!(Archive::open(&e.path, "auto")?.items()[0].name, "after.txt");
        Ok(())
    }

    #[test]
    fn external_edit_pending_save_survives_switch_close_and_end() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        let before = fs::read(&e.path)?;
        let session = EditSession::open(e.archive.as_mut().unwrap(), 0, &AtomicBool::new(false))?;
        let path = session.file_path().to_owned();
        e.active_edit = Some(Box::new(session));
        fs::write(&path, b"updated")?;
        e.open(tmp.path().join("other.zip"));
        assert!(!e.busy() && !e.close() && e.active_edit.is_some());
        e.end_edit();
        assert_eq!(e.retained_edit.as_ref(), Some(&path));
        assert_eq!(fs::read(&path)?, b"updated");
        assert_eq!(fs::read(&e.path)?, before);
        fs::remove_file(&path)?;
        fs::remove_dir(path.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn external_edit_session_auto_writes_back_and_keeps_backup() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        let before = fs::read(&e.path)?;
        let session = EditSession::open(e.archive.as_mut().unwrap(), 0, &AtomicBool::new(false))?;
        fs::write(session.file_path(), b"updated")?;
        e.active_edit = Some(Box::new(session));
        e.edit_poll = Some(Instant::now());
        let start = Instant::now();
        while !e.busy() {
            assert!(start.elapsed() < Duration::from_secs(5), "{}", e.status);
            e.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        idle(&mut e);
        let session = e.active_edit.as_ref().unwrap();
        assert_eq!(session.writebacks(), 1, "{}", e.status);
        assert_eq!(fs::read(session.backup_path().unwrap())?, before);
        e.start(Request::Preview(vec![0]));
        idle(&mut e);
        assert!(matches!(&e.preview,Some(Preview::Text(s)) if s=="updated"));
        assert!(e.close());
        Ok(())
    }

    #[test]
    fn mandatory_scan_blocks_native_drag_and_unscanned_item_extract() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        e.scan_required = true;
        for req in [
            Request::Drag(0),
            Request::DragDirectory("a".into()),
            Request::ExtractItem(0, tmp.path().into()),
        ] {
            e.start(req);
            assert!(!e.busy() && e.status.contains("Defender"));
        }
        Ok(())
    }

    fn files_in(path: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
        if path.is_file() {
            files.push(path.to_owned())
        } else {
            for child in fs::read_dir(path)? {
                files_in(&child?.path(), files)?
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a sibling pinezip-reader.exe and normal Windows LPAC access"]
    fn extended_format_dialog_submit_and_reopen_matrix() -> anyhow::Result<()> {
        use crate::forms::{Form, Forms};
        let fixture = tempfile::tempdir()?;
        let payload = b"PineZip dialog acceptance\n".repeat(128);
        let folder = fixture.path().join("資料");
        fs::create_dir(&folder)?;
        let input = folder.join("content.txt");
        fs::write(&input, &payload)?;
        for suffix in [
            "iso", "lha", "lzh", "rar4", "rar", "bz2", "tar.bz2", "lz4", "tar.lz4", "cab", "deb",
            "rpm", "cpio", "cpio.gz", "cpio.xz", "cpio.lz", "cpio.zst", "z", "tar.z", "uue",
            "tar.zst",
        ] {
            let output = fixture.path().join(format!("content.txt.{suffix}"));
            let format = Format::for_output(&output)?;
            let source = if format.write_capabilities().single_file_only {
                &input
            } else {
                &folder
            };
            let mut forms = Forms::default();
            forms.create(vec![source.clone()], &Default::default());
            forms.set_test_output(format, &output);
            let req = forms
                .submit(Form::Create)
                .unwrap_or_else(|err| panic!("{suffix}: {err}"));
            let mut e = Engine::default();
            e.start_unlocked(req, forms.take_unlock());
            idle(&mut e);
            assert!(output.is_file(), "{suffix}: {}", e.status);
            e.open(output);
            idle(&mut e);
            assert!(e.archive.is_some(), "{suffix}: {}", e.status);
            e.start(Request::Run(None));
            idle(&mut e);
            assert!(e.status.contains("通过"), "{suffix}: {}", e.status);
            let dest = tempfile::tempdir_in(fixture.path())?;
            let root = e
                .archive
                .as_ref()
                .unwrap()
                .planned_output_path(dest.path(), pinezip::ExtractMode::Smart);
            e.start(Request::Run(Some(worker::Extraction {
                destination: dest.path().into(),
                zip_threads: worker::ZipThreads::One,
                conflict: Default::default(),
                scan_required: false,
                mode: pinezip::ExtractMode::Smart,
                open_after: false,
                exit_after: false,
                delete_source_after: false,
            })));
            idle(&mut e);
            assert_eq!(e.task_state, TaskState::Succeeded, "{suffix}: {}", e.status);
            let mut files = Vec::new();
            files_in(&root, &mut files)?;
            assert_eq!(files.len(), 1, "{suffix}: {}", e.status);
            assert_eq!(fs::read(&files[0])?, payload, "{suffix}");
        }
        Ok(())
    }

    use crate::drag;
    use anyhow::Result;
    use std::io::{Cursor, Write};
    use worker::ZipThreads;
    use zip::{ZipWriter, write::SimpleFileOptions};
    fn extract(destination: &Path, zip_threads: ZipThreads) -> worker::Extraction {
        worker::Extraction {
            destination: destination.into(),
            zip_threads,
            conflict: Default::default(),
            scan_required: false,
            mode: pinezip::ExtractMode::Smart,
            open_after: false,
            exit_after: false,
            delete_source_after: false,
        }
    }

    fn tree_snapshot(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>> {
        let mut snapshot = std::collections::BTreeMap::new();
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                let rel = path.strip_prefix(root)?.to_path_buf();
                if path.is_dir() {
                    snapshot.insert(rel, None);
                    pending.push(path);
                } else {
                    snapshot.insert(rel, Some(fs::read(path)?));
                }
            }
        }
        Ok(snapshot)
    }
    #[test]
    fn drag_streams_beyond_preview_limit_and_rejects_bad_crc() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invalid.zip");
        let mut bytes = sample(&[
            ("bad.txt", b"unique payload"),
            (
                "large.bin",
                &vec![0; pinezip::preview::PREVIEW_BYTES as usize + 1],
            ),
        ])?;
        let offset = bytes
            .windows(14)
            .position(|w| w == b"unique payload")
            .unwrap();
        bytes[offset] ^= 1;
        fs::write(&path, bytes)?;
        let mut archive = Archive::open(&path, "auto")?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert!(archive.preview(1).is_err());
        let staged = drag::prepare(&mut archive, 1, &cancel)?;
        assert_eq!(
            fs::read(&staged.path)?,
            vec![0; pinezip::preview::PREVIEW_BYTES as usize + 1]
        );
        let corrupt = drag::prepare(&mut archive, 0, &cancel).err().unwrap();
        assert_eq!(
            pinezip::Status::classify(&corrupt),
            pinezip::Status::Corrupt
        );
        Ok(())
    }

    #[test]
    fn drag_directory_keeps_only_subtree_and_marks_each_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested.zip");
        let mut zip = ZipWriter::new(fs::File::create(&path)?);
        let options = SimpleFileOptions::default();
        zip.add_directory("root/data/", options)?;
        zip.add_directory("root/data/empty/", options)?;
        for name in [
            "root/data/a.txt",
            "root/data/sub/b.txt",
            "root/data-other/x.txt",
        ] {
            zip.start_file(name, options)?;
            zip.write_all(name.as_bytes())?;
        }
        zip.finish()?;
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let marked = pinezip::motw::write_zone(&path, zone)?;
        let mut z = Archive::open(&path, "auto")?;
        let flag = std::sync::atomic::AtomicBool::new(true);
        assert!(
            drag::prepare(&mut z, 0, &flag)
                .err()
                .unwrap()
                .is::<Cancelled>()
        );
        flag.store(false, std::sync::atomic::Ordering::Relaxed);
        let staged = drag::prepare(&mut z, 0, &flag)?;
        assert_eq!(staged.path.file_name().unwrap(), "data");
        let cache = staged.path.parent().unwrap().to_owned();
        assert_eq!(fs::read_dir(&cache)?.count(), 1);
        assert!(staged.path.join("empty").is_dir());
        for name in ["a.txt", "sub/b.txt"] {
            let file = staged.path.join(name);
            assert_eq!(fs::read_to_string(&file)?, format!("root/data/{name}"));
            assert_eq!(
                pinezip::motw::read_zone(&file)?.as_deref(),
                marked.then_some(zone)
            );
        }
        drop(staged);
        assert!(!cache.try_exists()?);
        Ok(())
    }

    #[test]
    fn drag_stream_and_solid_directories_exclude_siblings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source");
        fs::create_dir_all(src.join("data/sub"))?;
        fs::write(src.join("before.txt"), b"not selected")?;
        fs::write(src.join("data/sub/text.txt"), b"selected")?;
        fs::write(src.join("data-other.txt"), b"not selected")?;
        for ext in ["tar.gz", "7z"] {
            let archive = dir.path().join(format!("archive.{ext}"));
            pinezip::pack(&archive, &src)?;
            let mut z = Archive::open(&archive, "auto")?;
            let index = z
                .items()
                .iter()
                .position(|e| e.dir && Path::new(&e.name).ends_with("data"))
                .unwrap();
            let staged = drag::prepare(&mut z, index, &std::sync::atomic::AtomicBool::new(false))?;
            assert_eq!(fs::read_dir(staged.path.parent().unwrap())?.count(), 1);
            assert_eq!(fs::read(staged.path.join("sub/text.txt"))?, b"selected");
            assert_eq!(fs::read_dir(&staged.path)?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn native_implicit_folder_drag_rejects_aes_and_zipcrypto_children() -> Result<()> {
        use zip::unstable::write::FileOptionsExt;
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("mixed.zip");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let plain = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for name in [
            "mixed/aes/public.txt",
            "mixed/legacy/public.txt",
            "safe/open.txt",
        ] {
            zip.start_file(name, plain)?;
            zip.write_all(b"plain")?;
        }
        zip.start_file(
            "mixed/aes/secret.txt",
            plain.with_aes_encryption_bytes(zip::AesMode::Aes256, b"test-password"),
        )?;
        zip.write_all(b"AES content")?;
        zip.start_file(
            "mixed/legacy/secret.txt",
            plain.with_deprecated_encryption(b"test-password")?,
        )?;
        zip.write_all(b"legacy content")?;
        let original = zip.finish()?.into_inner();
        fs::write(&p, &original)?;
        let mut arch = Archive::open(&p, "auto")?;
        let details = arch.zip_details();
        assert_eq!(details.iter().filter(|detail| detail.encrypted).count(), 2);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        for path in ["mixed", "mixed/aes", "mixed/legacy"] {
            match arch.stage_drag_directory(path, &cancel) {
                Ok(_) => panic!("encrypted child allowed native staging of {path}"),
                Err(err) => assert!(err.to_string().contains("加密文件"), "{path}: {err:#}"),
            }
        }
        let (stage, staged) = arch.stage_drag_directory("safe", &cancel)?;
        let scratch = staged.parent().unwrap().to_owned();
        assert_eq!(fs::read(staged.join("open.txt"))?, b"plain");
        assert_eq!(fs::read_dir(&scratch)?.count(), 1);
        assert!(!scratch.join("mixed").exists());
        drop(stage);
        assert!(!scratch.exists());
        assert_eq!(fs::read(p)?, original);
        Ok(())
    }

    #[test]
    fn external_edit_writeback_stays_successful_when_reopen_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.zip");
        fs::write(&path, sample(&[("note.txt", b"before")])?)?;
        let mut archive = Box::new(Archive::open(&path, "auto")?);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut session = Box::new(pinezip::edit_session::EditSession::open(
            &mut archive,
            0,
            &cancel,
        )?);
        fs::write(session.file_path(), b"after")?;
        let (mut archive, outcome) = session.write_back(
            archive,
            "auto",
            &Default::default(),
            &cancel,
            &pinezip::RunOptions::default(),
        );
        let result = outcome?;
        let backup = result.backup_path.clone();
        let committed_path = dir.path().join("committed.zip");
        fs::rename(&path, &committed_path)?;

        let outcome =
            worker::finish_writeback(&mut archive, session, result, "auto", &Default::default());

        let Completion::WrittenBack {
            session,
            reopen_error,
            ..
        } = outcome
        else {
            panic!("a committed edit must report success even if reopening fails");
        };
        assert!(reopen_error.is_some());
        assert!(archive.is_none());
        assert_eq!(session.writebacks(), 1);
        let mut committed = Archive::open(&committed_path, "auto")?;
        let edited = committed.inspect_with_password(&[0], &cancel, None)?;
        assert!(matches!(edited, pinezip::Preview::Text(text) if text == "after"));
        let mut original = Archive::open(&backup, "auto")?;
        let original_text = original.inspect_with_password(&[0], &cancel, None)?;
        assert!(matches!(original_text, pinezip::Preview::Text(text) if text == "before"));
        drop(original);
        fs::remove_file(backup)?;
        Ok(())
    }

    #[test]
    fn zip_edit_remaps_legacy_encoding_overrides_after_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("legacy.zip");
        let mut bytes = sample(&[
            ("drop.txt", b"drop"),
            ("xxxx.txt", b"kept"),
            ("last.txt", b"last"),
        ])?;
        // Replace the second entry's name bytes in both headers with GBK for 图片.txt.
        for (signature, flags_offset, name_offset) in
            [(b"PK\x03\x04", 6, 30), (b"PK\x01\x02", 8, 46)]
        {
            let header = bytes
                .windows(signature.len())
                .enumerate()
                .find(|&(index, value)| {
                    value == signature
                        && bytes.get(index + name_offset..index + name_offset + 8)
                            == Some(b"xxxx.txt")
                })
                .unwrap()
                .0;
            bytes[header + flags_offset + 1] &= !8;
            bytes[header + name_offset..header + name_offset + 8]
                .copy_from_slice(b"\xcd\xbc\xc6\xac.txt");
        }
        fs::write(&path, bytes)?;

        let mut app = Engine::default();
        app.open(path.clone());
        idle(&mut app);
        app.mode = 1; // Strict UTF-8 exposes borrowing the wrong entry's override.
        app.overrides = HashMap::from([(0, "shift_jis".into()), (1, "gbk".into())]);
        app.reload();
        idle(&mut app);
        assert_eq!(app.list[1].name, "图片.txt");

        app.edits.mark_delete_entry(&app.list, 0);
        app.start(Request::EditZip {
            path,
            changes: app.edits.clone(),
            mode: MODES[app.mode],
            overrides: app.overrides.clone(),
        });
        idle(&mut app);

        assert_eq!(app.task_state, TaskState::Succeeded, "{}", app.status);
        assert_eq!(app.list.len(), 2);
        assert_eq!(app.list[0].name, "图片.txt");
        assert_eq!(app.list[1].name, "last.txt");
        assert_eq!(app.overrides, HashMap::from([(0, "gbk".into())]));
        assert!(app.edits.is_empty());
        Ok(())
    }

    #[test]
    fn tools_split_join_repair_report() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = Engine::default();
        let path = root.path().join("broken.zip");
        let mut bytes = sample(&[("keep.txt", b"original"), ("lost.txt", b"invalid")])?;
        let i = bytes.windows(7).position(|w| w == b"invalid").unwrap();
        bytes[i] ^= 1;
        fs::write(&path, &bytes)?;
        app.open(path.clone());
        idle(&mut app);
        let parts = root.path().join("parts");
        for request in [
            Request::Split(path.clone(), parts.clone(), 64),
            Request::Join(parts, root.path().join("merged-broken.zip")),
            Request::Repair(path.clone(), root.path().join("repaired.zip")),
        ] {
            app.start(request);
            idle(&mut app);
            assert_eq!(app.task_state, TaskState::Succeeded, "{}", app.status);
        }
        assert_eq!(fs::read(root.path().join("merged-broken.zip"))?, bytes);
        assert_eq!(fs::read(path)?, bytes);
        let (output, report) = app.report.as_ref().unwrap();
        assert_eq!(report["lost"][0]["name"], "lost.txt");
        assert_eq!(report["recovered"][0], "keep.txt");
        Archive::open(output, "auto")?.run(None, |_| {})?;
        assert!(app.archive.is_some());
        Ok(())
    }

    #[test]
    fn zip_extract_parallel_corrupt_leaves_no_residue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("corrupt10.zip");
        let files: Vec<(String, Vec<u8>)> = (0..10)
            .map(|i| {
                (
                    format!("part_{i:02}.txt"),
                    format!("unique-payload-for-entry-{i:02}-end").into_bytes(),
                )
            })
            .collect();
        let mut bytes = sample(
            &files
                .iter()
                .map(|(n, d)| (n.as_str(), d.as_slice()))
                .collect::<Vec<_>>(),
        )?;
        let needle = b"unique-payload-for-entry-09-end";
        let pos = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        bytes[pos] ^= 0x01;
        fs::write(&path, &bytes)?;

        let out = tempfile::tempdir()?;
        let sentinel = out.path().join("keep.txt");
        fs::write(&sentinel, b"sentinel")?;

        let mut app = Engine::default();
        app.open(path.clone());
        idle(&mut app);

        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Four))));
        idle(&mut app);
        assert!(app.status.starts_with("失败"), "{}", app.status);
        let entries: Vec<_> = fs::read_dir(out.path())?
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("keep.txt")]);
        assert_eq!(fs::read(&sentinel)?, b"sentinel");
        assert_eq!(fs::read(&path)?, bytes);
        assert!(app.archive.is_some());
        Ok(())
    }

    #[test]
    fn zip_extract_thread_selector_switches_all_modes_and_matches_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("all_modes.zip");
        {
            let mut writer = ZipWriter::new(fs::File::create(&path)?);
            let stored =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            let deflated =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            // 12 entries: 1 empty dir + 11 files (CJK names, nested subdir, Stored + Deflated)
            writer.add_directory("空目录/", stored)?;
            let entries: [(&str, &[u8], SimpleFileOptions); 11] = [
                ("说明.txt", b"readme content stored", stored),
                (
                    "数据/甲.txt",
                    b"alpha payload deflated repeated repeated",
                    deflated,
                ),
                ("数据/乙.txt", b"beta payload stored", stored),
                (
                    "数据/丙.txt",
                    b"gamma payload deflated 1234567890",
                    deflated,
                ),
                ("数据/子目录/丁.txt", b"delta nested stored", stored),
                (
                    "数据/子目录/戊.txt",
                    b"epsilon nested deflated xxxxxxxx",
                    deflated,
                ),
                ("数据/子目录/己.bin", &[0u8, 1, 2, 3, 255, 128, 64], stored),
                ("英文/file_a.txt", b"file a deflated hello world", deflated),
                ("英文/file_b.txt", b"file b stored", stored),
                (
                    "英文/file_c.txt",
                    b"file c deflated zip threads test",
                    deflated,
                ),
                ("英文/file_d.txt", b"file d stored end", stored),
            ];
            for (name, data, opts) in entries {
                writer.start_file(name, opts)?;
                writer.write_all(data)?;
            }
            writer.finish()?;
        }

        let mut app = Engine::default();
        assert_eq!(ZipThreads::default(), ZipThreads::Auto);
        app.open(path);
        idle(&mut app);
        assert_eq!(app.list.len(), 12);

        let auto_expected = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8);
        let cases = [
            (ZipThreads::Auto, "自动", auto_expected),
            (ZipThreads::One, "1 线程", 1),
            (ZipThreads::Two, "2 线程", 2),
            (ZipThreads::Four, "4 线程", 4),
            (ZipThreads::Eight, "8 线程", 8),
        ];

        let mut baseline = None;
        for (mode, label, expected) in cases {
            let out = tempfile::tempdir()?;
            app.start(Request::Run(Some(extract(out.path(), mode))));
            idle(&mut app);
            let prefix = format!("已解压到（ZIP {expected} 线程）");
            assert!(app.status.starts_with(&prefix), "{label}: {}", app.status);

            let snap = tree_snapshot(&out.path().join("all_modes"))?;
            assert!(snap.contains_key(Path::new("空目录")));
            assert_eq!(snap.len(), 15);
            if let Some(ref base) = baseline {
                assert_eq!(&snap, base, "mismatch for mode {label}");
            } else {
                baseline = Some(snap);
            }
        }
        Ok(())
    }

    #[test]
    fn create_gbk_mbcs_zip_in_gui_and_reject_unrepresentable_emoji() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("资料");
        fs::create_dir(&src)?;
        fs::write(src.join("图片.txt"), b"gbk content")?;
        let out_zip = dir.path().join("mbcs.zip");

        let mut app = Engine::default();
        app.start(Request::Pack {
            input: src,
            output: out_zip.clone(),
            name_encoding: pinezip::ZipNameEncoding::Gbk,
        });
        idle(&mut app);
        assert!(app.status.starts_with("已创建"), "{}", app.status);

        let archive = pinezip::Archive::open(&out_zip, "gbk")?;
        assert!(
            archive
                .items()
                .iter()
                .any(|e| e.name == "资料/图片.txt" && e.enc == "gbk")
        );

        // Unrepresentable emoji fails cleanly
        let bad_src = dir.path().join("bad");
        fs::create_dir(&bad_src)?;
        fs::write(bad_src.join("🌲.txt"), b"emoji")?;
        let bad_zip = dir.path().join("bad_mbcs.zip");
        app.start(Request::Pack {
            input: bad_src,
            output: bad_zip.clone(),
            name_encoding: pinezip::ZipNameEncoding::Gbk,
        });
        idle(&mut app);
        assert!(app.status.starts_with("失败"), "{}", app.status);
        assert!(!bad_zip.exists());
        Ok(())
    }

    #[test]
    fn auto_rename_extract_creates_numbered_dir_and_updates_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;
        let p = dir.path().join("资料.zip");
        fs::write(&p, sample(&[("a.txt", b"hello")])?)?;
        fs::create_dir(out.path().join("资料"))?;
        fs::write(out.path().join("资料/keep.txt"), b"original")?;

        let mut app = Engine::default();
        app.open(p);
        idle(&mut app);
        app.start(Request::Run(Some(worker::Extraction {
            destination: out.path().to_owned(),
            zip_threads: ZipThreads::Auto,
            conflict: pinezip::ConflictPolicy::AutoRename,
            scan_required: app.scan_required,
            mode: pinezip::ExtractMode::Smart,
            open_after: false,
            exit_after: false,
            delete_source_after: false,
        })));
        idle(&mut app);

        let renamed = out.path().join("资料 (2)");
        assert!(renamed.join("a.txt").is_file());
        assert_eq!(fs::read(renamed.join("a.txt"))?, b"hello");
        assert_eq!(fs::read(out.path().join("资料/keep.txt"))?, b"original");
        assert!(
            app.status.contains("资料 (2)"),
            "expected status to show renamed path, got: {}",
            app.status
        );
        Ok(())
    }

    #[test]
    fn stream_formats_create_preview_test_and_extract() -> Result<()> {
        let d = tempfile::tempdir()?;
        let input = d.path().join("说明.txt");
        fs::write(&input, "预览内容")?;
        let mut app = Engine::default();

        for (name, format) in [
            ("sample.7z", Format::SevenZip),
            ("sample.tar", Format::Tar),
            ("sample.tar.gz", Format::TarGz),
            ("sample.gz", Format::Gzip),
        ] {
            let output = d.path().join(name);
            app.start(Request::Pack {
                input: input.clone(),
                output: output.clone(),
                name_encoding: pinezip::ZipNameEncoding::Utf8,
            });
            idle(&mut app);
            assert!(app.status.starts_with("已创建"), "{}", app.status);
            app.open(output);
            idle(&mut app);
            assert_eq!(app.format, Some(format), "{}", app.status);
            app.start(Request::Preview(vec![0]));
            idle(&mut app);
            assert!(matches!(app.preview, Some(Preview::Text(ref text)) if text=="预览内容"));
            app.start(Request::Run(None));
            idle(&mut app);
            if format == Format::Tar {
                assert_eq!(
                    app.status,
                    "TAR 结构与复读检查通过 · 原包不含文件内容校验码"
                );
            } else {
                assert_eq!(app.status, "完整性测试通过");
            }
            let out = tempfile::tempdir()?;
            app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
            idle(&mut app);
            assert!(app.status.starts_with("已解压到"), "{}", app.status);
            assert_eq!(
                fs::read_to_string(out.path().join("sample/说明.txt"))?,
                "预览内容"
            );
        }
        Ok(())
    }

    #[test]
    fn thumbnail_view_decodes_visible_images_and_handles_corrupt() -> Result<()> {
        let make_png = |w: u32, h: u32, color: [u8; 4]| -> Result<Vec<u8>> {
            let img = image::RgbaImage::from_pixel(w, h, image::Rgba(color));
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)?;
            Ok(buf)
        };
        let png_a = make_png(240, 120, [20, 180, 120, 255])?;
        let png_b = make_png(64, 96, [200, 90, 40, 255])?;
        let corrupt_png = b"\x89PNG\r\n\x1a\nnot-a-valid-png".as_slice();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gallery.zip");
        fs::write(
            &path,
            sample(&[
                ("alpha.png", &png_a),
                ("beta.PNG", &png_b),
                ("broken.png", corrupt_png),
                ("readme.txt", b"hello thumbnails"),
            ])?,
        )?;

        let mut app = Engine::default();
        app.open(path);
        idle(&mut app);

        for index in 0..3 {
            app.thumbnail(index);
            idle(&mut app);
        }
        assert_eq!(app.thumbs[&0].as_ref().unwrap().1, [240, 120]);
        assert_eq!(app.thumbs[&1].as_ref().unwrap().1, [64, 96]);
        assert!(app.thumbs[&2].is_err());
        assert!(!app.thumbs.contains_key(&3));
        app.start(Request::Preview(vec![1]));
        idle(&mut app);
        assert!(matches!(
            app.preview,
            Some(Preview::Picture {
                original: [64, 96],
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn thumbnail_cache_evicts_lru_and_clears_on_archive_switch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut e = sample_engine(tmp.path())?;
        for i in 0..MAX_THUMBS {
            e.cache_thumb(i, Err(i.to_string()));
        }
        e.touch_thumbnail(0);
        e.cache_thumb(MAX_THUMBS, Err("next".into()));
        assert!(e.thumbs.contains_key(&0));
        assert!(!e.thumbs.contains_key(&1));
        assert!(e.thumbs.contains_key(&MAX_THUMBS));
        assert_eq!(e.thumbs.len(), MAX_THUMBS);
        e.reload();
        idle(&mut e);
        assert!(e.thumbs.is_empty());
        Ok(())
    }
    #[test]
    fn main_window_pause_and_resume_toggle_during_extraction() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;
        let p = dir.path().join("pause_many.zip");
        let names = (0..1500)
            .map(|i| format!("data/{i:04}.txt"))
            .collect::<Vec<_>>();
        let bytes = sample(
            &names
                .iter()
                .map(|name| (name.as_str(), b"line".as_slice()))
                .collect::<Vec<_>>(),
        )?;
        fs::write(&p, &bytes)?;
        let mut app = Engine::default();
        app.open(p);
        idle(&mut app);
        app.start(Request::Run(Some(worker::Extraction {
            destination: out.path().to_owned(),
            zip_threads: ZipThreads::Auto,
            conflict: pinezip::ConflictPolicy::AutoRename,
            scan_required: app.scan_required,
            mode: pinezip::ExtractMode::Smart,
            open_after: false,
            exit_after: false,
            delete_source_after: false,
        })));
        assert!(app.job.as_ref().is_some_and(|j| j.can_pause()));
        app.pause();
        assert!(app.paused());
        assert_eq!(app.task_state, TaskState::Paused);
        app.pause();
        assert!(!app.paused());
        idle(&mut app);
        assert!(app.status.starts_with("已解压到"), "{}", app.status);
        Ok(())
    }
    #[test]
    fn cancel_button_aborts_active_extraction_then_allows_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;
        let p = dir.path().join("many.zip");
        let names = (0..3000)
            .map(|i| format!("data/{i:04}.txt"))
            .collect::<Vec<_>>();
        let bytes = sample(
            &names
                .iter()
                .map(|name| (name.as_str(), b"line".as_slice()))
                .collect::<Vec<_>>(),
        )?;
        fs::write(&p, &bytes)?;
        let mut app = Engine::default();
        app.open(p.clone());
        idle(&mut app);
        app.start(Request::Run(Some(worker::Extraction {
            destination: out.path().to_owned(),
            zip_threads: ZipThreads::Auto,
            conflict: pinezip::ConflictPolicy::AutoRename,
            scan_required: app.scan_required,
            mode: pinezip::ExtractMode::Smart,
            open_after: false,
            exit_after: false,
            delete_source_after: false,
        })));
        let started = Instant::now();
        while out.path().read_dir()?.next().is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{}",
                app.status
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        app.cancel();
        idle(&mut app);
        assert_eq!(app.status, "已取消");
        assert_eq!(out.path().read_dir()?.count(), 0);
        assert_eq!(fs::read(&p)?, bytes);
        app.start(Request::Run(None));
        idle(&mut app);
        assert_eq!(app.status, "完整性测试通过");
        Ok(())
    }

    #[test]
    fn open_preview_and_extract_xz_and_tar_xz_in_gui() -> Result<()> {
        use lzma_rust2::{XzOptions, XzWriter};

        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;

        // .xz single file
        let xz_path = dir.path().join("说明.txt.xz");
        let mut xw = XzWriter::new(Vec::new(), XzOptions::with_preset(3))?;
        xw.write_all(b"hello xz gui")?;
        fs::write(&xz_path, xw.finish()?)?;

        let mut app = Engine::default();
        app.open(xz_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Xz));
        assert_eq!(app.list.len(), 1);
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(_))));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("说明.txt/说明.txt"))?,
            b"hello xz gui"
        );

        // .tar.xz archive
        let tar_xz_path = dir.path().join("pack.tar.xz");
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let data = b"hello tar.xz gui";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "notes.txt", &data[..])?;
            builder.finish()?;
        }
        let mut tw = XzWriter::new(Vec::new(), XzOptions::with_preset(3))?;
        tw.write_all(&tar_buf)?;
        fs::write(&tar_xz_path, tw.finish()?)?;

        app.open(tar_xz_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::TarXz));
        assert_eq!(app.archive.as_ref().unwrap().root(), "pack");
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(_))));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("pack/notes.txt"))?,
            b"hello tar.xz gui"
        );
        Ok(())
    }

    #[test]
    fn open_preview_and_extract_lz_and_tar_lz_in_gui() -> Result<()> {
        use lzma_rust2::{LzipOptions, LzipWriter};

        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;

        // .lz single file
        let lz_path = dir.path().join("说明.txt.lz");
        let mut lw = LzipWriter::new(Vec::new(), LzipOptions::with_preset(3));
        lw.write_all(b"hello lz gui")?;
        fs::write(&lz_path, lw.finish()?)?;

        let mut app = Engine::default();
        app.open(lz_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Lz));
        assert_eq!(app.list.len(), 1);
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(_))));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("说明.txt/说明.txt"))?,
            b"hello lz gui"
        );

        // .tar.lz archive
        let tar_lz_path = dir.path().join("bundle.tar.lz");
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let data = b"hello tar.lz gui";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "notes.txt", &data[..])?;
            builder.finish()?;
        }
        let mut tw = LzipWriter::new(Vec::new(), LzipOptions::with_preset(3));
        tw.write_all(&tar_buf)?;
        fs::write(&tar_lz_path, tw.finish()?)?;

        app.open(tar_lz_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::TarLz));
        assert_eq!(app.archive.as_ref().unwrap().root(), "bundle");
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(_))));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("bundle/notes.txt"))?,
            b"hello tar.lz gui"
        );
        Ok(())
    }

    #[test]
    fn open_preview_and_extract_cpio_gz_and_uue_in_gui() -> Result<()> {
        use flate2::{Compression, write::GzEncoder};

        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;

        // Build a minimal SVR4 newc cpio.gz
        let mut cpio = Vec::new();
        let push_newc = |buf: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]| {
            let mut name_nul = name.as_bytes().to_vec();
            name_nul.push(0);
            let hdr = format!(
                "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
                0u32,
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
                name_nul.len() as u32,
                0u32,
            );
            buf.extend_from_slice(hdr.as_bytes());
            buf.extend_from_slice(&name_nul);
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
            buf.extend_from_slice(data);
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
        };
        push_newc(&mut cpio, "note.txt", 0o100644, b"hello cpio.gz gui");
        push_newc(&mut cpio, "TRAILER!!!", 0, b"");

        let cpio_gz_path = dir.path().join("pack.cpio.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&cpio)?;
        fs::write(&cpio_gz_path, gz.finish()?)?;

        let mut app = Engine::default();
        app.open(cpio_gz_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::CpioGz));
        assert_eq!(app.archive.as_ref().unwrap().root(), "pack");
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(_))));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("pack/note.txt"))?,
            b"hello cpio.gz gui"
        );

        // UUE file
        let uue_path = dir.path().join("sample.uue");
        fs::write(&uue_path, b"begin 644 hello.txt\n%:&5L;&\\`\n`\nend\n")?;
        app.open(uue_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Uue));
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(ref text)) if text == "hello"));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(fs::read(out.path().join("sample/hello.txt"))?, b"hello");
        Ok(())
    }

    #[test]
    fn open_preview_and_extract_zipx_deb_and_rpm_in_gui() -> Result<()> {
        use flate2::{Compression, write::GzEncoder};

        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;

        // .zipx
        let src = dir.path().join("zx_src");
        fs::create_dir(&src)?;
        fs::write(src.join("说明.txt"), b"hello zipx gui")?;
        let zipx_path = dir.path().join("demo.zipx");
        pinezip::pack(&zipx_path, &src)?;

        let mut app = Engine::default();
        app.open(zipx_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Zip));
        assert!(app.list.iter().any(|e| e.zip_method == Some(95)));
        let file_idx = app.list.iter().position(|e| !e.dir).unwrap();
        app.start(Request::Preview(vec![file_idx]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(ref text)) if text == "hello zipx gui"));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("zx_src/说明.txt"))?,
            b"hello zipx gui"
        );

        // .deb (ar with debian-binary + data.tar.gz)
        let mut tar_buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_buf);
            let data = b"hello deb gui";
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            b.append_data(&mut hdr, "usr/share/doc/readme.txt", &data[..])?;
            b.finish()?;
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_buf)?;
        let data_tgz = gz.finish()?;
        let mut deb = b"!<arch>\n".to_vec();
        let push_ar = |buf: &mut Vec<u8>, name: &str, data: &[u8]| {
            buf.extend_from_slice(
                format!(
                    "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                    name,
                    0,
                    0,
                    0,
                    100644,
                    data.len()
                )
                .as_bytes(),
            );
            buf.extend_from_slice(data);
            if !data.len().is_multiple_of(2) {
                buf.push(b'\n');
            }
        };
        push_ar(&mut deb, "debian-binary", b"2.0\n");
        push_ar(&mut deb, "data.tar.gz", &data_tgz);
        let deb_path = dir.path().join("pkg.deb");
        fs::write(&deb_path, deb)?;

        app.open(deb_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Deb));
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(ref text)) if text == "hello deb gui"));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(
            fs::read(out.path().join("usr/share/doc/readme.txt"))?,
            b"hello deb gui"
        );

        // .rpm (lead + sig hdr + main hdr + cpio.gz)
        let mut cpio = Vec::new();
        let push_newc = |buf: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]| {
            let mut name_nul = name.as_bytes().to_vec();
            name_nul.push(0);
            let hdr = format!(
                "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
                0u32,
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
                name_nul.len() as u32,
                0u32,
            );
            buf.extend_from_slice(hdr.as_bytes());
            buf.extend_from_slice(&name_nul);
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
            buf.extend_from_slice(data);
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
        };
        push_newc(&mut cpio, "opt/app.txt", 0o100644, b"hello rpm gui");
        push_newc(&mut cpio, "TRAILER!!!", 0, b"");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&cpio)?;
        let cpio_gz = gz.finish()?;
        let mut rpm = vec![0u8; 96];
        rpm[0..4].copy_from_slice(b"\xed\xab\xee\xdb");
        rpm[4] = 3;
        // Signature header (empty, 16 bytes -> already 8-byte aligned)
        rpm.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // Main header (empty, 16 bytes)
        rpm.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        rpm.extend_from_slice(&cpio_gz);
        let rpm_path = dir.path().join("pkg.rpm");
        fs::write(&rpm_path, rpm)?;

        app.open(rpm_path);
        idle(&mut app);
        assert_eq!(app.format, Some(Format::Rpm));
        app.start(Request::Preview(vec![0]));
        idle(&mut app);
        assert!(matches!(app.preview, Some(Preview::Text(ref text)) if text == "hello rpm gui"));
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        idle(&mut app);
        assert_eq!(fs::read(out.path().join("opt/app.txt"))?, b"hello rpm gui");
        Ok(())
    }

    #[test]
    fn closing_waits_for_cancel_and_removes_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir()?;
        let p = dir.path().join("big.zip");
        fs::write(&p, sample(&[("large", &vec![0; 12 << 20])])?)?;
        let mut app = Engine::default();
        app.open(p.clone());
        idle(&mut app);
        app.start(Request::Run(Some(extract(out.path(), ZipThreads::Auto))));
        assert!(!app.close());
        idle(&mut app);
        assert!(app.exit_requested && app.job.is_none());
        assert_eq!(out.path().read_dir()?.count(), 0);
        assert!(p.is_file());
        Ok(())
    }
}
