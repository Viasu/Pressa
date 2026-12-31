//! Pure-Rust ZIPX writer using XZ compression (method 95).
use super::{
    Entry, Status, checkpoint,
    index::{Index, MAX_FILE, MAX_ITEMS},
    safe,
};
use anyhow::{Context, Result, ensure};
use lzma_rust2::{XzOptions, XzWriter};
use rayon::prelude::*;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const SPOOL_LIMIT: usize = 1 << 20;
const ZIP64_LIMIT: u64 = 0xffff_ffff;
const ZIP64_ENTRIES_LIMIT: usize = 0xffff;
const METHOD_STORED: u16 = 0;
const METHOD_XZ: u16 = 95;
const VERSION_STORED: u16 = 20;
const VERSION_ZIP64: u16 = 45;
const VERSION_XZ: u16 = 63;
const FLAG_UTF8: u16 = 0x0800;

/// In-memory buffer up to `SPOOL_LIMIT`, then spills into a temp file in `dir`.
struct Spool<'a> {
    dir: &'a Path,
    inner: SpoolInner,
}

enum SpoolInner {
    Mem(Vec<u8>),
    Disk(File),
}

impl<'a> Spool<'a> {
    fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            inner: SpoolInner::Mem(Vec::new()),
        }
    }

    fn len(&mut self) -> io::Result<u64> {
        match &mut self.inner {
            SpoolInner::Mem(v) => Ok(v.len() as u64),
            SpoolInner::Disk(f) => Ok(f.metadata()?.len()),
        }
    }

    fn copy_to(&mut self, out: &mut impl Write, cancel: &AtomicBool) -> Result<()> {
        match &mut self.inner {
            SpoolInner::Mem(v) => {
                for chunk in v.chunks(64 << 10) {
                    checkpoint(cancel)?;
                    out.write_all(chunk).context(Status::Io)?;
                }
            }
            SpoolInner::Disk(f) => {
                f.seek(SeekFrom::Start(0)).context(Status::Io)?;
                let mut buf = [0u8; 64 << 10];
                loop {
                    checkpoint(cancel)?;
                    let n = f.read(&mut buf).context(Status::Io)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).context(Status::Io)?;
                }
            }
        }
        Ok(())
    }
}

impl Write for Spool<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            SpoolInner::Mem(v) => {
                if v.len().saturating_add(buf.len()) <= SPOOL_LIMIT {
                    v.extend_from_slice(buf);
                    return Ok(buf.len());
                }
                let mut f = tempfile::tempfile_in(self.dir)?;
                f.write_all(v)?;
                f.write_all(buf)?;
                self.inner = SpoolInner::Disk(f);
                Ok(buf.len())
            }
            SpoolInner::Disk(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            SpoolInner::Mem(_) => Ok(()),
            SpoolInner::Disk(f) => f.flush(),
        }
    }
}

struct PlannedItem {
    path: PathBuf,
    name: String,
    dir: bool,
    size: u64,
}

struct CompressedItem<'a> {
    name: String,
    dir: bool,
    method: u16,
    crc: u32,
    uncomp_size: u64,
    comp_size: u64,
    data: Option<Spool<'a>>,
}

struct CdRecord {
    name: String,
    dir: bool,
    version_needed: u16,
    flags: u16,
    method: u16,
    crc: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_offset: u64,
}

fn compress_item<'a>(
    item: &PlannedItem,
    spool_dir: &'a Path,
    cancel: &AtomicBool,
) -> Result<CompressedItem<'a>> {
    checkpoint(cancel)?;
    if item.dir || item.size == 0 {
        return Ok(CompressedItem {
            name: if item.dir && !item.name.ends_with('/') {
                format!("{}/", item.name)
            } else {
                item.name.clone()
            },
            dir: item.dir,
            method: METHOD_STORED,
            crc: 0,
            uncomp_size: 0,
            comp_size: 0,
            data: None,
        });
    }

    let mut file = File::open(&item.path).context(Status::Io)?;
    let meta = file.metadata().context(Status::Io)?;
    policy!(
        meta.is_file() && meta.len() == item.size,
        "源文件在打包期间发生变化"
    );

    let spool = Spool::new(spool_dir);
    let mut writer = XzWriter::new(spool, XzOptions::with_preset(3)).context(Status::Io)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 64 << 10];
    let mut read_total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!(super::Cancelled));
        }
        let n = file.read(&mut buf).context(Status::Io)?;
        if n == 0 {
            break;
        }
        read_total += n as u64;
        policy!(read_total <= item.size, "源文件在打包期间变大");
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).context(Status::Io)?;
    }
    policy!(read_total == item.size, "源文件在打包期间变小");
    let mut spool = writer.finish().context(Status::Io)?;
    let comp_size = spool.len().context(Status::Io)?;

    Ok(CompressedItem {
        name: item.name.clone(),
        dir: false,
        method: METHOD_XZ,
        crc: hasher.finalize(),
        uncomp_size: read_total,
        comp_size,
        data: Some(spool),
    })
}

