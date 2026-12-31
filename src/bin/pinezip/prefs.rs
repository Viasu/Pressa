//! User preferences persisted to `%LOCALAPPDATA%\PineZip-Smooth-Experiment\prefs.json` using
//! manual `serde_json` serialization (zero extra crate dependencies).
//!
//! Secrets and passwords are NEVER stored in preferences or included in exports.

use super::themes::{ColorMode, ListDensity};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const MAX_RECENT_ARCHIVES: usize = 20;
const MAX_RECENT_DESTS: usize = 12;

/// Keys stripped on JSON import/export so secrets can never leak through prefs.
const FORBIDDEN_SECRET_KEYS: &[&str] = &["password", "passphrase", "secret", "token", "key"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionalColumns {
    pub packed: bool,
    pub file_type: bool,
    pub modified: bool,
    pub ratio: bool,
    pub crc: bool,
    pub encrypted: bool,
    pub method: bool,
    pub encoding: bool,
}

impl Default for OptionalColumns {
    fn default() -> Self {
        Self {
            packed: true,
            file_type: false,
            modified: false,
            ratio: true,
            crc: false,
            encrypted: false,
            method: false,
            encoding: false,
        }
    }
}

impl OptionalColumns {
    pub fn to_json_value(&self) -> Value {
        json!({
            "packed": self.packed,
            "file_type": self.file_type,
            "modified": self.modified,
            "ratio": self.ratio,
            "crc": self.crc,
            "encrypted": self.encrypted,
            "method": self.method,
            "encoding": self.encoding,
        })
    }

    pub fn from_json_value(v: &Value) -> Self {
        let d = Self::default();
        Self {
            packed: get_bool(v, "packed", d.packed),
            file_type: get_bool(v, "file_type", d.file_type),
            modified: get_bool(v, "modified", d.modified),
            ratio: get_bool(v, "ratio", d.ratio),
            crc: get_bool(v, "crc", d.crc),
            encrypted: get_bool(v, "encrypted", d.encrypted),
            method: get_bool(v, "method", d.method),
            encoding: get_bool(v, "encoding", d.encoding),
        }
    }
}

/// Saved compression preset. Intentionally contains NO password field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomPackPreset {
    pub name: String,
    pub format_code: String,
    pub preset_code: String,
    pub level_override: Option<u32>,
    pub threads: usize,
    pub solid: bool,
    pub exclude_patterns: Vec<String>,
    pub name_encoding: String,
}

impl CustomPackPreset {
    pub fn to_json_value(&self) -> Value {
        json!({
            "name": self.name,
            "format_code": self.format_code,
            "preset_code": self.preset_code,
            "level_override": self.level_override,
            "threads": self.threads,
            "solid": self.solid,
            "exclude_patterns": self.exclude_patterns,
            "name_encoding": self.name_encoding,
        })
    }

    pub fn from_json_value(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.trim().to_owned();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name,
            format_code: get_string(v, "format_code", "zip"),
            preset_code: get_string(v, "preset_code", "balanced"),
            level_override: v
                .get("level_override")
                .and_then(Value::as_u64)
                .map(|n| n as u32),
            threads: v.get("threads").and_then(Value::as_u64).unwrap_or(0) as usize,
            solid: get_bool(v, "solid", false),
            exclude_patterns: get_string_vec(v, "exclude_patterns"),
            name_encoding: get_string(v, "name_encoding", "utf8"),
        })
    }
}

/// Saved extraction preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomExtractPreset {
    pub name: String,
    pub mode_code: String,
    pub dest_template: String,
    pub open_after: bool,
    pub delete_source_after: bool,
    pub conflict_policy: String,
}

impl CustomExtractPreset {
    pub fn to_json_value(&self) -> Value {
        json!({
            "name": self.name,
            "mode_code": self.mode_code,
            "dest_template": self.dest_template,
            "open_after": self.open_after,
            "delete_source_after": self.delete_source_after,
            "conflict_policy": self.conflict_policy,
        })
    }

