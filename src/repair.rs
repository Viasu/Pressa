//! Recover verified unencrypted ZIP members to a fresh, independently tested archive.
//! With no usable directory, advance by local record lengths only. Never hunt for
//! magic bytes inside an untrusted payload or guess the extent of a descriptor.
use crate::{
    Archive, Source, Status, checkpoint,
    index::{MAX_FILE, MAX_ITEMS, MAX_RATIO, MAX_TOTAL},
    names::Header,
    safe,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::AtomicBool,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

struct Member {
    name: String,
    start: u64,
    packed: u64,
    size: u64,
    crc: u32,
    method: u16,
    dir: bool,
}

impl Member {
    fn read(
        file: &mut File,
        at: u64,
        limit: u64,
        central: Option<&zip::read::ZipFile<'_, File>>,
        label: &mut String,
        next: &mut Option<u64>,
    ) -> Result<Self> {
        file.seek(SeekFrom::Start(at))?;
        let mut fixed = [0; 30];
        file.read_exact(&mut fixed)?;
        ensure!(&fixed[..4] == b"PK\x03\x04", "本地头损坏，无法确定后续边界");
        let word = |i: usize| u16::from_le_bytes([fixed[i], fixed[i + 1]]);
        let dword = |i: usize| u32::from_le_bytes(fixed[i..i + 4].try_into().unwrap());
        let flags = word(6);
        let start = at + 30 + u64::from(word(26)) + u64::from(word(28));
        let mut crc = dword(14);
        let mut packed = u64::from(dword(18));
        let mut size = u64::from(dword(22));
        let local = Header::read(file, at, false)?;
        *label = local.name("auto")?.0.replace('\\', "/");
        let mut dir = label.ends_with('/');
        if let Some(z) = central {
            let h = Header::read(file, z.central_header_start(), true)?;
            ensure!(
                local.raw == h.raw
                    && h.utf8 == local.utf8
                    && local.method == h.method
                    && h.encrypted == local.encrypted
                    && (local.unicode.is_none() || local.unicode == h.unicode),
                "本地头与目录不一致"
            );
            *label = h.name("auto")?.0.replace('\\', "/");
            dir = z.is_dir() || label.ends_with('/');
            ensure!(!z.is_symlink() && !z.encrypted(), "链接或加密条目");
            if flags & 8 == 0 {
                ensure!(
                    crc == z.crc32()
                        && (packed == u32::MAX as u64 || packed == z.compressed_size())
                        && (size == u32::MAX as u64 || size == z.size()),
                    "本地头大小或 CRC 不一致"
                );
            }
            packed = z.compressed_size();
            size = z.size();
            crc = z.crc32();
        } else {
            ensure!(
                flags & 8 == 0 && packed != u32::MAX as u64 && size != u32::MAX as u64,
                "缺少可用目录，无法确定描述符或 ZIP64 边界"
            );
        }
        ensure!(start <= limit && packed <= limit - start, "条目被截断");
        *next = Some(start + packed);
        let name = if dir {
            label.strip_suffix('/').unwrap_or(label)
        } else {
            label
        };
        safe(name)?;
        ensure!(
            flags & !0x80e == 0 && !local.encrypted && matches!(local.method, 0 | 8),
            "加密或不支持的压缩方式"
        );
        ensure!(
            size <= MAX_FILE
                && packed <= MAX_FILE + (16 << 20)
                && size <= packed.saturating_mul(MAX_RATIO)
                && (!dir || size == 0),
            "条目超过限制或目录含数据"
        );
        Ok(Self {
            name: name.to_owned(),
            start,
            packed,
            size,
            crc,
            method: local.method,
            dir,
        })
    }

    // Check exact stream termination as well as the byte count. A truncated
    // DEFLATE stream can produce all the expected bytes but lack its end marker.
    fn verify(&self, file: &mut File, spool: &mut impl Write, cancel: &AtomicBool) -> Result<()> {
        file.seek(SeekFrom::Start(self.start))?;
        let mut src = file.take(self.packed);
        let mut input = vec![0; 65536];
        let mut output = vec![0; 65536];
        let mut hash = crc32fast::Hasher::new();
        let mut actual = 0;
        let mut decoder = flate2::Decompress::new(false);
        let mut remaining = &[][..];
        loop {
            checkpoint(cancel)?;
            if remaining.is_empty() {
                let n = src.read(&mut input)?;
                ensure!(n != 0 || src.limit() == 0, "压缩数据被截断");
                remaining = &input[..n];
            }
            let (chunk, end) = if self.method == 0 {
                let bytes = remaining;
                remaining = &[];
                (bytes, src.limit() == 0)
            } else {
                let before = (decoder.total_in(), decoder.total_out());
                let status =
                    decoder.decompress(remaining, &mut output, flate2::FlushDecompress::None)?;
                let consumed = (decoder.total_in() - before.0) as usize;
                let written = (decoder.total_out() - before.1) as usize;
                remaining = &remaining[consumed..];
                let end = status == flate2::Status::StreamEnd;
                ensure!(end || consumed + written > 0, "DEFLATE 数据不完整");
                (&output[..written], end)
            };
            actual += chunk.len() as u64;
            ensure!(actual <= self.size, "解压大小超出声明");
            hash.update(chunk);
            spool.write_all(chunk)?;
            if end {
                break;
            }
        }
        ensure!(
            remaining.is_empty()
                && src.limit() == 0
                && actual == self.size
                && hash.finalize() == self.crc,
            "长度或 CRC32 校验失败"
        );
        Ok(())
    }
}

fn conflict(seen: &BTreeMap<String, bool>, key: &str, dir: bool) -> bool {
    let prefix = format!("{key}/");
    seen.contains_key(key)
        || key
            .match_indices('/')
            .any(|(i, _)| seen.get(&key[..i]) == Some(&false))
        || (!dir
            && seen
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(k, _)| k.starts_with(&prefix)))
}

