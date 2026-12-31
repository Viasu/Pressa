//! Numbered byte slices of a *single* archive. Native ZIP disk offsets are never rewritten.
use crate::{Status, checkpoint, index::MAX_TOTAL, safe, transaction};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const MANIFEST: &str = "pinezip.json";
const KIND: &str = "pinezip-byte-slices-v1";
const MAX_PARTS: u64 = 10_000;
const MAX_MANIFEST: u64 = 8 << 20;

fn checked_path(path: &Path, directory: bool) -> Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    policy!(
        if directory { m.is_dir() } else { m.is_file() },
        "拒绝链接或特殊文件 {}",
        path.display()
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        policy!(m.file_attributes() & 0x400 == 0, "拒绝重解析点");
    }
    Ok(m)
}

fn input(path: &Path) -> Result<File> {
    checked_path(path, false)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x00200000);
    }
    let f = options.open(path)?;
    policy!(f.metadata()?.is_file(), "普通文件已被替换");
    Ok(f)
}

fn parent(target: &Path, needed: u64) -> Result<(PathBuf, PathBuf)> {
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的输出名称")?;
    safe(file_name)?;
    policy!(!target.try_exists()?, "目标已存在");
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    policy!(
        transaction::available(&dir)? >= needed + (64 << 20),
        "剩余空间不足"
    );
    let resolved = dir.join(file_name);
    Ok((dir, resolved))
}

fn number<const N: usize>(b: &[u8], offset: usize) -> [u8; N] {
    b[offset..offset + N].try_into().expect("fixed-size record")
}

// Check disk fields in the EOCD, ZIP64 locator and entry records, including archives
// where the central directory and EOCD are both on the same nonzero disk.
fn check_zip(f: &mut File, len: u64, cancel: &AtomicBool) -> Result<()> {
    let mut tail = vec![0; len.min(65535 + 22) as usize];
    f.seek(SeekFrom::End(-(tail.len() as i64)))?;
    f.read_exact(&mut tail)?;
    let i = (0..=tail.len() - 22)
        .rev()
        .find(|&i| {
            tail[i..].starts_with(b"PK\x05\x06")
                && i + 22 + u16::from_le_bytes(number(&tail, i + 20)) as usize == tail.len()
        })
        .ok_or_else(|| anyhow::anyhow!("ZIP 缺少完整尾记录").context(Status::Corrupt))?;
    let end = len - tail.len() as u64 + i as u64;
    let e = &tail[i..];
    policy!(
        e[4..8] == [0; 4] && e[8..10] == e[10..12],
        "不支持原生多磁盘 ZIP"
    );
    let mut entries = u16::from_le_bytes(number(e, 10)) as u64;
    let mut offset = u32::from_le_bytes(number(e, 16)) as u64;
    if end >= 20 {
        f.seek(SeekFrom::Start(end - 20))?;
        let mut locator = [0; 20];
        f.read_exact(&mut locator)?;
        if locator.starts_with(b"PK\x06\x07") {
            policy!(
                locator[4..8] == [0; 4] && u32::from_le_bytes(number(&locator, 16)) == 1,
                "不支持原生多磁盘 ZIP64"
            );
            let start = u64::from_le_bytes(number(&locator, 8));
            ensure!(
                start <= end - 20 && end - 20 - start >= 56,
                anyhow::anyhow!("ZIP64 尾记录无效").context(Status::Corrupt)
            );
            f.seek(SeekFrom::Start(start))?;
            let mut header = [0; 56];
            f.read_exact(&mut header)?;
            ensure!(
                header.starts_with(b"PK\x06\x06"),
                anyhow::anyhow!("ZIP64 签名无效").context(Status::Corrupt)
            );
            policy!(
                header[16..24] == [0; 8] && header[24..32] == header[32..40],
                "不支持原生多磁盘 ZIP64"
            );
            entries = u64::from_le_bytes(number(&header, 32));
            offset = u64::from_le_bytes(number(&header, 48));
        }
    }
    policy!(entries <= crate::index::MAX_ITEMS as u64, "ZIP 条目过多");
    let mut h = [0; 46];
    for _ in 0..entries {
        checkpoint(cancel)?;
        ensure!(
            offset <= end && end - offset >= 46,
            anyhow::anyhow!("ZIP 目录越界").context(Status::Corrupt)
        );
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(&mut h)?;
        ensure!(
            h.starts_with(b"PK\x01\x02"),
            anyhow::anyhow!("ZIP 中央目录无效").context(Status::Corrupt)
        );
        policy!(h[34..36] == [0; 2], "不支持原生多磁盘 ZIP 条目");
        offset += 46;
        for pos in [28, 30, 32] {
            offset += u16::from_le_bytes(number(&h, pos)) as u64;
        }
    }
    ensure!(
        offset <= end,
        anyhow::anyhow!("ZIP 目录越界").context(Status::Corrupt)
    );
    Ok(())
}