    pub fn from_json_value(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.trim().to_owned();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name,
            mode_code: get_string(v, "mode_code", "smart"),
            dest_template: get_string(v, "dest_template", ""),
            open_after: get_bool(v, "open_after", false),
            delete_source_after: get_bool(v, "delete_source_after", false),
            conflict_policy: get_string(v, "conflict_policy", "ask"),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserPrefs {
    pub english_ui: bool,
    pub color_mode: ColorMode,
    pub density: ListDensity,
    pub reduced_motion: bool,
    pub force_motion: bool,
    pub calm_motion: bool,
    pub motion_speed: i8,
    pub font_scale: f32,
    pub show_sidebar: bool,
    pub show_inspector: bool,
    pub record_recent: bool,
    pub show_recent_sidebar: bool,
    pub column_widths: Option<[f32; 10]>,
    pub accent_override: Option<[u8; 3]>,
    pub surface_override: Option<[u8; 3]>,
    pub follow_system_accent: bool,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    pub columns: OptionalColumns,
    pub default_threads: usize,
    pub default_extract_mode: String,
    pub telemetry_enabled: bool,
    pub telemetry_interval_ms: u64,
    pub picture_prefetch: usize,
    pub recent_archives: Vec<String>,
    pub recent_dests: Vec<String>,
    pub pack_presets: Vec<CustomPackPreset>,
    pub extract_presets: Vec<CustomExtractPreset>,
    pub remember_window_geometry: bool,
    pub window_pos: Option<[f32; 2]>,
    pub window_size: Option<[f32; 2]>,
    pub home_window_size: Option<[f32; 2]>,
    pub window_maximized: bool,
    pub confirm_delete_source: bool,
}

impl Default for UserPrefs {
    fn default() -> Self {
        Self {
            english_ui: false,
            color_mode: ColorMode::System,
            density: ListDensity::Comfortable,
            reduced_motion: false,
            force_motion: false,
            calm_motion: false,
            motion_speed: 0,
            font_scale: 1.15,
            show_sidebar: true,
            show_inspector: false,
            record_recent: true,
            show_recent_sidebar: true,
            column_widths: None,
            accent_override: None,
            surface_override: None,
            follow_system_accent: false,
            sidebar_width: 190.0,
            inspector_width: 218.0,
            columns: OptionalColumns::default(),
            default_threads: 0,
            default_extract_mode: "smart".to_owned(),
            telemetry_enabled: false,
            telemetry_interval_ms: 500,
            picture_prefetch: 3,
            recent_archives: Vec::new(),
            recent_dests: Vec::new(),
            pack_presets: Vec::new(),
            extract_presets: Vec::new(),
            remember_window_geometry: true,
            window_pos: None,
            window_size: None,
            home_window_size: None,
            window_maximized: false,
            confirm_delete_source: true,
        }
    }
}

impl UserPrefs {
    pub fn to_json_value(&self) -> Value {
        json!({
            "version": 1,
            "language": if self.english_ui { "en" } else { "zh-CN" },
            "color_mode": self.color_mode.code(),
            "density": self.density.code(),
            "reduced_motion": self.reduced_motion,
            "force_motion": self.force_motion,
            "calm_motion": self.calm_motion,
            "motion_speed": self.motion_speed,
            "font_scale": self.font_scale.clamp(0.85, 1.35),
            "show_sidebar": self.show_sidebar,
            "show_inspector": self.show_inspector,
            "record_recent": self.record_recent,
            "show_recent_sidebar": self.show_recent_sidebar,
            "column_widths": self.column_widths.and_then(normalize_column_widths),
            "accent_override": self.accent_override,
            "surface_override": self.surface_override,
            "follow_system_accent": self.follow_system_accent,
            "sidebar_width": self.sidebar_width.clamp(160.0, 420.0),
            "inspector_width": self.inspector_width.clamp(200.0, 480.0),
            "columns": self.columns.to_json_value(),
            "default_threads": self.default_threads,
            "default_extract_mode": self.default_extract_mode,
            "telemetry_enabled": self.telemetry_enabled,
            "telemetry_interval_ms": normalize_interval_ms(self.telemetry_interval_ms),
            "picture_prefetch": self.picture_prefetch.min(6),
            "recent_archives": self.recent_archives,
            "recent_dests": self.recent_dests,
            "pack_presets": self.pack_presets.iter().map(CustomPackPreset::to_json_value).collect::<Vec<_>>(),
            "extract_presets": self.extract_presets.iter().map(CustomExtractPreset::to_json_value).collect::<Vec<_>>(),
            "remember_window_geometry": self.remember_window_geometry,
            "window_pos": self.window_pos,
            "window_size": self.window_size,
            "home_window_size": self.home_window_size,
            "window_maximized": self.window_maximized,
            "confirm_delete_source": self.confirm_delete_source,
        })
    }

    pub fn from_json_value(v: &Value) -> Self {
        let d = Self::default();
        let color_mode = v
            .get("color_mode")
            .and_then(Value::as_str)
            .and_then(ColorMode::from_code)
            .unwrap_or(d.color_mode);
        let density = v
            .get("density")
            .and_then(Value::as_str)
            .map(ListDensity::from_code)
            .unwrap_or(d.density);
        let columns = v
            .get("columns")
            .map(OptionalColumns::from_json_value)
            .unwrap_or(d.columns);
        let pack_presets = v
            .get("pack_presets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(CustomPackPreset::from_json_value)
                    .collect()
            })
            .unwrap_or_default();
        let extract_presets = v
            .get("extract_presets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(CustomExtractPreset::from_json_value)
                    .collect()
            })
            .unwrap_or_default();

        Self {
            english_ui: v.get("language").and_then(Value::as_str) == Some("en"),
            color_mode,
            density,
            reduced_motion: get_bool(v, "reduced_motion", d.reduced_motion),
            force_motion: get_bool(v, "force_motion", d.force_motion),
            calm_motion: get_bool(v, "calm_motion", d.calm_motion),
            motion_speed: v
                .get("motion_speed")
                .and_then(Value::as_i64)
                .filter(|x| (-1..=1).contains(x))
                .map_or(d.motion_speed, |x| x as i8),
            font_scale: get_f32(v, "font_scale", d.font_scale).clamp(0.85, 1.35),
            show_sidebar: get_bool(v, "show_sidebar", d.show_sidebar),
            show_inspector: get_bool(v, "show_inspector", d.show_inspector),
            record_recent: get_bool(v, "record_recent", d.record_recent),
            show_recent_sidebar: get_bool(v, "show_recent_sidebar", d.show_recent_sidebar),
            column_widths: get_column_widths(v, "column_widths"),
            accent_override: get_rgb(v, "accent_override"),
            surface_override: get_rgb(v, "surface_override"),
            follow_system_accent: get_bool(v, "follow_system_accent", d.follow_system_accent),
            sidebar_width: get_f32(v, "sidebar_width", d.sidebar_width).clamp(160.0, 420.0),
            inspector_width: get_f32(v, "inspector_width", d.inspector_width).clamp(200.0, 480.0),
            columns,
            default_threads: v
                .get("default_threads")
                .and_then(Value::as_u64)
                .unwrap_or(d.default_threads as u64) as usize,
            default_extract_mode: get_string(v, "default_extract_mode", &d.default_extract_mode),
            telemetry_enabled: get_bool(v, "telemetry_enabled", d.telemetry_enabled),
            telemetry_interval_ms: normalize_interval_ms(
                v.get("telemetry_interval_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(d.telemetry_interval_ms),
            ),
            picture_prefetch: v
                .get("picture_prefetch")
                .and_then(Value::as_u64)
                .map_or(d.picture_prefetch, |value| value.min(6) as usize),
            recent_archives: get_string_vec_capped(v, "recent_archives", MAX_RECENT_ARCHIVES),
            recent_dests: get_string_vec_capped(v, "recent_dests", MAX_RECENT_DESTS),
            pack_presets,
            extract_presets,
            remember_window_geometry: get_bool(
                v,
                "remember_window_geometry",
                d.remember_window_geometry,
            ),
            window_pos: get_pair_f32(v, "window_pos"),
            window_size: get_pair_f32(v, "window_size"),
            home_window_size: get_pair_f32(v, "home_window_size"),
            window_maximized: get_bool(v, "window_maximized", d.window_maximized),
            confirm_delete_source: get_bool(v, "confirm_delete_source", d.confirm_delete_source),
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut value = self.to_json_value();
        strip_secret_keys(&mut value);
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let mut value: Value =
            serde_json::from_str(raw).map_err(|e| format!("配置 JSON 解析失败: {e}"))?;
        strip_secret_keys(&mut value);
        Ok(Self::from_json_value(&value))
    }

    pub fn load() -> Self {
        prefs_path()
            .map(|p| Self::load_from(&p))
            .unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::from_json_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) -> io::Result<()> {
        let path = prefs_path().ok_or_else(|| io::Error::other("未找到配置目录"))?;
        self.save_to(&path)
    }

    /// Atomic write: writes to a sibling temporary file, calls `sync_all`, then renames.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("prefs.json"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        let payload = self.to_json_string();
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }
        // On Windows, fs::rename replaces existing target on modern NTFS; fallback safely if needed.
        match fs::rename(&tmp_path, path) {
            Ok(()) => Ok(()),
            Err(_) => {
                let _ = fs::remove_file(path);
                let res = fs::rename(&tmp_path, path);
                if res.is_err() {
                    let _ = fs::remove_file(&tmp_path);
                }
                res
            }
        }
    }

