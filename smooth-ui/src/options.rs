//! Declarative settings and tools. The same rows provide text, hit targets and UIA labels.
use crate::{
    input::confirm,
    prefs::UserPrefs,
    prompt,
    themes::{ColorMode, ListDensity},
    worker::Request,
};
use pinezip::{
    ConflictPolicy, ZipNameEncoding,
    edit_session::ExternalTools,
    shell::{self, ShellCommand, ShellConfig},
};
use rfd::FileDialog;
use smooth_motion::{Speed, Style};
use std::path::{Path, PathBuf};

fn system_animations() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    // SPI_GETCLIENTAREAANIMATION writes a Win32 BOOL. Prefer reduced motion on failure.
    let mut enabled = windows::core::BOOL::default();
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && enabled.as_bool()
    }
}

fn resolve_motion(p: &UserPrefs, system: impl FnOnce() -> bool) -> smooth_motion::Motion {
    smooth_motion::Motion {
        reduced: p.reduced_motion || (!p.force_motion && !system()),
        style: if p.calm_motion {
            Style::Calm
        } else {
            Style::Springy
        },
        speed: match p.motion_speed {
            -1 => Speed::Relaxed,
            1 => Speed::Snappy,
            _ => Speed::Normal,
        },
    }
}

impl crate::State {
    pub fn motion(&self) -> smooth_motion::Motion {
        resolve_motion(&self.prefs, system_animations)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Settings,
    Tools,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    General,
    Appearance,
    Compression,
    Extraction,
    System,
    External,
    Performance,
    Security,
    About,
}

const FONT_SIZES: [(&str, f32); 4] = [("小", 0.90), ("标准", 1.00), ("大", 1.15), ("特大", 1.30)];

const GROUPS: [(Group, &str, &str); 9] = [
    (Group::General, "常规", "窗口位置、侧栏、预览、最近记录"),
    (
        Group::Appearance,
        "外观",
        "配色、强调色、字体、密度、动画、动效速度、列",
    ),
    (Group::Compression, "压缩", "线程、ZIP 文件名编码"),
    (Group::Extraction, "解压", "目标目录、重名冲突策略"),
    (
        Group::System,
        "系统集成",
        "Windows 右键菜单、默认应用、扩展名",
    ),
    (Group::External, "外部程序", "编辑器、看图器"),
    (Group::Performance, "性能", "系统资源监控、图片预读"),
    (
        Group::Security,
        "安全",
        "Defender 扫描、删除确认、口令凭据备份",
    ),
    (Group::About, "关于", "版本、格式、诊断信息"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Split,
    Join,
    Repair,
    Backup,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Group(Group),
    Back,
    Search,
    ClearSearch,
    Reset(Group),
    Import,
    Export,
    Language,
    Geometry,
    Sidebar,
    Inspector,
    Recent,
    RecentSidebar,
    ClearArchives,
    ClearDestinations,
    Color,
    Accent,
    Surface,
    SystemAccent,
    ResetColors,
    Motion,
    MotionStyle,
    MotionSpeed,
    Density,
    Scale(usize),
    SidebarWidth,
    InspectorWidth,
    Column(usize),
    ResetColumns,
    Threads,
    Encoding,
    ExtractMode,
    Conflict,
    Monitor,
    Interval,
    PicturePrefetch,
    Scan,
    ConfirmDelete,
    External(bool),
    ClearExternal(bool),
    SaveExternal,
    Defaults,
    CopyDiagnostics,
    Formats,
    Info,
    Start(Tool),
    Remember,
    Forget,
    Source,
    Output,
    Size,
    Preset(u64),
    Native,
    Run,
    ReloadShell,
    Cascade,
    Toggle(ShellCommand),
    Move(usize),
    Extensions,
    Install,
    SaveShell,
    Uninstall,
}

type Row = (Action, String, String);

#[derive(Default)]
pub struct Options {
    pub conflict: ConflictPolicy,
    pub scan_required: bool,
    pub zip_name_encoding: ZipNameEncoding,
    group: Option<Group>,
    formats_open: bool,
    query: String,
    tool: Option<JobForm>,
    shell: Option<ShellConfig>,
    shell_status: String,
    external: ExternalTools,
    reset_scroll: bool,
    notice: String,
    #[cfg(test)]
    pub(crate) clear_history_answer: Option<bool>,
}

struct JobForm {
    tool: Tool,
    native: bool,
    src: PathBuf,
    out: PathBuf,
    bytes: u64,
}

fn text(path: &Path) -> String {
    path.display().to_string()
}
fn on(b: bool) -> &'static str {
    if b { crate::language::tr("开启") } else { crate::language::tr("关闭") }
}
fn color(c: Option<[u8; 3]>) -> String {
    c.map_or_else(
        || crate::language::tr("默认").into(),
        |[r, g, b]| format!("#{r:02X}{g:02X}{b:02X}"),
    )
}
fn parse_color(raw: &str) -> Result<Option<[u8; 3]>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let digits = raw.strip_prefix('#').unwrap_or(raw);
    if !digits.is_ascii() || digits.len() != 6 {
        return Err(crate::language::tr("请输入六位十六进制色值").into());
    }
    let value = u32::from_str_radix(digits, 16).map_err(|_| crate::language::tr("无效的十六进制色值"))?;
    let [_, r, g, b] = value.to_be_bytes();
    Ok(Some([r, g, b]))
}
fn edit_color(value: &mut Option<[u8; 3]>) -> Result<(), String> {
    let initial = if value.is_some() {
        color(*value)
    } else {
        String::new()
    };
    if let Some(raw) = prompt(crate::language::tr("颜色 #RRGGBB（留空恢复默认）"), &initial, false) {
        *value = parse_color(&raw)?;
    }
    Ok(())
}
fn number(title: &str, value: &mut f32, min: f32, max: f32) -> Result<(), String> {
    if let Some(raw) = prompt(title, &value.to_string(), false) {
        let n = raw.trim().parse::<f32>().map_err(|_| crate::language::tr("请输入数字"))?;
        if !(min..=max).contains(&n) {
            return Err(crate::language::localized_format!("范围为 {min} 到 {max}", "Enter a value from {min} to {max}"));
        }
        *value = n;
    }
    Ok(())
}
fn next<T: Copy + PartialEq, const N: usize>(options: [T; N], current: T) -> T {
    options[options
        .iter()
        .position(|x| *x == current)
        .map_or(0, |i| (i + 1) % N)]
}
fn path_label(p: Option<&Path>) -> String {
    p.filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| crate::language::tr("请选择").into(), text)
}

