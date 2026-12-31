//! Pure-Rust read-only block devices, partition tables (GPT/MBR/APM), and filesystems
//! (FAT12/16/32 + VFAT LFN, ISO 9660 + Joliet, UDF ECMA-167, HFS+ / HFS wrapper).
use super::{ExtBuilder, be_u16, be_u32, be_u64, le_u16, le_u32, le_u64, utf16be_lossy};
use crate::{Status, checkpoint};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

const MAX_DEPTH: usize = 64;

pub(crate) trait BlockSource {
    fn len(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()>;

    fn read_vec(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.read_at(offset, &mut buf)?;
        Ok(buf)
    }
}

pub(crate) struct FileBlockSource<'a> {
    file: &'a mut File,
    len: u64,
}

impl<'a> FileBlockSource<'a> {
    pub(crate) fn new(file: &'a mut File, len: u64) -> Self {
        Self { file, len }
    }
}

impl BlockSource for FileBlockSource<'_> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        ensure!(
            offset.saturating_add(buf.len() as u64) <= self.len,
            anyhow!("块读取越界").context(Status::Corrupt)
        );
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| anyhow!(e).context(Status::Corrupt))?;
        self.file
            .read_exact(buf)
            .map_err(|e| anyhow!(e).context(Status::Corrupt))
    }
}

pub(crate) struct SliceBlockSource {
    data: Vec<u8>,
}

impl SliceBlockSource {
    pub(crate) fn new(data: Vec<u8>) -> Self {
        Self { data }
    }
}

impl BlockSource for SliceBlockSource {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let start =
            usize::try_from(offset).map_err(|_| anyhow!("偏移溢出").context(Status::Corrupt))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| anyhow!("偏移溢出").context(Status::Corrupt))?;
        ensure!(
            end <= self.data.len(),
            anyhow!("内存块读取越界").context(Status::Corrupt)
        );
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }
}

pub(crate) struct SubRegionSource<'a> {
    inner: &'a mut dyn BlockSource,
    start: u64,
    len: u64,
}

impl<'a> SubRegionSource<'a> {
    pub(crate) fn new(inner: &'a mut dyn BlockSource, start: u64, len: u64) -> Self {
        Self { inner, start, len }
    }
}

impl BlockSource for SubRegionSource<'_> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        ensure!(
            offset.saturating_add(buf.len() as u64) <= self.len,
            anyhow!("分区读取越界").context(Status::Corrupt)
        );
        self.inner.read_at(self.start + offset, buf)
    }
}

// ---------------------------------------------------------------------------
// Partition Tables: GPT, APM, MBR
// ---------------------------------------------------------------------------

pub(crate) fn parse_partitions(dev: &mut dyn BlockSource) -> Vec<(u64, u64)> {
    let len = dev.len();
    // 1. GPT (LBA 1 == offset 512)
    if len >= 1024
        && let Ok(hdr) = dev.read_vec(512, 92)
        && &hdr[0..8] == b"EFI PART"
    {
        let entry_lba = le_u64(&hdr, 72);
        let num_entries = le_u32(&hdr, 80) as usize;
        let entry_size = le_u32(&hdr, 84) as usize;
        if num_entries <= 1024 && (128..=512).contains(&entry_size) {
            let mut parts = Vec::new();
            let base = entry_lba.saturating_mul(512);
            for i in 0..num_entries {
                let off = base.saturating_add((i * entry_size) as u64);
                if off.saturating_add(entry_size as u64) > len {
                    break;
                }
                if let Ok(ent) = dev.read_vec(off, 128)
                    && ent[0..16].iter().any(|&b| b != 0)
                {
                    let first = le_u64(&ent, 32);
                    let last = le_u64(&ent, 40);
                    if last >= first {
                        let start = first.saturating_mul(512);
                        let size = (last - first + 1).saturating_mul(512);
                        if start.saturating_add(size) <= len {
                            parts.push((start, size));
                        }
                    }
                }
            }
            if !parts.is_empty() {
                return parts;
            }
        }
    }

    // 2. Apple Partition Map (APM)
    if len >= 1024
        && let Ok(first) = dev.read_vec(512, 512)
        && &first[0..2] == b"PM"
    {
        let map_blocks = be_u32(&first, 4) as usize;
        let mut parts = Vec::new();
        for i in 0..map_blocks.min(128) {
            let off = 512 + (i as u64) * 512;
            if let Ok(ent) = dev.read_vec(off, 512)
                && &ent[0..2] == b"PM"
            {
                let p_type = &ent[48..80];
                let type_str = std::str::from_utf8(p_type)
                    .unwrap_or("")
                    .trim_end_matches('\0');
                if type_str.contains("Apple_HFS")
                    || type_str.contains("Apple_ISO")
                    || type_str.contains("Apple_UFS")
                    || type_str.contains("DOS_FAT")
                {
                    let start = u64::from(be_u32(&ent, 8)) * 512;
                    let size = u64::from(be_u32(&ent, 12)) * 512;
                    if size > 0 && start.saturating_add(size) <= len {
                        parts.push((start, size));
                    }
                }
            }
        }
        if !parts.is_empty() {
            return parts;
        }
    }

    // 3. MBR
    if len >= 512
        && let Ok(mbr) = dev.read_vec(0, 512)
        && mbr[510] == 0x55
        && mbr[511] == 0xAA
        && !is_fat_bpb(&mbr)
    {
        let mut parts = Vec::new();
        for i in 0..4 {
            let off = 446 + i * 16;
            let ptype = mbr[off + 4];
            if ptype == 0 || ptype == 0xEE {
                continue;
            }
            let lba_start = u64::from(le_u32(&mbr, off + 8));
            let sectors = u64::from(le_u32(&mbr, off + 12));
            let start = lba_start.saturating_mul(512);
            let size = sectors.saturating_mul(512);
            if sectors > 0 && start.saturating_add(size) <= len {
                parts.push((start, size));
            }
        }
        if !parts.is_empty() {
            return parts;
        }
    }

    Vec::new()
}

