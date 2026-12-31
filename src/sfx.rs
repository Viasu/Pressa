//! Safe self-extracting (SFX) ZIP writer.
//! Appends a standard ZIP archive after the non-auto-executing `pinezip-sfx` stub binary.

use crate::{Status, ZipNameEncoding, checkpoint, write_zip_entry};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use zip::ZipWriter;

#[cfg(windows)]
const TEMPLATE_NAME: &str = "pinezip-sfx.exe";
#[cfg(not(windows))]
const TEMPLATE_NAME: &str = "pinezip-sfx";

/// Locate and validate the `pinezip-sfx` stub executable.
pub fn locate_template() -> Result<PathBuf> {
    let path = if let Some(custom) = std::env::var_os("PINEZIP_SFX_TEMPLATE") {
        PathBuf::from(custom)
    } else {
        std::env::current_exe()
            .context("无法定位当前可执行文件")?
            .with_file_name(TEMPLATE_NAME)
    };
    validate_template(&path)?;
    Ok(path)
}

fn validate_template(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("找不到自解压模板：{}", path.display()))
        .context(Status::Policy)?;
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_file() {
        return Err(anyhow::anyhow!(
            "自解压模板必须是普通文件且不能是符号链接：{}",
            path.display()
        )
        .context(Status::Policy));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(
                anyhow::anyhow!("拒绝重解析点自解压模板：{}", path.display())
                    .context(Status::Policy),
            );
        }
        let mut f = File::open(path)
            .with_context(|| format!("无法打开自解压模板：{}", path.display()))
            .context(Status::Policy)?;
        let mut magic = [0u8; 2];
        f.read_exact(&mut magic)
            .with_context(|| format!("自解压模板文件过小：{}", path.display()))
            .context(Status::Policy)?;
        if &magic != b"MZ" {
            return Err(
                anyhow::anyhow!("自解压模板缺少 PE MZ 魔数：{}", path.display())
                    .context(Status::Policy),
            );
        }
    }
    Ok(())
}

/// Write a self-extracting archive by copying the validated SFX stub and appending a ZIP.
pub fn write_sfx(
    out: &mut File,
    base: &Path,
    threads: usize,
    comment: &str,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<()> {
    let template = locate_template()?;
    write_sfx_with_template(out, &template, base, threads, comment, cancel, password)
}

fn write_sfx_with_template(
    out: &mut File,
    template: &Path,
    base: &Path,
    threads: usize,
    comment: &str,
    cancel: &AtomicBool,
    password: Option<&[u8]>,
) -> Result<()> {
    use rayon::prelude::*;
    checkpoint(cancel)?;
    ensure!((1..=64).contains(&threads), "threads must be 1..64");
    ensure!(
        comment.len() <= u16::MAX as usize,
        anyhow::anyhow!("comment too long").context(Status::Input)
    );
    ensure!(
        password.is_none_or(|p| !p.is_empty()),
        anyhow::anyhow!("password must not be empty").context(Status::Input)
    );
    validate_template(template)?;

    let mut stub = File::open(template)
        .with_context(|| format!("无法打开自解压模板：{}", template.display()))
        .context(Status::Policy)?;
    let mut buf = [0u8; 64 << 10];
    loop {
        checkpoint(cancel)?;
        let n = stub.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    drop(stub);

    let mut w = ZipWriter::new(&mut *out);
    w.set_comment(comment)?;
    let mut has_file = false;
    let source_parent = base.parent().context("root")?;
    let entries = walkdir::WalkDir::new(base).follow_links(false);
    if threads == 1 || base.is_file() {
        for entry in entries {
            let entry = entry?;
            has_file |= entry.file_type().is_file();
            write_zip_entry(
                &mut w,
                &entry,
                source_parent,
                ZipNameEncoding::Utf8,
                cancel,
                password,
            )?;
        }
    } else {
        let spool_dir = source_parent;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()?;
        let mut entries = entries.into_iter();
        loop {
            checkpoint(cancel)?;
            let batch = entries
                .by_ref()
                .take(threads * 2)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if batch.is_empty() {
                break;
            }
            has_file |= batch.iter().any(|entry| entry.file_type().is_file());
            let parts: Vec<Result<_>> = pool.install(|| {
                batch
                    .par_iter()
                    .map(|entry| {
                        let mut part =
                            ZipWriter::new(tempfile::spooled_tempfile_in(1024 * 1024, spool_dir));
                        write_zip_entry(
                            &mut part,
                            entry,
                            source_parent,
                            ZipNameEncoding::Utf8,
                            cancel,
                            password,
                        )?;
                        Ok(part.finish_into_readable()?)
                    })
                    .collect()
            });
            for part in parts {
                checkpoint(cancel)?;
                w.merge_archive(part?)?;
            }
        }
    }
    ensure!(password.is_none() || has_file, "no files to encrypt");
    w.finish()?;
    io::Write::flush(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};

    #[test]
    fn validate_template_rejects_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist-pinezip-sfx.exe");
        let err = validate_template(&missing).unwrap_err();
        assert_eq!(err.downcast_ref::<Status>(), Some(&Status::Policy));
    }

    #[test]
    fn sfx_appended_zip_is_readable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let stub = tmp.path().join("stub.exe");
        let mut preamble = b"MZ".to_vec();
        preamble.extend_from_slice(&[0u8; 254]);
        fs::write(&stub, &preamble)?;

        let src = tmp.path().join("sfx_src");
        fs::create_dir_all(src.join("nested"))?;
        fs::write(src.join("hello.txt"), b"hello sfx")?;
        fs::write(src.join("nested/中文.txt"), "松果自解压".as_bytes())?;

        let out_path = tmp.path().join("bundle.exe");
        let mut out = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&out_path)?;
        write_sfx_with_template(
            &mut out,
            &stub,
            &src,
            2,
            "sfx comment",
            &AtomicBool::new(false),
            None,
        )?;
        out.seek(SeekFrom::Start(0))?;
        let mut head = [0u8; 2];
        out.read_exact(&mut head)?;
        assert_eq!(&head, b"MZ");
        out.seek(SeekFrom::Start(0))?;
        let mut archive = zip::ZipArchive::new(out)?;
        assert_eq!(archive.comment(), b"sfx comment");
        let mut text = String::new();
        archive
            .by_name("sfx_src/hello.txt")?
            .read_to_string(&mut text)?;
        assert_eq!(text, "hello sfx");
        let mut cjk = String::new();
        archive
            .by_name("sfx_src/nested/中文.txt")?
            .read_to_string(&mut cjk)?;
        assert_eq!(cjk, "松果自解压");
        Ok(())
    }
}