impl JobForm {
    fn new(tool: Tool, archive: Option<&Path>) -> Self {
        let mut f = Self {
            tool,
            native: false,
            src: PathBuf::new(),
            out: PathBuf::new(),
            bytes: 100 << 20,
        };
        if let Some(p) = archive {
            if tool == Tool::Join {
                let mut parts = p.as_os_str().to_owned();
                parts.push(".parts");
                let folder = PathBuf::from(parts);
                if folder.join("pinezip.json").is_file() {
                    f.source(folder);
                }
            } else {
                f.source(p.to_owned());
            }
        }
        f
    }
    fn source(&mut self, path: PathBuf) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let filename = match self.tool {
            Tool::Split => format!("{name}.parts"),
            Tool::Join if self.native => {
                let lower = name.to_ascii_lowercase();
                if let Some(dot) = lower.rfind('.')
                    && lower[dot + 1..].bytes().all(|b| b.is_ascii_digit())
                {
                    format!("merged-{}", &name[..dot])
                } else {
                    format!(
                        "merged-{}.zip",
                        path.file_stem().unwrap_or_default().to_string_lossy()
                    )
                }
            }
            Tool::Join => format!("merged-{}", name.strip_suffix(".parts").unwrap_or(&name)),
            Tool::Repair => format!(
                "{}.repaired.zip",
                path.file_stem().unwrap_or_default().to_string_lossy()
            ),
            Tool::Backup | Tool::Restore => format!("{name}.pzb"),
        };
        self.out = path.with_file_name(filename);
        self.src = path;
    }
    fn choose(&mut self, output: bool) {
        let mut dialog = FileDialog::new();
        if output {
            if let Some(dir) = self.out.parent() {
                dialog = dialog.set_directory(dir);
            }
            if let Some(name) = self.out.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            if matches!(self.tool, Tool::Backup | Tool::Restore) {
                dialog = dialog.add_filter(crate::language::tr("Pressa 凭据备份"), &["pzb"]);
            }
            if self.tool == Tool::Split {
                dialog = dialog.set_title(crate::language::tr("输入新的分卷目录名（不能已存在）"));
            }
            let picked = if self.tool == Tool::Restore {
                dialog.pick_file()
            } else {
                dialog.save_file()
            };
            if let Some(path) = picked {
                self.out = path;
            }
        } else {
            let picked = if self.tool == Tool::Join && !self.native {
                dialog
                    .set_title(crate::language::tr("选择包含 pinezip.json 的目录"))
                    .pick_folder()
            } else {
                dialog.set_title(crate::language::tr("选择源文件")).pick_file()
            };
            if let Some(path) = picked {
                self.source(path);
            }
        }
    }
    fn request(&self) -> Result<Request, String> {
        let (src, out) = (self.src.clone(), self.out.clone());
        if src.as_os_str().is_empty() || out.as_os_str().is_empty() {
            return Err(crate::language::tr("请选择源和目标路径").into());
        }
        if self.tool == Tool::Join && !self.native {
            if !src.join("pinezip.json").is_file() {
                return Err(crate::language::tr("该目录缺少 pinezip.json").into());
            }
        } else if !src.is_file() {
            return Err(crate::language::tr("源文件不存在").into());
        }
        if self.tool == Tool::Restore {
            if !out.is_file() {
                return Err(crate::language::tr("请选择凭据备份文件").into());
            }
        } else if out.try_exists().map_err(|e| e.to_string())? {
            return Err(crate::language::tr("目标已存在，请选择新名称").into());
        }
        Ok(match self.tool {
            Tool::Split if self.bytes == 0 => return Err(crate::language::tr("每卷大小必须大于零").into()),
            // The engine applies the 64 KiB minimum only to ZIP by file signature.
            // Valid 7Z volumes may be smaller, regardless of the source suffix.
            Tool::Split if self.native => Request::SplitNative(src, out, self.bytes),
            Tool::Split => Request::Split(src, out, self.bytes),
            Tool::Join if self.native => Request::JoinNative(src, out),
            Tool::Join => Request::Join(src, out),
            Tool::Repair => Request::Repair(src, out),
            Tool::Backup => Request::BackupKey(src, out),
            Tool::Restore => Request::RestoreKey(src, out),
        })
    }
    fn rows(&self) -> Vec<Row> {
        use Action::*;
        let (label, run) = match self.tool {
            Tool::Split => (crate::language::tr("分卷"), crate::language::tr("开始分卷")),
            Tool::Join => (crate::language::tr("合并分卷"), crate::language::tr("校验并合并")),
            Tool::Repair => (crate::language::tr("修复 ZIP"), crate::language::tr("修复到新包")),
            Tool::Backup => (crate::language::tr("凭据备份"), crate::language::tr("设置备份口令并导出")),
            Tool::Restore => (crate::language::tr("恢复凭据"), crate::language::tr("输入备份口令并恢复")),
        };
        let mut rows = vec![(Back, crate::language::tr("返回工具").into(), label.into())];
        if matches!(self.tool, Tool::Split | Tool::Join) {
            rows.push((
                Native,
                crate::language::tr("分卷类型").into(),
                if self.native {
                    crate::language::tr("原生 ZIP / 7Z")
                } else {
                    crate::language::tr("Pressa 校验清单 · pinezip.json")
                }
                .into(),
            ));
        }
        rows.push((
            Source,
            if self.tool == Tool::Join && !self.native {
                crate::language::tr("分卷目录")
            } else {
                crate::language::tr("源文件")
            }
            .into(),
            path_label(Some(&self.src)),
        ));
        rows.push((
            Output,
            match self.tool {
                Tool::Split => crate::language::tr("新分卷目录"),
                Tool::Restore => crate::language::tr("凭据备份文件"),
                _ => crate::language::tr("新输出文件"),
            }
            .into(),
            path_label(Some(&self.out)),
        ));
        if self.tool == Tool::Split {
            rows.push((Size, crate::language::tr("每卷大小").into(), crate::language::localized_format!("{} 字节", "{} bytes", self.bytes)));
        }
        rows.push((
            Run,
            run.into(),
            if self.tool == Tool::Restore {
                crate::language::tr("将写入 Windows 凭据管理器")
            } else {
                crate::language::tr("保留源文件")
            }
            .into(),
        ));
        if self.tool == Tool::Split {
            for (label, n) in [
                ("100 MiB", 100u64 << 20),
                ("700 MiB", 700 << 20),
                ("4 GiB", 4 << 30),
            ] {
                rows.push((Preset(n), crate::language::localized_format!("预设 · {label}", "Preset · {label}"), crate::language::localized_format!("{n} 字节", "{n} bytes")));
            }
        }
        rows
    }
}
fn columns(p: &UserPrefs) -> [(&'static str, bool); 8] {
    let c = &p.columns;
    [
        (crate::language::tr("压缩后"), c.packed),
        (crate::language::tr("文件类型"), c.file_type),
        (crate::language::tr("修改时间"), c.modified),
        (crate::language::tr("压缩比"), c.ratio),
        ("CRC32", c.crc),
        (crate::language::tr("加密"), c.encrypted),
        (crate::language::tr("压缩算法"), c.method),
        (crate::language::tr("编码"), c.encoding),
    ]
}

impl Options {
    pub fn group_tabs(&self) -> impl Iterator<Item = (&'static str, bool)> + '_ {
        GROUPS
            .iter()
            .map(|(g, title, _)| (crate::language::tr(*title), self.group == Some(*g)))
    }

    pub fn settings_overview(&self) -> bool {
        self.group.is_none() && self.query.is_empty()
    }

    pub fn formats_open(&self) -> bool {
        self.formats_open
    }

    pub fn close_formats(&mut self) {
        self.formats_open = false;
    }

    pub fn enter(&mut self, section: Section) {
        self.close_formats();
        match section {
            Section::Settings => {
                self.group = None;
                self.query.clear();
                self.notice.clear();
            }
            Section::Tools => self.tool = None,
        }
        self.reset_scroll = false;
    }
    pub fn take_reset_scroll(&mut self) -> bool {
        std::mem::take(&mut self.reset_scroll)
    }
    pub fn rows(&self, section: Section, prefs: &UserPrefs) -> Vec<(String, String)> {
        self.entries(section, prefs)
            .into_iter()
            .map(|(_, title, value)| (title, value))
            .collect()
    }
    fn entries(&self, section: Section, p: &UserPrefs) -> Vec<Row> {
        use Action::*;
        let mut rows = vec![];
        macro_rules! add {
            ($a:expr,$name:expr,$value:expr) => {
                rows.push(($a, String::from($name), String::from($value)))
            };
        }
        if section == Section::Tools {
            if let Some(f) = &self.tool {
                return f.rows();
            }
            add!(Start(Tool::Split), crate::language::tr("分卷"), crate::language::tr("校验清单或原生多盘 ZIP / 7Z"));
            add!(Start(Tool::Join), crate::language::tr("合并分卷"), crate::language::tr("验证后写出新文件"));
            add!(Start(Tool::Repair), crate::language::tr("修复 ZIP"), crate::language::tr("只保留可验证的条目"));
            add!(Remember, crate::language::tr("保存归档口令"), crate::language::tr("验证后写入 Windows 凭据管理器"));
            add!(Forget, crate::language::tr("撤销归档口令"), crate::language::tr("从 Windows 凭据管理器移除"));
            add!(Start(Tool::Backup), crate::language::tr("导出凭据备份"), crate::language::tr("加密保存到 .pzb 文件"));
            add!(Start(Tool::Restore), crate::language::tr("从备份恢复凭据"), crate::language::tr("验证匹配后恢复"));
            return rows;
        }
        if self.formats_open {
            for format in pinezip::FORMATS {
                let extensions = format
                    .suffixes
                    .iter()
                    .map(|suffix| format!(".{suffix}"))
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                add!(Info, format.name, extensions);
            }
            return rows;
        }
        let Some(group) = self.group else {
            add!(
                Search,
                crate::language::tr("搜索设置"),
                if self.query.is_empty() {
                    crate::language::tr("输入关键词")
                } else {
                    &self.query
                }
            );
            if !self.query.is_empty() {
                add!(ClearSearch, crate::language::tr("清除筛选"), crate::language::tr("显示全部分类"));
            }
            for (group, name, details) in GROUPS {
                if format!("{} {} {name} {details}", crate::language::tr(name), crate::language::tr(details))
                    .to_lowercase()
                    .contains(&self.query)
                {
                    add!(Group(group), crate::language::tr(name), crate::language::tr(details));
                }
            }
            add!(Import, crate::language::tr("导入设置"), crate::language::tr("选择 JSON 文件"));
            add!(Export, crate::language::tr("导出设置"), crate::language::tr("不包含凭据"));
            if !self.notice.is_empty() {
                add!(Info, crate::language::tr("设置状态"), &self.notice);
            }
            return rows;
        };
        let title = GROUPS.iter().find(|g| g.0 == group).map_or(crate::language::tr("设置"), |g| crate::language::tr(g.1));
        add!(Back, crate::language::tr("返回设置"), title);
        match group {
            self::Group::General => {
                add!(Language, if p.english_ui { "Language" } else { "语言" }, if p.english_ui { "English" } else { "简体中文" });
                add!(
                    Geometry,
                    crate::language::tr("记住窗口位置和大小"),
                    on(p.remember_window_geometry)
                );
                add!(Sidebar, crate::language::tr("显示左侧导航栏"), on(p.show_sidebar));
                add!(Inspector, crate::language::tr("显示预览面板"), on(p.show_inspector));
                add!(Recent, crate::language::tr("记录最近打开"), on(p.record_recent));
                add!(
                    RecentSidebar,
                    crate::language::tr("在侧栏显示最近打开"),
                    on(p.show_recent_sidebar)
                );
                add!(
                    ClearArchives,
                    crate::language::tr("清除最近打开记录"),
                    crate::language::localized_format!("{} 项", "{} items", p.recent_archives.len())
                );
                add!(
                    ClearDestinations,
                    crate::language::tr("清除解压目录记录"),
                    crate::language::localized_format!("{} 项", "{} items", p.recent_dests.len())
                );
            }
            self::Group::Appearance => {
                add!(Color, crate::language::tr("颜色模式"), p.color_mode.label());
                add!(Density, crate::language::tr("列表密度"), p.density.label());
                for (index, (label, scale)) in FONT_SIZES.into_iter().enumerate() {
                    let label = crate::language::tr(label);
                    let selected = (p.font_scale - scale).abs() < 0.001;
                    let value = format!(
                        "{:.0}%{}",
                        scale * 100.,
                        if selected { crate::language::tr(" · 已选") } else { "" }
                    );
                    add!(Scale(index), crate::language::localized_format!("界面字号 · {label}", "Text size · {label}"), value);
                }
                add!(SystemAccent, crate::language::tr("跟随系统强调色"), on(p.follow_system_accent));
                add!(Accent, crate::language::tr("强调色"), color(p.accent_override));
                add!(Surface, crate::language::tr("背景色"), color(p.surface_override));
                add!(ResetColors, crate::language::tr("恢复默认配色"), crate::language::tr("清除自定义颜色"));
                add!(
                    Motion,
                    crate::language::tr("减少动画"),
                    if p.reduced_motion {
                        crate::language::tr("开启")
                    } else if p.force_motion {
                        crate::language::tr("关闭")
                    } else {
                        crate::language::tr("跟随系统")
                    }
                );
                add!(
                    MotionStyle,
                    crate::language::tr("动效风格"),
                    if p.calm_motion { crate::language::tr("平缓") } else { crate::language::tr("弹性") }
                );
                add!(
                    MotionSpeed,
                    crate::language::tr("动效速度"),
                    match p.motion_speed {
                        -1 => crate::language::tr("舒缓"),
                        1 => crate::language::tr("快速"),
                        _ => crate::language::tr("标准"),
                    }
                );
                add!(
                    SidebarWidth,
                    crate::language::tr("导航栏宽度"),
                    format!("{} DIP", p.sidebar_width)
                );
                add!(
                    InspectorWidth,
                    crate::language::tr("预览面板宽度"),
                    format!("{} DIP", p.inspector_width)
                );
                for (index, (name, visible)) in columns(p).into_iter().enumerate() {
                    add!(Column(index), crate::language::localized_format!("显示列 · {name}", "Show column · {name}"), on(visible));
                }
                add!(ResetColumns, crate::language::tr("重置列表列宽和可见列"), crate::language::tr("恢复默认值"));
            }
            self::Group::Compression => {
                add!(
                    Threads,
                    crate::language::tr("默认并发线程"),
                    if p.default_threads == 0 {
                        crate::language::tr("自动").into()
                    } else {
                        p.default_threads.to_string()
                    }
                );
                add!(Encoding, crate::language::tr("ZIP 文件名编码"), crate::language::tr(self.zip_name_encoding.label()));
            }
            self::Group::Extraction => {
                add!(
                    ExtractMode,
                    crate::language::tr("默认解压模式"),
                    match p.default_extract_mode.as_str() {
                        "named" => crate::language::tr("同名目录"),
                        "direct" => crate::language::tr("当前目录"),
                        _ => crate::language::tr("智能解压"),
                    }
                );
                add!(
                    Conflict,
                    crate::language::tr("遇到同名文件"),
                    if self.conflict == ConflictPolicy::Reject {
                        crate::language::tr("拒绝覆盖")
                    } else {
                        crate::language::tr("自动编号")
                    }
                );
            }
            self::Group::Performance => {
                add!(Monitor, crate::language::tr("实时资源监控"), on(p.telemetry_enabled));
                add!(
                    Interval,
                    crate::language::tr("采样间隔"),
                    format!("{} ms", p.telemetry_interval_ms)
                );
                add!(
                    PicturePrefetch,
                    crate::language::tr("相邻图片预读"),
                    if p.picture_prefetch == 0 {
                        crate::language::tr("关闭").into()
                    } else {
                        crate::language::localized_format!("前后各 {} 张", "{} images on each side", p.picture_prefetch)
                    }
                );
            }
            self::Group::Security => {
                add!(Scan, crate::language::tr("解压前强制 Defender 扫描"), on(self.scan_required));
                add!(
                    ConfirmDelete,
                    crate::language::tr("删除源文件前确认"),
                    on(p.confirm_delete_source)
                );
                add!(Info, crate::language::tr("口令和凭据"), crate::language::tr("在工具中保存、撤销、加密备份或恢复"));
            }
            self::Group::System => {
                add!(
                    Defaults,
                    crate::language::tr("压缩文件关联"),
                    crate::language::tr("在 Windows 默认应用中选择 Pressa")
                );
                add!(ReloadShell, crate::language::tr("重新读取经典右键菜单"), &self.shell_status);
                if let Some(config) = &self.shell {
                    add!(Cascade, crate::language::tr("折叠到 Pressa 子菜单"), on(config.cascaded));
                    add!(Extensions, crate::language::tr("关联扩展名"), config.extensions.join(", "));
                    for c in ShellCommand::ALL {
                        add!(Toggle(c), crate::language::shell_command(c), on(config.commands.contains(&c)));
                    }
                    for (i, cmd) in config.commands.iter().enumerate() {
                        add!(
                            Move(i),
                            format!("{}. {}", i + 1, crate::language::shell_command(*cmd)),
                            if i == 0 {
                                crate::language::tr("移至末尾")
                            } else {
                                crate::language::tr("上移一位")
                            }
                        );
                    }
                    add!(SaveShell, crate::language::tr("仅保存配置"), crate::language::tr("保留注册状态"));
                    add!(Install, crate::language::tr("注册经典菜单"), crate::language::tr("写入当前用户注册表"));
                    add!(Uninstall, crate::language::tr("卸载经典菜单"), crate::language::tr("保留其他应用"));
                    add!(
                        Info,
                        crate::language::tr("Windows 11 现代菜单"),
                        crate::language::tr("由稀疏包另行注册，共用命令和扩展名")
                    );
                }
            }
            self::Group::External => {
                for (is_editor, name, path) in [
                    (true, crate::language::tr("外部编辑器"), &self.external.editor),
                    (false, crate::language::tr("外部看图器"), &self.external.image_viewer),
                ] {
                    add!(External(is_editor), name, path_label(path.as_deref()));
                    if path.is_some() {
                        add!(ClearExternal(is_editor), crate::language::localized_format!("清除{name}", "Clear {name}"), crate::language::tr("移除路径"));
                    }
                }
                add!(SaveExternal, crate::language::tr("保存设置"), crate::language::tr("应用编辑器和看图器路径"));
                add!(Back, crate::language::tr("取消"), crate::language::tr("放弃未保存的路径"));
            }
            self::Group::About => {
                add!(
                    Info,
                    crate::language::tr("Pressa"),
                    format!("v{} · Smooth", env!("CARGO_PKG_VERSION"))
                );
                add!(Info, crate::language::tr("开发者"), "Alan & Samantha (AI)");
                add!(Info, crate::language::tr("联系邮箱"), "viasun@outlook.com");
                add!(
                    Formats,
                    crate::language::tr("支持的归档格式"),
                    crate::language::localized_format!("查看 {} 种格式", "View {} formats", pinezip::FORMATS.len())
                );
                add!(
                    Info,
                    crate::language::tr("核心组件"),
                    "Rust · Smooth · DirectWrite · Windows Composition"
                );
                add!(CopyDiagnostics, crate::language::tr("复制系统诊断信息"), crate::language::tr("不包含归档路径和凭据"));
            }
        }
        if !matches!(
            group,
            self::Group::About | self::Group::External | self::Group::System
        ) {
            add!(Reset(group), crate::language::tr("重置当前分类默认设置"), title);
        }
        if !self.notice.is_empty() {
            add!(Info, crate::language::tr("设置状态"), &self.notice);
        }
        rows
    }

    fn reload_shell(&mut self) {
        let status = shell::status();
        self.shell_status = if status.installed {
            crate::language::localized_format!("已注册 · {} 个键", "Registered · {} keys", status.registered_keys)
        } else {
            crate::language::tr("未注册").into()
        };
        self.shell = Some(status.config);
    }
    fn reset(&mut self, g: Group, p: &mut UserPrefs) {
        let d = UserPrefs::default();
        match g {
            Group::General => {
                p.remember_window_geometry = d.remember_window_geometry;
                p.show_sidebar = d.show_sidebar;
                p.show_inspector = d.show_inspector;
                p.record_recent = d.record_recent;
                p.show_recent_sidebar = d.show_recent_sidebar;
            }
            Group::Appearance => {
                p.color_mode = d.color_mode;
                p.density = d.density;
                p.reduced_motion = d.reduced_motion;
                p.force_motion = d.force_motion;
                p.calm_motion = d.calm_motion;
                p.motion_speed = d.motion_speed;
                p.font_scale = d.font_scale;
                p.accent_override = d.accent_override;
                p.surface_override = d.surface_override;
                p.follow_system_accent = d.follow_system_accent;
                p.columns = d.columns;
                p.column_widths = d.column_widths;
                p.sidebar_width = d.sidebar_width;
                p.inspector_width = d.inspector_width;
            }
            Group::Compression => {
                p.default_threads = d.default_threads;
                self.zip_name_encoding = ZipNameEncoding::default();
            }
            Group::Extraction => {
                p.default_extract_mode = d.default_extract_mode;
                self.conflict = ConflictPolicy::Reject;
            }
            Group::Performance => {
                p.telemetry_enabled = d.telemetry_enabled;
                p.telemetry_interval_ms = d.telemetry_interval_ms;
                p.picture_prefetch = d.picture_prefetch;
            }
            Group::Security => {
                p.confirm_delete_source = d.confirm_delete_source;
                self.scan_required = false;
            }
            _ => {}
        }
    }
    fn set_extensions(config: &mut ShellConfig, raw: &str) -> Result<(), String> {
        let mut next = config.clone();
        next.extensions = raw
            .split([',', '，'])
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        next.validate().map_err(|e| format!("{e:#}"))?;
        *config = next;
        Ok(())
    }
    fn shell_action(&mut self, action: Action) -> Result<Option<Request>, String> {
        let config = self.shell.as_mut().ok_or(crate::language::tr("请先读取菜单配置"))?;
        match action {
            Action::Cascade => config.cascaded = !config.cascaded,
            Action::Toggle(c) => {
                if config.commands.contains(&c) {
                    config.commands.retain(|cmd| *cmd != c);
                } else {
                    config.commands.push(c);
                }
            }
            Action::Move(i) if i < config.commands.len() => {
                if i == 0 {
                    config.commands.rotate_left(1)
                } else {
                    config.commands.swap(i - 1, i)
                }
            }
            Action::Extensions => {
                if let Some(raw) = prompt(
                    crate::language::tr("关联扩展名（逗号分隔）"),
                    &config.extensions.join(", "),
                    false,
                ) {
                    Self::set_extensions(config, &raw)?;
                }
            }
            Action::SaveShell | Action::Install => {
                config.validate().map_err(|e| format!("{e:#}"))?;
                if action == Action::SaveShell {
                    return Ok(Some(Request::ShellSave(config.clone())));
                }
                if confirm(crate::language::tr("将此实验版本注册到当前用户的经典右键菜单？")) {
                    return Ok(Some(Request::ShellInstall(config.clone())));
                }
            }
            Action::Uninstall if confirm(crate::language::tr("卸载当前用户的 Pressa 经典右键菜单？")) => {
                return Ok(Some(Request::ShellUninstall));
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn click(
        &mut self,
        section: Section,
        index: usize,
        prefs: &mut UserPrefs,
        archive: Option<&Path>,
    ) -> Result<Option<Request>, String> {
        let action = self
            .entries(section, prefs)
            .get(index)
            .map(|r| r.0)
            .ok_or(crate::language::tr("此操作已失效"))?;
        let mut edited = prefs.clone();
        let session = (self.conflict, self.scan_required, self.zip_name_encoding);
        let result = self.apply(action, &mut edited, archive)?;
        if edited != *prefs {
            if let Err(error) = edited.save() {
                (self.conflict, self.scan_required, self.zip_name_encoding) = session;
                self.notice.clear();
                return Err(crate::language::localized_format!("未保存设置：{error}", "Settings could not be saved: {error}"));
            }
            *prefs = edited;
        }
        Ok(result)
    }

    fn confirm_clear(&mut self, message: &str) -> bool {
        #[cfg(test)]
        if let Some(result) = self.clear_history_answer.take() {
            return result;
        }
        confirm(message)
    }
    fn apply(
        &mut self,
        action: Action,
        p: &mut UserPrefs,
        archive: Option<&Path>,
    ) -> Result<Option<Request>, String> {
        use Action::*;
        self.notice.clear();
        match action {
            Group(g) => {
                self.close_formats();
                self.group = Some(g);
                match g {
                    self::Group::External => self.external = ExternalTools::load(),
                    self::Group::System => self.reload_shell(),
                    _ => {}
                }
                self.reset_scroll = true;
            }
            Back => {
                self.group = None;
                self.tool = None;
                self.reset_scroll = true;
            }
            Search => {
                if let Some(value) = prompt(crate::language::tr("搜索设置"), &self.query, false) {
                    self.query = value.trim().to_lowercase();
                    self.reset_scroll = true;
                }
            }
            ClearSearch => {
                self.query.clear();
                self.reset_scroll = true;
            }
            Import => {
                if let Some(path) = FileDialog::new()
                    .add_filter(crate::language::tr("Pressa 设置"), &["json"])
                    .pick_file()
                {
                    let imported = UserPrefs::import_json(&path)?;
                    if confirm(crate::language::tr("使用导入的设置替换当前设置？")) {
                        *p = imported;
                        self.notice = crate::language::tr("已导入设置").into();
                    }
                }
            }
            Export => {
                if let Some(path) = FileDialog::new()
                    .add_filter(crate::language::tr("Pressa 设置"), &["json"])
                    .set_file_name("pinezip-prefs.json")
                    .save_file()
                {
                    p.export_json(&path).map_err(|e| crate::language::localized_format!("导出失败：{e}", "Export failed: {e}"))?;
                    self.notice = crate::language::tr("已导出设置").into();
                }
            }
            Reset(group) => {
                if confirm(crate::language::tr("将当前分类恢复为默认设置？")) {
                    self.reset(group, p);
                }
            }
            Language => p.english_ui = !p.english_ui,
            Geometry => p.remember_window_geometry = !p.remember_window_geometry,
            Sidebar => p.show_sidebar = !p.show_sidebar,
            Inspector => p.show_inspector = !p.show_inspector,
            Recent => p.record_recent = !p.record_recent,
            RecentSidebar => p.show_recent_sidebar = !p.show_recent_sidebar,
            ClearArchives => {
                if self.confirm_clear(crate::language::tr("仅清除最近打开的记录？源文件将保留。")) {
                    p.recent_archives.clear()
                }
            }
            ClearDestinations => {
                if self.confirm_clear(crate::language::tr("仅清除解压目录记录？原目录将保留。")) {
                    p.recent_dests.clear()
                }
            }
            Color => p.color_mode = next(ColorMode::OPTIONS.map(|option| option.1), p.color_mode),
            SystemAccent => p.follow_system_accent = !p.follow_system_accent,
            Accent => {
                let previous = p.accent_override;
                edit_color(&mut p.accent_override)?;
                if p.accent_override != previous {
                    p.follow_system_accent = false
                }
            }
            Surface => edit_color(&mut p.surface_override)?,
            ResetColors => {
                p.accent_override = None;
                p.surface_override = None;
                p.follow_system_accent = false;
            }
            Motion => {
                (p.reduced_motion, p.force_motion) = if p.reduced_motion {
                    (false, true)
                } else if p.force_motion {
                    (false, false)
                } else {
                    (true, false)
                };
            }
            MotionStyle => p.calm_motion = !p.calm_motion,
            MotionSpeed => p.motion_speed = next([0, 1, -1], p.motion_speed),
            Density => p.density = next(ListDensity::ALL, p.density),
            Scale(index) => p.font_scale = FONT_SIZES[index].1,
            SidebarWidth => number(
                crate::language::tr("导航栏宽度（160 到 420 DIP）"),
                &mut p.sidebar_width,
                160.,
                420.,
            )?,
            InspectorWidth => number(
                crate::language::tr("预览面板宽度（200 到 480 DIP）"),
                &mut p.inspector_width,
                200.,
                480.,
            )?,
            Column(i) => {
                let c = &mut p.columns;
                let value = [
                    &mut c.packed,
                    &mut c.file_type,
                    &mut c.modified,
                    &mut c.ratio,
                    &mut c.crc,
                    &mut c.encrypted,
                    &mut c.method,
                    &mut c.encoding,
                ]
                .into_iter()
                .nth(i)
                .ok_or(crate::language::tr("未知列"))?;
                *value = !*value;
            }
            ResetColumns => {
                p.columns = Default::default();
                p.column_widths = None;
            }
            Threads => p.default_threads = next([0, 1, 2, 4, 8], p.default_threads),
            Encoding => self.zip_name_encoding = next(ZipNameEncoding::ALL, self.zip_name_encoding),
            ExtractMode => {
                p.default_extract_mode = next(
                    ["smart", "direct", "named"],
                    p.default_extract_mode.as_str(),
                )
                .to_owned()
            }
            Conflict => {
                self.conflict = next(
                    [ConflictPolicy::Reject, ConflictPolicy::AutoRename],
                    self.conflict,
                )
            }
            Scan => self.scan_required = !self.scan_required,
            ConfirmDelete => p.confirm_delete_source = !p.confirm_delete_source,
            Monitor => p.telemetry_enabled = !p.telemetry_enabled,
            Interval => p.telemetry_interval_ms = next([250, 500, 1000], p.telemetry_interval_ms),
            PicturePrefetch => p.picture_prefetch = (p.picture_prefetch + 1) % 7,
            External(editor) | ClearExternal(editor) => {
                let mut updated = self.external.clone();
                let slot = if editor {
                    &mut updated.editor
                } else {
                    &mut updated.image_viewer
                };
                if matches!(action, External(_)) {
                    let Some(path) = FileDialog::new()
                        .add_filter(crate::language::tr("应用程序"), &["exe"])
                        .pick_file()
                    else {
                        return Ok(None);
                    };
                    *slot = Some(
                        ExternalTools::validate_executable(&path).map_err(|e| format!("{e:#}"))?,
                    );
                } else {
                    *slot = None;
                }
                self.external = updated;
            }
            SaveExternal => {
                self.external.save().map_err(|e| format!("{e:#}"))?;
                self.group = None;
                self.reset_scroll = true;
                self.notice = crate::language::tr("已保存外部程序设置").into();
            }
            Defaults => {
                use windows::{
                    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
                    core::{PCWSTR, w},
                };
                shell::register_smooth_associations()
                    .map_err(|e| crate::language::localized_format!("无法注册 Pressa 压缩格式 · {e:#}", "Could not register Pressa archive formats · {e:#}"))?;
                let open_settings = |uri: PCWSTR| unsafe {
                    ShellExecuteW(
                        None,
                        w!("open"),
                        uri,
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    )
                    .0 as usize
                        > 32
                };
                if !open_settings(w!(
                    "ms-settings:defaultapps?registeredAppUser=PineZip%20Smooth"
                )) && !open_settings(w!("ms-settings:defaultapps"))
                {
                    return Err(crate::language::tr("已注册 Pressa，无法打开 Windows 默认应用设置").into());
                }
            }
            Formats => {
                self.formats_open = true;
                self.reset_scroll = true;
            }
            CopyDiagnostics => {
                crate::copy_text(&format!(
                    "Pressa {}\nOS: {}\nArch: {}\nColorMode: {}\nDensity: {}\nTelemetry: {} ({}ms)",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    p.color_mode.code(),
                    p.density.code(),
                    p.telemetry_enabled,
                    p.telemetry_interval_ms
                ))?;
                self.notice = crate::language::tr("诊断信息已复制").into();
            }
            Info => {}
            ReloadShell => self.reload_shell(),
            Cascade | Toggle(_) | Move(_) | Extensions | Install | SaveShell | Uninstall => {
                return self.shell_action(action);
            }
            Remember | Forget => {
                let Some(path) = archive
                    .map(Path::to_owned)
                    .or_else(|| FileDialog::new().set_title(crate::language::tr("选择加密归档")).pick_file())
                else {
                    return Ok(None);
                };
                if action == Remember {
                    return Ok(Some(Request::Remember(path)));
                }
                if confirm(&crate::language::localized_format!(
                    "从 Windows 凭据管理器撤销该归档已保存的口令？\n{}", "Remove the saved password for this archive from Windows Credential Manager?\n{}",
                    path.display()
                )) {
                    return Ok(Some(Request::Forget(path)));
                }
            }
            Start(tool) => {
                self.tool = Some(JobForm::new(tool, archive));
                self.reset_scroll = true;
            }
            Source | Output | Native | Size | Preset(_) | Run => {
                let job = self.tool.as_mut().ok_or(crate::language::tr("请先选择工具"))?;
                match action {
                    Source => job.choose(false),
                    Output => job.choose(true),
                    Size => {
                        if let Some(input) =
                            prompt(crate::language::tr("每卷大小（字节）"), &job.bytes.to_string(), false)
                        {
                            job.bytes = input
                                .trim()
                                .parse::<u64>()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or(crate::language::tr("请输入正整数字节数"))?;
                        }
                    }
                    Native => {
                        job.native = !job.native;
                        if job.tool == Tool::Join {
                            job.src.clear();
                            job.out.clear();
                        }
                    }
                    Preset(bytes) => job.bytes = bytes,
                    Run => {
                        let request = job.request()?;
                        if job.tool == Tool::Restore
                            && !confirm(crate::language::tr("确认将验证后的口令写入 Windows 凭据管理器？"))
                        {
                            return Ok(None);
                        }
                        return Ok(Some(request));
                    }
                    _ => unreachable!(),
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::atomic::AtomicBool};

    fn item(o: &Options, p: &UserPrefs, section: Section, label: &str) -> usize {
        o.rows(section, p)
            .iter()
            .position(|row| row.0 == label)
            .unwrap_or_else(|| panic!("missing {label}"))
    }

    #[test]
    fn motion_overrides_system_and_survives_preferences_roundtrip() {
        let mut o = Options::default();
        let mut p = UserPrefs::from_json_str(r#"{"reduced_motion":false}"#).unwrap();
        assert!(resolve_motion(&p, || false).reduced);
        assert!(!resolve_motion(&p, || true).reduced);
        o.group = Some(Group::Appearance);
        let click = |o: &mut Options, p: &mut UserPrefs, label| {
            let i = item(o, p, Section::Settings, label);
            let action = o.entries(Section::Settings, p)[i].0;
            o.apply(action, p, None).unwrap();
        };
        click(&mut o, &mut p, "减少动画");
        assert!(resolve_motion(&p, || true).reduced);
        let legacy = UserPrefs::from_json_str(r#"{"reduced_motion":true}"#).unwrap();
        assert!(resolve_motion(&legacy, || true).reduced);
        click(&mut o, &mut p, "减少动画");
        click(&mut o, &mut p, "动效风格");
        for speed in [Speed::Snappy, Speed::Relaxed, Speed::Normal] {
            click(&mut o, &mut p, "动效速度");
            let saved = UserPrefs::from_json_str(&p.to_json_string()).unwrap();
            let m = resolve_motion(&saved, || false);
            assert!(!m.reduced);
            assert_eq!(m.style, Style::Calm);
            assert_eq!(m.speed, speed);
        }
        click(&mut o, &mut p, "减少动画");
        assert!(resolve_motion(&p, || false).reduced);
        o.reset(Group::Appearance, &mut p);
        assert_eq!(
            resolve_motion(&p, || true),
            smooth_motion::Motion::default()
        );
        assert!(resolve_motion(&p, || false).reduced);
    }

    #[test]
    fn categories_and_action_mapping() {
        let mut o = Options::default();
        let mut p = UserPrefs::default();
        for (g, label, _) in GROUPS {
            let i = item(&o, &p, Section::Settings, label);
            o.click(Section::Settings, i, &mut p, None).unwrap();
            assert_eq!(o.group, Some(g));
            assert!(o.take_reset_scroll());
            assert!(!o.take_reset_scroll());
            let fields = o.rows(Section::Settings, &p);
            assert_eq!(fields[0].0, "返回设置");
            assert!(fields.len() >= 3);
            o.click(Section::Settings, 0, &mut p, None).unwrap();
            assert!(o.group.is_none());
        }
        assert!(
            o.click(Section::Settings, usize::MAX, &mut p, None)
                .is_err()
        );
        o.query = "defender".to_owned();
        assert!(o.rows(Section::Settings, &p).iter().any(|r| r.0 == "安全"));
        assert!(!o.rows(Section::Settings, &p).iter().any(|r| r.0 == "外观"));
    }

    #[test]
    fn session_and_persistent_preferences_remain_separate() {
        let mut o = Options::default();
        let mut p = UserPrefs::default();
        let before = p.clone();
        for action in [Action::Encoding, Action::Conflict, Action::Scan] {
            o.apply(action, &mut p, None).unwrap();
        }
        assert!(o.scan_required);
        assert_eq!(o.zip_name_encoding, ZipNameEncoding::Gbk);
        assert_eq!(o.conflict, ConflictPolicy::AutoRename);
        assert_eq!(p, before);
        assert_eq!(p.picture_prefetch, 3);
        o.group = Some(Group::Performance);
        let prefetch = item(&o, &p, Section::Settings, "相邻图片预读");
        for expected in [4, 5, 6, 0, 1] {
            o.click(Section::Settings, prefetch, &mut p, None).unwrap();
            assert_eq!(p.picture_prefetch, expected);
        }
        assert_eq!(
            UserPrefs::from_json_str(&p.to_json_string())
                .unwrap()
                .picture_prefetch,
            1
        );
        o.group = None;
        for action in [
            Action::Recent,
            Action::Density,
            Action::ExtractMode,
            Action::Threads,
            Action::Interval,
            Action::Color,
        ] {
            o.apply(action, &mut p, None).unwrap();
        }
        for i in 0..8 {
            o.apply(Action::Column(i), &mut p, None).unwrap();
            assert_ne!(columns(&p)[i].1, columns(&before)[i].1);
        }
        assert!(o.apply(Action::Column(8), &mut p, None).is_err());
        assert_eq!(UserPrefs::from_json_str(&p.to_json_string()).unwrap(), p);
        o.reset(Group::Extraction, &mut p);
        assert!(o.scan_required);
        for (group, _, _) in GROUPS {
            o.reset(group, &mut p);
        }
        assert_eq!(p, before);
        assert!(!o.scan_required);
        assert_eq!(o.conflict, ConflictPolicy::Reject);
        assert_eq!(o.zip_name_encoding, ZipNameEncoding::Utf8);
    }

    #[test]
    fn color_roundtrip_and_validation() {
        assert_eq!(parse_color(" #1aC0Ff ").unwrap(), Some([26, 192, 255]));
        assert_eq!(color(Some([26, 192, 255])), "#1AC0FF");
        assert_eq!(parse_color(" ").unwrap(), None);
        for invalid in ["#fff", "1234567", "#12GH12", "#中文"] {
            assert!(parse_color(invalid).is_err())
        }
    }

    #[test]
    fn manifest_and_native_jobs_cannot_mix_sources() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("原始.zip");
        let bytes = crate::tests::sample(&[("资料/contents.txt", &vec![0x42; 128 << 10])]).unwrap();
        fs::write(&source, &bytes).unwrap();
        let mut o = Options::default();
        let mut p = UserPrefs::default();
        let split = item(&o, &p, Section::Tools, "分卷");
        o.click(Section::Tools, split, &mut p, Some(&source))
            .unwrap();
        o.tool.as_mut().unwrap().bytes = 64 << 10;
        let start = item(&o, &p, Section::Tools, "开始分卷");
        let Some(Request::Split(src, out, n)) =
            o.click(Section::Tools, start, &mut p, None).unwrap()
        else {
            panic!("manifest split expected")
        };
        let cancel = AtomicBool::new(false);
        pinezip::volumes::split(&src, &out, n, &cancel).unwrap();
        assert!(out.join("pinezip.json").is_file());
        assert!(o.click(Section::Tools, start, &mut p, None).is_err());
        o.click(Section::Tools, 0, &mut p, None).unwrap();
        let join = item(&o, &p, Section::Tools, "合并分卷");
        o.click(Section::Tools, join, &mut p, Some(&source))
            .unwrap();
        let start = item(&o, &p, Section::Tools, "校验并合并");
        let Some(Request::Join(src, dest)) = o.click(Section::Tools, start, &mut p, None).unwrap()
        else {
            panic!("manifest join expected")
        };
        pinezip::volumes::join(&src, &dest, &cancel).unwrap();
        assert_eq!(fs::read(dest).unwrap(), bytes);
        let mode = item(&o, &p, Section::Tools, "分卷类型");
        o.click(Section::Tools, mode, &mut p, None).unwrap();
        assert!(o.click(Section::Tools, start, &mut p, None).is_err());
        assert!(o.tool.as_ref().unwrap().src.as_os_str().is_empty());
        let mut native = JobForm::new(Tool::Split, Some(&source));
        native.native = true;
        native.out = temp.path().join("native");
        native.bytes = 0;
        assert!(native.request().is_err());
        native.bytes = 1;
        let Request::SplitNative(src, out, n) = native.request().unwrap() else {
            panic!("expected native split");
        };
        assert!(pinezip::native_volumes::split_native(&src, &out, n, &cancel).is_err());
        assert!(!out.exists());
        native.bytes = 64 << 10;
        let Request::SplitNative(src, out, size) = native.request().unwrap() else {
            panic!("native split expected")
        };
        let set = pinezip::native_volumes::split_native(&src, &out, size, &cancel).unwrap();
        assert!(!out.join("pinezip.json").exists());
        assert!(set.parts.len() > 1);
        o.tool
            .as_mut()
            .unwrap()
            .source(set.parts.last().unwrap().clone());
        let Some(Request::JoinNative(src, output)) =
            o.click(Section::Tools, start, &mut p, None).unwrap()
        else {
            panic!("native join expected")
        };
        pinezip::native_volumes::join_native(&src, &output, &cancel).unwrap();
        assert_eq!(fs::read(output).unwrap(), bytes);
    }

    #[test]
    fn native_small_seven_zip_roundtrip_and_tool_reentry() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("file.txt");
        fs::write(&source, b"Native 7Z volume test").unwrap();
        let archive = temp.path().join("sample.7z");
        pinezip::pack(&archive, &source).unwrap();
        let mut o = Options::default();
        let mut p = UserPrefs::default();
        o.apply(Action::Start(Tool::Split), &mut p, Some(&archive))
            .unwrap();
        o.apply(Action::Native, &mut p, None).unwrap();
        o.apply(Action::Preset(64), &mut p, None).unwrap();
        let Some(Request::SplitNative(src, out, n)) = o.apply(Action::Run, &mut p, None).unwrap()
        else {
            panic!("expected native 7Z split")
        };
        let cancel = AtomicBool::new(false);
        let parts = pinezip::native_volumes::split_native(&src, &out, n, &cancel)
            .unwrap()
            .parts;
        assert!(parts.len() > 1);
        let mut join = JobForm::new(Tool::Join, None);
        join.native = true;
        join.source(parts[0].clone());
        let Request::JoinNative(src, output) = join.request().unwrap() else {
            panic!("expected 7Z join")
        };
        assert_eq!(output.file_name().unwrap(), "merged-sample.7z");
        pinezip::native_volumes::join_native(&src, &output, &cancel).unwrap();
        assert_eq!(fs::read(output).unwrap(), fs::read(archive).unwrap());
        o.enter(Section::Tools);
        assert!(o.tool.is_none());
    }

    #[test]
    fn edited_shell_config_validates_before_dispatch() {
        let mut o = Options {
            shell: Some(ShellConfig::default()),
            ..Options::default()
        };
        let first = o.shell.as_ref().unwrap().commands[0];
        o.shell_action(Action::Move(0)).unwrap();
        assert_eq!(o.shell.as_ref().unwrap().commands.last(), Some(&first));
        o.shell_action(Action::Toggle(first)).unwrap();
        assert!(!o.shell.as_ref().unwrap().commands.contains(&first));
        assert!(matches!(
            o.shell_action(Action::SaveShell),
            Ok(Some(Request::ShellSave(_)))
        ));
        o.shell.as_mut().unwrap().commands.clear();
        assert!(o.shell_action(Action::SaveShell).is_err());
    }

    #[test]
    fn repair_and_backup_refuse_existing_targets() {
        let temp = tempfile::tempdir().unwrap();
        let zip = temp.path().join("archive.zip");
        fs::write(&zip, b"example").unwrap();
        let mut form = JobForm::new(Tool::Repair, Some(&zip));
        assert!(matches!(form.request(), Ok(Request::Repair(..))));
        form.out = zip.clone();
        assert!(form.request().is_err());
        let backup = JobForm::new(Tool::Backup, Some(&zip));
        let restore = JobForm::new(Tool::Restore, Some(&zip));
        assert!(matches!(backup.request(), Ok(Request::BackupKey(..))));
        assert!(restore.request().is_err());
        fs::write(&backup.out, b"placeholder").unwrap();
        assert!(backup.request().is_err());
        assert!(matches!(restore.request(), Ok(Request::RestoreKey(..))));
    }
}
