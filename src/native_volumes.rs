//! Split and join multi-disk ZIP, numbered ZIP byte slices, and numbered 7Z archives.
use crate::{Status, checkpoint, motw, safe, transaction};
use anyhow::{Context, Result, anyhow};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

pub const MIN_NATIVE_VOLUME_BYTES: u64 = 64 << 10;
pub const MAX_NATIVE_PARTS: u64 = 9_999;

const RESERVE_BYTES: u64 = 64 << 20;
const CHUNK_BYTES: usize = 64 << 10;
const SEVEN_MAGIC: &[u8; 6] = b"7z\xbc\xaf\x27\x1c";
const ZIP_SPLIT_SIG: &[u8; 4] = b"PK\x07\x08";
const ZIP_LOCAL_SIG: &[u8; 4] = b"PK\x03\x04";
const ZIP_CD_SIG: &[u8; 4] = b"PK\x01\x02";
const ZIP_EOCD_SIG: &[u8; 4] = b"PK\x05\x06";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeKind {
    Zip,
    SevenZip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeVolumeSet {
    pub kind: NativeKind,
    pub parts: Vec<PathBuf>,
    pub total_bytes: u64,
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

fn checked_regular(path: &Path) -> Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    policy!(m.is_file(), "拒绝链接或特殊文件 {}", path.display());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        policy!(m.file_attributes() & 0x400 == 0, "拒绝重解析点");
    }
    Ok(m)
}

fn open_input(path: &Path) -> Result<File> {
    checked_regular(path)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    let f = options.open(path)?;
    policy!(f.metadata()?.is_file(), "普通文件已被替换");
    Ok(f)
}

fn parse_zone_id(text: &str) -> u32 {
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("ZoneId=")
            && let Ok(id) = rest.trim().parse::<u32>()
        {
            return id;
        }
    }
    0
}

fn propagate_highest_motw(parts: &[PathBuf], output: &Path) -> Result<()> {
    let mut best: Option<(u32, String)> = None;
    for part in parts {
        if let Some(zone) = motw::read_zone(part)? {
            let id = parse_zone_id(&zone);
            if best.as_ref().is_none_or(|(prev, _)| id > *prev) {
                best = Some((id, zone));
            }
        }
    }
    if let Some((_, zone)) = best {
        let _ = motw::write_zone(output, &zone)?;
    }
    Ok(())
}

fn parse_seven_start_header(header: &[u8; 32]) -> Result<(u64, u64)> {
    if &header[..6] != SEVEN_MAGIC {
        return Err(anyhow!("无效的 7Z 签名").context(Status::Corrupt));
    }
    let start_crc = le32(header, 8);
    if crc32fast::hash(&header[12..32]) != start_crc {
        return Err(anyhow!("7Z 起始头 CRC 校验失败").context(Status::Corrupt));
    }
    Ok((le64(header, 12), le64(header, 20)))
}

struct Eocd {
    offset: u64,
    disk_number: u16,
    cd_start_disk: u16,
    entries_on_disk: u16,
    total_entries: u16,
    cd_size: u32,
    cd_offset: u32,
    comment: Vec<u8>,
}

fn read_eocd(f: &mut (impl Read + Seek), len: u64) -> Result<Eocd> {
    if len < 22 {
        return Err(anyhow!("ZIP 文件过短，缺少尾记录").context(Status::Corrupt));
    }
    let tail_len = len.min(65535 + 22) as usize;
    let mut tail = vec![0u8; tail_len];
    f.seek(SeekFrom::End(-(tail_len as i64)))?;
    f.read_exact(&mut tail).context(Status::Corrupt)?;
    let pos = (0..=tail_len - 22)
        .rev()
        .find(|&i| {
            tail[i..].starts_with(ZIP_EOCD_SIG)
                && i + 22 + usize::from(le16(&tail, i + 20)) == tail_len
        })
        .ok_or_else(|| anyhow!("ZIP 缺少完整尾记录").context(Status::Corrupt))?;
    let e = &tail[pos..];
    let comment_len = usize::from(le16(e, 20));
    Ok(Eocd {
        offset: len - tail_len as u64 + pos as u64,
        disk_number: le16(e, 4),
        cd_start_disk: le16(e, 6),
        entries_on_disk: le16(e, 8),
        total_entries: le16(e, 10),
        cd_size: le32(e, 12),
        cd_offset: le32(e, 16),
        comment: e[22..22 + comment_len].to_vec(),
    })
}

fn write_eocd(w: &mut impl Write, eocd: &Eocd) -> Result<()> {
    w.write_all(ZIP_EOCD_SIG)?;
    w.write_all(&eocd.disk_number.to_le_bytes())?;
    w.write_all(&eocd.cd_start_disk.to_le_bytes())?;
    w.write_all(&eocd.entries_on_disk.to_le_bytes())?;
    w.write_all(&eocd.total_entries.to_le_bytes())?;
    w.write_all(&eocd.cd_size.to_le_bytes())?;
    w.write_all(&eocd.cd_offset.to_le_bytes())?;
    w.write_all(&(eocd.comment.len() as u16).to_le_bytes())?;
    w.write_all(&eocd.comment)?;
    Ok(())
}

fn has_zip64_locator(f: &mut File, eocd_offset: u64) -> Result<bool> {
    if eocd_offset < 20 {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(eocd_offset - 20))?;
    let mut loc = [0u8; 20];
    f.read_exact(&mut loc)?;
    Ok(loc.starts_with(b"PK\x06\x07"))
}

