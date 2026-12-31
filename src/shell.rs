//! Per-user HKCU static Explorer context menu registration and owner-only Named Pipe IPC.
use crate::{Archive, RunOptions, Status, TaskControl, ZipNameEncoding, pack_controlled};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_FIRST_PIPE_INSTANCE,
        FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
            PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
        },
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
            RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
        },
    },
};

mod file_icons;

const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const MAX_IPC_BYTES: usize = 64 * 1024;
const DEFAULT_HKCU_ROOT: &str = r"Software\Classes";
const DEFAULT_EXTS: &[&str] = &["zip", "7z", "tar", "gz", "tgz", "rar", "iso", "pze"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellCommand {
    Open,
    SmartExtract,
    Test,
    CompressZip,
    Compress7z,
}

impl ShellCommand {
    pub const ALL: [ShellCommand; 5] = [
        Self::Open,
        Self::SmartExtract,
        Self::Test,
        Self::CompressZip,
        Self::Compress7z,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::SmartExtract => "extract",
            Self::Test => "test",
            Self::CompressZip => "compress-zip",
            Self::Compress7z => "compress-7z",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "用 Pressa 打开",
            Self::SmartExtract => "智能解压到此处",
            Self::Test => "测试归档完整性",
            Self::CompressZip => "压缩为 ZIP",
            Self::Compress7z => "压缩为 7Z",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }

    pub fn is_archive_action(self) -> bool {
        matches!(self, Self::Open | Self::SmartExtract | Self::Test)
    }

    pub fn is_pack_action(self) -> bool {
        matches!(self, Self::CompressZip | Self::Compress7z)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellConfig {
    pub cascaded: bool,
    pub commands: Vec<ShellCommand>,
    pub extensions: Vec<String>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            cascaded: true,
            commands: ShellCommand::ALL.to_vec(),
            extensions: DEFAULT_EXTS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

impl ShellConfig {
    pub fn validate(&self) -> Result<()> {
        policy!(!self.commands.is_empty(), "请至少启用一个右键菜单命令");
        let mut seen_cmds = HashSet::new();
        for cmd in &self.commands {
            policy!(seen_cmds.insert(cmd.id()), "右键菜单命令重复");
        }
        policy!(!self.extensions.is_empty(), "请至少指定一个扩展名");
        let mut seen_exts = HashSet::new();
        for ext in &self.extensions {
            let e = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            policy!(
                !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()),
                "无效的扩展名: {ext}"
            );
            policy!(seen_exts.insert(e), "扩展名重复: {ext}");
        }
        Ok(())
    }

    fn config_path() -> Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA").context("缺少 LOCALAPPDATA 环境变量")?;
        Ok(PathBuf::from(base)
            .join("PineZip")
            .join("shell-config.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read(&path)?;
        let v: Value = serde_json::from_slice(&raw)?;
        let cascaded = v["cascaded"].as_bool().unwrap_or(true);
        let commands = v["commands"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().and_then(ShellCommand::from_id))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| ShellCommand::ALL.to_vec());
        let extensions = v["extensions"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| DEFAULT_EXTS.iter().map(|s| (*s).to_owned()).collect());
        let cfg = Self {
            cascaded,
            commands,
            extensions,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        self.validate()?;
        let path = Self::config_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = json!({
            "cascaded": self.cascaded,
            "commands": self.commands.iter().map(|c| c.id()).collect::<Vec<_>>(),
            "extensions": self.extensions,
        });
        let bytes = serde_json::to_vec_pretty(&data)?;
        policy!(bytes.len() <= 65536, "菜单配置超过 64 KiB");
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("缺少配置目录")?)?;
        std::io::Write::write_all(tmp.as_file_mut(), &bytes)?;
        tmp.persist(path)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ShellStatus {
    pub installed: bool,
    pub config: ShellConfig,
    pub registered_keys: usize,
}

fn manifest_path() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("缺少 LOCALAPPDATA 环境变量")?;
    Ok(PathBuf::from(base)
        .join("PineZip")
        .join("shell-manifest.json"))
}

fn wide_str(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0]).collect()
}

fn reg_set_sz(key: HKEY, name: Option<&str>, value: &str) -> Result<()> {
    let wname = name.map(wide_str);
    let wval = wide_str(value);
    let name_ptr = wname.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
    let byte_len = (wval.len() * 2) as u32;
    // SAFETY: pointers are NUL-terminated and live for the duration of the call.
    let rc = unsafe {
        RegSetValueExW(
            key,
            name_ptr,
            0,
            REG_SZ,
            wval.as_ptr() as *const u8,
            byte_len,
        )
    };
    ensure!(rc == 0, "写入注册表值失败 (code={rc})");
    Ok(())
}

fn reg_create(root: HKEY, subkey: &str) -> Result<HKEY> {
    let wsub = wide_str(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: wsub is NUL-terminated and hkey is valid output storage.
    let rc = unsafe {
        RegCreateKeyExW(
            root,
            wsub.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    ensure!(rc == 0, "创建注册表键失败 {subkey} (code={rc})");
    Ok(hkey)
}

fn reg_exists(subkey: &str) -> bool {
    let wsub = wide_str(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: wsub is NUL-terminated.
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wsub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc == 0 {
        unsafe { RegCloseKey(hkey) };
        true
    } else {
        false
    }
}

fn reg_delete_value(subkey: &str, name: &str) -> Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegDeleteValueW(key: HKEY, value_name: *const u16) -> u32;
    }
    let wsub = wide_str(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: wsub is NUL-terminated.
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wsub.as_ptr(), 0, KEY_WRITE, &mut hkey) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    ensure!(rc == 0, "打开注册表键失败 {subkey} (code={rc})");
    let wname = wide_str(name);
    // SAFETY: hkey is open with KEY_WRITE and wname is NUL-terminated.
    let del_rc = unsafe { RegDeleteValueW(hkey, wname.as_ptr()) };
    unsafe { RegCloseKey(hkey) };
    if del_rc == 0 || del_rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        anyhow::bail!("删除注册表值失败 {subkey}\\{name} (code={del_rc})")
    }
}

fn notify_shell_assoc_changed() {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHChangeNotify(event_id: i32, flags: u32, item1: *const (), item2: *const ());
    }
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    // SAFETY: SHCNE_ASSOCCHANGED takes no item pointers.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null());
    }
}

fn reg_delete_tree(subkey: &str) -> Result<()> {
    let wsub = wide_str(subkey);
    // SAFETY: wsub is NUL-terminated.
    let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wsub.as_ptr()) };
    if rc == 0 || rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        anyhow::bail!("删除注册表键失败 {subkey} (code={rc})")
    }
}