fn archive_type(file: &mut File, len: u64, cancel: &AtomicBool) -> Result<&'static str> {
    ensure!(
        len >= 22,
        anyhow::anyhow!("归档过短").context(Status::Corrupt)
    );
    file.rewind()?;
    let mut magic = [0; 6];
    file.read_exact(&mut magic)?;
    if crate::format::zip_signature(&magic) {
        check_zip(file, len, cancel)?;
        return Ok("zip");
    }
    policy!(!magic.starts_with(b"PK\x07\x08"), "不支持原生多磁盘 ZIP");
    policy!(magic == *b"7z\xbc\xaf\x27\x1c", "仅支持独立 ZIP 或 7Z 文件");
    let mut h = [0; 26];
    file.read_exact(&mut h)
        .context("7Z 起始头不完整")
        .context(Status::Corrupt)?;
    let offset = u64::from_le_bytes(number(&h, 6));
    let size = u64::from_le_bytes(number(&h, 14));
    ensure!(
        crc32fast::hash(&h[6..]) == u32::from_le_bytes(number(&h, 2))
            && offset.checked_add(size) == Some(len - 32),
        anyhow::anyhow!("7Z 起始头或长度无效").context(Status::Corrupt)
    );
    Ok("7z")
}

fn check_count(total: u64, bytes: u64) -> Result<u64> {
    policy!(
        bytes > 0 && (1..=MAX_TOTAL).contains(&total),
        "分卷大小必须为正，总长不得超过 32 GiB"
    );
    let count = total.div_ceil(bytes);
    policy!(count <= MAX_PARTS, "分卷数不得超过 {MAX_PARTS}");
    Ok(count)
}

