//! Data model for the native Smooth creation and extraction panels.
//! The displayed rows and their actions come from the same model.
use crate::{
    prefs::{CustomExtractPreset, CustomPackPreset, UserPrefs},
    prompt,
    worker::{Extraction, Request, Unlock, ZipThreads},
};
use pinezip::{Archive, ConflictPolicy, ExtractMode};
use pinezip::{
    FORMATS, Format, ZipNameEncoding,
    pack_options::{CompressionPreset, PackConfig},
};
use rfd::FileDialog;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const PREFERRED_FORMATS: &[Format] = &[
    Format::Zip,
    Format::SevenZip,
    Format::TarGz,
    Format::Gzip,
    Format::TarZstd,
    Format::Zstd,
    Format::TarXz,
    Format::Xz,
    Format::TarLz,
    Format::Lz,
    Format::Tar,
    Format::TarPze,
    Format::TarGzPze,
    Format::Zipx,
    Format::Sfx,
    #[cfg(windows)]
    Format::Iso,
    Format::Lha,
];

const PRESETS: [CompressionPreset; 4] = [
    CompressionPreset::Store,
    CompressionPreset::Fast,
    CompressionPreset::Balanced,
    CompressionPreset::High,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ConflictMode {
    #[default]
    Reject,
    Overwrite,
    AutoRename,
}

impl ConflictMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Reject => crate::language::tr("遇重名拒绝 (默认)"),
            Self::Overwrite => crate::language::tr("覆盖已有文件"),
            Self::AutoRename => crate::language::tr("自动重命名"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SplitOption {
    #[default]
    None,
    MiB100,
    MiB700,
    GiB4,
    Custom,
}

impl SplitOption {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => crate::language::tr("不分卷"),
            Self::MiB100 => "100 MiB",
            Self::MiB700 => "700 MiB",
            Self::GiB4 => "4 GiB",
            Self::Custom => crate::language::tr("自定义"),
        }
    }
}

struct CreateDialogState {
    pub inputs: Vec<PathBuf>,
    pub output_name: String,
    pub output_dir: String,
    pub format: Format,
    pub preset: CompressionPreset,
    pub level_override: Option<u32>,
    pub threads: usize,
    pub solid: bool,
    pub split_option: SplitOption,
    pub split_custom_mb: String,
    pub split_native: bool,
    pub conflict: ConflictMode,
    pub password: Zeroizing<String>,
    pub password_confirm: Zeroizing<String>,
    pub comment: String,
    pub name_encoding: ZipNameEncoding,
    pub exclude_text: String,
    pub format_notice: Option<String>,
}

impl Default for CreateDialogState {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output_name: String::new(),
            output_dir: String::new(),
            format: Format::Zip,
            preset: CompressionPreset::Balanced,
            level_override: None,
            threads: 0,
            solid: false,
            split_option: SplitOption::None,
            split_custom_mb: "256".to_owned(),
            split_native: false,
            conflict: ConflictMode::Reject,
            password: Zeroizing::default(),
            password_confirm: Zeroizing::default(),
            comment: String::new(),
            name_encoding: ZipNameEncoding::Utf8,
            exclude_text: String::new(),
            format_notice: None,
        }
    }
}

impl CreateDialogState {
    pub fn reset_with_inputs(&mut self, inputs: Vec<PathBuf>, default_threads: usize) {
        self.inputs = inputs;
        self.password = Zeroizing::default();
        self.password_confirm = Zeroizing::default();
        self.format_notice = None;
        self.threads = default_threads;

        if let Some(first) = self.inputs.first() {
            if self.output_dir.trim().is_empty()
                && let Some(parent) = first.parent()
                && !parent.as_os_str().is_empty()
            {
                self.output_dir = parent.to_string_lossy().into_owned();
            }
            if self.output_name.trim().is_empty() {
                let stem = first
                    .file_stem()
                    .or_else(|| first.file_name())
                    .unwrap_or_default()
                    .to_string_lossy();
                let base = if stem.is_empty() { "archive" } else { &stem };
                self.output_name = format!("{base}.{}", format_ext(self.format));
            }
        } else if self.output_name.trim().is_empty() {
            self.output_name = format!("archive.{}", format_ext(self.format));
        }
    }

    fn switch_format(&mut self, next: Format) {
        if self.format == next {
            return;
        }
        let prev_caps = self.format.write_capabilities();
        let next_caps = next.write_capabilities();
        let mut notes: Vec<&str> = Vec::new();

        if !next_caps.supports_encryption && !self.password.is_empty() {
            notes.push(crate::language::tr("目标格式不支持加密，已保留口令输入但会阻止提交（不会静默降级为明文）"));
        } else if prev_caps.encrypts_filenames
            && !next_caps.encrypts_filenames
            && next_caps.supports_encryption
        {
            notes.push(crate::language::tr("目标格式仅加密文件内容，不加密文件名"));
        }
        if next_caps.requires_password && self.password.is_empty() {
            notes.push(crate::language::tr("目标格式必须设置口令才能创建"));
        }
        if prev_caps.supports_solid && !next_caps.supports_solid && self.solid {
            self.solid = false;
            notes.push(crate::language::tr("目标格式不支持固实压缩，已关闭"));
        }
        if prev_caps.supports_comment && !next_caps.supports_comment && !self.comment.is_empty() {
            notes.push(crate::language::tr("目标格式不支持注释，提交时将忽略注释"));
        }
        if prev_caps.supports_mbcs && !next_caps.supports_mbcs {
            self.name_encoding = ZipNameEncoding::Utf8;
            notes.push(crate::language::tr("目标格式使用自身的文件名编码，已关闭 ZIP 文件名编码选项"));
        }
        if !supports_dialog_split(next) && self.split_option != SplitOption::None {
            self.split_option = SplitOption::None;
            notes.push(crate::language::tr("创建窗口未提供此格式的分卷选项，已设为不分卷"));
        }
        if !next_caps.supports_level && self.level_override.is_some() {
            self.level_override = None;
            notes.push(crate::language::tr("目标格式使用固定压缩参数，已清除自定义等级"));
        }
        if next_caps.single_file_only && self.inputs.len() > 1 {
            notes.push(crate::language::tr("目标格式仅支持单个文件，请移除多余输入或切换为 TAR 复合格式"));
        }

        // Update file extension smoothly.
        let prev_ext = format!(".{}", format_ext(self.format));
        let next_ext = format!(".{}", format_ext(next));
        let trimmed = self.output_name.trim().to_owned();
        if let Some(stem) = trimmed.strip_suffix(&prev_ext) {
            self.output_name = format!("{stem}{next_ext}");
        } else if !trimmed.is_empty() && !trimmed.ends_with(&next_ext) {
            let base = Path::new(&trimmed)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or(trimmed);
            self.output_name = format!("{base}{next_ext}");
        }

        self.format = next;
        self.format_notice = if notes.is_empty() {
            None
        } else {
            Some(notes.join("；"))
        };
    }

    fn split_bytes(&self) -> Option<u64> {
        match self.split_option {
            SplitOption::None => None,
            SplitOption::MiB100 => Some(100_u64 << 20),
            SplitOption::MiB700 => Some(700_u64 << 20),
            SplitOption::GiB4 => Some(4_u64 << 30),
            SplitOption::Custom => {
                let mb = self.split_custom_mb.trim().parse::<u64>().ok()?;
                if mb == 0 {
                    None
                } else {
                    mb.checked_mul(1 << 20)
                }
            }
        }
    }