fn ensure_space_for(out_dir: &Path, needed: u64) -> Result<(PathBuf, PathBuf)> {
    let name = out_dir
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的输出目录名")?;
    safe(name)?;
    policy!(!out_dir.try_exists()?, "目标已存在: {}", out_dir.display());
    let parent = out_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let need = needed.saturating_add(RESERVE_BYTES);
    policy!(transaction::available(&parent)? >= need, "磁盘空间不足");
    Ok((parent.clone(), parent.join(name)))
}

fn zip_part_name(stem: &str, disk_index: u16) -> String {
    format!("{stem}.z{:02}", disk_index + 1)
}

fn seven_part_name(base_name: &str, index: u64) -> String {
    format!("{base_name}.{:03}", index + 1)
}

fn copy_exact_stream(
    src: &mut File,
    dst: &mut impl Write,
    mut remaining: u64,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<()> {
    while remaining > 0 {
        checkpoint(cancel)?;
        let want = remaining.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..want]).context(Status::Corrupt)?;
        dst.write_all(&buf[..want])?;
        remaining -= want as u64;
    }
    Ok(())
}

fn split_seven(
    src: &mut File,
    source_len: u64,
    base_name: &str,
    stage: &Path,
    volume_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    policy!(volume_bytes > 0, "分卷大小必须大于 0");
    if source_len < 32 {
        return Err(anyhow!("7Z 文件过短").context(Status::Corrupt));
    }
    src.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 32];
    src.read_exact(&mut header).context(Status::Corrupt)?;
    let (next_off, next_size) = parse_seven_start_header(&header)?;
    let expected = next_off
        .checked_add(next_size)
        .and_then(|v| v.checked_add(32))
        .ok_or_else(|| anyhow!("7Z 头尺寸溢出").context(Status::Corrupt))?;
    if expected != source_len {
        return Err(anyhow!("7Z 文件长度与起始头不匹配").context(Status::Corrupt));
    }
    let count = source_len.div_ceil(volume_bytes);
    policy!(count <= MAX_NATIVE_PARTS, "分卷数量超过上限");

    src.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut parts = Vec::with_capacity(count as usize);
    let mut remaining = source_len;
    for idx in 0..count {
        let part_name = seven_part_name(base_name, idx);
        let path = stage.join(part_name);
        let mut out = File::create_new(&path)?;
        let take = remaining.min(volume_bytes);
        copy_exact_stream(src, &mut out, take, cancel, &mut buf)?;
        out.sync_all()?;
        remaining -= take;
        parts.push(path);
    }
    Ok(parts)
}

struct ZipSplitWriter<'a> {
    stage: &'a Path,
    stem: &'a str,
    volume_bytes: u64,
    disk: u16,
    pos: u64,
    file: File,
    parts: Vec<PathBuf>,
}

impl<'a> ZipSplitWriter<'a> {
    fn new(stage: &'a Path, stem: &'a str, volume_bytes: u64) -> Result<Self> {
        let first_path = stage.join(zip_part_name(stem, 0));
        let mut file = File::create_new(&first_path)?;
        file.write_all(ZIP_SPLIT_SIG)?;
        Ok(Self {
            stage,
            stem,
            volume_bytes,
            disk: 0,
            pos: 4,
            file,
            parts: vec![first_path],
        })
    }

    fn rotate(&mut self) -> Result<()> {
        policy!(
            u64::from(self.disk) + 1 < MAX_NATIVE_PARTS,
            "分卷数量超过上限"
        );
        self.file.sync_all()?;
        self.disk = self
            .disk
            .checked_add(1)
            .ok_or_else(|| anyhow!("ZIP 分卷数超过 65535").context(Status::Policy))?;
        let next_path = self.stage.join(zip_part_name(self.stem, self.disk));
        self.file = File::create_new(&next_path)?;
        self.pos = 0;
        self.parts.push(next_path);
        Ok(())
    }

    fn ensure_contiguous(&mut self, needed: u64) -> Result<()> {
        if self.pos > 0 && self.pos.saturating_add(needed) > self.volume_bytes {
            self.rotate()?;
        }
        Ok(())
    }

    fn write_all_spanning(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let room = self.volume_bytes.saturating_sub(self.pos);
            if room == 0 {
                self.rotate()?;
                continue;
            }
            let take = bytes.len().min(room as usize);
            self.file.write_all(&bytes[..take])?;
            self.pos += take as u64;
            bytes = &bytes[take..];
        }
        Ok(())
    }

    fn copy_spanning(
        &mut self,
        src: &mut File,
        mut remaining: u64,
        cancel: &AtomicBool,
        buf: &mut [u8],
    ) -> Result<()> {
        while remaining > 0 {
            checkpoint(cancel)?;
            let room = self.volume_bytes.saturating_sub(self.pos);
            if room == 0 {
                self.rotate()?;
                continue;
            }
            let take = remaining.min(room).min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..take]).context(Status::Corrupt)?;
            self.file.write_all(&buf[..take])?;
            self.pos += take as u64;
            remaining -= take as u64;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<PathBuf>> {
        self.file.sync_all()?;
        drop(self.file);
        let final_name = format!("{}.zip", self.stem);
        let final_path = self.stage.join(final_name);
        let last = self.parts.pop().context("missing final zip part")?;
        fs::rename(&last, &final_path)?;
        self.parts.push(final_path);
        Ok(self.parts)
    }
}