fn write_command_key(
    base_key: &str,
    exe_str: &str,
    cmd: ShellCommand,
    with_icon: bool,
) -> Result<()> {
    let hkey = reg_create(HKEY_CURRENT_USER, base_key)?;
    let res: Result<()> = (|| {
        reg_set_sz(hkey, None, cmd.label())?;
        reg_set_sz(hkey, Some("MultiSelectModel"), "Player")?;
        if with_icon {
            reg_set_sz(hkey, Some("Icon"), &format!("{exe_str},0"))?;
        }
        Ok(())
    })();
    unsafe { RegCloseKey(hkey) };
    res?;

    let cmd_key = format!(r"{base_key}\command");
    let hcmd = reg_create(HKEY_CURRENT_USER, &cmd_key)?;
    let verb = format!("\"{exe_str}\" --shell {} \"%1\"", cmd.id());
    let res = reg_set_sz(hcmd, None, &verb);
    unsafe { RegCloseKey(hcmd) };
    res
}

fn flat_menu_key(parent: &str, index: usize, command: ShellCommand) -> String {
    format!(r"{parent}\PineZip.{index:02}_{}", command.id())
}

fn lock_manifest(path: &Path) -> Result<fs::File> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(lock)
        .context("无法锁定右键菜单清单")
}

fn registry_suffix<'a>(key: &'a str, root: &str) -> Option<&'a str> {
    let suffix = key.strip_prefix(root)?.strip_prefix('\\')?;
    (!suffix.contains('\0')).then_some(suffix)
}