fn transfer(
    from: &mut File,
    to: &mut File,
    mut len: u64,
    whole: &mut Sha256,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Result<String> {
    let mut hash = Sha256::new();
    while len > 0 {
        checkpoint(cancel)?;
        let n = len.min(buf.len() as u64) as usize;
        from.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        whole.update(&buf[..n]);
        to.write_all(&buf[..n])?;
        len -= n as u64;
    }
    Ok(crate::digest_hex(hash.finalize()))
}

/// Create a fresh directory containing <original>.001, ... and pinezip.json.
pub fn split(source: &Path, dir: &Path, bytes: u64, cancel: &AtomicBool) -> Result<()> {
    checkpoint(cancel)?;
    let name = source
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效源文件名")?;
    let mut src = input(source)?;
    let meta = src.metadata()?;
    let total = meta.len();
    let count = check_count(total, bytes)?;
    safe(&format!("{name}.{count:03}"))?;
    let kind = archive_type(&mut src, total, cancel)?;
    src.rewind()?;
    let (parent_dir, target) = parent(dir, total)?;
    let stage = tempfile::tempdir_in(&parent_dir)?;
    let mut whole = Sha256::new();
    let mut parts = Vec::new();
    let mut buf = vec![0; 256 << 10];
    for i in 1..=count {
        checkpoint(cancel)?;
        let filename = format!("{name}.{i:03}");
        let mut out = File::create_new(stage.path().join(&filename))?;
        let size = bytes.min(total - (i - 1) * bytes);
        let hash = transfer(&mut src, &mut out, size, &mut whole, &mut buf, cancel)?;
        out.sync_all()?;
        parts.push(json!({"index":i,"name":filename,"size":size,"sha256":hash}));
    }
    let after = src.metadata()?;
    ensure!(
        after.len() == total && after.modified()? == meta.modified()?,
        "分卷时源文件已改变"
    );
    let manifest = json!({"kind":KIND,"format":kind,"name":name,"total":total,"bytes":bytes,"parts":parts,"sha256":crate::digest_hex(whole.finalize())});
    {
        let mut f = File::create_new(stage.path().join(MANIFEST))?;
        f.write_all(&serde_json::to_vec(&manifest)?)?;
        f.sync_all()?;
    }
    checkpoint(cancel)?;
    transaction::publish(stage.path(), &target)?;
    let _ = stage.keep();
    Ok(())
}

/// Validate the entire sequence before creating a staging file. No path from the
/// manifest is joined to the input folder until it matches the derived basename.
pub fn join(dir: &Path, output: &Path, cancel: &AtomicBool) -> Result<()> {
    checkpoint(cancel)?;
    checked_path(dir, true)?;
    let mut raw = Vec::new();
    input(&dir.join(MANIFEST))?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut raw)?;
    policy!(raw.len() as u64 <= MAX_MANIFEST, "清单过大");
    let m: Value = serde_json::from_slice(&raw).context(Status::Corrupt)?;
    ensure!(
        m["kind"] == KIND,
        anyhow::anyhow!("不是 Pressa 普通分片清单").context(Status::Corrupt)
    );
    let name = m["name"]
        .as_str()
        .context("缺少归档名")
        .context(Status::Corrupt)?;
    safe(name)?;
    policy!(!name.contains('/'), "清单不得指定子路径");
    let total = m["total"]
        .as_u64()
        .context("缺少总长")
        .context(Status::Corrupt)?;
    let bytes = m["bytes"]
        .as_u64()
        .context("缺少分卷大小")
        .context(Status::Corrupt)?;
    ensure!(
        matches!(m["format"].as_str(), Some("zip" | "7z")),
        anyhow::anyhow!("归档格式字段无效").context(Status::Corrupt)
    );
    ensure!(
        m["sha256"]
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        anyhow::anyhow!("归档 SHA-256 字段无效").context(Status::Corrupt)
    );
    let count = check_count(total, bytes)?;
    let parts = m["parts"]
        .as_array()
        .context("缺少分卷列表")
        .context(Status::Corrupt)?;
    ensure!(
        parts.len() as u64 == count,
        anyhow::anyhow!("分卷数量错误").context(Status::Corrupt)
    );
    let mut zones = Vec::new();
    if let Some(z) = crate::motw::read_zone(&dir.join(MANIFEST))? {
        zones.push(z);
    }
    let mut plan = Vec::with_capacity(parts.len());
    for (j, part) in parts.iter().enumerate() {
        checkpoint(cancel)?;
        let i = j as u64 + 1;
        let filename = format!("{name}.{i:03}");
        safe(&filename)?;
        let size = bytes.min(total - (i - 1) * bytes);
        ensure!(
            part["index"] == i && part["name"] == filename && part["size"] == size,
            anyhow::anyhow!("分卷 {i} 序号、文件名或长度不符").context(Status::Corrupt)
        );
        let path = dir.join(filename);
        let part_meta =
            checked_path(&path, false).with_context(|| format!("缺少或无法打开第 {i} 卷"))?;
        ensure!(
            part_meta.len() == size,
            anyhow::anyhow!("第 {i} 卷长度不符").context(Status::Corrupt)
        );
        if let Some(z) = crate::motw::read_zone(&path)? {
            zones.push(z);
        }
        plan.push((path, size, &part["sha256"]));
    }
    let (parent_dir, target) = parent(output, total)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&parent_dir)?;
    let mut whole = Sha256::new();
    let mut buf = vec![0; 256 << 10];
    for (path, size, expected) in plan {
        checkpoint(cancel)?;
        let mut src = input(&path)?;
        let hash = transfer(
            &mut src,
            tmp.as_file_mut(),
            size,
            &mut whole,
            &mut buf,
            cancel,
        )?;
        if expected != &hash || src.metadata()?.len() != size {
            return Err(anyhow::anyhow!("分卷校验失败 {}", path.display()).context(Status::Corrupt));
        }
    }
    if m["sha256"] != crate::digest_hex(whole.finalize()) {
        return Err(anyhow::anyhow!("归档整体校验失败").context(Status::Corrupt));
    }
    ensure!(
        m["format"] == archive_type(tmp.as_file_mut(), total, cancel)?,
        anyhow::anyhow!("归档格式与清单不符").context(Status::Corrupt)
    );
    tmp.as_file().sync_all()?;
    if let Some(zone) = crate::motw::highest_zone(&zones) {
        let _ = crate::motw::write_zone(tmp.path(), &zone)?;
    }
    checkpoint(cancel)?;
    tmp.persist_noclobber(&target)?;
    Ok(())
}