    fn exclude_patterns(&self) -> Vec<String> {
        self.exclude_text
            .split([';', '\n', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn resolved_output_path(&self) -> Option<PathBuf> {
        let dir = self.output_dir.trim();
        let name = self.output_name.trim();
        if dir.is_empty() || name.is_empty() {
            return None;
        }
        let mut p = PathBuf::from(dir).join(name);
        if self.conflict == ConflictMode::AutoRename && p.exists() {
            // Preserve compound extensions when resolving collisions, e.g. archive (1).tar.gz.
            let cut = self
                .format
                .capability()
                .suffixes
                .iter()
                .map(|s| s.len() + 1)
                .filter(|n| {
                    name.len() > *n
                        && name.as_bytes()[name.len() - n] == b'.'
                        && self.format.capability().suffixes.iter().any(|s| {
                            name.get(name.len() - n + 1..)
                                .is_some_and(|v| v.eq_ignore_ascii_case(s))
                        })
                })
                .max()
                .unwrap_or_else(|| name.rfind('.').map_or(0, |i| name.len() - i));
            let (stem, ext) = name.split_at(name.len() - cut);
            for i in 1..=9999 {
                let candidate = p.with_file_name(format!("{stem} ({i}){ext}"));
                if !candidate.exists() {
                    p = candidate;
                    break;
                }
            }
        }
        Some(p)
    }

    fn validate(&self) -> Vec<String> {
        self.validate_fields(true)
    }

    fn validate_fields(&self, check_paths: bool) -> Vec<String> {
        let mut errs = Vec::new();
        let caps = self.format.write_capabilities();

        if self.inputs.is_empty() {
            errs.push(crate::language::tr("请至少添加一个文件或文件夹").to_owned());
        }
        if caps.single_file_only {
            if self.inputs.len() > 1 {
                errs.push(crate::language::localized_format!(
                    "{} 仅支持压缩单个文件，请移除多余项或改用 ZIP/7Z/TAR", "{} supports only one file. Remove extra items or use ZIP, 7Z, or TAR.",
                    format_ext(self.format).to_ascii_uppercase()
                ));
            }
            if let Some(first) = self.inputs.first()
                && first.is_dir()
            {
                errs.push(crate::language::localized_format!(
                    "{} 不能直接压缩文件夹，请改用 TAR 复合格式、ZIP 或 7Z", "{} cannot compress folders directly. Use compressed TAR, ZIP, or 7Z.",
                    format_ext(self.format).to_ascii_uppercase()
                ));
            }
        }
        if caps.single_path_only && self.inputs.len() > 1 {
            errs.push(crate::language::tr("当前格式只接受一个文件或文件夹，请移除多余项").to_owned());
        }
        if !caps.supports_exclude_patterns && !self.exclude_patterns().is_empty() {
            errs.push(crate::language::tr("当前格式不支持排除规则，请在高级选项中清除规则或更换格式").to_owned());
        }

        let name = self.output_name.trim();
        if name.is_empty() {
            errs.push(crate::language::tr("请输入输出归档文件名").to_owned());
        } else if name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        {
            errs.push(crate::language::tr("文件名包含非法字符 (< > : \" / \\ | ? *)").to_owned());
        } else if (!PREFERRED_FORMATS.contains(&self.format) || caps.single_path_only)
            && !self.format.accepts_output_name(Path::new(name))
        {
            let suffixes = self.format.capability().suffixes.join(" / .");
            errs.push(crate::language::localized_format!("输出文件名须以 .{suffixes} 结尾", "Output filename must end in .{suffixes}"));
        }

        let dir = self.output_dir.trim();
        if dir.is_empty() {
            errs.push(crate::language::tr("请选择输出目录").to_owned());
        }

        if check_paths && let Some(out) = self.resolved_output_path() {
            let output_exists = out.exists();
            if let Ok(out_abs) = std::fs::canonicalize(&out).or_else(|_| {
                out.parent()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .map(|p| p.join(out.file_name().unwrap_or_default()))
                    .ok_or_else(|| std::io::Error::other("no parent"))
            }) {
                for src in &self.inputs {
                    let source_is_dir = src.is_dir();
                    if !source_is_dir && !output_exists {
                        continue;
                    }
                    if let Ok(src_abs) = std::fs::canonicalize(src) {
                        if out_abs == src_abs {
                            errs.push(crate::language::tr("输出文件不能与输入路径相同").to_owned());
                            break;
                        }
                        if source_is_dir && out_abs.starts_with(&src_abs) {
                            errs.push(crate::language::tr("输出文件不能位于待压缩源目录内部").to_owned());
                            break;
                        }
                    }
                }
            }
            if self.conflict == ConflictMode::Reject && output_exists {
                errs.push(crate::language::tr("输出文件已存在，请更换名称或更改冲突策略").to_owned());
            }
        }

        if !self.password.is_empty() {
            if !caps.supports_encryption {
                errs.push(crate::language::tr("当前格式不支持加密；请清除口令或切换为支持加密的格式").to_owned());
            }
            if self.password.len() > 1024 || self.password.contains(['\0', '\r', '\n']) {
                errs.push(crate::language::tr("口令须在 1024 字节内，且不能包含换行或空字符").to_owned());
            }
            if self.password != self.password_confirm {
                errs.push(crate::language::tr("两次输入的口令不一致").to_owned());
            }
        } else if caps.requires_password {
            errs.push(crate::language::tr("当前加密格式必须设置口令").to_owned());
        }

        if caps.supports_comment && self.comment.len() > u16::MAX as usize {
            errs.push(crate::language::tr("归档注释超过 65535 字节上限").to_owned());
        }
        if self.split_option == SplitOption::Custom && self.split_bytes().is_none() {
            errs.push(crate::language::tr("自定义分卷大小必须为正整数（MiB）").to_owned());
        }

        errs
    }

    fn apply_preset(&mut self, p: &CustomPackPreset) {
        if let Some(fmt) = format_from_code(&p.format_code) {
            self.switch_format(fmt);
        }
        self.preset = preset_from_code(&p.preset_code);
        self.level_override = p.level_override;
        self.threads = p.threads;
        self.solid = p.solid;
        self.exclude_text = p.exclude_patterns.join("; ");
        self.name_encoding = encoding_from_code(&p.name_encoding);
    }

    fn capture_preset(&self, name: String) -> CustomPackPreset {
        CustomPackPreset {
            name,
            format_code: format_code(self.format).to_owned(),
            preset_code: preset_code(self.preset).to_owned(),
            level_override: self.level_override,
            threads: self.threads,
            solid: self.solid,
            exclude_patterns: self.exclude_patterns(),
            name_encoding: encoding_code(self.name_encoding).to_owned(),
        }
    }
}

fn supports_dialog_split(format: Format) -> bool {
    matches!(format, Format::Zip | Format::SevenZip) && format.write_capabilities().supports_split
}

fn writable_formats() -> impl Iterator<Item = Format> {
    PREFERRED_FORMATS.iter().copied().chain(
        FORMATS
            .iter()
            .map(|capability| capability.format)
            .filter(|format| !format.read_only() && !PREFERRED_FORMATS.contains(format)),
    )
}

fn format_ext(f: Format) -> &'static str {
    match f {
        Format::Zip => "zip",
        Format::SevenZip => "7z",
        Format::TarGz => "tar.gz",
        Format::Gzip => "gz",
        Format::TarZstd => "tar.zst",
        Format::Zstd => "zst",
        Format::TarXz => "tar.xz",
        Format::Xz => "xz",
        Format::TarLz => "tar.lz",
        Format::Lz => "lz",
        Format::Tar => "tar",
        Format::TarPze => "tar.pze",
        Format::TarGzPze => "tar.gz.pze",
        Format::Zipx => "zipx",
        Format::Sfx => "exe",
        #[cfg(windows)]
        Format::Iso => "iso",
        Format::Lha => "lzh",
        #[cfg(windows)]
        Format::Rar4 => "rar",
        _ => f.capability().suffixes[0],
    }
}

fn format_code(f: Format) -> &'static str {
    #[cfg(windows)]
    if f == Format::Rar4 {
        return "rar4";
    }
    format_ext(f)
}

fn format_from_code(code: &str) -> Option<Format> {
    writable_formats().find(|f| format_code(*f).eq_ignore_ascii_case(code))
}

fn preset_code(p: CompressionPreset) -> &'static str {
    match p {
        CompressionPreset::Store => "store",
        CompressionPreset::Fast => "fast",
        CompressionPreset::Balanced => "balanced",
        CompressionPreset::High => "high",
    }
}