fn manifest_extension(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn manifest_menu(name: &str) -> bool {
    name == "PineZip"
        || name
            .strip_prefix("PineZip.")
            .and_then(|name| name.split_once('_'))
            .is_some_and(|(index, command)| {
                index.len() == 2
                    && index.bytes().all(|b| b.is_ascii_digit())
                    && ShellCommand::from_id(command).is_some()
            })
}

fn manifest_class_key(key: &str, root: &str) -> bool {
    let Some(key) = registry_suffix(key, root) else {
        return false;
    };
    match key.split('\\').collect::<Vec<_>>().as_slice() {
        ["Applications", "pinezip.exe"] => true,
        [prog_id] => prog_id
            .strip_prefix("PineZip.")
            .is_some_and(manifest_extension),
        ["Directory" | "*", "shell", menu] => manifest_menu(menu),
        ["SystemFileAssociations", extension, "shell", menu] => {
            extension.strip_prefix('.').is_some_and(manifest_extension) && manifest_menu(menu)
        }
        _ => false,
    }
}

fn manifest_shared_value(key: &str, name: &str, classes: &str, software: Option<&str>) -> bool {
    if software.and_then(|root| registry_suffix(key, root)) == Some("RegisteredApplications") {
        return name == "PineZip";
    }
    registry_suffix(key, classes)
        .and_then(|key| key.strip_suffix(r"\OpenWithProgids"))
        .and_then(|ext| ext.strip_prefix('.'))
        .is_some_and(|ext| manifest_extension(ext) && name.strip_prefix("PineZip.") == Some(ext))
}

pub fn install_at(
    config: &ShellConfig,
    exe: &Path,
    hkcu_root: &str,
    manifest_file: &Path,
) -> Result<usize> {
    install_with_roots(config, exe, hkcu_root, None, manifest_file)
}

pub fn install_with_roots(
    config: &ShellConfig,
    exe: &Path,
    classes_root: &str,
    software_root: Option<&str>,
    manifest_file: &Path,
) -> Result<usize> {
    config.validate()?;
    let exe_abs = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let exe_str = exe_abs
        .to_str()
        .context("可执行文件路径包含非 UTF-8 字符")?;
    let exe_str = exe_str.strip_prefix(r"\\?\").unwrap_or(exe_str);
    let extensions: Vec<_> = config
        .extensions
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .collect();

    let archive_cmds: Vec<ShellCommand> = config
        .commands
        .iter()
        .copied()
        .filter(|c| c.is_archive_action())
        .collect();
    let pack_cmds: Vec<ShellCommand> = config
        .commands
        .iter()
        .copied()
        .filter(|c| c.is_pack_action())
        .collect();

    let mut targets: Vec<(String, Vec<ShellCommand>)> = Vec::new();
    if !archive_cmds.is_empty() {
        for ext in &extensions {
            targets.push((
                format!(r"{classes_root}\SystemFileAssociations\.{ext}\shell"),
                archive_cmds.clone(),
            ));
        }
    }
    if !pack_cmds.is_empty() {
        targets.push((
            format!(r"{classes_root}\Directory\shell"),
            pack_cmds.clone(),
        ));
        targets.push((format!(r"{classes_root}\*\shell"), pack_cmds));
    }

    let app_key = format!(r"{classes_root}\Applications\pinezip.exe");
    let mut top_keys = vec![app_key];
    for (parent, commands) in &targets {
        if config.cascaded {
            top_keys.push(format!(r"{parent}\PineZip"));
        } else {
            top_keys.extend(
                commands
                    .iter()
                    .enumerate()
                    .map(|(index, &command)| flat_menu_key(parent, index, command)),
            );
        }
    }
    let mut values = Vec::new();
    for ext in &extensions {
        let prog_id = format!("PineZip.{ext}");
        top_keys.push(format!(r"{classes_root}\{prog_id}"));
        values.push(
            json!({"key": format!(r"{classes_root}\.{ext}\OpenWithProgids"), "name": prog_id}),
        );
    }
    let mut extra_keys = Vec::new();
    if let Some(root) = software_root {
        extra_keys.push(format!(r"{root}\PineZip\Capabilities"));
        values.push(json!({"key": format!(r"{root}\RegisteredApplications"), "name": "PineZip"}));
    }

    let _lock = lock_manifest(manifest_file)?;
    let dir = manifest_file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    let manifest = json!({
        "hkcu_root": classes_root,
        "software_root": software_root,
        "keys": top_keys,
        "extra_keys": extra_keys,
        "values": values,
    });
    serde_json::to_writer_pretty(staged.as_file_mut(), &manifest)?;
    staged.as_file().sync_all()?;
    if let Some(old) = read_manifest(manifest_file)? {
        clear_registration(classes_root, software_root, &old)?;
    }
    // Publish the cleanup record before making registry changes, also for abrupt process exits.
    staged
        .persist(manifest_file)
        .context("无法提交右键菜单清单")?;
    if let Err(error) = register_menu(
        config.cascaded,
        targets,
        &extensions,
        classes_root,
        software_root,
        exe_str,
    ) {
        if let Err(cleanup) = clear_registration(classes_root, software_root, &manifest)
            .and_then(|()| fs::remove_file(manifest_file).map_err(Into::into))
        {
            anyhow::bail!("注册右键菜单失败: {error:#}。清理待重试: {cleanup:#}");
        }
        return Err(error);
    }
    Ok(top_keys.len())
}

fn register_menu(
    cascaded: bool,
    targets: Vec<(String, Vec<ShellCommand>)>,
    extensions: &[String],
    classes_root: &str,
    software_root: Option<&str>,
    exe_str: &str,
) -> Result<()> {
    let icon_val = format!("{exe_str},0");
    let open_cmd = format!("\"{exe_str}\" \"%1\"");

    for (parent_key, cmds) in targets {
        if cascaded {
            let menu_key = format!(r"{parent_key}\PineZip");
            let hmenu = reg_create(HKEY_CURRENT_USER, &menu_key)?;
            let res: Result<()> = (|| {
                reg_set_sz(hmenu, Some("MUIVerb"), "Pressa")?;
                reg_set_sz(hmenu, Some("Icon"), &icon_val)?;
                reg_set_sz(hmenu, Some("SubCommands"), "")?;
                Ok(())
            })();
            unsafe { RegCloseKey(hmenu) };
            res?;

            for (idx, cmd) in cmds.into_iter().enumerate() {
                let sub = format!(r"{menu_key}\shell\{idx:02}_{}", cmd.id());
                write_command_key(&sub, exe_str, cmd, false)?;
            }
        } else {
            for (idx, cmd) in cmds.into_iter().enumerate() {
                let flat_key = flat_menu_key(&parent_key, idx, cmd);
                write_command_key(&flat_key, exe_str, cmd, true)?;
            }
        }
    }

    // Register Applications\pinezip.exe for Windows "Open with..." dialog.
    let app_key = format!(r"{classes_root}\Applications\pinezip.exe");
    let happ = reg_create(HKEY_CURRENT_USER, &app_key)?;
    let res = reg_set_sz(happ, Some("FriendlyAppName"), "Pressa");
    unsafe { RegCloseKey(happ) };
    res?;

    let app_icon_key = format!(r"{app_key}\DefaultIcon");
    let hicon = reg_create(HKEY_CURRENT_USER, &app_icon_key)?;
    let res = reg_set_sz(hicon, None, &icon_val);
    unsafe { RegCloseKey(hicon) };
    res?;

    let app_cmd_key = format!(r"{app_key}\shell\open\command");
    let hcmd = reg_create(HKEY_CURRENT_USER, &app_cmd_key)?;
    let res = reg_set_sz(hcmd, None, &open_cmd);
    unsafe { RegCloseKey(hcmd) };
    res?;

    let supported_key = format!(r"{app_key}\SupportedTypes");
    let hsup = reg_create(HKEY_CURRENT_USER, &supported_key)?;
    let res: Result<()> = (|| {
        for ext in extensions {
            reg_set_sz(hsup, Some(&format!(".{ext}")), "")?;
        }
        Ok(())
    })();
    unsafe { RegCloseKey(hsup) };
    res?;

    // Register per-extension ProgIDs and OpenWithProgids values without stealing defaults.
    for e in extensions {
        let prog_id = format!("PineZip.{e}");
        let pid_key = format!(r"{classes_root}\{prog_id}");
        let hpid = reg_create(HKEY_CURRENT_USER, &pid_key)?;
        let res = reg_set_sz(
            hpid,
            None,
            &format!("Pressa {} 归档", e.to_ascii_uppercase()),
        );
        unsafe { RegCloseKey(hpid) };
        res?;

        let pid_icon = reg_create(HKEY_CURRENT_USER, &format!(r"{pid_key}\DefaultIcon"))?;
        let res = reg_set_sz(pid_icon, None, &icon_val);
        unsafe { RegCloseKey(pid_icon) };
        res?;

        let pid_cmd = reg_create(HKEY_CURRENT_USER, &format!(r"{pid_key}\shell\open\command"))?;
        let res = reg_set_sz(pid_cmd, None, &open_cmd);
        unsafe { RegCloseKey(pid_cmd) };
        res?;

        let owp_key = format!(r"{classes_root}\.{e}\OpenWithProgids");
        let howp = reg_create(HKEY_CURRENT_USER, &owp_key)?;
        let res = reg_set_sz(howp, Some(&prog_id), "");
        unsafe { RegCloseKey(howp) };
        res?;
    }

    // Register Capabilities and RegisteredApplications so PineZip appears in Settings -> Default apps.
    if let Some(sw) = software_root {
        let caps_key = format!(r"{sw}\PineZip\Capabilities");
        let hcaps = reg_create(HKEY_CURRENT_USER, &caps_key)?;
        let res: Result<()> = (|| {
            reg_set_sz(hcaps, Some("ApplicationName"), "Pressa")?;
            reg_set_sz(hcaps, Some("ApplicationDescription"), "Pressa 归档管理器")?;
            Ok(())
        })();
        unsafe { RegCloseKey(hcaps) };
        res?;

        let assoc_key = format!(r"{caps_key}\FileAssociations");
        let hassoc = reg_create(HKEY_CURRENT_USER, &assoc_key)?;
        let res: Result<()> = (|| {
            for e in extensions {
                reg_set_sz(hassoc, Some(&format!(".{e}")), &format!("PineZip.{e}"))?;
            }
            Ok(())
        })();
        unsafe { RegCloseKey(hassoc) };
        res?;

        let reg_apps_key = format!(r"{sw}\RegisteredApplications");
        let hreg = reg_create(HKEY_CURRENT_USER, &reg_apps_key)?;
        let res = reg_set_sz(hreg, Some("PineZip"), &caps_key);
        unsafe { RegCloseKey(hreg) };
        res?;
    }
    Ok(())
}

pub fn uninstall_at(hkcu_root: &str, manifest_file: &Path) -> Result<()> {
    uninstall_with_roots(hkcu_root, None, manifest_file)
}

pub fn uninstall_with_roots(
    classes_root: &str,
    software_root: Option<&str>,
    manifest_file: &Path,
) -> Result<()> {
    let _lock = lock_manifest(manifest_file)?;
    if let Some(manifest) = read_manifest(manifest_file)? {
        clear_registration(classes_root, software_root, &manifest)?;
        fs::remove_file(manifest_file)?;
    }
    Ok(())
}

fn read_manifest(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .context("右键菜单清单损坏"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法读取右键菜单清单"),
    }
}

fn clear_registration(
    classes_root: &str,
    software_root: Option<&str>,
    record: &Value,
) -> Result<()> {
    ensure!(
        record["hkcu_root"].as_str() == Some(classes_root)
            && record.get("software_root") == Some(&json!(software_root)),
        "右键菜单清单与注册表范围不匹配"
    );
    let keys = record["keys"].as_array().context("缺少右键菜单键")?;
    let extra = record["extra_keys"]
        .as_array()
        .context("缺少右键菜单应用键")?;
    let values = record["values"]
        .as_array()
        .context("缺少右键菜单共享键值")?;
    ensure!(
        keys.iter().all(|key| key
            .as_str()
            .is_some_and(|key| manifest_class_key(key, classes_root)))
            && extra.iter().all(|key| {
                software_root
                    .and_then(|root| key.as_str().and_then(|key| registry_suffix(key, root)))
                    == Some(r"PineZip\Capabilities")
            })
            && values.iter().all(|item| {
                item["key"]
                    .as_str()
                    .zip(item["name"].as_str())
                    .is_some_and(|(key, name)| {
                        manifest_shared_value(key, name, classes_root, software_root)
                    })
            }),
        "右键菜单清单包含非本应用的登记项"
    );

    let mut errors = Vec::new();
    for item in values {
        if let Err(error) = reg_delete_value(
            item["key"].as_str().unwrap(),
            item["name"].as_str().unwrap(),
        ) {
            errors.push(error.to_string());
        }
    }
    for key in extra.iter().chain(keys) {
        if let Err(error) = reg_delete_tree(key.as_str().unwrap()) {
            errors.push(error.to_string());
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(())
}

pub fn status_at(hkcu_root: &str, manifest_file: &Path, config: ShellConfig) -> ShellStatus {
    let mut registered_keys = 0usize;
    if let Ok(raw) = fs::read(manifest_file)
        && let Ok(v) = serde_json::from_slice::<Value>(&raw)
        && let Some(arr) = v["keys"].as_array()
    {
        for item in arr {
            if let Some(s) = item.as_str()
                && manifest_class_key(s, hkcu_root)
                && reg_exists(s)
            {
                registered_keys += 1;
            }
        }
    }
    ShellStatus {
        installed: registered_keys > 0,
        config,
        registered_keys,
    }
}

pub fn status() -> ShellStatus {
    let config = ShellConfig::load().unwrap_or_default();
    match manifest_path() {
        Ok(m) => status_at(DEFAULT_HKCU_ROOT, &m, config),
        Err(_) => ShellStatus {
            installed: false,
            config,
            registered_keys: 0,
        },
    }
}

pub fn install(config: &ShellConfig, exe: &Path) -> Result<usize> {
    let manifest = manifest_path()?;
    let count = install_with_roots(config, exe, DEFAULT_HKCU_ROOT, Some("Software"), &manifest)?;
    let _ = config.save();
    notify_shell_assoc_changed();
    Ok(count)
}

/// Registers the Smooth build as a candidate for archive file types for this user.
pub fn register_smooth_associations() -> Result<()> {
    let exe = std::env::current_exe().context("无法获取 Pressa 当前路径")?;
    let local = std::env::var_os("LOCALAPPDATA").context("缺少 LOCALAPPDATA 环境变量")?;
    let icons = PathBuf::from(local).join("PineZip").join("FileIcons");
    register_smooth_associations_at(&exe, &icons, DEFAULT_HKCU_ROOT, "Software")?;
    notify_shell_assoc_changed();
    Ok(())
}

fn register_smooth_associations_at(
    exe: &Path,
    icons: &Path,
    classes_root: &str,
    software_root: &str,
) -> Result<()> {
    use std::io::Write;

    // Stable registry identity remains compatible with existing installations.
    const REGISTERED_APP: &str = "PineZip Smooth";

    let exe = exe.to_str().context("Pressa 路径包含无效字符")?;
    let icons_root = icons.to_str().context("文件图标路径包含无效字符")?;
    let open = format!(r#""{exe}" --advanced "%1""#);
    let app_icon = format!(r#""{exe}",0"#);
    let capabilities = format!(r"{software_root}\PineZipSmooth\Capabilities");
    let associations = format!(r"{capabilities}\FileAssociations");

    // Finish publishing the icon files before any ProgID can reference them.
    fs::create_dir_all(icons).context("无法创建 Pressa 文件图标目录")?;
    for &(ext, bytes) in file_icons::FILE_ICONS {
        let path = icons.join(format!("{ext}.ico"));
        if !fs::read(&path).is_ok_and(|existing| existing.as_slice() == bytes) {
            let mut staged = tempfile::NamedTempFile::new_in(icons)?;
            staged.write_all(bytes)?;
            staged
                .persist(&path)
                .with_context(|| format!("无法写入 .{ext} 文件图标"))?;
        }
    }

    let write = |key: &str, name: Option<&str>, value: &str| -> Result<()> {
        let handle = reg_create(HKEY_CURRENT_USER, key)?;
        let result = reg_set_sz(handle, name, value);
        // SAFETY: reg_create returned an open registry handle owned by this call.
        unsafe { RegCloseKey(handle) };
        result.with_context(|| format!("无法写入关联注册表键 {key}"))
    };

    write(&capabilities, Some("ApplicationName"), "Pressa")?;
    write(
        &capabilities,
        Some("ApplicationDescription"),
        "Pressa 归档管理器",
    )?;
    write(&capabilities, Some("ApplicationIcon"), &app_icon)?;

    for &(ext, _) in file_icons::FILE_ICONS {
        let prog_id = format!("PineZip.Smooth.{ext}");
        let key = format!(r"{classes_root}\{prog_id}");
        let icon = format!(r#""{icons_root}\{ext}.ico",0"#);
        write(&key, None, &format!("{} 归档", ext.to_ascii_uppercase()))?;
        write(&format!(r"{key}\DefaultIcon"), None, &icon)?;
        write(&format!(r"{key}\shell\open\command"), None, &open)?;
        let open_with = format!(r"{classes_root}\.{ext}\OpenWithProgids");
        write(&open_with, Some(&prog_id), "")?;
        write(&associations, Some(&format!(".{ext}")), &prog_id)?;
    }

    write(
        &format!(r"{software_root}\RegisteredApplications"),
        Some(REGISTERED_APP),
        &capabilities,
    )
}

#[cfg(test)]
mod association_tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};

    fn read_string(key: &str, name: Option<&str>) -> String {
        let key = wide_str(key);
        let name = name.map(wide_str);
        let mut data = [0u16; 512];
        let mut len = size_of_val(&data) as u32;
        // SAFETY: paths are null-terminated, and data and len are writable buffers.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!(status, 0);
        String::from_utf16(&data[..len as usize / 2 - 1]).unwrap()
    }

    #[test]
    fn smooth_associations_bind_supported_suffixes_to_their_published_icons() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("PineZip Smooth.exe");
        let icons = dir.path().join("测试,图标");
        let software = format!(
            r"Software\PineZipTest_{}_{}",
            std::process::id(),
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let classes = format!(r"{software}\Classes");
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = reg_delete_tree(&self.0);
            }
        }
        let _cleanup = Cleanup(software.clone());
        let supported: HashSet<_> = crate::FORMATS
            .iter()
            .flat_map(|format| format.suffixes.iter().copied())
            .filter(|suffix| *suffix != "exe" && !suffix.contains('.'))
            .chain(["pze"])
            .collect();
        let actual: HashSet<_> = file_icons::FILE_ICONS.iter().map(|&(ext, _)| ext).collect();
        assert_eq!(actual, supported);
        assert_eq!(actual.len(), file_icons::FILE_ICONS.len());

        register_smooth_associations_at(&exe, &icons, &classes, &software)?;
        fs::write(icons.join("zip.ico"), b"old icon")?;
        register_smooth_associations_at(&exe, &icons, &classes, &software)?;

        let capabilities = format!(r"{software}\PineZipSmooth\Capabilities");
        assert_eq!(
            read_string(
                &format!(r"{software}\RegisteredApplications"),
                Some("PineZip Smooth")
            ),
            capabilities,
        );
        assert_eq!(read_string(&capabilities, Some("ApplicationName")), "Pressa");
        for &(ext, bytes) in file_icons::FILE_ICONS {
            assert_eq!(&bytes[..6], &[0, 0, 1, 0, 7, 0]);
            let prog_id = format!("PineZip.Smooth.{ext}");
            let key = format!(r"{classes}\{prog_id}");
            let icon_file = icons.join(format!("{ext}.ico"));
            assert_eq!(fs::read(&icon_file)?, bytes);
            assert_eq!(
                read_string(&format!(r"{key}\DefaultIcon"), None),
                format!(r#""{}",0"#, icon_file.display())
            );
            assert_eq!(
                read_string(&format!(r"{key}\shell\open\command"), None),
                format!(r#""{}" --advanced "%1""#, exe.display())
            );
            assert_eq!(
                read_string(
                    &format!(r"{capabilities}\FileAssociations"),
                    Some(&format!(".{ext}"))
                ),
                prog_id
            );
            assert_eq!(
                read_string(
                    &format!(r"{classes}\.{ext}\OpenWithProgids"),
                    Some(&prog_id)
                ),
                ""
            );
        }
        assert!(!reg_exists(&format!(r"{classes}\.exe")));
        assert!(!reg_exists(&format!(r"{classes}\.zip\UserChoice")));
        Ok(())
    }
}

pub fn uninstall() -> Result<()> {
    let manifest = manifest_path()?;
    uninstall_with_roots(DEFAULT_HKCU_ROOT, Some("Software"), &manifest)?;
    notify_shell_assoc_changed();
    Ok(())
}

#[derive(Debug, Clone)]
pub enum ShellBatch {
    Forwarded,
    Ready {
        action: ShellCommand,
        paths: Vec<PathBuf>,
        skipped: Vec<(PathBuf, String)>,
    },
}

fn current_user_sid() -> Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that does not need closing.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        anyhow::bail!("OpenProcessToken failed: {}", unsafe { GetLastError() });
    }
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        )
    };
    unsafe { CloseHandle(token) };
    ensure!(ok != 0, "GetTokenInformation(TokenUser) failed");
    let tu = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_ptr: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(tu.User.Sid, &mut sid_ptr) } == 0 {
        anyhow::bail!("ConvertSidToStringSidW failed");
    }
    let mut len = 0usize;
    unsafe {
        while *sid_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_ptr, len);
        let sid = String::from_utf16_lossy(slice);
        LocalFree(sid_ptr as _);
        Ok(sid)
    }
}

