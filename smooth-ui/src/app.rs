use crate::{
    copy_text,
    engine::Engine,
    forms::{Form, Forms},
    options::{Options, Section},
    prefs::UserPrefs,
    prompt,
    telemetry::TelemetrySampler,
    themes::ColorMode,
    tree::{SortColumn, ViewFilter, VisibleRow},
    view,
    worker::{Request, TaskState},
};
use pinezip::{
    Entry, MODES, Preview,
    edit_session::ExternalTools,
    shell::{self, ShellBatch, ShellCommand},
};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Home,
    Browse,
    Commands,
    Create,
    Extract,
    Tools,
    Settings,
    Tasks,
    Viewer,
    Edit,
    History,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Home,
    Advanced(Page),
    EnterWorkspace,
    Open,
    Pack(bool),
    Check,
    Extract,
    Page(bool),
    Theme,
    Min,
    WindowScale(i32),
    PinTop,
    PinBottom,
    Close,
    Cancel,
    Pause,
    Back,
    Forward,
    Up,
    Path,
    Search,
    AllDirs,
    Clear,
    Reload,
    Grid,
    Sidebar,
    Inspector,
    RecentPanel,
    SettingsGroup(usize),
    Metadata(bool),
    ColumnScroll(bool),
    Row(usize),
    HomeRow(usize),
    PreviewSelected,
    OpenDefault(usize),
    FileMenuChoice(usize),
    DismissFileMenu,
    Select(usize),
    SelectAll,
    Folder(usize),
    Recent(usize),
    Sort(SortColumn),
    Category(usize),
    Option(usize),
    Submit,
    ExtractSelected,
    Previous,
    Next,
    Zoom(i32),
    Reset,
    Scroll(i32),
    PreviewScroll(i32),
    Nested(usize),
    NestedUp,
    Copy,
    PdfTurn(i32),
    Add,
    Replace,
    Rename,
    Delete,
    Comment,
    Apply,
    Discard,
    Checksum,
    CopyHash(bool),
    Encoding,
    ChooseEncoding(usize),
    DismissEncoding,
    Override,
    ClearOverrides,
    External(bool),
    EndEdit,
    WriteBack,
    Columns,
    Density,
    SaveItem,
    Reveal,
}
pub struct Doc {
    pub path: PathBuf,
    pub items: Arc<[Entry]>,
    pub total: u64,
    pub format: &'static str,
}
pub struct PictureRequest {
    pub revision: u64,
    pub path: Vec<usize>,
    pub name: String,
    intent: PictureIntent,
}

#[derive(PartialEq, Eq)]
enum PictureIntent {
    Show,
    Enlarge,
    Navigate,
}

#[derive(Clone, Copy)]
pub struct EncodingMenu {
    pub entry: Option<usize>,
    pub selected: usize,
}

pub struct FileMenu {
    pub source: Action,
    pub index: usize,
    pub anchor: (f32, f32),
    pub items: Vec<(&'static str, Action)>,
    revision: u64,
}

#[derive(Default)]
pub struct State {
    pub e: Engine,
    pub prefs: UserPrefs,
    pub options: Options,
    pub forms: Forms,
    pub page: Page,
    pub viewport: Option<(f32, f32)>,
    pub doc: Option<Doc>,
    pub encoding_menu: Option<EncodingMenu>,
    pub file_menu: Option<FileMenu>,
    pub start: usize,
    pub dark: bool,
    pub busy: bool,
    pub failed: bool,
    pub paused: Option<bool>,
    pub message: String,
    pub rows: Vec<VisibleRow>,
    pub filter: ViewFilter,
    pub selected: BTreeSet<usize>,
    pub anchor: Option<usize>,
    pub offset: usize,
    pub panel: usize,
    pub preview_offset: usize,
    picture_prefetch_key: Option<(u64, usize, usize)>,
    pub meta: bool,
    pub temporary_inspector: bool,
    pub grid: bool,
    pub zoom: f32,
    pub commands: String,
    pub metrics: TelemetrySampler,
    pub history: Vec<String>,
    pub forward: Vec<String>,
    pub tree_offset: usize,
    pub last_open: Option<PathBuf>,
    pub horizontal: usize,
    revision: u64,
    pub quick: bool,
    pub close_at: Option<std::time::Instant>,
    pub pan: [f32; 2],
    pub focused: Option<usize>,
    picture_request: Option<PictureRequest>,
}
pub(crate) const DEFAULT_COL_WIDTHS: [f32; 10] = [
    280.0, // Name
    96.0,  // Size
    98.0,  // PackedSize
    82.0,  // FileType
    102.0, // Modified
    74.0,  // Ratio
    90.0,  // Crc
    64.0,  // Encrypted
    82.0,  // Method
    72.0,  // Encoding
];
pub fn recent_label(path: &str, label: &str) -> String {
    if matches!(std::path::Path::new(path).try_exists(), Ok(false)) {
        crate::language::localized_format!("缺失 · {label}", "Missing · {label}")
    } else {
        label.into()
    }
}
pub const CATEGORIES: [(&str, &str); 7] = [
    ("全部", "all"),
    ("图片", "image"),
    ("文本", "text"),
    ("文档", "doc"),
    ("音视频", "media"),
    ("压缩包", "archive"),
    ("其他", "other"),
];
pub const SORTS: [(SortColumn, &str); 10] = [
    (SortColumn::Name, "名称"),
    (SortColumn::Size, "原始大小"),
    (SortColumn::PackedSize, "压缩后"),
    (SortColumn::FileType, "类型"),
    (SortColumn::Modified, "修改日期"),
    (SortColumn::Ratio, "体积比"),
    (SortColumn::Crc, "CRC32"),
    (SortColumn::Encrypted, "加密"),
    (SortColumn::Method, "算法"),
    (SortColumn::Encoding, "编码"),
];

impl State {
    pub fn startup() -> Option<Self> {
        let prefs = UserPrefs::load();
        crate::language::set_english(prefs.english_ui);
        let mut s = Self {
            prefs,
            zoom: 1.,
            ..Default::default()
        };
        if !s.prefs.remember_window_geometry {
            s.prefs.window_pos = None;
            s.prefs.window_size = None;
            s.prefs.home_window_size = None;
            s.prefs.window_maximized = false;
        }
        s.set_preferences();
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        match args.first().and_then(|p| p.to_str()) {
            Some("--shell") => {
                let cmd = ShellCommand::from_id(args.get(1)?.to_str()?)?;
                let path = std::path::Path::new(args.get(2)?);
                let batch = if args.len() > 3 {
                    shell::selected_batch(cmd, args[2..].iter().map(PathBuf::from))
                } else {
                    shell::coalesce_invocation(cmd, path)
                };
                let ShellBatch::Ready {
                    action,
                    paths,
                    skipped,
                } = batch
                else {
                    return None;
                };
                if action == ShellCommand::Open {
                    s.page = Page::Browse;
                    s.e.open(paths.first()?.clone())
                } else {
                    s.quick = true;
                    s.page = Page::Tasks;
                    s.e.start(Request::ShellBatch(action, paths, skipped))
                }
            }
            Some("--advanced") => {
                s.page = Page::Browse;
                if let Some(path) = args.get(1) {
                    s.e.open(path.into())
                }
            }
            _ => {
                if let Some(p) = args.first() {
                    s.e.open(p.into())
                }
            }
        }
        s.sync();
        Some(s)
    }
    pub(crate) fn set_preferences(&mut self) {
        self.dark = match self.prefs.color_mode {
            ColorMode::Dark | ColorMode::HighContrast => true,
            ColorMode::Light => false,
            ColorMode::System => {
                self.prefs.color_mode.is_high_contrast_active() || crate::themes::system_dark()
            }
        };
        self.e.scan_required = self.options.scan_required;
        self.metrics.enabled = self.prefs.telemetry_enabled;
        if !self.metrics.enabled {
            self.metrics.reset();
        }
        self.metrics
            .set_interval_ms(self.prefs.telemetry_interval_ms);
    }
    pub fn sync(&mut self) {
        self.busy = self.e.busy() && !self.e.prefetching_picture();
        self.failed = self.e.task_state == TaskState::Failed;
        self.paused = self.e.can_pause().then(|| self.e.paused());
        self.message = self.e.status.clone();
        if self.e.revision != self.revision {
            self.file_menu = None;
            self.picture_request = None;
            self.revision = self.e.revision;
            self.doc = self.e.format.map(|f| Doc {
                path: self.e.path.clone(),
                items: self.e.list.clone(),
                total: self
                    .e
                    .list
                    .iter()
                    .fold(0u64, |n, e| n.saturating_add(e.size)),
                format: f.capability().name,
            });
            if self.doc.is_some() && self.prefs.record_recent {
                self.prefs
                    .push_recent_archive(self.e.path.display().to_string());
                if let Err(err) = self.prefs.save() {
                    self.message = crate::language::localized_format!("保存最近记录失败 · {err}", "Could not save recent history · {err}");
                }
            }
            self.start = 0;
            self.selected.clear();
            self.history.clear();
            self.forward.clear();
            self.filter = ViewFilter::default();
            self.grid = false;
            self.meta = false;
            self.tree_offset = 0;
            self.temporary_inspector = false;
            self.horizontal = 0;
            self.preview_offset = 0;
            self.rebuild();
        }
    }
    pub fn tick(&mut self) -> bool {
        let mut changed = self.e.poll();
        if self.quick
            && !self.e.busy()
            && self.e.shell.is_some()
            && self.e.task_state == TaskState::Succeeded
        {
            let now = std::time::Instant::now();
            if self.close_at.is_none() {
                changed = true;
            }
            if now
                >= *self
                    .close_at
                    .get_or_insert(now + std::time::Duration::from_secs(4))
            {
                self.e.exit_requested = true;
                self.quick = false;
                self.close_at = None;
            }
        }
        if self.revision != self.e.revision {
            self.sync();
            return true;
        }
        if let Some(p) = &self.e.progress
            && self.e.busy()
        {
            changed |= self
                .metrics
                .poll(p.speed_bps, p.active_threads, p.configured_threads)
                .is_some();
        }
        if self.grid && self.page == Page::Browse {
            for idx in self
                .rows
                .iter()
                .skip(self.offset)
                .take(self.capacity())
                .filter_map(|r| r.entry_index)
            {
                self.e.touch_thumbnail(idx);
            }
        }
        if self.file_menu.is_none()
            && !self.e.busy()
            && let Some(i) = self.next_thumbnail()
        {
            self.e.thumbnail(i);
            changed = true;
        }
        if self.file_menu.is_none() && self.picture_request.is_none() {
            self.e.prefetch_picture_when_idle();
        }
        if changed {
            if self.page == Page::Browse && matches!(self.e.preview, Some(Preview::Notice(_))) {
                self.temporary_inspector = true;
            }
            self.sync();
        }
        changed
    }
    pub fn set_viewport(&mut self, viewport: (f32, f32)) {
        let visible_focus = self.focused.filter(|&row| {
            row >= self.offset && row < self.offset + self.capacity()
        });
        self.viewport = Some(viewport);
        let stride = self.row_stride();
        let cap = self.capacity();
        if let Some(row) = visible_focus {
            if row >= self.offset + cap {
                self.offset = (row + 1 - cap).div_ceil(stride) * stride;
            }
        }
        self.offset = (self.offset / stride * stride).min(self.max_offset());
        self.start = self.start.min(self.e.list.len().saturating_sub(1));
        self.tree_offset = self.tree_offset.min(
            self.e.tree.nodes().len().saturating_sub(view::tree_capacity(self)),
        );
    }