struct CdEntry {
    raw: Vec<u8>,
    local_offset: u64,
    new_disk: u16,
    new_offset: u32,
}

fn split_zip(
    src: &mut File,
    source_len: u64,
    stem: &str,
    stage: &Path,
    volume_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    policy!(
        volume_bytes >= MIN_NATIVE_VOLUME_BYTES,
        "ZIP 分卷大小不得小于 {MIN_NATIVE_VOLUME_BYTES} 字节"
    );
    let eocd = read_eocd(src, source_len)?;
    policy!(
        eocd.disk_number == 0
            && eocd.cd_start_disk == 0
            && eocd.entries_on_disk == eocd.total_entries,
        "拒绝拆分已分卷的 ZIP"
    );
    policy!(
        !has_zip64_locator(src, eocd.offset)?,
        "暂不支持原生拆分 ZIP64"
    );
    let cd_start = u64::from(eocd.cd_offset);
    let cd_end = cd_start
        .checked_add(u64::from(eocd.cd_size))
        .ok_or_else(|| anyhow!("ZIP 中央目录偏移溢出").context(Status::Corrupt))?;
    if cd_end > eocd.offset {
        return Err(anyhow!("ZIP 中央目录越界").context(Status::Corrupt));
    }

    // Single-volume shortcut: no split signature.
    if source_len <= volume_bytes {
        let single_path = stage.join(format!("{stem}.zip"));
        src.seek(SeekFrom::Start(0))?;
        let mut out = File::create_new(&single_path)?;
        let mut buf = vec![0u8; CHUNK_BYTES];
        copy_exact_stream(src, &mut out, source_len, cancel, &mut buf)?;
        out.sync_all()?;
        return Ok(vec![single_path]);
    }

    // Read all CD records.
    src.seek(SeekFrom::Start(cd_start))?;
    let mut entries = Vec::with_capacity(usize::from(eocd.total_entries));
    for _ in 0..eocd.total_entries {
        checkpoint(cancel)?;
        let mut fixed = [0u8; 46];
        src.read_exact(&mut fixed).context(Status::Corrupt)?;
        if &fixed[..4] != ZIP_CD_SIG {
            return Err(anyhow!("ZIP 中央目录签名无效").context(Status::Corrupt));
        }
        let name_len = usize::from(le16(&fixed, 28));
        let extra_len = usize::from(le16(&fixed, 30));
        let comment_len = usize::from(le16(&fixed, 32));
        let mut raw = Vec::with_capacity(46 + name_len + extra_len + comment_len);
        raw.extend_from_slice(&fixed);
        raw.resize(46 + name_len + extra_len + comment_len, 0);
        src.read_exact(&mut raw[46..]).context(Status::Corrupt)?;
        let local_offset = u64::from(le32(&fixed, 42));
        entries.push(CdEntry {
            raw,
            local_offset,
            new_disk: 0,
            new_offset: 0,
        });
    }

    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| entries[i].local_offset);

    let mut writer = ZipSplitWriter::new(stage, stem, volume_bytes)?;
    let mut buf = vec![0u8; CHUNK_BYTES];

    for (pos, &idx) in order.iter().enumerate() {
        checkpoint(cancel)?;
        let start = entries[idx].local_offset;
        let end = if pos + 1 < order.len() {
            entries[order[pos + 1]].local_offset
        } else {
            cd_start
        };
        if end < start || end > cd_start {
            return Err(anyhow!("ZIP 本地条目边界无效").context(Status::Corrupt));
        }
        src.seek(SeekFrom::Start(start))?;
        let mut lfh = [0u8; 30];
        src.read_exact(&mut lfh).context(Status::Corrupt)?;
        if &lfh[..4] != ZIP_LOCAL_SIG {
            return Err(anyhow!("ZIP 本地头签名无效").context(Status::Corrupt));
        }
        let name_len = usize::from(le16(&lfh, 26));
        let extra_len = usize::from(le16(&lfh, 28));
        let hdr_total = 30u64 + name_len as u64 + extra_len as u64;
        if start + hdr_total > end {
            return Err(anyhow!("ZIP 本地头越界").context(Status::Corrupt));
        }
        writer.ensure_contiguous(hdr_total)?;
        entries[idx].new_disk = writer.disk;
        entries[idx].new_offset = u32::try_from(writer.pos)
            .map_err(|_| anyhow!("ZIP 偏移溢出").context(Status::Policy))?;

        let mut hdr_rest = vec![0u8; name_len + extra_len];
        src.read_exact(&mut hdr_rest).context(Status::Corrupt)?;
        writer.write_all_spanning(&lfh)?;
        writer.write_all_spanning(&hdr_rest)?;
        let payload_len = end - (start + hdr_total);
        writer.copy_spanning(src, payload_len, cancel, &mut buf)?;
    }

    // Write Central Directory records.
    let mut cd_start_disk = writer.disk;
    let mut cd_offset = writer.pos;
    let mut entries_on_last_disk: u16 = 0;
    let mut cd_size: u64 = 0;
    for (i, entry) in entries.iter_mut().enumerate() {
        let rec_len = entry.raw.len() as u64;
        let prev_disk = writer.disk;
        writer.ensure_contiguous(rec_len)?;
        if i == 0 {
            cd_start_disk = writer.disk;
            cd_offset = writer.pos;
        }
        if writer.disk != prev_disk {
            entries_on_last_disk = 0;
        }
        entry.raw[34..36].copy_from_slice(&entry.new_disk.to_le_bytes());
        entry.raw[42..46].copy_from_slice(&entry.new_offset.to_le_bytes());
        writer.write_all_spanning(&entry.raw)?;
        entries_on_last_disk += 1;
        cd_size += rec_len;
    }

    // Write EOCD on final disk.
    let eocd_len = 22u64 + eocd.comment.len() as u64;
    let prev_disk = writer.disk;
    writer.ensure_contiguous(eocd_len)?;
    if writer.disk != prev_disk {
        entries_on_last_disk = 0;
    }
    let out_eocd = Eocd {
        offset: 0,
        disk_number: writer.disk,
        cd_start_disk,
        entries_on_disk: entries_on_last_disk,
        total_entries: eocd.total_entries,
        cd_size: u32::try_from(cd_size)
            .map_err(|_| anyhow!("ZIP 中央目录过大").context(Status::Policy))?,
        cd_offset: u32::try_from(cd_offset)
            .map_err(|_| anyhow!("ZIP 中央目录偏移溢出").context(Status::Policy))?,
        comment: eocd.comment,
    };
    let mut eocd_buf = Vec::with_capacity(eocd_len as usize);
    write_eocd(&mut eocd_buf, &out_eocd)?;
    writer.write_all_spanning(&eocd_buf)?;
    writer.finish()
}

