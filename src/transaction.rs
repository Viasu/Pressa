use anyhow::Result;
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};

/// A provider must return an error on a detection, timeout or unavailable service.
/// It must scan read-only and enforce its own I/O deadline.
pub trait Scanner {
    fn scan(&self, file: &Path) -> Result<()>;
}

#[derive(Default)]
pub enum Scan<'a> {
    #[default]
    Off,
    Required(Option<&'a dyn Scanner>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    #[default]
    Reject,
    AutoRename,
}

pub struct RunOptions<'a> {
    pub reserve_bytes: u64,
    pub timeout: Option<Duration>,
    pub scan: Scan<'a>,
    pub pause: Option<&'a AtomicBool>,
    pub conflict: ConflictPolicy,
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        Self {
            reserve_bytes: 64 << 20,
            timeout: None,
            scan: Scan::Off,
            pause: None,
            conflict: ConflictPolicy::Reject,
        }
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
pub fn available(path: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0;
    let dir = wide(path);
    // dir is nul-terminated, free is writable and the two optional outputs are unused.
    if unsafe {
        GetDiskFreeSpaceExW(
            dir.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(unix)]
pub fn available(path: &Path) -> io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

// The OS must reject an existing destination in the rename operation itself.
#[cfg(windows)]
pub fn publish(stage: &Path, target: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let from = wide(stage);
    let to = wide(target);
    // Both paths are nul-terminated. No replace or cross-volume copy flags.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn publish(stage: &Path, target: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(
        CWD,
        stage,
        CWD,
        target,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no exclusive rename backend",
    ))
}

pub fn is_conflict_error(err: &io::Error, target: &Path) -> bool {
    if err.kind() == io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(183 | 5)) && target.try_exists().unwrap_or(false) {
        return true;
    }
    #[cfg(not(windows))]
    let _ = target;
    false
}

pub fn publish_with_policy(
    stage: &Path,
    parent: &Path,
    root: &str,
    policy: ConflictPolicy,
) -> anyhow::Result<PathBuf> {
    let candidate = parent.join(root);
    match publish(stage, &candidate) {
        Ok(()) => Ok(candidate),
        Err(err) => {
            if !is_conflict_error(&err, &candidate) {
                return Err(err.into());
            }
            if policy == ConflictPolicy::Reject {
                return Err(anyhow::Error::new(err).context(crate::Status::Policy));
            }
            for n in 2..=1000 {
                let renamed = parent.join(format!("{root} ({n})"));
                match publish(stage, &renamed) {
                    Ok(()) => return Ok(renamed),
                    Err(next_err) if is_conflict_error(&next_err, &renamed) => continue,
                    Err(next_err) => return Err(next_err.into()),
                }
            }
            Err(anyhow::anyhow!("目标目录重名次数超过上限: {root}").context(crate::Status::Policy))
        }
    }
}

/// Atomically replace an existing file at `target` with `stage` on the same volume.
#[cfg(windows)]
pub fn replace_file(stage: &Path, target: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let from = wide(stage);
    let to = wide(target);
    // Both paths are nul-terminated. Replace existing file atomically with write-through.
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub fn replace_file(stage: &Path, target: &Path) -> io::Result<()> {
    std::fs::rename(stage, target)
}

#[cfg(test)]
mod tests {
    #[test]
    fn exclusive_publish_rejects_empty_directory() -> std::io::Result<()> {
        let parent = tempfile::tempdir()?;
        let stage = tempfile::tempdir_in(parent.path())?;
        let target = tempfile::tempdir_in(parent.path())?;
        std::fs::write(stage.path().join("new"), b"sample")?;
        assert!(super::publish(stage.path(), target.path()).is_err());
        assert!(stage.path().join("new").is_file());
        assert_eq!(target.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn publish_with_policy_rejects_existing_target() -> anyhow::Result<()> {
        let parent = tempfile::tempdir()?;
        let stage = tempfile::tempdir_in(parent.path())?;
        std::fs::write(stage.path().join("payload.txt"), b"new")?;
        let existing = parent.path().join("archive");
        std::fs::create_dir(&existing)?;
        let err = super::publish_with_policy(
            stage.path(),
            parent.path(),
            "archive",
            super::ConflictPolicy::Reject,
        )
        .unwrap_err();
        assert_eq!(crate::Status::classify(&err), crate::Status::Policy);
        assert!(stage.path().join("payload.txt").is_file());
        assert!(!parent.path().join("archive (2)").try_exists()?);
        Ok(())
    }

    #[test]
    fn publish_with_policy_auto_renames_colliding_targets() -> anyhow::Result<()> {
        let parent = tempfile::tempdir()?;

        let stage1 = tempfile::tempdir_in(parent.path())?;
        std::fs::write(stage1.path().join("id"), b"1")?;
        let p1 = super::publish_with_policy(
            stage1.path(),
            parent.path(),
            "archive",
            super::ConflictPolicy::AutoRename,
        )?;
        assert_eq!(p1, parent.path().join("archive"));
        assert_eq!(std::fs::read(p1.join("id"))?, b"1");

        let stage2 = tempfile::tempdir_in(parent.path())?;
        std::fs::write(stage2.path().join("id"), b"2")?;
        let p2 = super::publish_with_policy(
            stage2.path(),
            parent.path(),
            "archive",
            super::ConflictPolicy::AutoRename,
        )?;
        assert_eq!(p2, parent.path().join("archive (2)"));
        assert_eq!(std::fs::read(p2.join("id"))?, b"2");

        let stage3 = tempfile::tempdir_in(parent.path())?;
        std::fs::write(stage3.path().join("id"), b"3")?;
        let p3 = super::publish_with_policy(
            stage3.path(),
            parent.path(),
            "archive",
            super::ConflictPolicy::AutoRename,
        )?;
        assert_eq!(p3, parent.path().join("archive (3)"));
        assert_eq!(std::fs::read(p3.join("id"))?, b"3");

        Ok(())
    }
}