fn pipe_name_for(scope: &str) -> Result<String> {
    let sid = current_user_sid()?;
    let hash = crate::digest_hex(Sha256::digest(sid.as_bytes()));
    let safe_scope: String = scope
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    let suffix = if safe_scope.is_empty() {
        "default"
    } else {
        &safe_scope
    };
    Ok(format!(
        r"\\.\pipe\PineZip.Shell.{}.{}",
        &hash[..16],
        suffix
    ))
}

fn make_owner_sd(sid: &str) -> Result<PSECURITY_DESCRIPTOR> {
    let sddl = wide_str(&format!("D:(A;;GA;;;{sid})"));
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        anyhow::bail!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
            unsafe { GetLastError() }
        );
    }
    Ok(sd)
}

pub fn validate_path(path: &Path) -> Result<PathBuf> {
    let raw = path.to_str().context("路径包含无效 UTF-8")?;
    ensure!(
        !raw.is_empty() && !raw.chars().any(|c| c.is_control() || c == '\0'),
        "路径为空或包含控制字符"
    );
    ensure!(path.is_absolute(), "仅接受绝对路径");
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("路径不可用或离线: {}", path.display()))?;
    {
        use std::os::windows::fs::MetadataExt;
        policy!(
            meta.file_attributes() & 0x400 == 0,
            "拒绝重解析点或符号链接: {}",
            path.display()
        );
    }
    policy!(meta.is_file() || meta.is_dir(), "仅支持普通文件和目录");
    let canon = path
        .canonicalize()
        .with_context(|| format!("无法解析路径: {}", path.display()))?;
    Ok(canon)
}