pub fn split_native(
    source: &Path,
    out_dir: &Path,
    volume_bytes: u64,
    cancel: &AtomicBool,
) -> Result<NativeVolumeSet> {
    checkpoint(cancel)?;
    let meta = checked_regular(source)?;
    let source_len = meta.len();
    let (parent, resolved_out) = ensure_space_for(out_dir, source_len)?;
    let mut src = open_input(source)?;
    let mut magic = [0u8; 6];
    let n = src.read(&mut magic)?;
    src.seek(SeekFrom::Start(0))?;

    let stage = tempfile::tempdir_in(&parent)?;
    let base_name = source
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的源文件名称")?;

    let (kind, staged_parts) = if n >= 6 && &magic == SEVEN_MAGIC {
        let parts = split_seven(
            &mut src,
            source_len,
            base_name,
            stage.path(),
            volume_bytes,
            cancel,
        )?;
        (NativeKind::SevenZip, parts)
    } else if n >= 4
        && (magic.starts_with(ZIP_LOCAL_SIG)
            || magic.starts_with(ZIP_EOCD_SIG)
            || magic.starts_with(b"PK\x06\x06"))
    {
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .context("无效的 ZIP 文件名")?;
        let parts = split_zip(
            &mut src,
            source_len,
            stem,
            stage.path(),
            volume_bytes,
            cancel,
        )?;
        (NativeKind::Zip, parts)
    } else {
        return Err(anyhow!("仅支持原生拆分 ZIP 或 7Z 文件").context(Status::Policy));
    };

    let zone = motw::read_zone(source)?;
    if let Some(zone) = zone {
        for part in &staged_parts {
            let _ = motw::write_zone(part, &zone)?;
        }
    }

    checkpoint(cancel)?;
    transaction::publish(stage.path(), &resolved_out)?;
    let final_parts: Vec<PathBuf> = staged_parts
        .into_iter()
        .map(|p| resolved_out.join(p.file_name().unwrap()))
        .collect();
    let total_bytes = final_parts.iter().try_fold(0u64, |acc, p| -> Result<u64> {
        Ok(acc.saturating_add(p.metadata()?.len()))
    })?;
    Ok(NativeVolumeSet {
        kind,
        parts: final_parts,
        total_bytes,
    })
}