/// Returns a JSON list of the recovered names and a reason for every known loss.
/// A terminal local-header failure may hide further entries not listed by name.
pub fn repair(source: &Path, output: &Path, cancel: &AtomicBool) -> Result<Value> {
    checkpoint(cancel)?;
    policy!(!output.try_exists()?, "目标已存在");
    ensure!(
        output
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip")),
        "请选择新的 ZIP 输出路径"
    );
    let output_name = output
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的 ZIP 输出文件名")?;
    safe(output_name)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let target = parent.join(output_name);
    let source_meta = source.symlink_metadata()?;
    policy!(
        source_meta.is_file(),
        "拒绝链接或特殊文件 {}",
        source.display()
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        policy!(source_meta.file_attributes() & 0x400 == 0, "拒绝重解析点");
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1 | 4);
    }
    let mut file = options.open(source)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "需要普通 ZIP 文件");
    let original = Source {
        path: std::path::absolute(source)?,
        handle: same_file::Handle::from_file(file.try_clone()?)?,
        length: meta.len(),
        modified: meta.modified()?,
    };
    let mut archive = match ZipArchive::new(file.try_clone()?) {
        Ok(z) => Some(z),
        Err(zip::result::ZipError::InvalidArchive(_)) => None,
        Err(zip::result::ZipError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => None,
        Err(e) => return Err(e.into()),
    };
    let limit = archive
        .as_ref()
        .map_or(meta.len(), ZipArchive::central_directory_start);
    if let Some(z) = &archive {
        policy!(
            z.len() <= MAX_ITEMS && !z.has_duplicate_names(),
            "条目数量超限或重名"
        );
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    let mut writer = ZipWriter::new(tmp.as_file_mut());
    let mut recovered = Vec::new();
    let mut verified = Vec::new();
    let mut lost = Vec::new();
    let mut seen = BTreeMap::new();
    let mut total = 0u64;
    let mut next = Some(0u64);
    for i in 0.. {
        checkpoint(cancel)?;
        let mut label;
        let entry = if let Some(z) = archive.as_mut() {
            if i == z.len() {
                break;
            }
            label = z
                .name_for_index(i)
                .and_then(Result::ok)
                .map(|s| s.into_owned())
                .unwrap_or_else(|| format!("#{i}"));
            match z.by_index_raw(i) {
                Ok(raw) => Member::read(
                    &mut file,
                    raw.header_start(),
                    limit,
                    Some(&raw),
                    &mut label,
                    &mut next,
                ),
                Err(e) => Err(e.into()),
            }
        } else {
            let Some(at) = next.take() else { break };
            if at == limit {
                break;
            }
            file.seek(SeekFrom::Start(at))?;
            let mut magic = [0; 4];
            if limit - at >= 4 {
                file.read_exact(&mut magic)?;
                if &magic == b"PK\x01\x02" || &magic == b"PK\x05\x06" {
                    break;
                }
            }
            policy!(i < MAX_ITEMS, "条目数量超限");
            label = format!("@{at}");
            Member::read(&mut file, at, limit, None, &mut label, &mut next)
        };
        let mut spool = tempfile::spooled_tempfile_in(1 << 20, &parent);
        let result = entry.and_then(|m| {
            let key = m.name.to_lowercase();
            ensure!(!conflict(&seen, &key, m.dir), "路径冲突");
            let next_total = total.checked_add(m.size).context("总大小溢出")?;
            ensure!(next_total <= MAX_TOTAL, "总大小超限");
            m.verify(&mut file, &mut spool, cancel)?;
            total = next_total;
            seen.insert(key, m.dir);
            Ok(m)
        });
        let m = match result {
            Ok(m) => m,
            Err(e) => {
                checkpoint(cancel)?;
                if let Some(err) = e.downcast_ref::<io::Error>()
                    && err.kind() != io::ErrorKind::UnexpectedEof
                {
                    return Err(e);
                }
                lost.push(json!({"name":label,"reason":e.to_string()}));
                continue;
            }
        };
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        if m.dir {
            writer.add_directory(format!("{}/", m.name), opts)?;
        } else {
            writer.start_file(&m.name, opts.large_file(m.size >= u32::MAX as u64))?;
            spool.rewind()?;
            let mut buf = [0; 65536];
            loop {
                checkpoint(cancel)?;
                let n = spool.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
            }
        }
        verified.push((m.crc, m.size, m.dir));
        recovered.push(m.name);
    }
    ensure!(
        !recovered.is_empty(),
        anyhow::anyhow!("没有通过校验的 ZIP 条目").context(Status::Corrupt)
    );
    writer.finish()?.sync_all()?;
    let path = tmp.into_temp_path();
    let mut test = Archive::open_cancellable(&path, "auto", &HashMap::new(), cancel)?;
    ensure!(
        test.items().len() == recovered.len(),
        "修复后条目计数不一致"
    );
    for ((entry, name), expected) in test.items().iter().zip(&recovered).zip(verified) {
        ensure!(
            entry.name == *name && (entry.crc, entry.size, entry.dir) == expected,
            "修复后条目校验信息不一致"
        );
    }
    test.run_cancellable(None, cancel, |_| {})?;
    drop(test);
    original.check()?;
    let zone = crate::motw::read_zone(&original.path)?;
    let mut motw_warning = false;
    if let Some(z) = zone
        && !crate::motw::write_zone(&path, &z)?
    {
        motw_warning = true;
    }
    checkpoint(cancel)?;
    path.persist_noclobber(&target)?;
    let mut report = json!({"recovered":recovered,"lost":lost,"mode":if archive.is_some(){"central"}else{"local"}});
    if motw_warning {
        report["motw_warning"] = json!(true);
    }
    Ok(report)
}