    pub fn row_stride(&self) -> usize {
        if self.grid { view::browser_layout(self).tile_columns() } else { 1 }
    }

    fn max_offset(&self) -> usize {
        let stride = self.row_stride();
        self.rows.len().saturating_sub(self.capacity()).div_ceil(stride) * stride
    }
    fn next_thumbnail(&self) -> Option<usize> {
        if !self.grid || self.page != Page::Browse {
            return None;
        }
        self.rows
            .iter()
            .skip(self.offset)
            .take(self.capacity())
            .filter_map(|r| r.entry_index)
            .find(|i| {
                !self.e.thumbs.contains_key(i)
                    && pinezip::preview::is_previewable_image_name(&self.e.list[*i].name)
            })
    }
    pub fn active(&self) -> bool {
        self.close_at.is_some()
            || self.e.busy()
            || self.e.active_edit.is_some()
            || self.next_thumbnail().is_some()
            || self.e.picture_prefetch_pending()
    }
    pub fn capacity(&self) -> usize {
        let (_, height) = view::dimensions(self);
        if self.grid {
            self.row_stride() * (((height - 305.) / 149.).floor() as usize).max(1)
        } else {
            (((height - 328.) / (self.prefs.density.row_height() + 6.)).floor() as usize).max(1)
        }
    }
    pub fn rebuild(&mut self) {
        self.rows = self.e.tree.visible_rows(&self.filter);
        self.offset = 0;
        self.anchor = None;
        self.focused = None;
    }
    fn navigate(&mut self, path: String, remember: bool) {
        let clean = path.trim_matches('/');
        if clean == self.filter.dir_path
            && self.filter.query.is_empty()
            && self.filter.category.is_none()
        {
            return;
        }
        if self.e.tree.node_by_path(clean).is_none() {
            self.e.status = crate::language::tr("目录不存在").into();
            return;
        }
        if remember {
            self.history.push(self.filter.dir_path.clone());
            self.forward.clear();
        }
        self.filter.dir_path = clean.into();
        self.picture_request = None;
        self.filter.query.clear();
        self.filter.category = None;
        self.selected.clear();
        self.temporary_inspector = false;
        self.e.preview = None;
        self.rebuild();
    }
    fn selection_changed(&mut self) {
        self.picture_request = None;
        self.preview_offset = 0;
        self.pan = [0.; 2];
        self.meta = true;
        if self.selected_index().ok().as_ref() != self.e.preview_path.first() {
            self.e.preview = None;
            self.e.preview_path.clear();
        }
    }

    fn select_file(&mut self, index: usize) {
        self.selected = BTreeSet::from([index]);
        self.selection_changed();
    }

    fn reveal_home_selection(&mut self, index: usize) {
        if self.page != Page::Home {
            return;
        }
        self.page = Page::Browse;
        let name = self.e.list[index].name.replace('\\', "/");
        self.navigate(
            name.rsplit_once('/').map_or("", |(dir, _)| dir).into(),
            true,
        );
        if let Some(row) = self
            .rows
            .iter()
            .position(|row| row.entry_index == Some(index))
        {
            self.offset = row / self.capacity() * self.capacity();
            self.focused = Some(row);
            self.anchor = Some(row);
        }
        self.select_file(index);
    }