enum PartName<'a> {
    Numbered(NativeKind, &'a str, u64),
    ZipDisk(&'a str, u64),
    ZipFinal(&'a str),
}

fn ordinal(digits: &str, min_width: usize) -> Option<u64> {
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    (value > 0 && digits == format!("{value:0min_width$}")).then_some(value)
}

fn part_name(name: &str) -> Option<PartName<'_>> {
    let (base, ext) = name.rsplit_once('.')?;
    if base.is_empty() {
        return None;
    }
    if ext.eq_ignore_ascii_case("zip") {
        return Some(PartName::ZipFinal(base));
    }
    if let Some(digits) = ext.strip_prefix(['z', 'Z']) {
        return Some(PartName::ZipDisk(base, ordinal(digits, 2)?));
    }
    let (_, suffix) = base.rsplit_once('.')?;
    let kind = if suffix.eq_ignore_ascii_case("zip") {
        NativeKind::Zip
    } else if suffix.eq_ignore_ascii_case("7z") {
        NativeKind::SevenZip
    } else {
        return None;
    };
    Some(PartName::Numbered(kind, base, ordinal(ext, 3)?))
}

fn split_marker_len(part: &Path) -> Result<u64> {
    let mut sig = [0u8; 4];
    open_input(part)?
        .read_exact(&mut sig)
        .context(Status::Corrupt)?;
    match &sig {
        ZIP_SPLIT_SIG => Ok(4),
        ZIP_LOCAL_SIG => Ok(0),
        _ => Err(anyhow!("ZIP 首分卷缺少分卷签名或文件头").context(Status::Corrupt)),
    }
}

fn validate_contiguous(set: &NativeVolumeSet) -> Result<()> {
    let mut reader = MultiVolumeReader::open(&set.parts)?;
    match set.kind {
        NativeKind::Zip => {
            let eocd = read_eocd(&mut reader, set.total_bytes)?;
            if eocd.disk_number != 0 || eocd.cd_start_disk != 0 {
                return Err(anyhow!("ZIP 字节分片必须包含单盘 ZIP").context(Status::Corrupt));
            }
            zip::ZipArchive::new(reader).context(Status::Corrupt)?;
        }
        NativeKind::SevenZip => {
            let mut header = [0u8; 32];
            reader.read_exact(&mut header).context(Status::Corrupt)?;
            let (next_offset, next_size) = parse_seven_start_header(&header)?;
            let next_header = next_offset.checked_add(32).context(Status::Corrupt)?;
            if next_header.checked_add(next_size) != Some(set.total_bytes) {
                return Err(anyhow!("7Z 分卷缺失或截断").context(Status::Corrupt));
            }
        }
    }
    Ok(())
}

pub fn discover_native(selected: &Path) -> Result<NativeVolumeSet> {
    checked_regular(selected)?;
    let dir = selected
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = selected
        .file_name()
        .and_then(|s| s.to_str())
        .context(Status::Input)?;
    let (kind, base, numbered) = match part_name(name) {
        Some(PartName::Numbered(kind, base, _)) => (kind, base, true),
        Some(PartName::ZipDisk(base, _) | PartName::ZipFinal(base)) => {
            (NativeKind::Zip, base, false)
        }
        None => return Err(anyhow!("无法识别的原生分卷文件名: {name}").context(Status::Input)),
    };

    let mut parts_by_number = BTreeMap::new();
    let mut last = None;
    let mut total_bytes = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(part_name) else {
            continue;
        };
        let ordinal = match name {
            PartName::Numbered(k, stem, n)
                if numbered && kind == k && stem.eq_ignore_ascii_case(base) =>
            {
                Some(n)
            }
            PartName::ZipDisk(stem, n) if !numbered && stem.eq_ignore_ascii_case(base) => Some(n),
            PartName::ZipFinal(stem) if !numbered && stem.eq_ignore_ascii_case(base) => None,
            _ => continue,
        };
        let path = entry.path();
        let len = checked_regular(&path)?.len();
        if len == 0 || ordinal.is_some_and(|n| n > MAX_NATIVE_PARTS) {
            return Err(
                anyhow!("空分卷或卷号超出范围: {}", path.display()).context(Status::Corrupt)
            );
        }
        total_bytes = total_bytes.checked_add(len).context(Status::Corrupt)?;
        let duplicate = match ordinal {
            Some(n) => parts_by_number.insert(n, path).is_some(),
            None => last.replace(path).is_some(),
        };
        if duplicate {
            return Err(anyhow!("分卷编号或名称重复: {base}").context(Status::Corrupt));
        }
    }

    let expected_count = if numbered {
        parts_by_number
            .last_key_value()
            .map(|(&n, _)| n)
            .context(Status::Corrupt)?
    } else {
        let zip = last
            .as_ref()
            .with_context(|| format!("缺少 ZIP 末分卷: {base}.zip"))
            .context(Status::Corrupt)?;
        let mut file = open_input(zip)?;
        let len = file.metadata()?.len();
        let eocd = read_eocd(&mut file, len)?;
        if eocd.disk_number != 0 && has_zip64_locator(&mut file, eocd.offset)? {
            return Err(anyhow!("暂不支持 ZIP64 多盘 ZIP").context(Status::Policy));
        }
        if eocd.cd_start_disk > eocd.disk_number || u64::from(eocd.disk_number) >= MAX_NATIVE_PARTS
        {
            return Err(anyhow!("无效的 ZIP 多盘目录").context(Status::Corrupt));
        }
        u64::from(eocd.disk_number)
    };
    let mut parts = Vec::with_capacity(expected_count as usize + usize::from(!numbered));
    for n in 1..=expected_count {
        let part = parts_by_number
            .remove(&n)
            .with_context(|| format!("缺少分卷 {base} #{n}"))
            .context(Status::Corrupt)?;
        parts.push(part);
    }
    if !parts_by_number.is_empty() {
        return Err(anyhow!("检测到多余分卷: {base}").context(Status::Corrupt));
    }
    if let Some(last) = last {
        if let Some(first) = parts.first() {
            split_marker_len(first)?;
        }
        parts.push(last);
    }
    let set = NativeVolumeSet {
        kind,
        parts,
        total_bytes,
    };
    if numbered {
        validate_contiguous(&set)?;
    }
    Ok(set)
}

struct DiskCursor {
    files: Vec<(File, u64)>,
    disk: usize,
    pos: u64,
}

impl DiskCursor {
    fn new(parts: &[PathBuf], disk: usize, pos: u64) -> Result<Self> {
        let mut files = Vec::with_capacity(parts.len());
        for p in parts {
            let meta = checked_regular(p)?;
            let f = open_input(p)?;
            files.push((f, meta.len()));
        }
        let mut c = Self { files, disk, pos };
        c.seek_current()?;
        Ok(c)
    }

    fn seek_current(&mut self) -> Result<()> {
        if self.disk < self.files.len() {
            self.files[self.disk].0.seek(SeekFrom::Start(self.pos))?;
        }
        Ok(())
    }