    /// Exports preferences as JSON, explicitly excluding any secret keys.
    pub fn export_json(&self, path: &Path) -> io::Result<()> {
        self.save_to(path)
    }

    /// Imports preferences from JSON, ignoring any secret keys.
    pub fn import_json(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("读取导入文件失败: {e}"))?;
        Self::from_json_str(&raw)
    }

    pub fn push_recent_archive(&mut self, path: impl Into<String>) {
        if self.record_recent {
            push_recent(&mut self.recent_archives, path.into(), MAX_RECENT_ARCHIVES);
        }
    }

    pub fn push_recent_dest(&mut self, path: impl Into<String>) {
        push_recent(&mut self.recent_dests, path.into(), MAX_RECENT_DESTS);
    }
}

pub fn prefs_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
    };
    base.filter(|p| p.is_absolute())
        .map(|p| p.join("PineZip-Smooth-Experiment").join("prefs.json"))
}

fn push_recent(list: &mut Vec<String>, item: String, cap: usize) {
    let trimmed = item.trim();
    if trimmed.is_empty() {
        return;
    }
    list.retain(|existing| existing != trimmed);
    list.insert(0, trimmed.to_owned());
    list.truncate(cap);
}

fn normalize_interval_ms(ms: u64) -> u64 {
    match ms {
        0..=375 => 250,
        376..=750 => 500,
        _ => 1000,
    }
}