fn preset_from_code(code: &str) -> CompressionPreset {
    match code {
        "store" => CompressionPreset::Store,
        "fast" => CompressionPreset::Fast,
        "high" => CompressionPreset::High,
        _ => CompressionPreset::Balanced,
    }
}

fn encoding_code(e: ZipNameEncoding) -> &'static str {
    match e {
        ZipNameEncoding::Utf8 => "utf8",
        ZipNameEncoding::Gbk => "gbk",
        ZipNameEncoding::Big5 => "big5",
        ZipNameEncoding::ShiftJis => "shiftjis",
        ZipNameEncoding::EucKr => "euckr",
    }
}

fn encoding_from_code(code: &str) -> ZipNameEncoding {
    match code {
        "gbk" => ZipNameEncoding::Gbk,
        "big5" => ZipNameEncoding::Big5,
        "shiftjis" => ZipNameEncoding::ShiftJis,
        "euckr" => ZipNameEncoding::EucKr,
        _ => ZipNameEncoding::Utf8,
    }
}

fn format_label(f: Format) -> String {
    match f {
        Format::Zip => "ZIP (.zip)".to_owned(),
        Format::SevenZip => "7Z (.7z)".to_owned(),
        Format::TarGz => "TAR.GZ (.tar.gz)".to_owned(),
        Format::Gzip => "GZIP (.gz)".to_owned(),
        Format::TarZstd => "TAR.ZST (.tar.zst)".to_owned(),
        Format::Zstd => "ZSTD (.zst)".to_owned(),
        Format::TarXz => "TAR.XZ (.tar.xz)".to_owned(),
        Format::Xz => "XZ (.xz)".to_owned(),
        Format::TarLz => "TAR.LZ (.tar.lz)".to_owned(),
        Format::Lz => "LZIP (.lz)".to_owned(),
        Format::Tar => "TAR (.tar)".to_owned(),
        Format::TarPze => "TAR.PZE (.tar.pze)".to_owned(),
        Format::TarGzPze => "TAR.GZ.PZE (.tar.gz.pze)".to_owned(),
        Format::Zipx => "ZIPX (.zipx)".to_owned(),
        Format::Sfx => "SFX (.exe)".to_owned(),
        #[cfg(windows)]
        Format::Iso => "ISO (Joliet) (.iso)".to_owned(),
        Format::Lha => "LHA/LZH (-lh7-) (.lzh/.lha)".to_owned(),
        #[cfg(windows)]
        Format::Rar => "RAR5 (.rar)".to_owned(),
        #[cfg(windows)]
        Format::Rar4 => "RAR4 (.rar/.rar4)".to_owned(),
        _ => format!("{} (.{})", f.capability().name, format_ext(f)),
    }
}

struct ExtractDialogState {
    pub selected_indices: Option<Vec<usize>>,
    pub dest: String,
    pub mode: ExtractMode,
    pub conflict: ConflictPolicy,
    pub zip_threads: ZipThreads,
    pub scan_required: bool,
    pub open_after: bool,
    pub exit_after: bool,
    pub delete_source_after: bool,
}

impl Default for ExtractDialogState {
    fn default() -> Self {
        Self {
            selected_indices: None,
            dest: String::new(),
            mode: ExtractMode::Smart,
            conflict: ConflictPolicy::Reject,
            zip_threads: ZipThreads::Auto,
            scan_required: false,
            open_after: false,
            exit_after: false,
            delete_source_after: false,
        }
    }
}

fn mode_code(mode: ExtractMode) -> &'static str {
    match mode {
        ExtractMode::Smart => "smart",
        ExtractMode::DirectHere => "direct",
        ExtractMode::NamedFolder => "named",
    }
}

fn mode_from_code(code: &str) -> ExtractMode {
    match code {
        "direct" => ExtractMode::DirectHere,
        "named" => ExtractMode::NamedFolder,
        _ => ExtractMode::Smart,
    }
}

fn conflict_code(c: ConflictPolicy) -> &'static str {
    match c {
        ConflictPolicy::Reject => "reject",
        ConflictPolicy::AutoRename => "rename",
    }
}

fn conflict_from_code(code: &str) -> ConflictPolicy {
    match code {
        "rename" => ConflictPolicy::AutoRename,
        _ => ConflictPolicy::Reject,
    }
}

fn user_folder(sub: &str) -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| PathBuf::from(h).join(sub))
}