    fn read_exact_spanning(&mut self, mut out: &mut [u8]) -> Result<()> {
        while !out.is_empty() {
            if self.disk >= self.files.len() {
                return Err(anyhow!("ZIP 分卷数据截断").context(Status::Corrupt));
            }
            let len = self.files[self.disk].1;
            if self.pos >= len {
                self.disk += 1;
                self.pos = 0;
                self.seek_current()?;
                continue;
            }
            let take = (len - self.pos).min(out.len() as u64) as usize;
            self.files[self.disk]
                .0
                .read_exact(&mut out[..take])
                .context(Status::Corrupt)?;
            self.pos += take as u64;
            out = &mut out[take..];
        }
        Ok(())
    }
}

pub fn join_native(first_or_last: &Path, output: &Path, cancel: &AtomicBool) -> Result<NativeKind> {
    checkpoint(cancel)?;
    let set = discover_native(first_or_last)?;
    join_set(&set, output, cancel)?;
    Ok(set.kind)
}

pub(crate) fn prepare_open(
    selected: &Path,
    cancel: &AtomicBool,
) -> Result<Option<(tempfile::TempDir, PathBuf)>> {
    let Some(name) = selected
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(part_name)
    else {
        return Ok(None);
    };
    if let PartName::ZipFinal(_) = name {
        let mut file = File::open(selected)?;
        let len = file.metadata()?.len();
        if !read_eocd(&mut file, len)
            .is_ok_and(|e| e.disk_number != 0 && u64::from(e.disk_number) < MAX_NATIVE_PARTS)
        {
            return Ok(None);
        }
    }
    let set = discover_native(selected)?;
    let logical = match name {
        PartName::Numbered(_, _, _) => set.parts[0]
            .file_stem()
            .and_then(|s| s.to_str())
            .context(Status::Input)?,
        PartName::ZipDisk(_, _) | PartName::ZipFinal(_) => set
            .parts
            .last()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .context(Status::Input)?,
    };
    safe(logical)?;
    let storage = tempfile::Builder::new()
        .prefix("pinezip-volumes-")
        .tempdir()?;
    let path = storage.path().join(logical);
    join_set(&set, &path, cancel)?;
    Ok(Some((storage, path)))
}