    fn request_picture(&mut self, path: Vec<usize>, name: String, intent: PictureIntent) {
        self.picture_request = Some(PictureRequest {
            revision: self.e.revision,
            path,
            name,
            intent,
        });
    }
    fn preview_selected(&mut self, intent: PictureIntent) -> Result<(), String> {
        let index = self.metadata_file().ok_or(crate::language::tr("请只选择一个文件"))?;
        self.reveal_home_selection(index);
        let path =
            if intent == PictureIntent::Enlarge && self.e.preview_path.first() == Some(&index) {
                self.e.preview_path.clone()
            } else {
                vec![index]
            };
        let loaded = self.e.preview_path == path && self.e.preview.is_some();
        let pending = self.e.preview_pending(&path);
        if !loaded && !pending && !self.e.can_start_file_request() {
            return Err(crate::language::tr("当前任务尚未结束，请稍后再预览").into());
        }
        self.meta = false;
        self.temporary_inspector = true;
        self.preview_offset = 0;
        let name = self.e.list[index].name.clone();
        if !loaded && !pending {
            self.e.start(Request::Preview(path.clone()));
        }
        if intent == PictureIntent::Enlarge {
            self.request_picture(path, name, intent);
        } else {
            // An inline preview must never create a detached picture window.
            self.picture_request = None;
        }
        Ok(())
    }
    pub fn take_picture(&mut self) -> Option<PictureRequest> {
        let request = self.picture_request.as_ref()?;
        if self.e.preview_path == request.path && self.e.revision == request.revision {
            let request = self.picture_request.take()?;
            if matches!(self.e.preview, Some(Preview::Picture { .. })) {
                return Some(request);
            }
            if request.intent == PictureIntent::Enlarge && self.e.preview.is_some() {
                self.show_viewer();
            }
        } else if !self.e.preview_pending(&request.path) {
            self.picture_request = None;
        }
        None
    }
    pub fn dismiss_picture_navigation(&mut self) {
        if self
            .picture_request
            .as_ref()
            .is_some_and(|request| request.intent == PictureIntent::Navigate)
        {
            self.picture_request = None;
        }
    }
    fn show_viewer(&mut self) {
        self.pan = [0.; 2];
        self.meta = false;
        self.zoom = 1.;
        self.preview_offset = 0;
        self.page = Page::Viewer;
    }
    fn picture_siblings(&self, index: usize) -> Vec<usize> {
        fn parent(name: &str) -> &str {
            name.rsplit_once(['/', '\\']).map_or("", |(dir, _)| dir)
        }
        let parent_name = parent(&self.e.list[index].name);
        self.e
            .list
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                !entry.dir
                    && parent(&entry.name) == parent_name
                    && pinezip::preview::is_previewable_image_name(&entry.name)
            })
            .map(|(i, _)| i)
            .collect()
    }
    pub fn update_picture_prefetch(&mut self, current: Option<&PictureRequest>) {
        let count = self.prefs.picture_prefetch.min(6);
        let key = current.and_then(|request| match request.path.as_slice() {
            [index] if request.revision == self.e.revision && count != 0 => {
                Some((request.revision, *index, count))
            }
            _ => None,
        });
        if self.picture_prefetch_key == key {
            return;
        }
        self.picture_prefetch_key = key;
        let mut neighbors = Vec::new();
        if let Some((_, index, count)) = key {
            let siblings = self.picture_siblings(index);
            if let Some(position) = siblings.iter().position(|&sibling| sibling == index) {
                let len = siblings.len();
                for step in 1..=count.min(len - 1) {
                    for candidate in [
                        siblings[(position + step) % len],
                        siblings[(position + len - step) % len],
                    ] {
                        if !self
                            .e
                            .zip_details
                            .get(candidate)
                            .is_some_and(|details| details.encrypted)
                            && !neighbors.contains(&candidate)
                        {
                            neighbors.push(candidate);
                        }
                    }
                }
            }
        }
        self.e.plan_picture_prefetch(neighbors);
    }
    pub fn adjacent_picture(&mut self, current: &PictureRequest, forward: bool) {
        if current.revision != self.e.revision
            || current.path.len() != 1
            || (self.e.busy() && !self.e.prefetching_picture())
        {
            return;
        }
        let index = current.path[0];
        let siblings = self.picture_siblings(index);
        if let Some(pos) = siblings.iter().position(|&i| i == index)
            && siblings.len() > 1
        {
            let step = if forward { 1 } else { siblings.len() - 1 };
            let next = siblings[(pos + step) % siblings.len()];
            let name = self.e.list[next].name.clone();
            self.select_file(next);
            self.meta = false;
            self.e.start(Request::Preview(vec![next]));
            self.request_picture(vec![next], name, PictureIntent::Navigate);
        }
    }
    pub fn inspector_visible(&self) -> bool {
        self.prefs.show_inspector || self.temporary_inspector
    }
    fn selected_index(&self) -> Result<usize, String> {
        if self.selected.len() != 1 {
            return Err(crate::language::tr("请只选择一个文件").into());
        }
        Ok(*self.selected.first().unwrap())
    }
    pub fn dropped(&mut self, mut paths: Vec<PathBuf>) {
        if self.page == Page::Create {
            self.forms.add_inputs(paths);
            self.panel = 0;
            return;
        }
        if paths.len() == 1 && paths[0].is_file() && self.page != Page::Create {
            let p = paths.pop().unwrap();
            if self.e.format.is_some()
                && self.e.zip_editable()
                && crate::input::message(
                    crate::language::tr("添加文件"),
                    crate::language::tr("添加到当前 ZIP？"),
                    &[(1, crate::language::tr("添加")), (2, crate::language::tr("打开归档"))],
                ) == 1
            {
                if let Err(err) = self.add_files(vec![p]) {
                    self.e.status = err;
                }
            } else {
                self.e.open(p);
            }
        } else if !paths.is_empty() {
            self.create(paths);
        }
        self.sync()
    }
    fn create(&mut self, inputs: Vec<PathBuf>) {
        self.forms.create(inputs, &self.prefs);
        self.forms.zip_name_encoding(self.options.zip_name_encoding);
        self.page = Page::Create;
        self.panel = 0;
    }
    fn extract(&mut self, selected: bool) -> Result<(), String> {
        if self.e.format.is_none() {
            return Err(crate::language::tr("请先打开归档").into());
        }
        if selected && self.selected.is_empty() {
            return Err(crate::language::tr("请选择要解压的文件").into());
        }
        self.forms.extract(
            &self.e.path,
            selected.then(|| self.selected.iter().copied().collect()),
            &self.prefs,
        );
        if let Some(z) = &self.e.archive {
            self.forms.archive(z)
        }
        self.forms
            .extraction_options(self.options.conflict, self.options.scan_required);
        self.page = Page::Extract;
        self.panel = 0;
        Ok(())
    }
    fn add_files(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        let mut changes = self.e.edits.clone();
        for path in paths {
            let name = view::name(&path);
            let target = if self.filter.dir_path.is_empty() {
                name
            } else {
                format!("{}/{name}", self.filter.dir_path)
            };
            changes.add_path(path, target).map_err(|e| e.to_string())?;
        }
        self.e.edits = changes;
        self.e.status = crate::language::localized_format!("{} 项待保存", "{} pending changes", self.e.edits.pending_count());
        Ok(())
    }
    pub fn form(&self) -> Option<Form> {
        match self.page {
            Page::Create => Some(Form::Create),
            Page::Extract => Some(Form::Extract),
            _ => None,
        }
    }
    fn section(&self) -> Option<Section> {
        match self.page {
            Page::Settings => Some(Section::Settings),
            Page::Tools => Some(Section::Tools),
            _ => None,
        }
    }
    pub fn menu(&self) -> Vec<(&'static str, &'static str, Action)> {
        use Action::*;
        let mut menu = if self.page == crate::app::Page::Edit {
            vec![
                (crate::language::tr("添加文件"), crate::language::tr("选择一个或多个文件"), Add),
                (crate::language::tr("重命名"), "F2", Rename),
                (crate::language::tr("替换文件"), crate::language::tr("保留条目路径"), Replace),
                (crate::language::tr("删除或恢复"), "Delete", Delete),
                (crate::language::tr("归档注释"), crate::language::tr("编辑 ZIP 注释"), Comment),
                (crate::language::tr("应用修改"), crate::language::tr("保存到原归档"), Apply),
                (crate::language::tr("放弃修改"), crate::language::tr("清空待保存操作"), Discard),
                (crate::language::tr("外部编辑"), crate::language::tr("监控并自动回写"), External(true)),
                (crate::language::tr("立即回写"), crate::language::tr("同步修改"), WriteBack),
                (crate::language::tr("结束编辑"), crate::language::tr("保留未回写的副本"), EndEdit),
            ]
        } else {
            vec![
                (crate::language::tr("打开压缩包"), "Ctrl+O", Open),
                (crate::language::tr("新建压缩包"), "Ctrl+N", Advanced(crate::app::Page::Create)),
                (crate::language::tr("解压全部"), crate::language::tr("选择解压模式"), Extract),
                (crate::language::tr("解压所选"), crate::language::tr("仅解压选中项"), ExtractSelected),
                (crate::language::tr("提取单项到目录"), crate::language::tr("保留文件名，不覆盖已有文件"), SaveItem),
                (crate::language::tr("测试归档"), "F5", Check),
                (crate::language::tr("计算校验和"), crate::language::tr("CRC32 和 SHA-256"), Checksum),
                (
                    crate::language::tr("编辑 ZIP"),
                    crate::language::tr("添加、替换、删除、注释与回写"),
                    Advanced(crate::app::Page::Edit),
                ),
                (crate::language::tr("外部查看"), crate::language::tr("使用配置的程序打开副本"), External(false)),
                (crate::language::tr("外部编辑"), crate::language::tr("保存后监控回写"), External(true)),
                (
                    crate::language::tr("工具箱"),
                    crate::language::tr("分卷、合并、修复和凭据"),
                    Advanced(crate::app::Page::Tools),
                ),
                (crate::language::tr("设置"), "Ctrl+,", Advanced(crate::app::Page::Settings)),
                (crate::language::tr("任务详情"), crate::language::tr("进度与诊断"), Advanced(crate::app::Page::Tasks)),
                (crate::language::tr("文件名编码"), crate::language::tr("自动或指定字符集"), Encoding),
                (crate::language::tr("单项编码"), crate::language::tr("为所选项指定字符集"), Override),
                (crate::language::tr("清空单项编码"), crate::language::tr("重新读取目录"), ClearOverrides),
                (crate::language::tr("切换缩略图"), crate::language::tr("列表与图片"), Grid),
                (crate::language::tr("侧边栏"), crate::language::tr("显示或隐藏"), Sidebar),
                (crate::language::tr("预览面板"), crate::language::tr("显示或隐藏"), Inspector),
                (crate::language::tr("列表密度"), crate::language::tr("切换行高"), Density),
                (crate::language::tr("列宽"), crate::language::tr("输入各列显示宽度"), Columns),
                (
                    crate::language::tr("最近打开"),
                    crate::language::tr("查看或清空记录"),
                    Advanced(crate::app::Page::History),
                ),
                (crate::language::tr("刷新"), crate::language::tr("重新读取归档"), Reload),
            ]
        };
        if !self.e.zip_editable() {
            menu.retain(|(_, _, cmd)| !matches!(cmd, Advanced(crate::app::Page::Edit)));
        }
        if self.page == crate::app::Page::Commands && !self.commands.is_empty() {
            menu.retain(|(t, h, _)| t.contains(&self.commands) || h.contains(&self.commands));
        }
        menu
    }
    pub fn fields(&self) -> Vec<(String, String)> {
        if let Some(f) = self.form() {
            return self.forms.rows(f);
        }
        if let Some(s) = self.section() {
            return self.options.rows(s, &self.prefs);
        }
        if self.page == Page::History {
            return self
                .prefs
                .recent_archives
                .iter()
                .map(|p| {
                    (
                        recent_label(p, &view::name(std::path::Path::new(p))),
                        p.clone(),
                    )
                })
                .collect();
        }
        self.menu()
            .into_iter()
            .map(|(l, v, _)| (l.into(), v.into()))
            .collect()
    }
    pub fn active_columns(&self) -> [bool; 10] {
        let c = &self.prefs.columns;
        [
            true,
            true,
            c.packed,
            c.file_type,
            c.modified,
            c.ratio,
            c.crc,
            c.encrypted,
            c.method,
            c.encoding,
        ]
    }
    pub fn pan_image(&mut self, offset: [f32; 2]) {
        if let Some(Preview::Picture { pixels, .. }) = &self.e.preview {
            let fit =
                (1104. / pixels.width() as f32).min(553. / pixels.height() as f32) * self.zoom;
            let x = ((pixels.width() as f32 * fit - 1104.) * 0.5).max(0.);
            let y = ((pixels.height() as f32 * fit - 553.) * 0.5).max(0.);
            self.pan = [offset[0].clamp(-x, x), offset[1].clamp(-y, y)];
        }
    }
    pub fn resize_column(&mut self, i: usize, w: f32) {
        let widths = self.prefs.column_widths.get_or_insert(DEFAULT_COL_WIDTHS);
        widths[i] = w.clamp(if i == 0 { 110. } else { 48. }, 600.);
    }
    pub fn nested_available(&self, i: usize) -> bool {
        let Some(Preview::Directory(dir)) = &self.e.preview else {
            return false;
        };
        dir.depth < pinezip::preview::MAX_NESTING
            && dir.entries.get(i).is_some_and(|e| {
                let lower = e.name.to_ascii_lowercase();
                !e.dir
                    && e.size <= dir.remaining_bytes
                    && [
                        ".zip", ".zipx", ".jar", ".apk", ".docx", ".xlsx", ".pptx", ".epub",
                    ]
                    .iter()
                    .any(|suffix| lower.ends_with(suffix))
            })
    }
    fn scroll_preview(&mut self, n: i32) {
        let width = if self.page == Page::Viewer {
            view::dimensions(self).0 - 48.
        } else {
            view::browser_layout(self).inspector.map_or(244., |r| r.w - 24.)
        };
        let next = self.preview_offset.saturating_add_signed(n as isize);
        let count = |s: &str| {
            view::wrapped_lines(s, (width / 7.8) as usize)
                .take(next + 1)
                .count()
        };
        let rows = if self.meta {
            view::metadata_rows(&self.metadata(), width, self.prefs.font_scale).len()
        } else {
            match &self.e.preview {
                Some(Preview::Text(t)) => count(t),
                Some(Preview::Notice(message)) => count(message),
                Some(Preview::Directory(d)) => d.entries.len(),
                _ => 0,
            }
        };
        self.preview_offset = next.min(rows.saturating_sub(1));
    }
    pub fn scroll(&mut self, n: i32) {
        if self.page == Page::Home {
            let len = self.e.list.len();
            let page = view::home_capacity(self);
            if n > 0 && self.start + page < len {
                self.start += page;
            } else if n < 0 {
                self.start = self.start.saturating_sub(page);
            }
        } else if self.page == Page::Browse {
            let step = self.row_stride();
            self.offset = self.offset.saturating_add_signed(n as isize * step as isize).min(self.max_offset());
        } else if self.page == Page::Viewer {
            self.scroll_preview(n)
        } else if self.page == Page::Tasks {
            let (w, h) = view::dimensions(self);
            let width = ((w - 142.) / 7.8).max(8.) as usize;
            let rows = view::wrapped_lines(&self.task_report(), width).count();
            let visible = ((h - 573.) / 22.) as usize;
            self.panel = self
                .panel
                .saturating_add_signed(n as isize)
                .min(rows.saturating_sub(visible));
        } else {
            self.panel = self
                .panel
                .saturating_add_signed(n as isize)
                .min(self.fields().len().saturating_sub(view::field_capacity(self)))
        }
    }
    fn file_menu_items(&self, index: usize) -> Vec<(&'static str, Action)> {
        let entry = &self.e.list[index];
        let mut items = Vec::new();
        let link = self
            .e
            .archive
            .as_ref()
            .is_some_and(|archive| archive.is_link(index));
        let encrypted = self
            .e
            .zip_details
            .get(index)
            .is_some_and(|details| details.encrypted);
        if !link && self.e.can_start_file_request() {
            items.push((crate::language::tr("用默认应用打开"), Action::OpenDefault(index)));
            let image = pinezip::preview::is_previewable_image_name(&entry.name);
            let text_or_archive = std::path::Path::new(&entry.name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "txt"
                            | "log"
                            | "csv"
                            | "tsv"
                            | "json"
                            | "xml"
                            | "ini"
                            | "yaml"
                            | "yml"
                            | "toml"
                            | "html"
                            | "css"
                            | "rs"
                            | "py"
                            | "js"
                            | "zip"
                            | "zipx"
                    )
                });
            if image
                || (entry.size <= pinezip::preview::PREVIEW_BYTES
                    && (text_or_archive
                        || pinezip::preview::is_previewable_document_name(&entry.name)))
            {
                items.push((crate::language::tr("预览"), Action::PreviewSelected));
            }
            if !encrypted {
                items.push((crate::language::tr("提取到目录"), Action::SaveItem));
            }
            items.push((crate::language::tr("计算校验和"), Action::Checksum));
        }
        items.push((crate::language::tr("元数据"), Action::Metadata(true)));
        if !self.e.busy() && self.e.zip_editable() {
            if self.e.edits.deletes.contains(&index) {
                items.push((crate::language::tr("撤销删除标记"), Action::Delete));
                return items;
            }
            items.push((crate::language::tr("重命名"), Action::Rename));
            if !link && !encrypted {
                items.push((crate::language::tr("替换文件"), Action::Replace));
                if self.e.edits.is_empty() && ExternalTools::load().editor.is_some() {
                    items.push((crate::language::tr("外部编辑"), Action::External(true)));
                }
            }
            items.push((crate::language::tr("标记删除"), Action::Delete));
        }
        items
    }

    pub fn open_file_menu(&mut self, hit: Option<Action>, anchor: (f32, f32)) -> bool {
        let Some(source) = hit else { return false };
        let index = match (self.page, source) {
            (Page::Browse, Action::Row(row) | Action::Select(row)) => {
                self.rows.get(row).and_then(|row| row.entry_index)
            }
            (Page::Home, Action::HomeRow(index)) => Some(index),
            _ => None,
        };
        let Some(index) = index.filter(|&i| self.e.list.get(i).is_some_and(|entry| !entry.dir))
        else {
            return false;
        };
        self.file_menu = Some(FileMenu {
            source,
            index,
            anchor,
            revision: self.e.revision,
            items: self.file_menu_items(index),
        });
        true
    }

    fn run_file_menu_choice(&mut self, choice: usize) -> Result<(), String> {
        let Some(menu) = self.file_menu.take() else {
            return Ok(());
        };
        let Some(&(_, action)) = menu.items.get(choice) else {
            return Ok(());
        };
        if self.e.revision != menu.revision
            || !self.e.list.get(menu.index).is_some_and(|entry| !entry.dir)
        {
            return Err(crate::language::tr("归档已变化，请重新打开文件菜单").into());
        }
        if !self
            .file_menu_items(menu.index)
            .iter()
            .any(|&(_, candidate)| candidate == action)
        {
            return Err(crate::language::tr("当前无法执行此文件操作").into());
        }

        self.select_file(menu.index);
        if !matches!(
            action,
            Action::OpenDefault(_) | Action::SaveItem | Action::PreviewSelected
        ) {
            self.reveal_home_selection(menu.index);
        }
        if let Action::Row(row) | Action::Select(row) = menu.source {
            self.anchor = Some(row);
        }
        self.handle(action, false, false)
    }
    pub fn double_click(&self, hit: Option<Action>, y: f32) -> Option<Action> {
        match hit {
            None if y < 68. && self.page != Page::Home => Some(Action::WindowScale(0)),
            Some(Action::Row(i)) => self
                .rows
                .get(i)
                .and_then(|row| row.entry_index)
                .filter(|&index| !self.e.list[index].dir)
                .map(Action::OpenDefault),
            Some(Action::HomeRow(index)) if self.page == Page::Home => self
                .e
                .list
                .get(index)
                .filter(|entry| !entry.dir)
                .map(|_| Action::OpenDefault(index)),
            _ => None,
        }
    }
    pub fn act(&mut self, a: Action, ctrl: bool, shift: bool) {
        if self.quick && !matches!(a, Action::Pause | Action::Cancel | Action::Min) {
            self.quick = false;
            self.close_at = None;
        }
        let old_language = crate::language::english();
        let result = self.handle(a, ctrl, shift);
        crate::language::set_english(self.prefs.english_ui);
        match result {
            Err(err) => self.e.status = err,
            Ok(()) if old_language != self.prefs.english_ui => self.e.refresh_status_language(),
            Ok(()) => {}
        }
        self.sync();
    }

    fn handle(&mut self, a: Action, ctrl: bool, shift: bool) -> Result<(), String> {
        use crate::app::Page as P;
        use Action::*;
        if !matches!(a, FileMenuChoice(_)) {
            self.file_menu = None;
        }
        if !matches!(a, Encoding | Override | ChooseEncoding(_)) {
            self.encoding_menu = None;
        }
        if self.e.busy()
            && matches!(
                a,
                Submit
                    | Apply
                    | Delete
                    | Replace
                    | Add
                    | Rename
                    | Comment
                    | Discard
                    | Override
                    | Encoding
                    | ChooseEncoding(_)
                    | ClearOverrides
            )
        {
            return Err(crate::language::tr("请等待当前任务结束").into());
        }
        if matches!(a, Add | Rename | Replace | Comment | Delete | Apply) && !self.e.zip_editable()
        {
            return Err(crate::language::tr("当前归档不支持 ZIP 编辑").into());
        }
        match a {
            Home => {
                self.picture_request = None;
                self.forms.clear_secrets();
                if self.page == P::Home {
                    if self.e.close() {
                        self.e.clear_archive();
                        self.doc = None;
                        self.revision = 0;
                        self.start = 0;
                        self.rows.clear();
                        self.selected.clear();
                        self.e.scan_required = self.options.scan_required;
                    }
                } else {
                    self.page = P::Home;
                }
            }
            EnterWorkspace => self.handle(Advanced(P::Browse), ctrl, shift)?,
            Advanced(page) => {
                if page != P::Viewer {
                    self.picture_request = None;
                }
                if self.form().is_some() && page != self.page {
                    self.forms.clear_secrets()
                }
                self.panel = 0;
                match page {
                    P::Tools => {
                        self.options.enter(Section::Tools);
                        self.page = page
                    }
                    P::Settings => {
                        self.options.enter(Section::Settings);
                        self.page = page
                    }
                    P::Create => self.create(vec![]),
                    P::Extract => self.extract(false)?,
                    P::Commands => {
                        self.commands.clear();
                        self.page = page
                    }
                    P::Viewer => self.preview_selected(PictureIntent::Enlarge)?,
                    _ => self.page = page,
                }
            }
            Back if self.page == P::Settings && self.options.formats_open() => {
                self.options.close_formats();
                self.panel = 0;
            }
            Back if self.page != P::Browse => {
                self.forms.clear_secrets();
                self.page = if self.page == P::Home {
                    P::Home
                } else {
                    P::Browse
                };
                self.panel = 0;
            }
            Back => {
                if let Some(p) = self.history.pop() {
                    self.forward.push(self.filter.dir_path.clone());
                    self.navigate(p, false)
                }
            }
            Forward => {
                if let Some(p) = self.forward.pop() {
                    self.history.push(self.filter.dir_path.clone());
                    self.navigate(p, false)
                }
            }
            Up => self.navigate(
                self.filter
                    .dir_path
                    .rsplit_once('/')
                    .map_or("", |v| v.0)
                    .into(),
                true,
            ),
            Path => {
                if let Some(v) = prompt(crate::language::tr("转到归档目录"), &self.filter.dir_path, false) {
                    self.navigate(v.replace('\\', "/"), true)
                }
            }
            Open => {
                if let Some(path) = rfd::FileDialog::new().pick_file() {
                    if self.page != P::Home {
                        self.page = P::Browse;
                    }
                    self.e.open(path)
                }
            }
            Pack(folder) => {
                let f = rfd::FileDialog::new();
                let src = if folder {
                    f.pick_folder()
                } else {
                    f.pick_file()
                };
                if let Some(input) = src
                    && let Some(output) = rfd::FileDialog::new()
                        .add_filter("ZIP", &["zip"])
                        .set_file_name(format!("{}.zip", view::name(&input)))
                        .save_file()
                {
                    if output.exists()
                        || !output
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                    {
                        return Err(crate::language::tr("请指定尚不存在的 .zip 文件").into());
                    }
                    self.e.start(Request::Pack {
                        input,
                        output,
                        name_encoding: self.options.zip_name_encoding,
                    });
                }
            }
            Check if self.doc.is_some() => self.e.start(Request::Run(None)),
            Check => return Err(crate::language::tr("请先打开归档").into()),
            Extract | ExtractSelected => self.extract(a == ExtractSelected)?,
            Theme => {
                self.prefs.color_mode = ColorMode::toggled(self.dark);
                self.set_preferences();
                self.save()?;
            }
            Cancel => self.e.cancel(),
            Pause => self.e.pause(),
            Page(d) => self.scroll(
                if d { 1 } else { -1 }
                    * if self.page == P::Browse {
                        (self.capacity() / self.row_stride()) as i32
                    } else {
                        view::field_capacity(self) as i32
                    },
            ),
            Scroll(n) => self.scroll(n),
            PreviewScroll(n) => self.scroll_preview(n),
            HomeRow(index) => {
                if let Some(entry) = self.e.list.get(index) {
                    if entry.dir {
                        let path = entry.name.clone();
                        self.page = P::Browse;
                        self.navigate(path, true);
                    } else {
                        self.select_file(index);
                    }
                }
            }
            FileMenuChoice(choice) => self.run_file_menu_choice(choice)?,
            DismissFileMenu => {}
            OpenDefault(index) => {
                if self.e.list.get(index).is_some_and(|entry| !entry.dir) {
                    if !self.e.can_start_file_request() {
                        return Err(crate::language::tr("当前任务尚未结束，请稍后再打开文件").into());
                    }
                    self.select_file(index);
                    self.e.start(Request::OpenDefault {
                        index,
                        scan_required: self.e.scan_required,
                    });
                }
            }
            Row(i) | Select(i) => {
                let Some(row) = self.rows.get(i) else {
                    return Ok(());
                };
                self.focused = Some(i);
                if row.is_virtual_dir {
                    self.navigate(row.dir_path.clone(), true);
                    return Ok(());
                }
                if let Some(idx) = row.entry_index {
                    if shift {
                        let j = self
                            .anchor
                            .filter(|&anchor| anchor < self.rows.len())
                            .unwrap_or(i);
                        if !ctrl {
                            self.selected.clear()
                        }
                        self.selected.extend(
                            self.rows[j.min(i)..=j.max(i)]
                                .iter()
                                .filter_map(|r| r.entry_index),
                        );
                        self.selection_changed();
                    } else if ctrl || matches!(a, Select(_)) {
                        if !self.selected.remove(&idx) {
                            self.selected.insert(idx);
                        }
                        self.anchor = Some(i);
                        self.selection_changed();
                    } else {
                        if let Some(entry) = self.e.list.get(idx).filter(|entry| entry.dir) {
                            self.navigate(entry.name.clone(), true);
                            return Ok(());
                        }
                        self.select_file(idx);
                        self.anchor = Some(i);
                    }
                }
            }
            SelectAll => {
                self.selected = self.rows.iter().filter_map(|r| r.entry_index).collect();
                self.selection_changed();
                self.e.status = crate::language::localized_format!("已选 {} 项", "{} selected", self.selected.len());
            }
            Sort(col) => {
                self.filter.sort_asc = self.filter.sort_col != col || !self.filter.sort_asc;
                self.filter.sort_col = col;
                self.rebuild()
            }
            Folder(i) => {
                if let Some(node) = self.e.tree.node(i) {
                    self.navigate(node.full_path.clone(), true)
                }
            }
            Recent(i) => {
                if let Some(p) = self.prefs.recent_archives.get(i).map(PathBuf::from) {
                    if p.is_file() {
                        self.e.open(p);
                        self.page = P::Browse;
                    } else if confirm(crate::language::tr("文件不存在，移除此记录？")) {
                        self.prefs.recent_archives.remove(i);
                        self.save()?;
                    }
                }
            }
            Search if self.page == P::Commands => {
                if let Some(q) = prompt(crate::language::tr("搜索命令"), &self.commands, false) {
                    self.commands = q;
                    self.panel = 0;
                }
            }
            Search => {
                if let Some(q) = prompt(crate::language::tr("搜索归档内容"), &self.filter.query, false) {
                    self.filter.query = q;
                    self.rebuild()
                }
            }
            AllDirs => {
                self.filter.search_all = !self.filter.search_all;
                self.rebuild()
            }
            Clear if self.page == P::History => {
                if confirm(crate::language::tr("清空最近打开记录？")) {
                    self.prefs.recent_archives.clear();
                    self.save()?;
                    self.panel = 0;
                }
            }
            Clear => {
                self.filter.query.clear();
                self.filter.category = None;
                self.rebuild();
            }
            Reload => {
                if self.doc.is_some() {
                    self.e.reload()
                }
            }
            Category(i) => {
                self.filter.category = (i != 0).then(|| CATEGORIES[i].1.into());
                self.rebuild();
            }
            Grid => {
                self.grid = !self.grid;
                self.offset = 0
            }
            Sidebar => {
                self.prefs.show_sidebar = !self.prefs.show_sidebar;
                self.save()?;
            }
            RecentPanel => {
                self.prefs.show_recent_sidebar = !self.prefs.show_recent_sidebar;
                self.save()?;
            }
            SettingsGroup(i)
                if self.page == P::Settings && i < self.options.group_tabs().count() =>
            {
                self.options.enter(Section::Settings);
                self.handle(Option(i + 1), false, false)?;
            }
            SettingsGroup(_) => return Err(crate::language::tr("找不到设置分类").into()),
            Inspector => {
                self.prefs.show_inspector = !self.inspector_visible();
                self.temporary_inspector = false;
                self.save()?;
            }
            ColumnScroll(forward) => {
                let active = self.active_columns();
                self.horizontal = if forward {
                    (self.horizontal + 1..active.len())
                        .find(|&i| active[i] && active[i + 1..].contains(&true))
                        .unwrap_or(self.horizontal)
                } else {
                    (1..self.horizontal).rev().find(|&i| active[i]).unwrap_or(0)
                };
            }
            PreviewSelected | Metadata(false) => self.preview_selected(PictureIntent::Show)?,
            Metadata(true) => {
                if let Some(index) = self.metadata_file() {
                    self.reveal_home_selection(index);
                }
                self.meta = true;
                self.preview_offset = 0;
                self.temporary_inspector = true;
                self.picture_request = None;
            }
            Option(i) => {
                self.horizontal = 0;
                if let Some(f) = self.form() {
                    self.forms.click(f, i)?;
                    self.forms.sync_prefs(&mut self.prefs)?;
                    if let Some(n) = self.forms.scroll_to() {
                        self.panel = n
                    }
                } else if let Some(s) = self.section() {
                    let req = self.options.click(
                        s,
                        i,
                        &mut self.prefs,
                        self.e.format.map(|_| self.e.path.as_path()),
                    )?;
                    if self.options.take_reset_scroll() {
                        self.panel = 0
                    }
                    self.set_preferences();
                    if let Some(req) = req {
                        self.e.start(req);
                        if self.e.busy() {
                            self.page = P::Tasks;
                        }
                    }
                } else if let Some((_, _, cmd)) = self.menu().get(i).copied() {
                    self.page = P::Browse;
                    self.handle(cmd, false, false)?;
                }
            }
            Submit => {
                if let Some(f) = self.form() {
                    let req = self.forms.submit(f)?;
                    let secret = self.forms.take_unlock();
                    self.forms.sync_prefs(&mut self.prefs)?;
                    self.forms.clear_secrets();
                    self.metrics.reset();
                    self.e.start_unlocked(req, secret);
                    self.page = P::Tasks;
                }
            }
            Next | Previous => {
                let pics: Vec<_> = self
                    .rows
                    .iter()
                    .filter_map(|r| r.entry_index)
                    .filter(|&i| pinezip::preview::is_previewable_image_name(&self.e.list[i].name))
                    .collect();
                if !pics.is_empty() {
                    let cur = pics
                        .iter()
                        .position(|i| self.selected.contains(i))
                        .unwrap_or(0);
                    let index =
                        pics[(cur + if a == Next { 1 } else { pics.len() - 1 }) % pics.len()];
                    self.select_file(index);
                    self.meta = false;
                    self.e.start(Request::Preview(vec![index]));
                    self.zoom = 1.;
                }
            }
            Zoom(step) => {
                self.zoom = (self.zoom * 1.2f32.powi(step)).clamp(0.2, 12.);
                self.pan_image(self.pan);
            }
            Reset => {
                self.pan = [0.; 2];
                self.zoom = 1.;
                self.preview_offset = 0;
                self.horizontal = 0;
            }
            Nested(i) => {
                if !self.nested_available(i) {
                    return Err(crate::language::tr("此条目仅支持查看目录信息").into());
                }
                let mut path = self.e.preview_path.clone();
                path.push(i);
                self.picture_request = None;
                self.e.start(Request::Preview(path));
                self.preview_offset = 0;
            }
            NestedUp => {
                self.picture_request = None;
                let mut path = self.e.preview_path.clone();
                path.pop();
                if !path.is_empty() {
                    self.e.start(Request::Preview(path));
                    self.preview_offset = 0;
                }
            }
            PdfTurn(delta) => {
                if let Some(Preview::PdfPage { page, count, .. }) = &self.e.preview
                    && let [index] = self.e.preview_path.as_slice()
                    && let Some(target) = page
                        .checked_add_signed(delta)
                        .filter(|target| target < count)
                {
                    self.e.start(Request::PdfPage {
                        index: *index,
                        page: target,
                    });
                }
            }
            Copy => {
                let data = if self.page == P::Tasks {
                    self.task_report()
                } else if self.meta {
                    self.metadata()
                } else if let Some(Preview::Text(t)) = &self.e.preview {
                    t.clone()
                } else {
                    self.e.status.clone()
                };
                copy_text(&data)?;
                self.e.status = crate::language::tr("已复制").into();
            }
            Add => {
                if let Some(paths) = rfd::FileDialog::new().pick_files() {
                    self.add_files(paths)?;
                }
            }
            Replace => {
                let i = self.selected_index()?;
                if let Some(path) = rfd::FileDialog::new().pick_file() {
                    self.e
                        .edits
                        .set_replace_entry(&self.e.list, i, path)
                        .map_err(|e| e.to_string())?;
                }
            }
            Rename => {
                let i = self.selected_index()?;
                let name = self.e.edits.renames.get(&i).unwrap_or(&self.e.list[i].name);
                if let Some(n) = prompt(crate::language::tr("重命名归档条目"), name, false) {
                    self.e
                        .edits
                        .set_rename_entry(&self.e.list, i, &n)
                        .map_err(|e| e.to_string())?;
                }
            }
            Delete => {
                if self.selected.is_empty() {
                    return Err(crate::language::tr("请选择条目").into());
                }
                for &i in &self.selected {
                    if self.e.edits.deletes.contains(&i) {
                        self.e.edits.unmark_delete_entry(&self.e.list, i)
                    } else {
                        self.e.edits.mark_delete_entry(&self.e.list, i)
                    }
                }
            }
            Comment => {
                if let Some(text) = prompt(
                    crate::language::tr("ZIP 注释"),
                    self.e.edits.comment.as_ref().unwrap_or(&self.e.comment),
                    false,
                ) {
                    self.e.edits.comment = Some(text);
                }
            }
            Apply => {
                if !self.e.edits.is_empty()
                    && confirm(&crate::language::localized_format!(
                        "将 {} 项修改写入原 ZIP？", "Apply {} changes to the original ZIP?",
                        self.e.edits.pending_count()
                    ))
                {
                    self.e.commit_edits();
                }
            }
            Discard => {
                if confirm(crate::language::tr("放弃当前全部待保存修改？")) {
                    self.e.edits = Default::default();
                    self.e.status = crate::language::tr("已放弃修改").into()
                }
            }
            CopyHash(sha) => {
                let i = self.selected_index()?;
                let h = self
                    .e
                    .checksum
                    .as_ref()
                    .filter(|h| h.index == i)
                    .ok_or(crate::language::tr("请先计算校验和"))?;
                copy_text(&if sha {
                    h.sha256.clone()
                } else {
                    format!("{:08X}", h.crc32)
                })?;
                self.e.status = crate::language::tr("已复制校验和").into();
            }
            Checksum => {
                self.preview_offset = 0;
                let i = self.selected_index()?;
                self.e.start(Request::Checksum(i));
                self.meta = true;
                self.temporary_inspector = true;
            }
            Encoding | Override => {
                if self.encoding_menu.take().is_none() {
                    let entry = if a == Override {
                        Some(self.selected_index()?)
                    } else {
                        None
                    };
                    let selected = match entry {
                        Some(i) => self
                            .e
                            .overrides
                            .get(&i)
                            .and_then(|code| MODES.iter().position(|mode| *mode == code))
                            .unwrap_or(0),
                        None => self.e.mode,
                    };
                    self.encoding_menu = Some(EncodingMenu { entry, selected });
                }
            }
            ChooseEncoding(index) => {
                if let Some(menu) = self.encoding_menu.take()
                    && let Some(&mode) = MODES.get(index)
                    && index != menu.selected
                {
                    if let Some(entry) = menu.entry {
                        if index == 0 {
                            self.e.overrides.remove(&entry);
                        } else {
                            self.e.overrides.insert(entry, mode.into());
                        }
                    } else {
                        self.e.mode = index;
                    }
                    self.e.reload();
                }
            }
            DismissEncoding => {}
            ClearOverrides => {
                self.e.overrides.clear();
                self.e.reload();
            }
            External(edit) => {
                let index = self.selected_index()?;
                let tools = ExternalTools::load();
                let program = if !edit
                    && pinezip::preview::is_previewable_image_name(&self.e.list[index].name)
                {
                    tools.image_viewer
                } else {
                    tools.editor
                }
                .ok_or(crate::language::tr("请先在设置中配置外部程序"))?;
                self.e.start(if edit {
                    Request::StartExternalEdit { index, program }
                } else {
                    Request::StartExternalView { index, program }
                });
            }
            EndEdit => self.e.end_edit(),
            WriteBack => self.e.write_back(),
            SaveItem => {
                let i = self.selected_index()?;
                if let Some(out) = rfd::FileDialog::new()
                    .set_title(crate::language::tr("提取到目录（保留原名）"))
                    .pick_folder()
                {
                    self.e.start(Request::ExtractItem(i, out))
                }
            }
            Reveal => {
                if let Some(p) = self
                    .e
                    .summary
                    .as_ref()
                    .and_then(|s| s.output_path.as_ref())
                    .or_else(|| self.e.shell.as_ref()?.destination.as_ref())
                    .or(self.last_open.as_ref())
                    && p.exists()
                {
                    std::process::Command::new("explorer.exe")
                        .arg(p.canonicalize().map_err(|e| e.to_string())?)
                        .spawn()
                        .map_err(|e| e.to_string())?;
                }
            }
            Density => {
                let ds = crate::themes::ListDensity::ALL;
                self.prefs.density = ds[(ds
                    .iter()
                    .position(|d| *d == self.prefs.density)
                    .unwrap_or(1)
                    + 1)
                    % 3];
                self.save()?
            }
            Columns => {
                if let Some(s) = prompt(
                    crate::language::tr("列宽 · 名称、大小、压缩后、类型、日期、比例、CRC、加密、算法、编码"),
                    &self
                        .prefs
                        .column_widths
                        .unwrap_or(DEFAULT_COL_WIDTHS)
                        .map(|v| v.to_string())
                        .join(","),
                    false,
                ) {
                    let v: Vec<f32> = s
                        .split([',', '，'])
                        .filter_map(|q| q.trim().parse().ok())
                        .collect();
                    if v.len() != 10 || v.iter().any(|n| !(48.0..=600.).contains(n)) {
                        return Err(crate::language::tr("请提供 10 项 48–600 之间的列宽").into());
                    }
                    self.prefs.column_widths = v.try_into().ok();
                    self.save()?;
                }
            }
            WindowScale(delta) => {
                self.prefs.window_maximized = delta == 0 && !self.prefs.window_maximized;
                if delta != 0 {
                    let [w, h] = self.prefs.window_size.unwrap_or([view::DESK.0, view::DESK.1]);
                    self.prefs.window_size = Some([
                        (w + 96. * delta as f32).max(view::MIN_WORKSPACE.0),
                        (h + 64. * delta as f32).max(view::MIN_WORKSPACE.1),
                    ]);
                }
                if self.prefs.remember_window_geometry {
                    self.save()?;
                }
            }
            Min | Close | PinTop | PinBottom => {}
        }
        Ok(())
    }
    fn save(&self) -> Result<(), String> {
        self.prefs.save().map_err(|e| e.to_string())
    }
    pub fn metadata_file(&self) -> Option<usize> {
        let index = self.selected_index().ok()?;
        self.e
            .list
            .get(index)
            .is_some_and(|entry| !entry.dir)
            .then_some(index)
    }

    pub fn metadata(&self) -> String {
        if let Ok(index) = self.selected_index()
            && let Some(entry) = self.e.list.get(index)
        {
            let kind = if entry.dir { crate::language::tr("目录") } else { crate::language::tr("文件") };
            let mut info = format!("{}\n{}    {kind}\n{}    {}", entry.name, crate::language::tr("类型"), crate::language::tr("编码"), entry.enc);
            if !entry.dir {
                info.push_str(&format!("\n{}    {}", crate::language::tr("原始大小"), view::size(entry.size)));
            }
            if let Some(details) = self.e.zip_details.get(index) {
                if !entry.dir {
                    info.push_str(&format!("\n{}    {}", crate::language::tr("压缩后"), view::size(details.packed)));
                    let encrypted = if details.encrypted { crate::language::tr("是") } else { crate::language::tr("否") };
                    info.push_str(&format!("\n{}    {encrypted}", crate::language::tr("加密")));
                }
                if let Some((year, month, day)) = details.date {
                    info.push_str(&format!("\n{}    {year:04}-{month:02}-{day:02}", crate::language::tr("修改日期")));
                }
            }
            if let Some(hash) = &self.e.checksum
                && hash.index == index
            {
                info.push_str(&format!(
                    "\nCRC32    {:08X}\nSHA-256\n{}",
                    hash.crc32, hash.sha256
                ));
            } else if !entry.dir && (entry.zip_method.is_some() || entry.crc != 0) {
                info.push_str(&format!("\nCRC32    {:08X}", entry.crc));
            }
            return info;
        }
        if !self.selected.is_empty() {
            return if crate::language::english() { format!("{} selected\nSelect one file to see properties", self.selected.len()) } else { format!("已选 {} 项\n请选择单个文件查看属性", self.selected.len()) };
        }
        let mut info = if crate::language::english() { format!("{}\n{} items", self.e.path.display(), self.e.list.len()) } else { format!("{}\n{} 项", self.e.path.display(), self.e.list.len()) };
        if !self.e.comment.is_empty() {
            info.push_str(&format!("\n{}    {}", crate::language::tr("归档注释"), self.e.comment));
        }
        info
    }
    pub fn task_report(&self) -> String {
        let mut s = self.e.status.clone();
        if let Some(summary) = &self.e.summary {
            s.push_str(&crate::language::localized_format!(
                "\n{} · {} / {} · {:.1} 秒 · {}/s\n跳过 {} 项 · 失败 {} 项\n{}", "\n{} · {} / {} · {:.1} s · {}/s\n{} skipped · {} failed\n{}",
                crate::language::task_state(summary.state),
                view::size(summary.bytes_done),
                view::size(summary.bytes_total),
                summary.elapsed_secs,
                view::size(summary.avg_speed_bps as u64),
                summary.skipped_count,
                summary.fail_count,
                summary.message
            ));
        }
        if let Some(r) = &self.e.shell {
            if let Some(path) = &r.single_archive {
                s.push_str(&format!("\n{}", path.display()));
            }
            s.push_str(&crate::language::localized_format!(
                "\n{} · 失败 {} · 跳过 {}\n{}", "\n{} · {} failed · {} skipped\n{}",
                r.summary,
                r.fail_count,
                r.skipped_count,
                r.errors.join("\n")
            ));
        }
        if let Some((path, r)) = &self.e.report {
            s.push_str(&format!("\n{}\n{}", path.display(), r));
        }
        if let Some(path) = &self.e.retained_edit {
            s.push_str(&crate::language::localized_format!("\n已保留副本 {}", "\nCopy retained at {}", path.display()));
        }
        s
    }
}
pub fn confirm(s: &str) -> bool {
    crate::input::confirm(s)
}
