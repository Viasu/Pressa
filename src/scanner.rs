use crate::{Scanner, Status};
use anyhow::{Result, anyhow};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct DefenderScanner {
    exe: PathBuf,
    timeout: Duration,
}

impl DefenderScanner {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

    pub fn with_exe(exe: PathBuf, timeout: Duration) -> Self {
        Self { exe, timeout }
    }

    #[cfg(windows)]
    pub fn detect(timeout: Duration) -> Result<Self> {
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let platform_dir = PathBuf::from(program_data)
                .join("Microsoft")
                .join("Windows Defender")
                .join("Platform");
            let current = platform_dir.join("CurrentVersion").join("MpCmdRun.exe");
            if current.is_file() {
                return Ok(Self::with_exe(current, timeout));
            }
            if let Ok(entries) = fs::read_dir(&platform_dir) {
                let mut versions: Vec<(String, PathBuf)> = entries
                    .filter_map(|e| e.ok())
                    .filter_map(|entry| {
                        let path = entry.path();
                        if !path.is_dir() {
                            return None;
                        }
                        let name = entry.file_name().into_string().ok()?;
                        Some((name, path.join("MpCmdRun.exe")))
                    })
                    .collect();
                versions.sort_by(|a, b| b.0.cmp(&a.0));
                for (_, candidate) in versions {
                    if candidate.is_file() {
                        return Ok(Self::with_exe(candidate, timeout));
                    }
                }
            }
        }
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            let fallback = PathBuf::from(program_files)
                .join("Windows Defender")
                .join("MpCmdRun.exe");
            if fallback.is_file() {
                return Ok(Self::with_exe(fallback, timeout));
            }
        }
        Err(anyhow!("未找到 Windows Defender 扫描器 (MpCmdRun.exe)").context(Status::Policy))
    }
}

pub fn default_scanner(timeout: Duration) -> Result<Box<dyn Scanner>> {
    #[cfg(windows)]
    {
        Ok(Box::new(DefenderScanner::detect(timeout)?))
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
        Err(anyhow!("当前平台尚未集成系统杀毒扫描器").context(Status::Policy))
    }
}

fn validate_target(file: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(file).map_err(|e| {
        anyhow!("无法访问待扫描文件 {}: {e}", file.display()).context(Status::Policy)
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(anyhow!("拒绝扫描重解析点文件: {}", file.display()).context(Status::Policy));
        }
    }
    if !meta.is_file() {
        return Err(anyhow!("待扫描路径不是常规文件: {}", file.display()).context(Status::Policy));
    }
    Ok(())
}

fn drain_capped(mut reader: impl Read) -> Vec<u8> {
    let mut captured = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(captured.len());
        if remaining > 0 {
            captured.extend_from_slice(&buf[..n.min(remaining)]);
        }
    }
    captured
}

fn spawn_drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || match pipe {
        Some(reader) => drain_capped(reader),
        None => Vec::new(),
    })
}

fn format_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

impl Scanner for DefenderScanner {
    fn scan(&self, file: &Path) -> Result<()> {
        validate_target(file)?;
        if !self.exe.is_file() {
            return Err(anyhow!("杀毒扫描器不存在: {}", self.exe.display()).context(Status::Policy));
        }
        let mut cmd = Command::new(&self.exe);
        cmd.args(["-Scan", "-ScanType", "3", "-File"])
            .arg(file)
            .arg("-DisableRemediation")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("启动杀毒扫描器失败: {e}").context(Status::Policy))?;
        let stdout_handle = spawn_drain(child.stdout.take());
        let stderr_handle = spawn_drain(child.stderr.take());
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(anyhow!("病毒扫描超时").context(Status::Policy));
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(POLL_INTERVAL.min(remaining));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(anyhow!("等待杀毒扫描结果失败: {e}").context(Status::Policy));
                }
            }
        };
        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        match status.code() {
            Some(0) => Ok(()),
            Some(2) => Err(anyhow!("病毒扫描检出威胁: {}", file.display()).context(Status::Policy)),
            Some(code) => {
                let err_text = format_output(&stderr);
                let out_text = format_output(&stdout);
                let detail = if !err_text.is_empty() {
                    err_text
                } else {
                    out_text
                };
                if detail.is_empty() {
                    Err(anyhow!("病毒扫描失败，退出码: {code}").context(Status::Policy))
                } else {
                    Err(anyhow!("病毒扫描失败，退出码: {code}: {detail}").context(Status::Policy))
                }
            }
            None => Err(anyhow!("病毒扫描进程异常终止").context(Status::Policy)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_exe_fails_closed_with_policy_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("sample.txt");
        fs::write(&file, b"hello")?;
        let scanner = DefenderScanner::with_exe(
            dir.path().join("missing-MpCmdRun.exe"),
            Duration::from_secs(5),
        );
        let err = scanner.scan(&file).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[test]
    fn nonexistent_file_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let scanner =
            DefenderScanner::with_exe(dir.path().join("MpCmdRun.exe"), Duration::from_secs(5));
        let err = scanner.scan(&dir.path().join("absent.bin")).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[test]
    fn directory_rejected_as_not_regular_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("folder");
        fs::create_dir(&sub)?;
        let scanner =
            DefenderScanner::with_exe(dir.path().join("MpCmdRun.exe"), Duration::from_secs(5));
        let err = scanner.scan(&sub).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn reparse_point_rejected_when_symlink_allowed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        fs::write(&target, b"hello")?;
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            return Ok(());
        }
        let scanner =
            DefenderScanner::with_exe(dir.path().join("MpCmdRun.exe"), Duration::from_secs(5));
        let err = scanner.scan(&link).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[test]
    fn drain_capped_consumes_stream_and_limits_buffer() {
        let payload = vec![b'x'; MAX_OUTPUT_BYTES + 1024];
        let mut cursor = std::io::Cursor::new(payload);
        let captured = drain_capped(&mut cursor);
        assert_eq!(captured.len(), MAX_OUTPUT_BYTES);
        assert_eq!(cursor.position() as usize, MAX_OUTPUT_BYTES + 1024);
    }
}