fn join_set(set: &NativeVolumeSet, output: &Path, cancel: &AtomicBool) -> Result<()> {
    checkpoint(cancel)?;
    policy!(!output.try_exists()?, "目标已存在: {}", output.display());
    let file_name = output
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的输出文件名")?;
    safe(file_name)?;
    let out_parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let need = set.total_bytes.saturating_add(RESERVE_BYTES);
    policy!(transaction::available(&out_parent)? >= need, "磁盘空间不足");

    let mut tmp = tempfile::NamedTempFile::new_in(&out_parent)?;
    let mut buf = vec![0u8; CHUNK_BYTES];

    let first_name = set.parts[0]
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(part_name);
    if set.parts.len() == 1 || matches!(first_name, Some(PartName::Numbered(..))) {
        for part in &set.parts {
            let mut f = open_input(part)?;
            let len = f.metadata()?.len();
            copy_exact_stream(&mut f, tmp.as_file_mut(), len, cancel, &mut buf)?;
        }
        if tmp.as_file().metadata()?.len() != set.total_bytes {
            return Err(anyhow!("分卷在合并期间发生变化").context(Status::Corrupt));
        }
    } else {
        let last_path = set.parts.last().unwrap();
        let last_len = last_path.metadata()?.len();
        let mut last_f = open_input(last_path)?;
        let eocd = read_eocd(&mut last_f, last_len)?;
        let cd_start_disk = usize::from(eocd.cd_start_disk);
        let cd_offset = u64::from(eocd.cd_offset);
        if cd_start_disk >= set.parts.len() {
            return Err(anyhow!("ZIP 分卷中央目录盘号无效").context(Status::Corrupt));
        }

        let marker_len = split_marker_len(&set.parts[0])?;
        // Map input disk offsets after stripping the optional split marker.
        let mut base_offsets = Vec::with_capacity(set.parts.len());
        let mut lengths = Vec::with_capacity(set.parts.len());
        let mut running = 0u64;
        for (i, p) in set.parts.iter().enumerate() {
            let len = p.metadata()?.len();
            base_offsets.push(running);
            lengths.push(len);
            let effective = if i == 0 {
                len.checked_sub(marker_len).context(Status::Corrupt)?
            } else {
                len
            };
            running = running.checked_add(effective).context(Status::Corrupt)?;
        }
        if running.checked_add(marker_len) != Some(set.total_bytes) {
            return Err(anyhow!("分卷在合并期间发生变化").context(Status::Corrupt));
        }
        let map_offset = |disk: usize, off: u64| -> Result<u64> {
            if disk >= base_offsets.len() || off >= lengths[disk] {
                return Err(anyhow!("ZIP 分卷条目盘号越界").context(Status::Corrupt));
            }
            if disk == 0 {
                let adj = off.checked_sub(marker_len).context(Status::Corrupt)?;
                Ok(base_offsets[0] + adj)
            } else {
                Ok(base_offsets[disk] + off)
            }
        };

        // Stream all data bytes up to (cd_start_disk, cd_offset).
        for (i, p) in set.parts.iter().enumerate().take(cd_start_disk + 1) {
            let len = p.metadata()?.len();
            let mut f = open_input(p)?;
            let start = if i == 0 { marker_len } else { 0 };
            let end = if i == cd_start_disk { cd_offset } else { len };
            if end < start || end > len {
                return Err(anyhow!("ZIP 分卷中央目录偏移无效").context(Status::Corrupt));
            }
            f.seek(SeekFrom::Start(start))?;
            copy_exact_stream(&mut f, tmp.as_file_mut(), end - start, cancel, &mut buf)?;
        }

        let new_cd_offset = tmp.as_file_mut().stream_position()?;
        let mut cursor = DiskCursor::new(&set.parts, cd_start_disk, cd_offset)?;
        let mut new_cd_size = 0u64;
        for _ in 0..eocd.total_entries {
            checkpoint(cancel)?;
            let mut fixed = [0u8; 46];
            cursor.read_exact_spanning(&mut fixed)?;
            if &fixed[..4] != ZIP_CD_SIG {
                return Err(anyhow!("ZIP 分卷中央目录签名无效").context(Status::Corrupt));
            }
            let name_len = usize::from(le16(&fixed, 28));
            let extra_len = usize::from(le16(&fixed, 30));
            let comment_len = usize::from(le16(&fixed, 32));
            let mut rec = Vec::with_capacity(46 + name_len + extra_len + comment_len);
            rec.extend_from_slice(&fixed);
            rec.resize(46 + name_len + extra_len + comment_len, 0);
            cursor.read_exact_spanning(&mut rec[46..])?;

            let old_disk = usize::from(le16(&rec, 34));
            let old_off = u64::from(le32(&rec, 42));
            let new_off = map_offset(old_disk, old_off)?;
            if new_off >= new_cd_offset {
                return Err(anyhow!("ZIP 条目偏移指向中央目录").context(Status::Corrupt));
            }
            let new_off_u32 = u32::try_from(new_off)
                .map_err(|_| anyhow!("合并后 ZIP 偏移超过 4 GiB").context(Status::Policy))?;
            rec[34..36].copy_from_slice(&0u16.to_le_bytes());
            rec[42..46].copy_from_slice(&new_off_u32.to_le_bytes());
            tmp.as_file_mut().write_all(&rec)?;
            new_cd_size += rec.len() as u64;
        }
        if new_cd_size != u64::from(eocd.cd_size) {
            return Err(anyhow!("ZIP 分卷中央目录长度不符").context(Status::Corrupt));
        }

        let joined_eocd = Eocd {
            offset: 0,
            disk_number: 0,
            cd_start_disk: 0,
            entries_on_disk: eocd.total_entries,
            total_entries: eocd.total_entries,
            cd_size: u32::try_from(new_cd_size)
                .map_err(|_| anyhow!("合并后 ZIP 中央目录过大").context(Status::Policy))?,
            cd_offset: u32::try_from(new_cd_offset)
                .map_err(|_| anyhow!("合并后 ZIP 偏移溢出").context(Status::Policy))?,
            comment: eocd.comment,
        };
        write_eocd(tmp.as_file_mut(), &joined_eocd)?;
    }

    if set.kind == NativeKind::Zip {
        tmp.as_file_mut().rewind()?;
        zip::ZipArchive::new(tmp.as_file().try_clone()?).context(Status::Corrupt)?;
    }
    checkpoint(cancel)?;
    propagate_highest_motw(&set.parts, tmp.path())?;
    tmp.as_file_mut().sync_all()?;
    let final_path = out_parent.join(file_name);
    tmp.persist_noclobber(&final_path)
        .map_err(|e| anyhow::Error::new(e.error).context(Status::Policy))?;
    Ok(())
}

/// Contiguous `Read + Seek` view across a numbered archive set.
pub struct MultiVolumeReader {
    parts: Vec<(File, u64, u64)>, // (file, start_offset, length)
    total_len: u64,
    pos: u64,
}

impl MultiVolumeReader {
    pub fn open(parts: &[PathBuf]) -> Result<Self> {
        let mut opened = Vec::with_capacity(parts.len());
        let mut running = 0u64;
        for p in parts {
            let meta = checked_regular(p)?;
            let len = meta.len();
            let f = open_input(p)?;
            opened.push((f, running, len));
            running = running.saturating_add(len);
        }
        Ok(Self {
            parts: opened,
            total_len: running,
            pos: 0,
        })
    }