fn strip_secret_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|k, _| {
                let lower = k.to_ascii_lowercase();
                !FORBIDDEN_SECRET_KEYS.iter().any(|s| lower.contains(s))
            });
            for v in map.values_mut() {
                strip_secret_keys(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_secret_keys(v);
            }
        }
        _ => {}
    }
}

fn get_bool(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn get_f32(v: &Value, key: &str, default: f32) -> f32 {
    v.get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n as f32)
        .unwrap_or(default)
}

fn get_string(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| default.to_owned())
}

fn get_string_vec(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn get_string_vec_capped(v: &Value, key: &str, cap: usize) -> Vec<String> {
    let mut items = get_string_vec(v, key);
    items.truncate(cap);
    items
}

const MIN_COLUMN_DIP: f32 = 48.0;
const MAX_COLUMN_DIP: f32 = 1600.0;

fn normalize_column_widths(mut widths: [f32; 10]) -> Option<[f32; 10]> {
    for width in &mut widths {
        if !width.is_finite() {
            return None;
        }
        *width = width.clamp(MIN_COLUMN_DIP, MAX_COLUMN_DIP);
    }
    Some(widths)
}

fn get_column_widths(v: &Value, key: &str) -> Option<[f32; 10]> {
    let arr = v.get(key)?.as_array()?;
    if arr.len() != 10 {
        return None;
    }
    let mut widths = [0.0; 10];
    for (slot, item) in widths.iter_mut().zip(arr) {
        let n = item.as_f64()?;
        if !n.is_finite() {
            return None;
        }
        *slot = n.clamp(MIN_COLUMN_DIP as f64, MAX_COLUMN_DIP as f64) as f32;
    }
    Some(widths)
}

fn get_rgb(v: &Value, key: &str) -> Option<[u8; 3]> {
    let arr = v.get(key)?.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut rgb = [0; 3];
    for (slot, item) in rgb.iter_mut().zip(arr) {
        *slot = u8::try_from(item.as_u64()?).ok()?;
    }
    Some(rgb)
}

fn get_pair_f32(v: &Value, key: &str) -> Option<[f32; 2]> {
    let arr = v.get(key)?.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let a = arr[0].as_f64()?;
    let b = arr[1].as_f64()?;
    if a.is_finite() && b.is_finite() {
        Some([a as f32, b as f32])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_appearance_prefs_roundtrip_and_legacy_defaults() {
        let legacy = UserPrefs::from_json_value(&json!({"version": 1}));
        assert!(legacy.record_recent);
        assert!(legacy.show_recent_sidebar);
        assert!(!legacy.show_inspector);
        assert!(!legacy.follow_system_accent);
        assert_eq!(legacy.column_widths, None);
        assert_eq!(legacy.accent_override, None);
        assert_eq!(legacy.surface_override, None);
        let prefs = UserPrefs {
            record_recent: false,
            show_recent_sidebar: false,
            show_inspector: true,
            column_widths: Some([120.0; 10]),
            accent_override: Some([12, 34, 56]),
            surface_override: Some([210, 219, 212]),
            follow_system_accent: true,
            ..Default::default()
        };
        assert_eq!(
            UserPrefs::from_json_str(&prefs.to_json_string()).unwrap(),
            prefs
        );
    }

    #[test]
    fn malformed_widths_and_colors_are_rejected_or_clamped() {
        let prefs = UserPrefs::from_json_value(&json!({
            "column_widths": [-1, 80000, 80, 90, 100, 110, 120, 130, 140, 150],
            "accent_override": [300, 0, 0],
            "surface_override": [1.5, 2, 3]
        }));
        let widths = prefs.column_widths.unwrap();
        assert_eq!(widths[0], MIN_COLUMN_DIP);
        assert_eq!(widths[1], MAX_COLUMN_DIP);
        assert_eq!(prefs.accent_override, None);
        assert_eq!(prefs.surface_override, None);
        assert_eq!(
            UserPrefs::from_json_value(&json!({"column_widths": [100, 100]})).column_widths,
            None
        );
        let invalid = UserPrefs {
            column_widths: Some([f32::NAN; 10]),
            ..Default::default()
        };
        assert!(invalid.to_json_value()["column_widths"].is_null());
    }

    #[test]
    fn disabling_recent_archive_recording_preserves_but_never_adds_history() {
        let mut prefs = UserPrefs::default();
        prefs.push_recent_archive("old.zip");
        prefs.push_recent_dest("old-destination");
        prefs.record_recent = false;
        prefs.push_recent_archive("new.zip");
        prefs.push_recent_dest("new-destination");
        assert_eq!(prefs.recent_archives, ["old.zip"]);
        assert_eq!(prefs.recent_dests, ["new-destination", "old-destination"]);
    }

    #[test]
    fn prefs_roundtrip_and_atomic_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");

        let mut prefs = UserPrefs {
            color_mode: ColorMode::Dark,
            density: ListDensity::Compact,
            reduced_motion: true,
            font_scale: 1.15,
            telemetry_enabled: true,
            telemetry_interval_ms: 250,
            window_pos: Some([120.0, 80.0]),
            window_size: Some([1280.0, 760.0]),
            ..Default::default()
        };
        prefs.columns.crc = true;
        prefs.push_recent_archive("C:\\data\\a.zip");
        prefs.push_recent_dest("C:\\out");
        prefs.pack_presets.push(CustomPackPreset {
            name: "Fast Backup".to_owned(),
            format_code: "7z".to_owned(),
            preset_code: "fast".to_owned(),
            level_override: Some(3),
            threads: 8,
            solid: true,
            exclude_patterns: vec!["*.tmp".to_owned(), "node_modules".to_owned()],
            name_encoding: "utf8".to_owned(),
        });
        prefs.extract_presets.push(CustomExtractPreset {
            name: "Direct Extract".to_owned(),
            mode_code: "direct_here".to_owned(),
            dest_template: "".to_owned(),
            open_after: true,
            delete_source_after: false,
            conflict_policy: "keep_both".to_owned(),
        });

        prefs.save_to(&path).unwrap();
        let loaded = UserPrefs::load_from(&path);
        assert_eq!(loaded, prefs);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.to_ascii_lowercase().contains("password"));
    }

    #[test]
    fn corrupt_and_missing_prefs_fallback_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does_not_exist.json");
        assert_eq!(UserPrefs::load_from(&missing), UserPrefs::default());

        let corrupt = dir.path().join("corrupt.json");
        fs::write(&corrupt, "{ not valid json !!!").unwrap();
        assert_eq!(UserPrefs::load_from(&corrupt), UserPrefs::default());
    }

    #[test]
    fn export_import_strips_secret_fields() {
        let dir = tempfile::tempdir().unwrap();
        let import_path = dir.path().join("import.json");
        let injected = r#"{
            "color_mode": "high_contrast",
            "password": "should-be-dropped",
            "pack_presets": [{
                "name": "Safe",
                "format_code": "zip",
                "password": "leak-attempt",
                "secret_token": "abc"
            }]
        }"#;
        fs::write(&import_path, injected).unwrap();

        let prefs = UserPrefs::import_json(&import_path).unwrap();
        assert_eq!(prefs.color_mode, ColorMode::HighContrast);
        assert_eq!(prefs.pack_presets.len(), 1);
        assert_eq!(prefs.pack_presets[0].name, "Safe");

        let export_path = dir.path().join("export.json");
        prefs.export_json(&export_path).unwrap();
        let exported = fs::read_to_string(&export_path).unwrap();
        assert!(!exported.contains("password"));
        assert!(!exported.contains("leak-attempt"));
        assert!(!exported.contains("secret_token"));
    }
}