pub fn selected_batch(
    action: ShellCommand,
    selected: impl IntoIterator<Item = PathBuf>,
) -> ShellBatch {
    let (mut seen, mut paths, mut skipped) = (HashSet::new(), Vec::new(), Vec::new());
    for path in selected {
        push_unique(path, &mut seen, &mut paths, &mut skipped);
    }
    ShellBatch::Ready {
        action,
        paths,
        skipped,
    }
}

fn push_unique(
    path: PathBuf,
    seen: &mut HashSet<String>,
    paths: &mut Vec<PathBuf>,
    skipped: &mut Vec<(PathBuf, String)>,
) {
    match validate_path(&path) {
        Ok(canon) => {
            let key = canon.to_string_lossy().to_lowercase();
            if seen.insert(key) {
                paths.push(canon);
            }
        }
        Err(e) => {
            skipped.push((path, format!("{e:#}")));
        }
    }
}

fn send_to_existing(pipe_name: &str, action: ShellCommand, path: &Path) -> Result<()> {
    let wname = wide_str(pipe_name);
    let bytes = serde_json::to_vec(&json!({
        "action": action.id(),
        "path": path.to_str().context("invalid Unicode path")?,
    }))?;
    ensure!(bytes.len() <= MAX_IPC_BYTES, "shell message too large");
    // WaitNamedPipe does not reserve an instance. Another waiting process
    // can win CreateFile, in which case retry only before sending any bytes.
    let until = Instant::now() + Duration::from_millis(500);
    let handle = loop {
        let handle = unsafe {
            CreateFileW(
                wname.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break handle;
        }
        let err = unsafe { GetLastError() };
        ensure!(
            err == ERROR_PIPE_BUSY && Instant::now() < until,
            "pipe unavailable: {err}"
        );
        unsafe { WaitNamedPipeW(wname.as_ptr(), 20) };
    };
    let mut written = 0;
    let mut ack = [0u8; 3];
    let mut read = 0;
    let accepted = unsafe {
        WriteFile(
            handle,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
            && written as usize == bytes.len()
            && ReadFile(
                handle,
                ack.as_mut_ptr(),
                ack.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            ) != 0
            && read == 3
            && &ack == b"ok\n"
    };
    unsafe { CloseHandle(handle) };
    ensure!(accepted, "shell request not acknowledged");
    Ok(())
}

// Every pending operation must finish before its stack OVERLAPPED or buffer goes away.
fn pipe_io(
    pipe: HANDLE,
    event: HANDLE,
    until: Instant,
    start: impl FnOnce(*mut OVERLAPPED) -> bool,
) -> Option<u32> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event;
    unsafe { ResetEvent(event) };
    if !start(&mut ov) {
        match unsafe { GetLastError() } {
            ERROR_PIPE_CONNECTED => return Some(0),
            ERROR_IO_PENDING => {}
            _ => return None,
        }
        let ms = until
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, u32::MAX as u128 - 1) as u32;
        if unsafe { WaitForSingleObject(event, ms) } != WAIT_OBJECT_0 {
            unsafe { CancelIoEx(pipe, &ov) };
        }
    }
    let mut count = 0;
    (unsafe { GetOverlappedResult(pipe, &ov, &mut count, 1) } != 0).then_some(count)
}