    fn locate(&self, pos: u64) -> Option<(usize, u64)> {
        let idx = self
            .parts
            .binary_search_by(|&(_, start, len)| {
                if pos < start {
                    std::cmp::Ordering::Greater
                } else if pos >= start + len {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()?;
        Some((idx, pos - self.parts[idx].1))
    }
}

impl Read for MultiVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }
        let Some((idx, inner_off)) = self.locate(self.pos) else {
            return Ok(0);
        };
        let avail = (self.parts[idx].2 - inner_off).min(buf.len() as u64) as usize;
        let file = &mut self.parts[idx].0;
        file.seek(SeekFrom::Start(inner_off))?;
        let n = file.read(&mut buf[..avail])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for MultiVolumeReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next = match style {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::End(n) => i128::from(self.total_len) + i128::from(n),
            SeekFrom::Current(n) => i128::from(self.pos) + i128::from(n),
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to negative offset",
            ));
        }
        self.pos = u64::try_from(next).unwrap_or(u64::MAX);
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    fn make_zip(path: &Path, payload_size: usize) -> Result<Vec<u8>> {
        let mut f = File::create(path)?;
        let mut w = ZipWriter::new(&mut f);
        w.set_comment("split-test")?;
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut all = Vec::with_capacity(payload_size);
        for i in 0..payload_size {
            all.push((i as u8).wrapping_mul(31).wrapping_add(7));
        }
        w.start_file("a/one.bin", opts)?;
        w.write_all(&all[..payload_size / 2])?;
        w.start_file("b/two.bin", opts)?;
        w.write_all(&all[payload_size / 2..])?;
        w.finish()?;
        f.sync_all()?;
        Ok(all)
    }

    fn make_fake_valid_7z(path: &Path, body_len: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0u8; 32 + body_len];
        bytes[..6].copy_from_slice(SEVEN_MAGIC);
        bytes[6] = 0;
        bytes[7] = 4;
        // next_header_offset = body_len - 10, next_header_size = 10
        let off = (body_len - 10) as u64;
        let sz = 10u64;
        bytes[12..20].copy_from_slice(&off.to_le_bytes());
        bytes[20..28].copy_from_slice(&sz.to_le_bytes());
        let start_crc = crc32fast::hash(&bytes[12..32]);
        bytes[8..12].copy_from_slice(&start_crc.to_le_bytes());
        for (i, slot) in bytes[32..].iter_mut().enumerate() {
            *slot = (i % 251) as u8;
        }
        fs::write(path, &bytes)?;
        Ok(bytes)
    }

    #[test]
    fn seven_zip_three_volume_split_discover_join_and_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("sample.7z");
        let original = make_fake_valid_7z(&src, 1500)?;
        let out_dir = dir.path().join("parts");
        let cancel = AtomicBool::new(false);

        let set = split_native(&src, &out_dir, 600, &cancel)?;
        assert_eq!(set.kind, NativeKind::SevenZip);
        assert_eq!(set.parts.len(), 3);
        assert!(out_dir.join("sample.7z.001").is_file());
        assert!(out_dir.join("sample.7z.002").is_file());
        assert!(out_dir.join("sample.7z.003").is_file());

        let found = discover_native(&set.parts[0])?;
        assert_eq!(found, set);

        // MultiVolumeReader contiguous read + seek
        let mut reader = MultiVolumeReader::open(&set.parts)?;
        let mut all = Vec::new();
        reader.read_to_end(&mut all)?;
        assert_eq!(all, original);
        reader.seek(SeekFrom::Start(590))?;
        let mut slice = [0u8; 30];
        reader.read_exact(&mut slice)?;
        assert_eq!(&slice[..], &original[590..620]);
        drop(reader);

        let joined = dir.path().join("joined.7z");
        assert_eq!(
            join_native(&set.parts[0], &joined, &cancel)?,
            NativeKind::SevenZip
        );
        assert_eq!(fs::read(&joined)?, original);

        // Truncated .003
        let p3 = &set.parts[2];
        let p3_bytes = fs::read(p3)?;
        fs::write(p3, &p3_bytes[..p3_bytes.len() - 1])?;
        let err = discover_native(&set.parts[0]).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);
        fs::write(p3, &p3_bytes)?;

        // Missing .002
        fs::remove_file(&set.parts[1])?;
        let err = discover_native(&set.parts[0]).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);
        Ok(())
    }

    #[test]
    fn zip_three_volume_split_discover_join_and_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("big.zip");
        // ~160 KiB uncompressed stored -> 3 volumes of 64 KiB each.
        let payload_len = 160 << 10;
        let payload = make_zip(&src, payload_len)?;
        let out_dir = dir.path().join("zparts");
        let cancel = AtomicBool::new(false);

        let set = split_native(&src, &out_dir, MIN_NATIVE_VOLUME_BYTES, &cancel)?;
        assert_eq!(set.kind, NativeKind::Zip);
        assert_eq!(set.parts.len(), 3);
        assert!(out_dir.join("big.z01").is_file());
        assert!(out_dir.join("big.z02").is_file());
        assert!(out_dir.join("big.zip").is_file());

        // Discover from both .z01 and .zip
        assert_eq!(discover_native(&set.parts[0])?, set);
        assert_eq!(discover_native(&set.parts[2])?, set);

        // Join and verify with ZipArchive
        let joined = dir.path().join("joined.zip");
        assert_eq!(
            join_native(&set.parts[2], &joined, &cancel)?,
            NativeKind::Zip
        );
        let mut archive = zip::ZipArchive::new(File::open(&joined)?)?;
        assert_eq!(archive.comment(), b"split-test");
        let mut one = Vec::new();
        archive.by_name("a/one.bin")?.read_to_end(&mut one)?;
        let mut two = Vec::new();
        archive.by_name("b/two.bin")?.read_to_end(&mut two)?;
        assert_eq!(one, &payload[..payload_len / 2]);
        assert_eq!(two, &payload[payload_len / 2..]);

        // Missing .z02
        let p2_backup = fs::read(&set.parts[1])?;
        fs::remove_file(&set.parts[1])?;
        let err = discover_native(&set.parts[2]).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);
        fs::write(&set.parts[1], &p2_backup)?;

        // Corrupt .zip tail
        fs::write(&set.parts[2], b"corrupt")?;
        let err = discover_native(&set.parts[2]).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Corrupt);
        Ok(())
    }
}
