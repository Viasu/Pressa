use crate::Status;
use anyhow::{Result, anyhow};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

pub fn ensure_no_reparse_point(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| anyhow!("无法检查路径 {}: {e}", path.display()).context(Status::Policy))?;
    if meta.file_type().is_symlink() {
        return Err(anyhow!("拒绝访问符号链接: {}", path.display()).context(Status::Policy));
    }
    #[cfg(windows)]
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(anyhow!("拒绝访问重解析点: {}", path.display()).context(Status::Policy));
    }
    Ok(())
}

fn ensure_dir_no_reparse(path: &Path) -> Result<()> {
    ensure_no_reparse_point(path)?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| anyhow!("无法检查目录 {}: {e}", path.display()).context(Status::Policy))?;
    if !meta.is_dir() {
        return Err(anyhow!("路径不是目录: {}", path.display()).context(Status::Policy));
    }
    Ok(())
}

fn validate_relative_normal(relative: &Path) -> Result<()> {
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(anyhow!("拒绝非法相对路径: {}", relative.display()).context(Status::Policy));
        }
    }
    Ok(())
}

pub fn create_dir_all_safe(root: &Path, relative: &Path) -> Result<PathBuf> {
    ensure_dir_no_reparse(root)?;
    let mut cur = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                cur.push(part);
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
                ensure_dir_no_reparse(&cur)?;
            }
            _ => {
                return Err(
                    anyhow!("拒绝非法相对路径: {}", relative.display()).context(Status::Policy)
                );
            }
        }
    }
    Ok(cur)
}

pub fn create_file_safe(root: &Path, relative: &Path) -> Result<File> {
    if relative.as_os_str().is_empty() {
        return Err(anyhow!("目标文件路径不能为空").context(Status::Policy));
    }
    validate_relative_normal(relative)?;
    let parent_dir = match relative.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => create_dir_all_safe(root, parent)?,
        _ => {
            ensure_dir_no_reparse(root)?;
            root.to_path_buf()
        }
    };
    let file_name = relative.file_name().ok_or_else(|| {
        anyhow!("目标路径缺少文件名: {}", relative.display()).context(Status::Policy)
    })?;
    let full_path = parent_dir.join(file_name);

    #[cfg(not(windows))]
    if fs::symlink_metadata(&full_path).is_ok() {
        ensure_no_reparse_point(&full_path)?;
    }

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);

    let file = options.open(&full_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(
            anyhow!("目标路径不是常规文件: {}", full_path.display()).context(Status::Policy)
        );
    }
    #[cfg(windows)]
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(anyhow!("拒绝写入重解析点: {}", full_path.display()).context(Status::Policy));
    }
    ensure_no_reparse_point(&full_path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn create_dir_all_safe_nested_and_empty() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert_eq!(
            create_dir_all_safe(root.path(), Path::new(""))?,
            root.path()
        );
        let nested = create_dir_all_safe(root.path(), Path::new("a/b/c"))?;
        assert!(nested.is_dir());
        assert_eq!(nested, root.path().join("a").join("b").join("c"));
        // Idempotent when directory already exists.
        assert_eq!(
            create_dir_all_safe(root.path(), Path::new("a/b/c"))?,
            nested
        );
        Ok(())
    }

    #[test]
    fn rejects_parent_current_and_absolute_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        let abs = root.path().join("abs");
        for bad in [
            Path::new(".."),
            Path::new("a/../b"),
            Path::new("."),
            Path::new("./a"),
            abs.as_path(),
        ] {
            let err = create_dir_all_safe(root.path(), bad).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy, "dir {bad:?}");
            let err = create_file_safe(root.path(), bad).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy, "file {bad:?}");
        }
        let err = create_file_safe(root.path(), Path::new("")).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[test]
    fn rejects_file_as_parent() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("blocker"), b"file")?;
        let err = create_dir_all_safe(root.path(), Path::new("blocker/child")).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        let err = create_file_safe(root.path(), Path::new("blocker/file.txt")).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
        Ok(())
    }

    #[test]
    fn create_file_safe_writes_and_rejects_collision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut f = create_file_safe(root.path(), Path::new("dir/sub/hello.txt"))?;
        f.write_all(b"world")?;
        drop(f);
        assert_eq!(fs::read(root.path().join("dir/sub/hello.txt"))?, b"world");

        let mut top = create_file_safe(root.path(), Path::new("top.txt"))?;
        top.write_all(b"ok")?;
        drop(top);
        assert_eq!(fs::read(root.path().join("top.txt"))?, b"ok");

        // Pre-existing file must not be overwritten.
        assert!(create_file_safe(root.path(), Path::new("top.txt")).is_err());
        assert_eq!(fs::read(root.path().join("top.txt"))?, b"ok");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_reparse_points_when_symlink_allowed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let target_dir = outside.path().join("real_dir");
        fs::create_dir(&target_dir)?;
        let link_dir = root.path().join("link_dir");
        if std::os::windows::fs::symlink_dir(&target_dir, &link_dir).is_ok() {
            let err = create_dir_all_safe(root.path(), Path::new("link_dir/sub")).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy);
            let err = create_file_safe(root.path(), Path::new("link_dir/evil.txt")).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy);
        }

        let target_file = outside.path().join("real.txt");
        fs::write(&target_file, b"secret")?;
        let link_file = root.path().join("link.txt");
        if std::os::windows::fs::symlink_file(&target_file, &link_file).is_ok() {
            let err = ensure_no_reparse_point(&link_file).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy);
            assert!(create_file_safe(root.path(), Path::new("link.txt")).is_err());
            assert_eq!(fs::read(&target_file)?, b"secret");
        }
        Ok(())
    }
}