pub(crate) fn open_partitioned_or_fs(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<bool> {
    if try_open_any_fs(dev, builder, cancel)? {
        return Ok(true);
    }
    let parts = parse_partitions(dev);
    for (start, size) in parts {
        checkpoint(cancel)?;
        let mut sub = SubRegionSource::new(dev, start, size);
        if try_open_any_fs(&mut sub, builder, cancel)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn try_open_any_fs(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<bool> {
    if is_udf_volume(dev) {
        scan_udf(dev, builder, cancel)?;
        return Ok(true);
    }
    if is_hfs_volume(dev) {
        scan_hfs(dev, builder, cancel)?;
        return Ok(true);
    }
    if is_iso9660_volume(dev) {
        scan_iso9660(dev, builder, cancel)?;
        return Ok(true);
    }
    if is_fat_volume(dev) {
        scan_fat(dev, builder, cancel)?;
        return Ok(true);
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// ISO 9660 + Joliet (for inside ISZ / DAA / DMG / IMG)
// ---------------------------------------------------------------------------

pub(crate) fn is_iso9660_volume(dev: &mut dyn BlockSource) -> bool {
    if dev.len() < 17 * 2048 {
        return false;
    }
    let Ok(pvd) = dev.read_vec(16 * 2048, 132) else {
        return false;
    };
    pvd[0] == 1 && &pvd[1..6] == b"CD001" && pvd[6] == 1 && le_u16(&pvd, 128) == 2048
}

pub(crate) fn scan_iso9660(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut root_lba = 0u32;
    let mut root_size = 0u32;
    let mut joliet = false;
    for sector in 16u64..32 {
        if (sector + 1) * 2048 > dev.len() {
            break;
        }
        let vd = dev.read_vec(sector * 2048, 2048)?;
        if &vd[1..6] != b"CD001" {
            break;
        }
        if vd[0] == 1 && !joliet {
            root_lba = le_u32(&vd, 156 + 2);
            root_size = le_u32(&vd, 156 + 10);
        } else if vd[0] == 2
            && (vd[88..91] == [0x25, 0x2F, 0x45]
                || vd[88..91] == [0x25, 0x2F, 0x43]
                || vd[88..91] == [0x25, 0x2F, 0x40])
        {
            root_lba = le_u32(&vd, 156 + 2);
            root_size = le_u32(&vd, 156 + 10);
            joliet = true;
        } else if vd[0] == 255 {
            break;
        }
    }
    ensure!(
        root_lba > 0 && root_size > 0,
        anyhow!("ISO 9660 根目录无效").context(Status::Corrupt)
    );
    let mut visited = HashSet::new();
    walk_iso_dir(
        dev,
        root_lba,
        root_size,
        joliet,
        "",
        0,
        &mut visited,
        builder,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_iso_dir(
    dev: &mut dyn BlockSource,
    lba: u32,
    size: u32,
    joliet: bool,
    prefix: &str,
    depth: usize,
    visited: &mut HashSet<u32>,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    policy!(depth <= MAX_DEPTH, "ISO 目录层级超限");
    if !visited.insert(lba) {
        return Ok(());
    }
    let raw = dev.read_vec(u64::from(lba) * 2048, size as usize)?;
    let mut pos = 0usize;
    while pos < raw.len() {
        let rec_len = usize::from(raw[pos]);
        if rec_len == 0 {
            let next_sector = ((pos / 2048) + 1) * 2048;
            if next_sector >= raw.len() {
                break;
            }
            pos = next_sector;
            continue;
        }
        if pos + rec_len > raw.len() || rec_len < 34 {
            break;
        }
        let rec = &raw[pos..pos + rec_len];
        pos += rec_len;
        let id_len = usize::from(rec[32]);
        if 33 + id_len > rec.len() {
            continue;
        }
        let id = &rec[33..33 + id_len];
        if id == [0x00] || id == [0x01] {
            continue;
        }
        let entry_lba = le_u32(rec, 2);
        let entry_size = le_u32(rec, 10);
        let is_dir = (rec[25] & 0x02) != 0;
        let mut name = if joliet {
            utf16be_lossy(id)
        } else {
            String::from_utf8_lossy(id).into_owned()
        };
        if !is_dir && let Some((base, _)) = name.rsplit_once(';') {
            name = base.to_owned();
        }
        let name = name.trim_end_matches('.').to_owned();
        if name.is_empty() {
            continue;
        }
        let full = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            builder.push_dir(full.as_bytes().to_vec(), true)?;
            walk_iso_dir(
                dev,
                entry_lba,
                entry_size,
                joliet,
                &full,
                depth + 1,
                visited,
                builder,
                cancel,
            )?;
        } else {
            let data = dev.read_vec(u64::from(entry_lba) * 2048, entry_size as usize)?;
            builder.push_bytes(full.into_bytes(), true, false, data, None)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FAT12 / FAT16 / FAT32 + VFAT LFN
// ---------------------------------------------------------------------------

pub(crate) fn is_fat_bpb(sector0: &[u8]) -> bool {
    if sector0.len() < 512 {
        return false;
    }
    if sector0[510] != 0x55 || sector0[511] != 0xAA {
        return false;
    }
    let bps = le_u16(sector0, 11);
    let spc = sector0[13];
    let reserved = le_u16(sector0, 14);
    let num_fats = sector0[16];
    matches!(bps, 512 | 1024 | 2048 | 4096)
        && spc.is_power_of_two()
        && reserved > 0
        && matches!(num_fats, 1 | 2)
        && (&sector0[54..62] == b"FAT12   "
            || &sector0[54..62] == b"FAT16   "
            || &sector0[82..90] == b"FAT32   ")
}

pub(crate) fn is_fat_volume(dev: &mut dyn BlockSource) -> bool {
    if dev.len() < 512 {
        return false;
    }
    dev.read_vec(0, 512).is_ok_and(|s| is_fat_bpb(&s))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

struct FatFs {
    kind: FatKind,
    bps: u32,
    spc: u32,
    fat_offset: u64,
    fat_size: u64,
    data_offset: u64,
    root_dir_offset: u64,
    root_dir_size: u32,
    root_cluster: u32,
    total_clusters: u32,
}

impl FatFs {
    fn parse(dev: &mut dyn BlockSource) -> Result<Self> {
        let bpb = dev.read_vec(0, 512)?;
        ensure!(
            is_fat_bpb(&bpb),
            anyhow!("无效 FAT BPB").context(Status::Corrupt)
        );
        let bps = u32::from(le_u16(&bpb, 11));
        let spc = u32::from(bpb[13]);
        let reserved = u32::from(le_u16(&bpb, 14));
        let num_fats = u32::from(bpb[16]);
        let root_entries = u32::from(le_u16(&bpb, 17));
        let total_sec16 = u32::from(le_u16(&bpb, 19));
        let fat_sz16 = u32::from(le_u16(&bpb, 22));
        let total_sec32 = le_u32(&bpb, 32);
        let fat_sz32 = le_u32(&bpb, 36);
        let root_cluster = le_u32(&bpb, 44);

        let fat_sz = if fat_sz16 != 0 { fat_sz16 } else { fat_sz32 };
        let total_sec = if total_sec16 != 0 {
            total_sec16
        } else {
            total_sec32
        };
        let root_dir_sectors = (root_entries * 32).div_ceil(bps);
        let first_data_sec = reserved + num_fats * fat_sz + root_dir_sectors;
        let data_sec = total_sec
            .checked_sub(first_data_sec)
            .ok_or_else(|| anyhow!("FAT 扇区计数无效").context(Status::Corrupt))?;
        let total_clusters = data_sec / spc;
        let kind = if fat_sz16 == 0 || total_clusters >= 65_525 {
            FatKind::Fat32
        } else if total_clusters < 4_085 {
            FatKind::Fat12
        } else {
            FatKind::Fat16
        };
        Ok(Self {
            kind,
            bps,
            spc,
            fat_offset: u64::from(reserved) * u64::from(bps),
            fat_size: u64::from(fat_sz) * u64::from(bps),
            data_offset: u64::from(first_data_sec) * u64::from(bps),
            root_dir_offset: u64::from(reserved + num_fats * fat_sz) * u64::from(bps),
            root_dir_size: root_dir_sectors * bps,
            root_cluster,
            total_clusters,
        })
    }

    fn cluster_offset(&self, cluster: u32) -> u64 {
        self.data_offset + u64::from(cluster - 2) * u64::from(self.spc) * u64::from(self.bps)
    }

    fn next_cluster(&self, dev: &mut dyn BlockSource, cluster: u32) -> Result<Option<u32>> {
        let val = match self.kind {
            FatKind::Fat12 => {
                let off = self.fat_offset + u64::from(cluster) + u64::from(cluster / 2);
                if off + 2 > self.fat_offset + self.fat_size {
                    return Ok(None);
                }
                let b = dev.read_vec(off, 2)?;
                let w = le_u16(&b, 0);
                let v = if cluster & 1 != 0 { w >> 4 } else { w & 0x0FFF };
                if v >= 0x0FF8 {
                    return Ok(None);
                }
                u32::from(v)
            }
            FatKind::Fat16 => {
                let off = self.fat_offset + u64::from(cluster) * 2;
                if off + 2 > self.fat_offset + self.fat_size {
                    return Ok(None);
                }
                let b = dev.read_vec(off, 2)?;
                let v = le_u16(&b, 0);
                if v >= 0xFFF8 {
                    return Ok(None);
                }
                u32::from(v)
            }
            FatKind::Fat32 => {
                let off = self.fat_offset + u64::from(cluster) * 4;
                if off + 4 > self.fat_offset + self.fat_size {
                    return Ok(None);
                }
                let b = dev.read_vec(off, 4)?;
                let v = le_u32(&b, 0) & 0x0FFF_FFFF;
                if v >= 0x0FFF_FFF8 {
                    return Ok(None);
                }
                v
            }
        };
        if val < 2 || val >= self.total_clusters + 2 {
            Ok(None)
        } else {
            Ok(Some(val))
        }
    }

    fn read_chain(&self, dev: &mut dyn BlockSource, start: u32, max_len: usize) -> Result<Vec<u8>> {
        if start < 2 || max_len == 0 {
            return Ok(Vec::new());
        }
        let cluster_bytes = (self.spc * self.bps) as usize;
        let mut out = Vec::with_capacity(max_len.min(64 << 10));
        let mut seen = HashSet::new();
        let mut cur = Some(start);
        while let Some(c) = cur {
            if !seen.insert(c) {
                return Err(anyhow!("FAT 簇链存在循环").context(Status::Corrupt));
            }
            let take = (max_len - out.len()).min(cluster_bytes);
            if take == 0 {
                break;
            }
            let chunk = dev.read_vec(self.cluster_offset(c), take)?;
            out.extend_from_slice(&chunk);
            if out.len() >= max_len {
                break;
            }
            cur = self.next_cluster(dev, c)?;
        }
        Ok(out)
    }
}

pub(crate) fn scan_fat(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let fat = FatFs::parse(dev)?;
    let root_data = if fat.kind == FatKind::Fat32 {
        fat.read_chain(dev, fat.root_cluster, 4 << 20)?
    } else {
        dev.read_vec(fat.root_dir_offset, fat.root_dir_size as usize)?
    };
    let mut visited = HashSet::new();
    walk_fat_dir(&fat, dev, &root_data, "", 0, &mut visited, builder, cancel)
}

fn decode_sfn(entry: &[u8]) -> String {
    let base = String::from_utf8_lossy(&entry[0..8]).trim_end().to_owned();
    let ext = String::from_utf8_lossy(&entry[8..11]).trim_end().to_owned();
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

fn push_lfn_part(parts: &mut Vec<(u8, String)>, entry: &[u8]) {
    let seq = entry[0] & 0x1F;
    let mut units = Vec::with_capacity(13);
    for &off in &[1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
        let u = le_u16(entry, off);
        if u == 0 || u == 0xFFFF {
            break;
        }
        units.push(u);
    }
    parts.push((seq, String::from_utf16_lossy(&units)));
}

#[allow(clippy::too_many_arguments)]
fn walk_fat_dir(
    fat: &FatFs,
    dev: &mut dyn BlockSource,
    dir_bytes: &[u8],
    prefix: &str,
    depth: usize,
    visited: &mut HashSet<u32>,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    policy!(depth <= MAX_DEPTH, "FAT 目录层级超限");
    let mut lfn_parts: Vec<(u8, String)> = Vec::new();
    for ent in dir_bytes.as_chunks::<32>().0 {
        if ent[0] == 0x00 {
            break;
        }
        if ent[0] == 0xE5 {
            lfn_parts.clear();
            continue;
        }
        let attr = ent[11];
        if attr == 0x0F {
            push_lfn_part(&mut lfn_parts, ent);
            continue;
        }
        if (attr & 0x08) != 0 {
            lfn_parts.clear();
            continue;
        }
        let name = if !lfn_parts.is_empty() {
            lfn_parts.sort_by_key(|(seq, _)| *seq);
            let s: String = lfn_parts.drain(..).map(|(_, s)| s).collect();
            s
        } else {
            decode_sfn(ent)
        };
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        let hi = u32::from(le_u16(ent, 20));
        let lo = u32::from(le_u16(ent, 26));
        let cluster = (hi << 16) | lo;
        let size = le_u32(ent, 28) as usize;
        let is_dir = (attr & 0x10) != 0;
        let full = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            builder.push_dir(full.as_bytes().to_vec(), true)?;
            if cluster >= 2 && visited.insert(cluster) {
                let sub_bytes = fat.read_chain(dev, cluster, 4 << 20)?;
                walk_fat_dir(
                    fat,
                    dev,
                    &sub_bytes,
                    &full,
                    depth + 1,
                    visited,
                    builder,
                    cancel,
                )?;
            }
        } else {
            let data = fat.read_chain(dev, cluster, size)?;
            ensure!(
                data.len() == size,
                anyhow!("FAT 文件长度与簇链不匹配").context(Status::Corrupt)
            );
            builder.push_bytes(full.into_bytes(), true, false, data, None)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// UDF (ECMA-167 / ISO 13346)
// ---------------------------------------------------------------------------

pub(crate) fn is_udf_volume(dev: &mut dyn BlockSource) -> bool {
    if dev.len() < 257 * 2048 {
        return false;
    }
    let mut saw_bea = false;
    let mut saw_nsr = false;
    for sector in 16u64..32 {
        let Ok(s) = dev.read_vec(sector * 2048, 8) else {
            break;
        };
        match &s[1..6] {
            b"BEA01" => saw_bea = true,
            b"NSR02" | b"NSR03" => saw_nsr = true,
            b"TEA01" => break,
            _ => {}
        }
    }
    saw_bea && saw_nsr
}

fn decode_osta_cs0(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    match bytes[0] {
        8 => bytes[1..].iter().map(|&b| char::from(b)).collect(),
        16 => utf16be_lossy(&bytes[1..]),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn udf_read_fe_data(
    dev: &mut dyn BlockSource,
    part_start_bytes: u64,
    block_size: u64,
    lbn: u32,
) -> Result<(u8, u64, Vec<u8>)> {
    let fe = dev.read_vec(
        part_start_bytes + u64::from(lbn) * block_size,
        block_size as usize,
    )?;
    let tag = le_u16(&fe, 0);
    ensure!(
        tag == 261 || tag == 266,
        anyhow!("无效 UDF File Entry 标签: {tag}").context(Status::Corrupt)
    );
    let icb_flags = le_u16(&fe, 34);
    let ad_type = icb_flags & 0x07;
    let file_type = fe[27];
    let info_len = le_u64(&fe, 56);
    let (ea_len, ad_len, ad_off) = if tag == 261 {
        let ea = le_u32(&fe, 168) as usize;
        let ad = le_u32(&fe, 172) as usize;
        (ea, ad, 176 + ea)
    } else {
        let ea = le_u32(&fe, 208) as usize;
        let ad = le_u32(&fe, 212) as usize;
        (ea, ad, 216 + ea)
    };
    let _ = ea_len;
    ensure!(
        ad_off + ad_len <= fe.len(),
        anyhow!("UDF AD 字段越界").context(Status::Corrupt)
    );
    let ads = &fe[ad_off..ad_off + ad_len];
    let mut data = Vec::with_capacity(info_len.min(64 << 10) as usize);
    match ad_type {
        3 => {
            // Inline data inside AD area
            let take = (info_len as usize).min(ads.len());
            data.extend_from_slice(&ads[..take]);
        }
        0 => {
            // Short AD (8 bytes each: len, pos)
            for ad in ads.as_chunks::<8>().0 {
                let raw_len = le_u32(ad, 0);
                let kind = raw_len >> 30;
                let len = (raw_len & 0x3FFF_FFFF) as usize;
                let pos = le_u32(ad, 4);
                if len == 0 {
                    break;
                }
                if kind == 0 {
                    let chunk =
                        dev.read_vec(part_start_bytes + u64::from(pos) * block_size, len)?;
                    data.extend_from_slice(&chunk);
                } else {
                    data.resize(data.len() + len, 0);
                }
            }
            data.truncate(info_len as usize);
        }
        1 => {
            // Long AD (16 bytes each: len, lbn, part_ref, impl)
            for ad in ads.as_chunks::<16>().0 {
                let raw_len = le_u32(ad, 0);
                let kind = raw_len >> 30;
                let len = (raw_len & 0x3FFF_FFFF) as usize;
                let pos = le_u32(ad, 4);
                if len == 0 {
                    break;
                }
                if kind == 0 {
                    let chunk =
                        dev.read_vec(part_start_bytes + u64::from(pos) * block_size, len)?;
                    data.extend_from_slice(&chunk);
                } else {
                    data.resize(data.len() + len, 0);
                }
            }
            data.truncate(info_len as usize);
        }
        _ => return Err(anyhow!("不支持的 UDF 分配描述符类型: {ad_type}").context(Status::Policy)),
    }
    Ok((file_type, info_len, data))
}

pub(crate) fn scan_udf(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let block_size = 2048u64;
    let avdp = dev.read_vec(256 * block_size, block_size as usize)?;
    ensure!(
        le_u16(&avdp, 0) == 2,
        anyhow!("无效 UDF Anchor Volume Descriptor").context(Status::Corrupt)
    );
    let vds_len = le_u32(&avdp, 16) as u64;
    let vds_loc = le_u32(&avdp, 20) as u64;
    let mut part_start = 0u64;
    let mut fsd_lbn = 0u32;
    let mut fsd_len = 0u32;
    let mut found_part = false;
    let mut found_lvd = false;
    let vds_sectors = vds_len.div_ceil(block_size).min(64);
    for i in 0..vds_sectors {
        let s = dev.read_vec((vds_loc + i) * block_size, block_size as usize)?;
        match le_u16(&s, 0) {
            5 => {
                // Partition Descriptor
                part_start = u64::from(le_u32(&s, 188));
                found_part = true;
            }
            6 => {
                // Logical Volume Descriptor
                fsd_len = le_u32(&s, 248);
                fsd_lbn = le_u32(&s, 252);
                found_lvd = true;
            }
            8 => break,
            _ => {}
        }
    }
    ensure!(
        found_part && found_lvd && fsd_len >= 416,
        anyhow!("UDF 卷描述符不完整").context(Status::Corrupt)
    );
    let part_start_bytes = part_start * block_size;
    let fsd = dev.read_vec(
        part_start_bytes + u64::from(fsd_lbn) * block_size,
        block_size as usize,
    )?;
    ensure!(
        le_u16(&fsd, 0) == 256,
        anyhow!("无效 UDF File Set Descriptor").context(Status::Corrupt)
    );
    let root_lbn = le_u32(&fsd, 404);
    let mut visited = HashSet::new();
    walk_udf_dir(
        dev,
        part_start_bytes,
        block_size,
        root_lbn,
        "",
        0,
        &mut visited,
        builder,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_udf_dir(
    dev: &mut dyn BlockSource,
    part_start_bytes: u64,
    block_size: u64,
    dir_lbn: u32,
    prefix: &str,
    depth: usize,
    visited: &mut HashSet<u32>,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    policy!(depth <= MAX_DEPTH, "UDF 目录层级超限");
    if !visited.insert(dir_lbn) {
        return Ok(());
    }
    let (_, _, dir_bytes) = udf_read_fe_data(dev, part_start_bytes, block_size, dir_lbn)?;
    let mut pos = 0usize;
    while pos + 38 <= dir_bytes.len() {
        let tag = le_u16(&dir_bytes, pos);
        if tag != 257 {
            break;
        }
        let chars = dir_bytes[pos + 18];
        let lfi = usize::from(dir_bytes[pos + 19]);
        let icb_lbn = le_u32(&dir_bytes, pos + 24);
        let l_iu = usize::from(le_u16(&dir_bytes, pos + 36));
        let raw_len = 38 + l_iu + lfi;
        let padded = (raw_len + 3) & !3;
        if pos + raw_len > dir_bytes.len() {
            break;
        }
        let name_bytes = &dir_bytes[pos + 38 + l_iu..pos + 38 + l_iu + lfi];
        pos += padded;
        if (chars & 0x08) != 0 || (chars & 0x01) != 0 {
            continue; // parent or hidden
        }
        let is_dir = (chars & 0x02) != 0;
        let name = decode_osta_cs0(name_bytes);
        if name.is_empty() {
            continue;
        }
        let full = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            builder.push_dir(full.as_bytes().to_vec(), true)?;
            walk_udf_dir(
                dev,
                part_start_bytes,
                block_size,
                icb_lbn,
                &full,
                depth + 1,
                visited,
                builder,
                cancel,
            )?;
        } else {
            let (ftype, _info_len, data) =
                udf_read_fe_data(dev, part_start_bytes, block_size, icb_lbn)?;
            policy!(ftype == 5, "UDF 拒绝链接或特殊文件");
            builder.push_bytes(full.into_bytes(), true, false, data, None)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HFS+ / HFS wrapper
// ---------------------------------------------------------------------------

pub(crate) fn is_hfs_volume(dev: &mut dyn BlockSource) -> bool {
    if dev.len() < 2048 {
        return false;
    }
    let Ok(hdr) = dev.read_vec(1024, 128) else {
        return false;
    };
    (matches!(&hdr[0..2], b"H+" | b"HX") && {
        let bs = be_u32(&hdr, 40);
        (512..=65536).contains(&bs) && bs.is_power_of_two()
    }) || (&hdr[0..2] == b"BD" && hdr.len() >= 128 && matches!(&hdr[124..126], b"H+" | b"HX"))
}

fn read_hfs_fork(
    dev: &mut dyn BlockSource,
    base: u64,
    block_size: u64,
    logical_size: u64,
    extents_bytes: &[u8],
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(logical_size.min(64 << 10) as usize);
    for ext in extents_bytes.as_chunks::<8>().0 {
        if out.len() as u64 >= logical_size {
            break;
        }
        let start = u64::from(be_u32(ext, 0));
        let count = u64::from(be_u32(ext, 4));
        if count == 0 {
            break;
        }
        let remain = logical_size - (out.len() as u64);
        let take = remain.min(count * block_size) as usize;
        let chunk = dev.read_vec(base + start * block_size, take)?;
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) fn scan_hfs(
    dev: &mut dyn BlockSource,
    builder: &mut ExtBuilder<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut base = 0u64;
    let mut vh = dev.read_vec(1024, 512)?;
    if &vh[0..2] == b"BD" && matches!(&vh[124..126], b"H+" | b"HX") {
        let al_blk_size = u64::from(be_u32(&vh, 20));
        let al_blk_start = u64::from(be_u16(&vh, 28));
        let embed_start = u64::from(be_u16(&vh, 126));
        base = al_blk_start * 512 + embed_start * al_blk_size;
        vh = dev.read_vec(base + 1024, 512)?;
    }
    ensure!(
        matches!(&vh[0..2], b"H+" | b"HX"),
        anyhow!("无效 HFS+ 卷头签名").context(Status::Corrupt)
    );
    let block_size = u64::from(be_u32(&vh, 40));
    ensure!(
        block_size >= 512 && block_size.is_power_of_two(),
        anyhow!("无效 HFS+ 块大小").context(Status::Corrupt)
    );
    // Catalog file fork data starts at offset 272 in HFSPlusVolumeHeader
    let cat_logical = be_u64(&vh, 272);
    let cat_data = read_hfs_fork(dev, base, block_size, cat_logical, &vh[288..352])?;
    ensure!(
        cat_data.len() >= 106,
        anyhow!("HFS+ Catalog B-tree 过短").context(Status::Corrupt)
    );

    let root_node = be_u32(&cat_data, 16) as usize;
    let node_size = usize::from(be_u16(&cat_data, 32));
    ensure!(
        node_size >= 512 && node_size.is_power_of_two(),
        anyhow!("无效 HFS+ B-tree 节点大小").context(Status::Corrupt)
    );

    // Collect folders and files by walking B-tree leaf nodes starting from first_leaf
    let mut first_leaf = be_u32(&cat_data, 24) as usize;
    if first_leaf == 0 {
        first_leaf = root_node;
    }
    let mut folders: std::collections::HashMap<u32, (u32, String)> =
        std::collections::HashMap::new();
    let mut files: Vec<(u32, String, u64, Vec<u8>)> = Vec::new();
    let mut seen_nodes = HashSet::new();
    let mut cur_node = first_leaf;

    while cur_node != 0 && cur_node * node_size + node_size <= cat_data.len() {
        checkpoint(cancel)?;
        if !seen_nodes.insert(cur_node) {
            break;
        }
        let node = &cat_data[cur_node * node_size..(cur_node + 1) * node_size];
        let flink = be_u32(node, 0) as usize;
        let kind = node[8] as i8;
        let num_records = usize::from(be_u16(node, 10));
        if kind == -1 {
            // Leaf node
            for r in 0..num_records {
                let off_pos = node_size - 2 * (r + 1);
                let rec_off = usize::from(be_u16(node, off_pos));
                if rec_off + 8 > node_size {
                    continue;
                }
                let key_len = usize::from(be_u16(node, rec_off));
                let val_off = rec_off + 2 + key_len;
                if key_len < 6 || val_off + 2 > node_size {
                    continue;
                }
                let parent_id = be_u32(node, rec_off + 2);
                let name_len = usize::from(be_u16(node, rec_off + 6));
                let name_start = rec_off + 8;
                let name_end = name_start + name_len * 2;
                if name_end > node_size {
                    continue;
                }
                let name = utf16be_lossy(&node[name_start..name_end]);
                let rec_type = be_u16(node, val_off);
                match rec_type {
                    0x0001 if val_off + 12 <= node_size => {
                        // Folder record
                        let folder_id = be_u32(node, val_off + 8);
                        folders.insert(folder_id, (parent_id, name));
                    }
                    0x0002 if val_off + 168 <= node_size => {
                        // File record: dataFork at offset +88 (logicalSize 8B, clump 4B, totalBlocks 4B, extents 64B)
                        let logical_size = be_u64(node, val_off + 88);
                        let extents = node[val_off + 104..val_off + 168].to_vec();
                        files.push((parent_id, name, logical_size, extents));
                    }
                    _ => {}
                }
            }
        }
        cur_node = flink;
    }

    let build_path = |mut parent_id: u32, name: &str| -> String {
        let mut parts = vec![name.to_owned()];
        let mut guard = 0usize;
        while parent_id > 2 && guard < MAX_DEPTH {
            guard += 1;
            if let Some((pid, pname)) = folders.get(&parent_id) {
                if !pname.is_empty() {
                    parts.push(pname.clone());
                }
                parent_id = *pid;
            } else {
                break;
            }
        }
        parts.reverse();
        parts.join("/")
    };

    let mut folder_ids: Vec<u32> = folders.keys().copied().filter(|&id| id > 2).collect();
    folder_ids.sort_unstable();
    for fid in folder_ids {
        let (pid, name) = &folders[&fid];
        let full = build_path(*pid, name);
        if !full.is_empty() {
            builder.push_dir(full.into_bytes(), true)?;
        }
    }
    for (pid, name, size, extents) in files {
        checkpoint(cancel)?;
        let full = build_path(pid, &name);
        if full.is_empty() {
            continue;
        }
        let data = read_hfs_fork(dev, base, block_size, size, &extents)?;
        builder.push_bytes(full.into_bytes(), true, false, data, None)?;
    }
    Ok(())
}