fn write_zipx_entry(
    out: &mut File,
    mut item: CompressedItem<'_>,
    local_offset: u64,
    cancel: &AtomicBool,
) -> Result<CdRecord> {
    checkpoint(cancel)?;
    let flags = if item.name.is_ascii() { 0 } else { FLAG_UTF8 };
    let need_zip64_sizes = item.comp_size >= ZIP64_LIMIT || item.uncomp_size >= ZIP64_LIMIT;
    let version_needed = if item.method == METHOD_XZ {
        VERSION_XZ
    } else if need_zip64_sizes {
        VERSION_ZIP64
    } else {
        VERSION_STORED
    };

    let mut extra = Vec::new();
    if need_zip64_sizes {
        extra.extend_from_slice(&0x0001u16.to_le_bytes());
        extra.extend_from_slice(&16u16.to_le_bytes());
        extra.extend_from_slice(&item.uncomp_size.to_le_bytes());
        extra.extend_from_slice(&item.comp_size.to_le_bytes());
    }

    let name_bytes = item.name.as_bytes();
    ensure!(name_bytes.len() <= u16::MAX as usize, Status::Input);

    let comp_field = if need_zip64_sizes {
        u32::MAX
    } else {
        item.comp_size as u32
    };
    let uncomp_field = if need_zip64_sizes {
        u32::MAX
    } else {
        item.uncomp_size as u32
    };

    // Local File Header (PK\x03\x04)
    let mut lfh = Vec::with_capacity(30 + name_bytes.len() + extra.len());
    lfh.extend_from_slice(b"PK\x03\x04");
    lfh.extend_from_slice(&version_needed.to_le_bytes());
    lfh.extend_from_slice(&flags.to_le_bytes());
    lfh.extend_from_slice(&item.method.to_le_bytes());
    lfh.extend_from_slice(&0u16.to_le_bytes()); // DOS time
    lfh.extend_from_slice(&0u16.to_le_bytes()); // DOS date
    lfh.extend_from_slice(&item.crc.to_le_bytes());
    lfh.extend_from_slice(&comp_field.to_le_bytes());
    lfh.extend_from_slice(&uncomp_field.to_le_bytes());
    lfh.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    lfh.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    lfh.extend_from_slice(name_bytes);
    lfh.extend_from_slice(&extra);
    out.write_all(&lfh).context(Status::Io)?;

    if let Some(spool) = &mut item.data {
        spool.copy_to(out, cancel)?;
    }

    Ok(CdRecord {
        name: item.name,
        dir: item.dir,
        version_needed,
        flags,
        method: item.method,
        crc: item.crc,
        comp_size: item.comp_size,
        uncomp_size: item.uncomp_size,
        local_offset,
    })
}