fn threads_from_usize(n: usize) -> ZipThreads {
    match n {
        1 => ZipThreads::One,
        2 => ZipThreads::Two,
        4 => ZipThreads::Four,
        8 => ZipThreads::Eight,
        _ => ZipThreads::Auto,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Create,
    Extract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Picker {
    #[default]
    Main,
    Format,
    Encoding,
    Preset,
    Level,
    Threads,
    Split,
    Conflict,
    Mode,
    Destination,
    Inputs,
    LoadPreset,
    RemovePreset,
}

#[derive(Clone, Copy)]
enum Field {
    Pick(Picker),
    Choice(usize),
    Info,
    Files,
    Folder,
    Clear,
    Name,
    Browse,
    EditDest,
    Solid,
    SplitType,
    Password,
    ClearPassword,
    Comment,
    Exclude,
    Scan,
    OpenAfter,
    ExitAfter,
    DeleteAfter,
    SavePreset,
}
type Row = (Field, String, String);

#[derive(Default)]
pub struct Forms {
    pack: CreateDialogState,
    unpack: ExtractDialogState,
    source: PathBuf,
    zip_archive: bool,
    scan_enforced: bool,
    smart: PathBuf,
    named: PathBuf,
    recent: Vec<String>,
    pack_presets: Vec<CustomPackPreset>,
    extract_presets: Vec<CustomExtractPreset>,
    picker: Picker,
    scroll: Option<usize>,
    return_to: usize,
    pending_unlock: Option<Unlock>,
    dirty_presets: Option<Form>,
    recent_dest: Option<String>,
}

fn visible(value: bool) -> String {
    if value { crate::language::tr("开") } else { crate::language::tr("关") }.into()
}
fn confirmed(text: &str) -> bool {
    crate::input::confirm(text)
}
const SPLITS: [SplitOption; 5] = [
    SplitOption::None,
    SplitOption::MiB100,
    SplitOption::MiB700,
    SplitOption::GiB4,
    SplitOption::Custom,
];
const MODES: [(ExtractMode, &str); 3] = [
    (ExtractMode::Smart, "智能解压"),
    (ExtractMode::NamedFolder, "解压到同名子目录"),
    (ExtractMode::DirectHere, "直接解压到目标目录"),
];
const ENCODINGS: [(ZipNameEncoding, &str); 5] = [
    (ZipNameEncoding::Utf8, "UTF-8"),
    (ZipNameEncoding::Gbk, "GBK"),
    (ZipNameEncoding::Big5, "Big5"),
    (ZipNameEncoding::ShiftJis, "Shift JIS"),
    (ZipNameEncoding::EucKr, "EUC-KR"),
];
const CONFLICTS: [ConflictMode; 3] = [
    ConflictMode::Reject,
    ConflictMode::AutoRename,
    ConflictMode::Overwrite,
];

impl Forms {
    pub fn create(&mut self, inputs: Vec<PathBuf>, prefs: &UserPrefs) {
        *self = Self::default();
        self.pack.reset_with_inputs(inputs, prefs.default_threads);
        self.pack_presets = prefs.pack_presets.clone();
    }
    pub fn extract(&mut self, path: &Path, indices: Option<Vec<usize>>, prefs: &UserPrefs) {
        *self = Self::default();
        self.source = path.to_owned();
        self.unpack.selected_indices = indices;
        self.unpack.dest = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.display().to_string())
            .or_else(|| prefs.recent_dests.first().cloned())
            .unwrap_or_default();
        self.unpack.mode = mode_from_code(&prefs.default_extract_mode);
        self.unpack.zip_threads = threads_from_usize(prefs.default_threads);
        self.recent = prefs.recent_dests.clone();
        self.extract_presets = prefs.extract_presets.clone();
    }
    pub fn archive(&mut self, archive: &Archive) {
        if archive.source_path() == self.source {
            self.zip_archive = archive.format() == Format::Zip;
            self.smart = archive.planned_output_path(Path::new(""), ExtractMode::Smart);
            self.named = archive.planned_output_path(Path::new(""), ExtractMode::NamedFolder);
        }
    }
    pub fn zip_name_encoding(&mut self, encoding: ZipNameEncoding) {
        if self.pack.format.write_capabilities().supports_mbcs {
            self.pack.name_encoding = encoding;
        }
    }
    pub fn extraction_options(&mut self, conflict: ConflictPolicy, scan_required: bool) {
        self.unpack.conflict = conflict;
        self.unpack.scan_required = scan_required;
        self.scan_enforced = scan_required;
    }
    pub fn take_unlock(&mut self) -> Option<Unlock> {
        self.pending_unlock.take()
    }
    pub fn clear_secrets(&mut self) {
        self.pending_unlock = None;
        self.pack.password = Zeroizing::default();
        self.pack.password_confirm = Zeroizing::default();
    }
    pub fn sync_prefs(&mut self, prefs: &mut UserPrefs) -> Result<(), String> {
        let mut next = prefs.clone();
        match self.dirty_presets {
            Some(Form::Create) => next.pack_presets.clone_from(&self.pack_presets),
            Some(Form::Extract) => next.extract_presets.clone_from(&self.extract_presets),
            None if self.recent_dest.is_none() => return Ok(()),
            None => {}
        }
        if next.record_recent
            && let Some(dest) = self.recent_dest.as_ref()
        {
            next.push_recent_dest(dest.clone());
        }
        if next != *prefs {
            next.save().map_err(|e| crate::language::localized_format!("保存偏好失败：{e}", "Could not save preferences: {e}"))?;
            *prefs = next;
        }
        self.dirty_presets = None;
        self.recent_dest = None;
        Ok(())
    }
    pub fn scroll_to(&mut self) -> Option<usize> {
        self.scroll.take()
    }
    pub fn rows(&self, form: Form) -> Vec<(String, String)> {
        self.fields(form)
            .into_iter()
            .map(|(_, k, v)| (k, v))
            .collect()
    }
    fn planned(&self) -> PathBuf {
        let dest = Path::new(self.unpack.dest.trim());
        match self.unpack.mode {
            ExtractMode::Smart => dest.join(&self.smart),
            ExtractMode::NamedFolder => dest.join(&self.named),
            ExtractMode::DirectHere => dest.to_owned(),
        }
    }
    fn destinations(&self) -> Vec<PathBuf> {
        self.source
            .parent()
            .map(Path::to_owned)
            .into_iter()
            .chain(user_folder("Desktop"))
            .chain(user_folder("Downloads"))
            .chain(self.recent.iter().map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
            .collect()
    }
    fn choices(&self, form: Form) -> Vec<String> {
        use Picker::*;
        let pack = form == Form::Create;
        let caps = self.pack.format.write_capabilities();
        match self.picker {
            Main => vec![],
            Format => writable_formats().map(format_label).collect(),
            Encoding => ENCODINGS.iter().map(|e| e.1.to_owned()).collect(),
            Preset => PRESETS
                .iter()
                .filter(|v| **v != CompressionPreset::Store || caps.supports_store)
                .map(|v| crate::language::tr(v.label()).to_owned())
                .collect(),
            Level => std::iter::once(crate::language::tr("跟随预设").into())
                .chain(
                    (0..=if matches!(
                        self.pack.format,
                        pinezip::Format::Zstd | pinezip::Format::TarZstd
                    ) {
                        19
                    } else {
                        9
                    })
                        .map(|x| x.to_string()),
                )
                .collect(),
            Threads if pack => std::iter::once(crate::language::tr("自动").into())
                .chain(
                    [1, 2, 4, 8, 16, 32, 64]
                        .into_iter()
                        .filter(|&n| n <= caps.max_threads)
                        .map(|n| crate::language::localized_format!("{n} 线程", "{n} threads")),
                )
                .collect(),
            Threads => ZipThreads::OPTIONS
                .iter()
                .map(|v| v.label().to_owned())
                .collect(),
            Split => SPLITS.iter().map(|v| v.label().to_owned()).collect(),
            Conflict => CONFLICTS
                .iter()
                .take(if pack { 3 } else { 2 })
                .map(|v| v.label().to_owned())
                .collect(),
            Mode => MODES.iter().map(|v| crate::language::tr(v.1).to_owned()).collect(),
            Destination => self
                .destinations()
                .iter()
                .map(|v| v.display().to_string())
                .collect(),
            Inputs => self
                .pack
                .inputs
                .iter()
                .map(|v| v.display().to_string())
                .collect(),
            LoadPreset | RemovePreset if pack => {
                self.pack_presets.iter().map(|p| p.name.clone()).collect()
            }
            LoadPreset | RemovePreset => self
                .extract_presets
                .iter()
                .map(|p| p.name.clone())
                .collect(),
        }
    }

    fn fields(&self, form: Form) -> Vec<Row> {
        use Field::*;
        let mut rows = Vec::new();
        let mut row = |f: Field, k: &str, v: String| rows.push((f, k.to_owned(), v));
        if self.picker != Picker::Main {
            row(Pick(Picker::Main), crate::language::tr("返回表单"), crate::language::tr("取消选择").into());
            for (i, name) in self.choices(form).into_iter().enumerate() {
                let hint = match self.picker {
                    Picker::Inputs => crate::language::tr("移除此项"),
                    Picker::RemovePreset => crate::language::tr("删除预设"),
                    _ => crate::language::tr("选择"),
                };
                row(Choice(i), &name, hint.into());
            }
            return rows;
        }
        let presets = match form {
            Form::Create => {
                let p = &self.pack;
                let caps = p.format.write_capabilities();
                row(Files, crate::language::tr("添加文件"), crate::language::tr("可多选").into());
                row(Folder, crate::language::tr("添加文件夹"), crate::language::tr("保留目录结构").into());
                if !p.inputs.is_empty() {
                    row(
                        Pick(Picker::Inputs),
                        crate::language::tr("输入项目"),
                        crate::language::localized_format!("{} 项 · 查看或移除", "{} items · View or remove", p.inputs.len()),
                    );
                    row(Clear, crate::language::tr("清空输入"), crate::language::tr("仅从列表移除").into());
                }
                row(Name, crate::language::tr("输出文件名"), p.output_name.clone());
                row(
                    Info,
                    crate::language::tr("输入检查"),
                    p.validate_fields(false)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| crate::language::tr("提交时检查目标路径与同名文件").into()),
                );
                row(Browse, crate::language::tr("输出目录"), p.output_dir.clone());
                row(EditDest, crate::language::tr("手动输入目录"), p.output_dir.clone());
                row(Pick(Picker::Format), crate::language::tr("归档格式"), format_label(p.format));
                if let Some(notice) = &p.format_notice {
                    row(Info, crate::language::tr("格式提示"), notice.clone());
                }
                row(
                    Info,
                    crate::language::tr("压缩方法"),
                    format!("{}  {}", caps.method_label, caps.dict_note),
                );
                if caps.supports_level {
                    row(
                        Pick(Picker::Preset),
                        crate::language::tr("压缩预设"),
                        crate::language::tr(p.preset.label()).to_owned(),
                    );
                    row(
                        Pick(Picker::Level),
                        crate::language::tr("压缩等级"),
                        p.level_override
                            .map_or_else(|| crate::language::tr("跟随预设").to_owned(), |v| v.to_string()),
                    );
                }
                if caps.supports_threads {
                    row(
                        Pick(Picker::Threads),
                        crate::language::tr("并发线程"),
                        if p.threads == 0 {
                            crate::language::tr("自动").into()
                        } else {
                            p.threads.to_string()
                        },
                    );
                }
                if p.format == Format::SevenZip && caps.supports_solid {
                    row(Solid, crate::language::tr("固实压缩"), visible(p.solid));
                }
                if caps.supports_mbcs {
                    row(
                        Pick(Picker::Encoding),
                        crate::language::tr("文件名编码"),
                        ENCODINGS
                            .iter()
                            .find(|v| v.0 == p.name_encoding)
                            .unwrap()
                            .1
                            .to_owned(),
                    );
                }
                row(
                    Pick(Picker::Conflict),
                    crate::language::tr("同名冲突"),
                    p.conflict.label().into(),
                );
                if supports_dialog_split(p.format) {
                    row(
                        Pick(Picker::Split),
                        crate::language::tr("分卷大小"),
                        if p.split_option == SplitOption::Custom {
                            format!("{} MiB", p.split_custom_mb)
                        } else {
                            p.split_option.label().to_owned()
                        },
                    );
                    if p.split_option != SplitOption::None {
                        row(
                            SplitType,
                            crate::language::tr("分卷类型"),
                            if p.split_native {
                                crate::language::tr("原生多盘分卷")
                            } else {
                                crate::language::tr("pinezip.json 校验分卷")
                            }
                            .into(),
                        );
                    }
                }
                if caps.supports_encryption {
                    row(
                        Password,
                        crate::language::tr("加密口令"),
                        if !p.password.is_empty() {
                            crate::language::tr("已设置")
                        } else if caps.requires_password {
                            crate::language::tr("必须设置")
                        } else {
                            crate::language::tr("未设置")
                        }
                        .into(),
                    );
                    row(
                        Info,
                        crate::language::tr("文件名保护"),
                        if caps.encrypts_filenames {
                            crate::language::tr("加密内容与名称")
                        } else {
                            crate::language::tr("仅加密内容，文件名可见")
                        }
                        .into(),
                    );
                }
                if !p.password.is_empty() {
                    row(ClearPassword, crate::language::tr("清除加密口令"), crate::language::tr("从当前表单移除").into());
                }
                if caps.supports_comment {
                    row(Comment, crate::language::tr("归档注释"), p.comment.clone());
                }
                if caps.supports_exclude_patterns || !p.exclude_text.is_empty() {
                    row(Exclude, crate::language::tr("排除规则"), p.exclude_text.clone());
                }
                if let Some(dest) = p.resolved_output_path() {
                    row(Info, crate::language::tr("最终路径"), dest.display().to_string());
                }
                self.pack_presets.len()
            }
            Form::Extract => {
                let u = &self.unpack;
                row(
                    Info,
                    crate::language::tr("解压范围"),
                    u.selected_indices
                        .as_ref()
                        .map_or_else(|| crate::language::tr("全部文件").into(), |i| crate::language::localized_format!("已选 {} 项", "{} selected", i.len())),
                );
                row(Browse, crate::language::tr("目标目录"), u.dest.clone());
                row(EditDest, crate::language::tr("手动输入目录"), u.dest.clone());
                row(
                    Pick(Picker::Destination),
                    crate::language::tr("快捷位置"),
                    crate::language::tr("归档目录、桌面、下载和最近目录").into(),
                );
                row(
                    Pick(Picker::Mode),
                    crate::language::tr("解压方式"),
                    crate::language::tr(MODES.iter().find(|v| v.0 == u.mode).unwrap().1).to_owned(),
                );
                row(Info, crate::language::tr("最终路径"), self.planned().display().to_string());
                row(
                    Pick(Picker::Conflict),
                    crate::language::tr("同名冲突"),
                    if u.conflict == ConflictPolicy::Reject {
                        CONFLICTS[0]
                    } else {
                        CONFLICTS[1]
                    }
                    .label()
                    .into(),
                );
                if self.zip_archive && u.selected_indices.is_none() {
                    row(
                        Pick(Picker::Threads),
                        crate::language::tr("ZIP 并发线程"),
                        u.zip_threads.label().into(),
                    );
                }
                row(Scan, crate::language::tr("强制 Defender 扫描"), visible(u.scan_required));
                row(OpenAfter, crate::language::tr("完成后打开目录"), visible(u.open_after));
                row(ExitAfter, crate::language::tr("完成后退出程序"), visible(u.exit_after));
                if u.selected_indices.is_none() {
                    row(
                        DeleteAfter,
                        crate::language::tr("成功后删除源归档"),
                        visible(u.delete_source_after),
                    );
                }
                self.extract_presets.len()
            }
        };
        row(SavePreset, crate::language::tr("保存自定义预设"), crate::language::tr("不包含口令").into());
        if presets > 0 {
            row(
                Pick(Picker::LoadPreset),
                crate::language::tr("应用自定义预设"),
                crate::language::localized_format!("{presets} 项", "{presets} presets"),
            );
            row(Pick(Picker::RemovePreset), crate::language::tr("删除预设"), crate::language::tr("选择预设").into());
        }
        rows
    }
    pub fn add_inputs(&mut self, files: Vec<PathBuf>) {
        let p = &mut self.pack;
        let first = p.inputs.is_empty();
        for file in files {
            if !p.inputs.contains(&file) {
                p.inputs.push(file);
            }
        }
        if first && let Some(file) = p.inputs.first() {
            if p.output_dir.trim().is_empty()
                && let Some(dir) = file.parent()
            {
                p.output_dir = dir.display().to_string();
            }
            if p.output_name == format!("archive.{}", format_ext(p.format))
                && let Some(stem) = file.file_stem()
            {
                p.output_name = format!("{}.{}", stem.to_string_lossy(), format_ext(p.format));
            }
        }
    }
    pub fn click(&mut self, form: Form, index: usize) -> Result<(), String> {
        use Field::*;
        let Some((action, title, value)) = self.fields(form).into_iter().nth(index) else {
            return Err(crate::language::tr("选项已失效").into());
        };
        let pack = form == Form::Create;
        let p = &mut self.pack;
        let u = &mut self.unpack;
        match action {
            Pick(Picker::Main) => self.back(),
            Pick(picker) => {
                self.picker = picker;
                self.scroll = Some(0);
                self.return_to = index;
            }
            Choice(i) => {
                self.choose(form, i)?;
                self.back();
            }
            Files => {
                if let Some(files) = FileDialog::new().pick_files() {
                    self.add_inputs(files);
                }
            }
            Folder => {
                if let Some(dir) = FileDialog::new().pick_folder() {
                    self.add_inputs(vec![dir]);
                }
            }
            Clear => p.inputs.clear(),
            Name => {
                if let Some(v) = prompt(&title, &value, false) {
                    p.output_name = v;
                }
            }
            Browse | EditDest => {
                let path = if matches!(action, EditDest) {
                    prompt(&title, &value, false)
                } else {
                    let mut dialog = FileDialog::new();
                    if !value.is_empty() {
                        dialog = dialog.set_directory(value);
                    }
                    dialog.pick_folder().map(|dir| dir.display().to_string())
                };
                if let Some(path) = path {
                    if pack {
                        p.output_dir = path
                    } else {
                        u.dest = path
                    }
                }
            }
            Solid => p.solid = !p.solid,
            SplitType => p.split_native = !p.split_native,
            Password => {
                let Some(first) = prompt(crate::language::tr("设置加密口令"), "", true).map(Zeroizing::new) else {
                    return Ok(());
                };
                if first.is_empty() || first.len() > 1024 || first.contains(['\0', '\r', '\n']) {
                    return Err(crate::language::tr("请输入 1–1024 字节的单行口令").into());
                }
                let Some(second) = prompt(crate::language::tr("确认加密口令"), "", true).map(Zeroizing::new)
                else {
                    return Ok(());
                };
                if first != second {
                    return Err(crate::language::tr("两次输入不一致，口令未更改").into());
                }
                p.password = first;
                p.password_confirm = second;
            }
            ClearPassword => self.clear_secrets(),
            Comment => {
                if let Some(v) = prompt(&title, &value, false) {
                    p.comment = v;
                }
            }
            Exclude => {
                if let Some(v) = prompt(crate::language::tr("排除规则（分号分隔）"), &value, false) {
                    p.exclude_text = v;
                }
            }
            Scan if self.scan_enforced => return Err(crate::language::tr("请先在安全设置中关闭强制扫描").into()),
            Scan => u.scan_required = !u.scan_required,
            OpenAfter => u.open_after = !u.open_after,
            ExitAfter => u.exit_after = !u.exit_after,
            DeleteAfter => u.delete_source_after = !u.delete_source_after,
            SavePreset => {
                if let Some(name) = prompt(crate::language::tr("预设名称"), "", false) {
                    let name = name.trim().to_owned();
                    if name.is_empty() {
                        return Err(crate::language::tr("预设名称不能为空").into());
                    }
                    if pack {
                        self.pack_presets.retain(|v| v.name != name);
                        self.pack_presets.push(p.capture_preset(name));
                    } else {
                        self.extract_presets.retain(|v| v.name != name);
                        self.extract_presets.push(CustomExtractPreset {
                            name,
                            mode_code: mode_code(u.mode).into(),
                            dest_template: u.dest.clone(),
                            open_after: u.open_after,
                            delete_source_after: u.delete_source_after,
                            conflict_policy: conflict_code(u.conflict).into(),
                        });
                    }
                    self.dirty_presets = Some(form);
                }
            }
            Info => {
                crate::input::message(&title, &value, &[(1, crate::language::tr("确定"))]);
            }
        }
        Ok(())
    }
    fn back(&mut self) {
        self.picker = Picker::Main;
        self.scroll = Some(self.return_to)
    }

    fn choose(&mut self, form: Form, index: usize) -> Result<(), String> {
        // The caller resolves an index from the current, freshly generated list.
        let pack = form == Form::Create;
        let p = &mut self.pack;
        let u = &mut self.unpack;
        let caps = p.format.write_capabilities();
        match self.picker {
            Picker::Main => return Err(crate::language::tr("请选择表单字段").into()),
            Picker::Format => {
                p.switch_format(writable_formats().nth(index).ok_or(crate::language::tr("格式不可用"))?);
                let caps = p.format.write_capabilities();
                if p.preset == CompressionPreset::Store && !caps.supports_store {
                    p.preset = CompressionPreset::Balanced;
                }
                if p.threads > caps.max_threads && caps.supports_threads {
                    p.threads = 0;
                }
                if p.level_override.is_some_and(|level| level > 9)
                    && !matches!(p.format, Format::Zstd | Format::TarZstd)
                {
                    p.level_override = None;
                }
            }
            Picker::Encoding => p.name_encoding = ENCODINGS[index].0,
            Picker::Preset => {
                p.preset = PRESETS
                    .into_iter()
                    .filter(|v| *v != CompressionPreset::Store || caps.supports_store)
                    .nth(index)
                    .ok_or(crate::language::tr("预设不可用"))?;
                p.level_override = None;
            }
            Picker::Level => p.level_override = index.checked_sub(1).map(|v| v as u32),
            Picker::Threads if pack => p.threads = [0, 1, 2, 4, 8, 16, 32, 64][index],
            Picker::Threads => u.zip_threads = ZipThreads::OPTIONS[index],
            Picker::Split => {
                if SPLITS[index] == SplitOption::Custom {
                    let Some(mb) = prompt(crate::language::tr("每卷大小（MiB）"), &p.split_custom_mb, false)
                    else {
                        return Ok(());
                    };
                    if !mb
                        .trim()
                        .parse::<u64>()
                        .is_ok_and(|v| v > 0 && v.checked_mul(1 << 20).is_some())
                    {
                        return Err(crate::language::tr("分卷大小须为正整数，不能超出范围").into());
                    }
                    p.split_custom_mb = mb;
                }
                p.split_option = SPLITS[index];
            }
            Picker::Conflict if pack => p.conflict = CONFLICTS[index],
            Picker::Conflict => {
                u.conflict = if index == 0 {
                    ConflictPolicy::Reject
                } else {
                    ConflictPolicy::AutoRename
                }
            }
            Picker::Mode => u.mode = MODES[index].0,
            Picker::Destination => {
                self.unpack.dest = self
                    .destinations()
                    .get(index)
                    .ok_or(crate::language::tr("目标位置已失效"))?
                    .display()
                    .to_string()
            }
            Picker::Inputs => {
                p.inputs.remove(index);
            }
            Picker::LoadPreset if pack => {
                let preset = &self.pack_presets[index];
                if format_from_code(&preset.format_code).is_none() {
                    return Err(crate::language::tr("该预设使用未知或只读的格式").into());
                }
                p.apply_preset(preset);
            }
            Picker::LoadPreset => {
                let preset = &self.extract_presets[index];
                u.mode = mode_from_code(&preset.mode_code);
                if !preset.dest_template.trim().is_empty() {
                    u.dest.clone_from(&preset.dest_template);
                }
                u.open_after = preset.open_after;
                u.delete_source_after = u.selected_indices.is_none() && preset.delete_source_after;
                u.conflict = conflict_from_code(&preset.conflict_policy);
            }
            Picker::RemovePreset => {
                if confirmed(crate::language::tr("删除这个自定义预设？")) {
                    if pack {
                        self.pack_presets.remove(index);
                    } else {
                        self.extract_presets.remove(index);
                    }
                    self.dirty_presets = Some(form);
                }
            }
        }
        Ok(())
    }
    pub fn submit(&mut self, form: Form) -> Result<Request, String> {
        self.submit_confirming(form, confirmed)
    }
    fn submit_confirming(
        &mut self,
        form: Form,
        confirm: impl Fn(&str) -> bool,
    ) -> Result<Request, String> {
        self.pending_unlock = None;
        if self.picker != Picker::Main {
            return Err(crate::language::tr("请先选择一项或返回表单").into());
        }
        match form {
            Form::Create => {
                let p = &mut self.pack;
                let errors = p.validate();
                if !errors.is_empty() {
                    return Err(errors.join(" · "));
                }
                let output = p.resolved_output_path().ok_or(crate::language::tr("输出路径为空"))?;
                if !p.format.accepts_output_name(&output) {
                    return Err(crate::language::localized_format!(
                        "输出文件名须以 .{} 结尾", "Output filename must end in .{}",
                        p.format.capability().suffixes.join(" / .")
                    ));
                }
                let caps = p.format.write_capabilities();
                if !caps.supports_mbcs && p.name_encoding != ZipNameEncoding::Utf8 {
                    return Err(crate::language::tr("目标格式不支持预设中的文件名编码").into());
                }
                let overwrite = p.conflict == ConflictMode::Overwrite
                    && output.exists()
                    && p.split_bytes().is_none();
                if overwrite && !confirm(&crate::language::localized_format!("确定替换已有文件 {}？", "Replace existing file {}?", output.display()))
                {
                    return Err(crate::language::tr("已取消覆盖").into());
                }
                let config = PackConfig {
                    inputs: p.inputs.clone(),
                    output,
                    format: p.format,
                    preset: p.preset,
                    level_override: if caps.supports_level {
                        p.level_override
                    } else {
                        None
                    },
                    threads: if p.threads == 0 {
                        std::thread::available_parallelism().map_or(1, usize::from)
                    } else {
                        p.threads
                    }
                    .min(caps.max_threads.max(1)),
                    solid: p.format == Format::SevenZip && caps.supports_solid && p.solid,
                    comment: if caps.supports_comment {
                        p.comment.clone()
                    } else {
                        String::new()
                    },
                    name_encoding: p.name_encoding,
                    exclude_patterns: p.exclude_patterns(),
                    split_bytes: p.split_bytes(),
                    split_native: p.split_native && p.split_bytes().is_some(),
                    overwrite_existing: overwrite,
                };
                if !p.password.is_empty() {
                    self.pending_unlock = Some(Unlock::Typed(std::mem::take(&mut p.password)));
                    p.password_confirm = Zeroizing::default();
                }
                Ok(Request::PackConfigured(config))
            }
            Form::Extract => {
                let u = &self.unpack;
                if u.dest.trim().is_empty() {
                    return Err(crate::language::tr("请选择解压目标目录").into());
                }
                if u.scan_required && u.mode == ExtractMode::DirectHere {
                    return Err(crate::language::tr("直接解压不支持强制扫描，请改用智能或同名目录").into());
                }
                if u.selected_indices.as_ref().is_some_and(Vec::is_empty) {
                    return Err(crate::language::tr("请选择要解压的文件").into());
                }
                if std::fs::canonicalize(self.planned())
                    .ok()
                    .zip(std::fs::canonicalize(&self.source).ok())
                    .is_some_and(|(a, b)| a == b)
                {
                    return Err(crate::language::tr("解压路径不能覆盖源归档").into());
                }
                let delete_source_after = u.selected_indices.is_none() && u.delete_source_after;
                if delete_source_after
                    && !confirm(&crate::language::localized_format!(
                        "解压成功后将删除源归档 {}，是否继续？", "Delete source archive {} after successful extraction?",
                        self.source.display()
                    ))
                {
                    return Err(crate::language::tr("已取消操作，源文件未修改").into());
                }
                let extraction = Extraction {
                    destination: PathBuf::from(u.dest.trim()),
                    zip_threads: if u.selected_indices.is_some() {
                        ZipThreads::Auto
                    } else {
                        u.zip_threads
                    },
                    mode: u.mode,
                    conflict: u.conflict,
                    scan_required: u.scan_required,
                    open_after: u.open_after,
                    exit_after: u.exit_after,
                    delete_source_after,
                };
                self.recent_dest = Some(u.dest.trim().to_owned());
                Ok(match &u.selected_indices {
                    Some(indices) => Request::ExtractSelected {
                        indices: indices.clone(),
                        extraction,
                    },
                    None => Request::Run(Some(extraction)),
                })
            }
        }
    }
}

#[cfg(test)]
impl Forms {
    pub(crate) fn set_test_destination(&mut self, dir: &Path) {
        self.unpack.dest = dir.display().to_string();
    }
    pub(crate) fn set_test_output(&mut self, format: pinezip::Format, output: &std::path::Path) {
        self.pack.switch_format(format);
        self.pack.output_dir = output.parent().unwrap().display().to_string();
        self.pack.output_name = output.file_name().unwrap().to_string_lossy().into_owned();
    }
}

#[cfg(test)]
mod native_form_tests {
    use super::*;
    use std::{fs, sync::atomic::AtomicBool};

    fn click_named(forms: &mut Forms, form: Form, label: &str) {
        let index = forms
            .rows(form)
            .iter()
            .position(|(k, _)| k == label)
            .unwrap_or_else(|| panic!("missing {label}"));
        forms.click(form, index).unwrap();
    }
    #[test]
    fn picker_switches_formats_and_clears_incompatible_settings() {
        let mut f = Forms::default();
        f.create(vec![], &UserPrefs::default());
        f.pack.split_option = SplitOption::GiB4;
        f.pack.name_encoding = ZipNameEncoding::Big5;
        f.pack.password = Zeroizing::new("test-secret".to_owned());
        f.pack.password_confirm = f.pack.password.clone();
        click_named(&mut f, Form::Create, "归档格式");
        assert_eq!(f.scroll_to(), Some(0));
        assert!(f.submit(Form::Create).is_err());
        click_named(&mut f, Form::Create, "GZIP (.gz)");
        assert_eq!(f.pack.output_name, "archive.gz");
        assert_eq!(f.pack.split_bytes(), None);
        assert_eq!(f.pack.name_encoding, ZipNameEncoding::Utf8);
        assert!(f.pack.validate().iter().any(|s| s.contains("不支持加密")));
        assert!(!format!("{:?}", f.rows(Form::Create)).contains("test-secret"));
        click_named(&mut f, Form::Create, "清除加密口令");
        assert!(f.pack.password.is_empty());
        assert!(f.pack.password_confirm.is_empty());
    }

    #[test]
    fn native_create_with_exclusions_and_secret_reopens() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("中文目录");
        fs::create_dir(&src)?;
        fs::write(src.join("keep.txt"), b"payload")?;
        fs::write(src.join("skip.tmp"), b"ignored")?;
        let mut f = Forms::default();
        f.create(vec![src], &UserPrefs::default());
        f.pack.exclude_text = "*.tmp".into();
        f.pack.password = Zeroizing::new("temporary-test-password".into());
        assert!(f.submit(Form::Create).is_err());
        f.pack.password_confirm = f.pack.password.clone();
        let Request::PackConfigured(config) = f.submit(Form::Create).unwrap() else {
            panic!("missing pack request")
        };
        let Some(Unlock::Typed(pw)) = f.take_unlock() else {
            panic!("missing password")
        };
        assert!(f.take_unlock().is_none());
        assert!(f.pack.password.is_empty() && f.pack.password_confirm.is_empty());
        let cancel = AtomicBool::new(false);
        let output =
            pinezip::pack_options::pack_with_config(&config, &cancel, Some(pw.as_bytes()), |_| {})?;
        let mut z = Archive::open(&output, "auto")?;
        assert!(z.items().iter().any(|e| e.name.ends_with("keep.txt")));
        assert!(!z.items().iter().any(|e| e.name.ends_with("skip.tmp")));
        assert!(z.run(None, |_| {}).is_err());
        z.run_with_password(
            None,
            &cancel,
            &Default::default(),
            Some(pw.as_bytes()),
            |_| {},
        )?;
        Ok(())
    }

    #[test]
    fn extract_mode_guard_and_partial_safety() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("sample.txt");
        fs::write(&src, b"test")?;
        let zip = tmp.path().join("pkg.zip");
        pinezip::pack(&zip, &src)?;
        let archive = Archive::open(&zip, "auto")?;
        let mut f = Forms::default();
        f.extract(&zip, Some(vec![0]), &UserPrefs::default());
        f.archive(&archive);
        f.extraction_options(ConflictPolicy::AutoRename, true);
        for (mode, label) in MODES {
            click_named(&mut f, Form::Extract, "解压方式");
            click_named(&mut f, Form::Extract, label);
            assert_eq!(f.planned(), archive.planned_output_path(tmp.path(), mode));
            if mode == ExtractMode::DirectHere {
                assert!(f.submit(Form::Extract).is_err());
                continue;
            }
            f.unpack.delete_source_after = true;
            let Request::ExtractSelected {
                indices,
                extraction,
            } = f.submit(Form::Extract).unwrap()
            else {
                panic!("missing partial request")
            };
            assert_eq!(indices, vec![0]);
            assert!(extraction.scan_required);
            assert!(!extraction.delete_source_after);
            assert_eq!(extraction.conflict, ConflictPolicy::AutoRename);
        }
        f.unpack.mode = ExtractMode::DirectHere;
        f.unpack.scan_required = false;
        f.unpack.dest = zip.display().to_string();
        assert!(f.submit(Form::Extract).is_err());
        assert!(zip.exists());
        Ok(())
    }

    #[test]
    fn collision_keeps_compound_extension_and_original() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("demo.txt");
        fs::write(&source, b"test")?;
        let output = tmp.path().join("测试.tar.gz");
        fs::write(&output, b"existing")?;
        let mut f = Forms::default();
        f.create(vec![source], &UserPrefs::default());
        f.set_test_output(Format::TarGz, &output);
        assert!(f.submit(Form::Create).is_err());
        click_named(&mut f, Form::Create, "同名冲突");
        click_named(&mut f, Form::Create, "自动重命名");
        let Request::PackConfigured(config) = f.submit(Form::Create).unwrap() else {
            panic!("missing pack request")
        };
        assert_eq!(config.output, tmp.path().join("测试 (1).tar.gz"));
        assert!(!config.overwrite_existing);
        assert_eq!(fs::read(output)?, b"existing");
        Ok(())
    }
    #[test]
    fn zip_extract_thread_selector_reaches_whole_archive_job() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let zip = tmp.path().join("a.zip");
        fs::write(&zip, crate::tests::sample(&[("example.txt", b"archive")])?)?;
        let archive = Archive::open(&zip, "auto")?;
        let mut f = Forms::default();
        f.extract(&zip, None, &UserPrefs::default());
        f.archive(&archive);
        for threads in ZipThreads::OPTIONS {
            click_named(&mut f, Form::Extract, "ZIP 并发线程");
            click_named(&mut f, Form::Extract, threads.label());
            let Request::Run(Some(ex)) = f.submit(Form::Extract).unwrap() else {
                panic!()
            };
            assert_eq!(threads, ex.zip_threads);
        }
        Ok(())
    }
    #[test]
    fn zip_extract_thread_selector_hidden_for_non_zip() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("example.tar");
        let src = tmp.path().join("sample.txt");
        fs::write(&src, "data")?;
        pinezip::pack(&path, &src)?;
        let mut f = Forms::default();
        f.extract(&path, None, &UserPrefs::default());
        f.archive(&Archive::open(&path, "auto")?);
        assert!(
            !f.rows(Form::Extract)
                .iter()
                .any(|(name, _)| name == "ZIP 并发线程")
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_menu_covers_writable_formats_and_has_unambiguous_preset_codes() {
        let entries: Vec<_> = writable_formats().collect();
        for capability in FORMATS {
            let format = capability.format;
            let count = entries.iter().filter(|entry| **entry == format).count();
            assert_eq!(count, usize::from(!format.read_only()), "{format:?}");
            if count == 1 {
                assert_eq!(format_from_code(format_code(format)), Some(format));
                let output = format!("out.{}", format_ext(format));
                assert!(format.accepts_output_name(Path::new(&output)), "{format:?}");
            }
        }
    }

    #[test]
    fn iso_and_lha_creation_formats_validate_inputs_and_suffixes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        std::fs::create_dir(&source)?;
        let formats = [
            #[cfg(windows)]
            (Format::Iso, "iso"),
            (Format::Lha, "lzh"),
        ];

        for (format, extension) in formats {
            let mut dialog = CreateDialogState::default();
            dialog.reset_with_inputs(vec![source.clone()], 1);
            dialog.split_option = SplitOption::MiB100;
            dialog.switch_format(format);
            assert_eq!(dialog.format, format_from_code(extension).unwrap());
            assert_eq!(dialog.output_name, format!("source.{extension}"));
            assert_eq!(dialog.split_bytes(), None);
            assert!(dialog.validate().is_empty(), "{:?}", dialog.validate());

            dialog.inputs.push(dir.path().join("other.txt"));
            assert!(
                dialog
                    .validate()
                    .iter()
                    .any(|error| error.contains("只接受一个"))
            );
            dialog.inputs.pop();

            dialog.exclude_text = "*.tmp".into();
            assert!(
                dialog
                    .validate()
                    .iter()
                    .any(|error| error.contains("排除规则"))
            );
            dialog.exclude_text.clear();

            dialog.output_name = "wrong.zip".into();
            assert!(dialog.validate().iter().any(|error| error.contains("结尾")));
            if format == Format::Lha {
                dialog.output_name = "alias.LHA".into();
                assert!(dialog.validate().is_empty(), "{:?}", dialog.validate());
            }

            let single_file = dir.path().join(format!("single.{extension}"));
            std::fs::write(&single_file, "source")?;
            dialog.inputs = vec![single_file.clone()];
            dialog.output_name = format!("new.{extension}");
            assert!(dialog.validate().is_empty(), "{:?}", dialog.validate());
            dialog.output_name = single_file
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            dialog.conflict = ConflictMode::Overwrite;
            assert!(
                dialog
                    .validate()
                    .iter()
                    .any(|error| error.contains("输入路径相同"))
            );
        }
        Ok(())
    }
}