fn create_pipe_instance(wname: &[u16], sd: PSECURITY_DESCRIPTOR) -> HANDLE {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE;
    let pipe_mode =
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    unsafe {
        CreateNamedPipeW(
            wname.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            MAX_IPC_BYTES as u32,
            MAX_IPC_BYTES as u32,
            0,
            &sa,
        )
    }
}

pub fn coalesce_invocation(action: ShellCommand, path: &Path) -> ShellBatch {
    coalesce_invocation_scoped(action, path, "default", Duration::from_millis(120))
}

pub fn coalesce_invocation_scoped(
    action: ShellCommand,
    path: &Path,
    scope: &str,
    window: Duration,
) -> ShellBatch {
    let fallback = || {
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        let mut skipped = Vec::new();
        push_unique(path.to_path_buf(), &mut seen, &mut paths, &mut skipped);
        ShellBatch::Ready {
            action,
            paths,
            skipped,
        }
    };
    let (Ok(pipe_name), Ok(sid)) = (pipe_name_for(scope), current_user_sid()) else {
        return fallback();
    };
    let Ok(sd) = make_owner_sd(&sid) else {
        return fallback();
    };
    let pipe_name = format!("{pipe_name}.{}", action.id());
    let wname = wide_str(&pipe_name);

    let first_pipe = create_pipe_instance(&wname, sd);
    if first_pipe == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        unsafe { LocalFree(sd) };
        if matches!(err, ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)
            && send_to_existing(&pipe_name, action, path).is_ok()
        {
            return ShellBatch::Forwarded;
        }
        return fallback();
    }

    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    let mut skipped = Vec::new();
    push_unique(path.to_path_buf(), &mut seen, &mut paths, &mut skipped);

    let deadline = Instant::now() + window;
    let current_pipe = first_pipe;
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        unsafe {
            CloseHandle(current_pipe);
            LocalFree(sd);
        }
        return ShellBatch::Ready {
            action,
            paths,
            skipped,
        };
    }

    let mut buf = vec![0u8; MAX_IPC_BYTES];
    while Instant::now() < deadline {
        if pipe_io(current_pipe, event, deadline, |ov| unsafe {
            ConnectNamedPipe(current_pipe, ov) != 0
        })
        .is_none()
        {
            break;
        }
        let until = Instant::now() + Duration::from_millis(100);
        if let Some(n) = pipe_io(current_pipe, event, until, |ov| unsafe {
            ReadFile(
                current_pipe,
                buf.as_mut_ptr(),
                buf.len() as u32,
                std::ptr::null_mut(),
                ov,
            ) != 0
        }) && let Ok(v) = serde_json::from_slice::<Value>(&buf[..n as usize])
            && v["action"].as_str() == Some(action.id())
            && let Some(p) = v["path"].as_str()
        {
            let ack = b"ok\n";
            if pipe_io(current_pipe, event, until, |ov| unsafe {
                WriteFile(
                    current_pipe,
                    ack.as_ptr(),
                    ack.len() as u32,
                    std::ptr::null_mut(),
                    ov,
                ) != 0
            }) == Some(3)
            {
                // The client closes after reading the ACK. Bound this wait even
                // when a client exits early or stops reading.
                let mut end = [0u8; 1];
                pipe_io(current_pipe, event, until, |ov| unsafe {
                    ReadFile(current_pipe, end.as_mut_ptr(), 1, std::ptr::null_mut(), ov) != 0
                });
                push_unique(PathBuf::from(p), &mut seen, &mut paths, &mut skipped);
            }
        }
        unsafe { DisconnectNamedPipe(current_pipe) };
    }
    unsafe {
        CloseHandle(current_pipe);
        CloseHandle(event);
        LocalFree(sd);
    }
    ShellBatch::Ready {
        action,
        paths,
        skipped,
    }
}