pub fn write_zipx(
    out: &mut File,
    base: &Path,
    threads: usize,
    comment: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let comment_bytes = comment.as_bytes();
    ensure!(
        comment_bytes.len() <= u16::MAX as usize,
        anyhow::anyhow!("归档注释不能超过 65535 字节").context(Status::Input)
    );

    let parent = base.parent().context("cannot pack a filesystem root")?;
    let mut index = Index::default();
    let mut planned = Vec::new();
    for entry in walkdir::WalkDir::new(base).follow_links(false) {
        checkpoint(cancel)?;
        let entry = entry?;
        let name = entry
            .path()
            .strip_prefix(parent)?
            .to_str()
            .context("non Unicode path")?
            .replace('\\', "/");
        let dir = entry.file_type().is_dir();
        policy!(dir || entry.file_type().is_file(), "拒绝链接和特殊文件");
        safe(&name)?;
        let size = if dir {
            0
        } else {
            let meta = entry.metadata()?;
            policy!(meta.len() <= MAX_FILE, "只接受不超过 8 GiB 的普通文件");
            meta.len()
        };
        index.push(Entry {
            raw_name: Box::default(),
            name: name.clone(),
            enc: "utf-8",
            size,
            dir,
            crc: 0,
            zip_method: None,
        })?;
        policy!(planned.len() < MAX_ITEMS, "归档条目数超过上限");
        planned.push(PlannedItem {
            path: entry.path().to_path_buf(),
            name,
            dir,
            size,
        });
    }
    index.check_parents()?;

    let spool_dir = tempfile::tempdir_in(parent)
        .map(|d| d.keep())
        .unwrap_or_else(|_| parent.to_path_buf());
    let cleanup_dir = (spool_dir != parent).then(|| spool_dir.clone());

    let result = (|| -> Result<()> {
        let mut records = Vec::with_capacity(planned.len());
        let mut offset = 0u64;

        let workers = threads.clamp(1, 64);
        if workers > 1 && !base.is_file() {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .context("failed to build ZIPX thread pool")?;
            let batch_size = workers * 2;
            for chunk in planned.chunks(batch_size) {
                checkpoint(cancel)?;
                let compressed: Vec<Result<CompressedItem<'_>>> = pool.install(|| {
                    chunk
                        .par_iter()
                        .map(|item| compress_item(item, &spool_dir, cancel))
                        .collect()
                });
                for item in compressed {
                    let rec = write_zipx_entry(out, item?, offset, cancel)?;
                    offset = out.stream_position().context(Status::Io)?;
                    records.push(rec);
                }
            }
        } else {
            for item in &planned {
                let comp = compress_item(item, &spool_dir, cancel)?;
                let rec = write_zipx_entry(out, comp, offset, cancel)?;
                offset = out.stream_position().context(Status::Io)?;
                records.push(rec);
            }
        }

        let cd_offset = offset;
        let mut cd_size = 0u64;
        for rec in &records {
            checkpoint(cancel)?;
            let name_bytes = rec.name.as_bytes();
            let need_uncomp = rec.uncomp_size >= ZIP64_LIMIT;
            let need_comp = rec.comp_size >= ZIP64_LIMIT;
            let need_off = rec.local_offset >= ZIP64_LIMIT;
            let mut extra = Vec::new();
            if need_uncomp || need_comp || need_off {
                let mut payload = Vec::new();
                if need_uncomp {
                    payload.extend_from_slice(&rec.uncomp_size.to_le_bytes());
                }
                if need_comp {
                    payload.extend_from_slice(&rec.comp_size.to_le_bytes());
                }
                if need_off {
                    payload.extend_from_slice(&rec.local_offset.to_le_bytes());
                }
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&(payload.len() as u16).to_le_bytes());
                extra.extend_from_slice(&payload);
            }

            let ext_attr: u32 = if rec.dir { 0x10 } else { 0x20 };
            let comp_field = if need_comp {
                u32::MAX
            } else {
                rec.comp_size as u32
            };
            let uncomp_field = if need_uncomp {
                u32::MAX
            } else {
                rec.uncomp_size as u32
            };
            let off_field = if need_off {
                u32::MAX
            } else {
                rec.local_offset as u32
            };

            let mut cd = Vec::with_capacity(46 + name_bytes.len() + extra.len());
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&VERSION_XZ.to_le_bytes()); // version made by
            cd.extend_from_slice(&rec.version_needed.to_le_bytes());
            cd.extend_from_slice(&rec.flags.to_le_bytes());
            cd.extend_from_slice(&rec.method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // DOS time
            cd.extend_from_slice(&0u16.to_le_bytes()); // DOS date
            cd.extend_from_slice(&rec.crc.to_le_bytes());
            cd.extend_from_slice(&comp_field.to_le_bytes());
            cd.extend_from_slice(&uncomp_field.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&off_field.to_le_bytes());
            cd.extend_from_slice(name_bytes);
            cd.extend_from_slice(&extra);
            out.write_all(&cd).context(Status::Io)?;
            cd_size += cd.len() as u64;
        }

        let total_entries = records.len();
        let need_zip64_eocd = total_entries >= ZIP64_ENTRIES_LIMIT
            || cd_size >= ZIP64_LIMIT
            || cd_offset >= ZIP64_LIMIT;
        if need_zip64_eocd {
            let zip64_eocd_offset = cd_offset + cd_size;
            let mut z64 = Vec::with_capacity(56);
            z64.extend_from_slice(b"PK\x06\x06");
            z64.extend_from_slice(&44u64.to_le_bytes());
            z64.extend_from_slice(&VERSION_XZ.to_le_bytes());
            z64.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
            z64.extend_from_slice(&0u32.to_le_bytes());
            z64.extend_from_slice(&0u32.to_le_bytes());
            z64.extend_from_slice(&(total_entries as u64).to_le_bytes());
            z64.extend_from_slice(&(total_entries as u64).to_le_bytes());
            z64.extend_from_slice(&cd_size.to_le_bytes());
            z64.extend_from_slice(&cd_offset.to_le_bytes());
            out.write_all(&z64).context(Status::Io)?;

            let mut loc = Vec::with_capacity(20);
            loc.extend_from_slice(b"PK\x06\x07");
            loc.extend_from_slice(&0u32.to_le_bytes());
            loc.extend_from_slice(&zip64_eocd_offset.to_le_bytes());
            loc.extend_from_slice(&1u32.to_le_bytes());
            out.write_all(&loc).context(Status::Io)?;
        }

        let entries_field = total_entries.min(ZIP64_ENTRIES_LIMIT) as u16;
        let cd_size_field = cd_size.min(ZIP64_LIMIT) as u32;
        let cd_offset_field = cd_offset.min(ZIP64_LIMIT) as u32;
        let mut eocd = Vec::with_capacity(22 + comment_bytes.len());
        eocd.extend_from_slice(b"PK\x05\x06");
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&entries_field.to_le_bytes());
        eocd.extend_from_slice(&entries_field.to_le_bytes());
        eocd.extend_from_slice(&cd_size_field.to_le_bytes());
        eocd.extend_from_slice(&cd_offset_field.to_le_bytes());
        eocd.extend_from_slice(&(comment_bytes.len() as u16).to_le_bytes());
        eocd.extend_from_slice(comment_bytes);
        out.write_all(&eocd).context(Status::Io)?;
        out.flush().context(Status::Io)?;
        Ok(())
    })();

    if let Some(dir) = cleanup_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use zip::ZipArchive;

    #[test]
    fn writes_valid_zipx_with_xz_method_95_and_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("资料");
        fs::create_dir_all(src.join("empty_dir")).unwrap();
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("empty.txt"), b"").unwrap();
        let body = "你好 ZIPX XZ! ".repeat(500);
        fs::write(src.join("sub").join("中文.txt"), body.as_bytes()).unwrap();

        let out_path = tmp.path().join("out.zipx");
        let mut out = File::create(&out_path).unwrap();
        let cancel = AtomicBool::new(false);
        write_zipx(&mut out, &src, 4, "zipx comment 测试", &cancel).unwrap();

        let mut archive = ZipArchive::new(File::open(&out_path).unwrap()).unwrap();
        assert_eq!(archive.comment(), "zipx comment 测试".as_bytes());

        let mut saw_empty = false;
        let mut saw_empty_dir = false;
        let mut saw_cjk = false;
        for i in 0..archive.len() {
            let mut raw = archive.by_index_raw(i).unwrap();
            let name = raw.name().unwrap().to_string();
            if name.ends_with("empty_dir/") {
                saw_empty_dir = true;
                assert_eq!(raw.compression(), zip::CompressionMethod::Stored);
            } else if name.ends_with("empty.txt") {
                saw_empty = true;
                assert_eq!(raw.compression(), zip::CompressionMethod::Stored);
            } else if name.ends_with("中文.txt") {
                saw_cjk = true;
                assert_eq!(raw.compression(), zip::CompressionMethod::XZ);
                let expected_crc = raw.crc32();
                let mut reader = lzma_rust2::XzReader::new_mem_limit(&mut raw, false, 128 * 1024);
                let mut decoded = Vec::new();
                reader.read_to_end(&mut decoded).unwrap();
                assert_eq!(decoded, body.as_bytes());
                assert_eq!(crc32fast::hash(&decoded), expected_crc);
            }
        }
        assert!(saw_empty && saw_empty_dir && saw_cjk);
    }
}
