//! Per-user records for interrupted exports. Never glob or sweep a destination.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::ERROR_SHARING_VIOLATION,
    Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT},
};

const PREFIX: &str = ".pinezip-export-";
const VERSION: &[u8] = b"PineZip/export/1\n";

fn records() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("缺少 LOCALAPPDATA")?)
            .join("PineZip")
            .join("ExportLeases"),
    )
}

fn regular(path: &Path, directory: bool) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && if directory { m.is_dir() } else { m.is_file() },
        "无效的暂存路径"
    );
    Ok(())
}

fn locked(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(0)
        .open(path)
}

pub struct Stage {
    root: PathBuf,
    record: PathBuf,
    lock: Option<File>,
    token: [u8; 32],
}

impl Stage {
    pub(crate) fn new(parent: &Path) -> Result<Self> {
        let parent = parent.canonicalize()?;
        let registry = records()?;
        fs::create_dir_all(&registry)?;
        regular(&registry, true)?;
        let mut id = [0u8; 16];
        let mut token = [0u8; 32];
        getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("{e}"))?;
        getrandom::fill(&mut token).map_err(|e| anyhow::anyhow!("{e}"))?;
        let name = format!("{PREFIX}{}", crate::digest_hex(id));
        let root = parent.join(&name);
        let record = registry.join(name);
        let mut lock = locked(&record, true)?;
        let init = (|| -> Result<()> {
            lock.write_all(VERSION)?;
            lock.write_all(&token)?;
            let wide: Vec<_> = parent
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect();
            lock.write_all(&wide)?;
            lock.sync_all()?;
            fs::create_dir(&root)?;
            Ok(())
        })();
        if let Err(err) = init {
            drop(lock);
            let _ = fs::remove_file(record);
            return Err(err);
        }
        let stage = Self {
            root,
            record,
            lock: Some(lock),
            token,
        };
        let mut marker = File::create_new(stage.root.join("owner"))?;
        marker.write_all(&token)?;
        marker.sync_all()?;
        drop(marker);
        fs::create_dir(stage.path())?;
        Ok(stage)
    }

    pub fn path(&self) -> PathBuf {
        self.root.join("payload")
    }

    #[allow(dead_code)]
    pub(crate) fn publish(mut self, target: &Path) -> Result<()> {
        crate::transaction::publish(&self.path(), target)?;
        self.cleanup()?;
        Ok(())
    }

    pub(crate) fn publish_with_policy(
        mut self,
        parent: &Path,
        root: &str,
        policy: crate::transaction::ConflictPolicy,
    ) -> Result<PathBuf> {
        let published =
            crate::transaction::publish_with_policy(&self.path(), parent, root, policy)?;
        self.cleanup()?;
        Ok(published)
    }

    fn cleanup(&mut self) -> Result<()> {
        if self.root.try_exists()? {
            regular(&self.root, true)?;
            let owner = self.root.join("owner");
            regular(&owner, false)?;
            let mut bytes = Vec::new();
            locked_read(&owner)?.take(33).read_to_end(&mut bytes)?;
            ensure!(bytes == self.token, "暂存目录所有权不匹配");
            let payload = self.path();
            if payload.try_exists()? {
                regular(&payload, true)?;
                fs::remove_dir_all(payload)?;
            }
            fs::remove_file(owner)?;
            fs::remove_dir(&self.root)?;
        }
        drop(self.lock.take());
        fs::remove_file(&self.record)?;
        Ok(())
    }
}

fn locked_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(0)
        .open(path)
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.lock.is_some()
            && let Err(e) = self.cleanup()
        {
            eprintln!("暂存清理待重试: {e}");
        }
    }
}

fn recover_one(record: PathBuf, name: &str) -> Result<bool> {
    regular(&record, false)?;
    let mut file = match locked(&record, false) {
        Ok(f) => f,
        Err(e)
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
                || e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(file.metadata()?.len() <= 66000, "无效的暂存记录长度");
    let mut header = [0u8; VERSION.len()];
    file.read_exact(&mut header)?;
    ensure!(header == VERSION, "无效的暂存记录");
    let mut token = [0; 32];
    file.read_exact(&mut token)?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    ensure!(raw.len().is_multiple_of(2), "无效的暂存记录路径");
    let wide: Vec<_> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    ensure!(!wide.contains(&0), "无效的暂存记录路径");
    let parent = PathBuf::from(OsString::from_wide(&wide));
    ensure!(
        parent.is_absolute() && parent.canonicalize()?.as_os_str() == parent.as_os_str(),
        "暂存位置发生变化"
    );
    let mut stage = Stage {
        root: parent.join(name),
        record,
        lock: Some(file),
        token,
    };
    let result = stage.cleanup();
    drop(stage.lock.take());
    result?;
    Ok(true)
}

pub fn recover() -> Result<usize> {
    let dir = records()?;
    if !dir.try_exists()? {
        return Ok(0);
    }
    regular(&dir, true)?;
    let mut count = 0;
    let mut failed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name
            .strip_prefix(PREFIX)
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        match recover_one(entry.path(), name) {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(_) => failed += 1,
        }
    }
    ensure!(failed == 0, "{failed} 项暂存记录未能安全清理");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn interrupted_export_recovery() -> Result<()> {
        // A distinct process owns the lease so the OS releases it on forced exit.
        if let Some(mode) = std::env::var_os("PINEZIP_LEASE_TEST_MODE") {
            let sandbox = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
            if mode == "hold" {
                let stage = Stage::new(&sandbox)?;
                fs::write(stage.path().join("partial"), b"uncommitted")?;
                fs::write(
                    sandbox.join("ready"),
                    stage.root.file_name().unwrap().to_str().unwrap(),
                )?;
                loop {
                    thread::sleep(Duration::from_secs(1));
                }
            }
            if mode == "tampered" {
                assert!(recover().is_err());
            } else {
                assert_eq!(recover()?, usize::from(mode == "recover"));
            }
            return Ok(());
        }
        let sandbox = tempfile::tempdir_in(std::env::current_dir()?)?;
        let dir = sandbox.path();
        let command = |mode: &str| -> Result<Command> {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args(["--exact", "export::tests::interrupted_export_recovery"])
                .env("LOCALAPPDATA", dir)
                .env("PINEZIP_LEASE_TEST_MODE", mode);
            Ok(cmd)
        };
        let mut child = command("hold")?.spawn()?;
        let start = Instant::now();
        while !dir.join("ready").is_file() {
            if start.elapsed() > Duration::from_secs(10) || child.try_wait()?.is_some() {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("child did not stage data")
            }
            thread::sleep(Duration::from_millis(20));
        }
        let live = command("live")?.output()?;
        child.kill()?;
        child.wait()?;
        assert!(live.status.success());
        let root = dir.join(fs::read_to_string(dir.join("ready"))?);
        let data = root.join("payload/partial");
        assert_eq!(fs::read(&data)?, b"uncommitted");
        let owner = root.join("owner");
        let token = fs::read(&owner)?;
        fs::write(&owner, b"not the owner")?;
        assert!(command("tampered")?.output()?.status.success());
        assert!(data.exists());
        fs::write(&owner, token)?;
        let unrelated = dir.join(".pinezip-export-00000000000000000000000000000000");
        fs::create_dir(&unrelated)?;
        assert!(command("recover")?.output()?.status.success());
        assert!(!root.try_exists()?);
        assert!(unrelated.is_dir());
        assert!(command("again")?.output()?.status.success());
        Ok(())
    }
}