fn next_free_target(base: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = base.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let candidate = base.join(format!("{stem} ({n}).{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base.join(format!("{stem}-{}.{ext}", std::process::id()))
}

pub struct ShellProgress<'a> {
    pub item_index: usize,
    pub item_total: usize,
    pub item_name: &'a str,
    pub entry_name: &'a str,
    pub bytes: u64,
    pub total: u64,
    pub bytes_per_second: f64,
    pub eta_seconds: f64,
    pub fraction: f32,
}

pub fn dispatch_batch(
    action: ShellCommand,
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Vec<(PathBuf, Result<String>)>> {
    dispatch_batch_with_progress(action, paths, cancel, None, |_| {})
}

pub fn dispatch_batch_with_progress(
    action: ShellCommand,
    paths: &[PathBuf],
    cancel: &AtomicBool,
    pause: Option<&AtomicBool>,
    mut on_progress: impl FnMut(ShellProgress<'_>),
) -> Result<Vec<(PathBuf, Result<String>)>> {
    let total_items = paths.len().max(1);
    let mut results = Vec::with_capacity(paths.len());
    let control = TaskControl { cancel, pause };
    for (idx, path) in paths.iter().enumerate() {
        control.check()?;
        let item_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let res = match action {
            ShellCommand::Open => Ok(format!("打开 {}", path.display())),
            ShellCommand::Test => {
                Archive::open_cancellable(path, "auto", &Default::default(), cancel).and_then(
                    |mut z| {
                        let opts = RunOptions {
                            pause,
                            ..RunOptions::default()
                        };
                        z.run_with_password(None, cancel, &opts, None, |p| {
                            let inner_frac = if p.total == 0 {
                                1.0
                            } else {
                                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
                            };
                            on_progress(ShellProgress {
                                item_index: idx,
                                item_total: total_items,
                                item_name,
                                entry_name: p.name,
                                bytes: p.bytes,
                                total: p.total,
                                bytes_per_second: p.bytes_per_second,
                                eta_seconds: p.eta_seconds,
                                fraction: ((idx as f32 + inner_frac) / total_items as f32)
                                    .clamp(0.0, 1.0),
                            });
                        })?;
                        Ok(format!("校验通过 · {}", path.display()))
                    },
                )
            }
            ShellCommand::SmartExtract => {
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                Archive::open_cancellable(path, "auto", &Default::default(), cancel).and_then(
                    |mut z| {
                        let opts = RunOptions {
                            pause,
                            ..RunOptions::default()
                        };
                        z.run_with_password(Some(parent), cancel, &opts, None, |p| {
                            let inner_frac = if p.total == 0 {
                                1.0
                            } else {
                                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
                            };
                            on_progress(ShellProgress {
                                item_index: idx,
                                item_total: total_items,
                                item_name,
                                entry_name: p.name,
                                bytes: p.bytes,
                                total: p.total,
                                bytes_per_second: p.bytes_per_second,
                                eta_seconds: p.eta_seconds,
                                fraction: ((idx as f32 + inner_frac) / total_items as f32)
                                    .clamp(0.0, 1.0),
                            });
                        })?;
                        let mut msg = format!("已解压到 {}", parent.join(z.root()).display());
                        if z.motw_unsupported() {
                            msg.push_str("（目标卷不支持数据流，未写入安全区域标记）");
                        }
                        Ok(msg)
                    },
                )
            }
            ShellCommand::CompressZip | ShellCommand::Compress7z => {
                let ext = if action == ShellCommand::CompressZip {
                    "zip"
                } else {
                    "7z"
                };
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let stem = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("archive");
                let target = next_free_target(parent, stem, ext);
                let threads = std::thread::available_parallelism()
                    .map(|n| n.get().min(16))
                    .unwrap_or(2);
                on_progress(ShellProgress {
                    item_index: idx,
                    item_total: total_items,
                    item_name,
                    entry_name: item_name,
                    bytes: 0,
                    total: 0,
                    bytes_per_second: 0.0,
                    eta_seconds: 0.0,
                    fraction: (idx as f32 / total_items as f32).clamp(0.0, 1.0),
                });
                let packed = pack_controlled(
                    &target,
                    path,
                    threads,
                    "",
                    ZipNameEncoding::Utf8,
                    control,
                    None,
                )
                .map(|()| format!("已压缩为 {}", target.display()));
                if packed.is_ok() {
                    on_progress(ShellProgress {
                        item_index: idx + 1,
                        item_total: total_items,
                        item_name,
                        entry_name: item_name,
                        bytes: 0,
                        total: 0,
                        bytes_per_second: 0.0,
                        eta_seconds: 0.0,
                        fraction: ((idx + 1) as f32 / total_items as f32).clamp(0.0, 1.0),
                    });
                }
                packed
            }
        };
        if let Err(ref e) = res
            && Status::classify(e) == Status::Cancelled
        {
            return Err(crate::Cancelled.into());
        }
        results.push((path.clone(), res));
    }
    Ok(results)
}
