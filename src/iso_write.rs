//! Pure-Rust ISO 9660 (Level 2) + Joliet (UCS-2BE) image writer.
use super::{Status, checkpoint, index::MAX_ITEMS, safe};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const SECTOR: usize = 2048;
const MAX_ISO_FILE: u64 = 0xffff_fffe;
const MAX_JOLIET_UNITS: usize = 64;
const MAX_ISO_LEVEL2_NAME: usize = 30;

fn write_both_u16(buf: &mut [u8], val: u16) {
    buf[..2].copy_from_slice(&val.to_le_bytes());
    buf[2..4].copy_from_slice(&val.to_be_bytes());
}

fn write_both_u32(buf: &mut [u8], val: u32) {
    buf[..4].copy_from_slice(&val.to_le_bytes());
    buf[4..8].copy_from_slice(&val.to_be_bytes());
}

fn write_padded_ascii(buf: &mut [u8], text: &str) {
    buf.fill(b' ');
    let bytes = text.as_bytes();
    let n = bytes.len().min(buf.len());
    buf[..n].copy_from_slice(&bytes[..n]);
}

fn write_padded_ucs2be(buf: &mut [u8], text: &str) {
    let mut out = Vec::with_capacity(buf.len());
    for ch in text.encode_utf16() {
        if out.len() + 2 > buf.len() {
            break;
        }
        out.extend_from_slice(&ch.to_be_bytes());
    }
    let n = out.len();
    buf[..n].copy_from_slice(&out);
    for chunk in buf[n..].chunks_mut(2) {
        if chunk.len() == 2 {
            chunk.copy_from_slice(&0x0020u16.to_be_bytes());
        } else {
            chunk[0] = 0x20;
        }
    }
}

fn encode_joliet_name(component: &str, is_dir: bool) -> Result<Vec<u8>> {
    ensure!(
        component.chars().all(|c| (c as u32) <= 0xFFFF),
        anyhow::anyhow!("Joliet 仅支持 BMP Unicode 字符: {component:?}").context(Status::Policy)
    );
    let mut full = component.to_string();
    if !is_dir {
        full.push_str(";1");
    }
    let units: Vec<u16> = full.encode_utf16().collect();
    policy!(
        units.len() <= MAX_JOLIET_UNITS,
        "Joliet 文件名超过 64 个 UTF-16 字符"
    );
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for u in units {
        bytes.extend_from_slice(&u.to_be_bytes());
    }
    Ok(bytes)
}

fn sanitize_iso_component(name: &str, is_dir: bool) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                let u = c.to_ascii_uppercase();
                if u.is_ascii_uppercase() || u.is_ascii_digit() || u == '_' {
                    u
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut out = if is_dir {
        let mut s = clean(name);
        if s.is_empty() {
            s = "DIR".into();
        }
        s.truncate(MAX_ISO_LEVEL2_NAME);
        s
    } else if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        let mut ext_c = clean(ext);
        ext_c.truncate(8);
        let max_stem = MAX_ISO_LEVEL2_NAME.saturating_sub(1 + ext_c.len());
        let mut stem_c = clean(stem);
        stem_c.truncate(max_stem.max(1));
        format!("{stem_c}.{ext_c}")
    } else {
        let mut s = clean(name);
        if s.is_empty() {
            s = "FILE".into();
        }
        s.truncate(MAX_ISO_LEVEL2_NAME);
        s
    };
    out.truncate(MAX_ISO_LEVEL2_NAME);
    out
}

fn unique_iso_name(raw: &str, is_dir: bool, used: &mut HashSet<String>) -> String {
    let base = sanitize_iso_component(raw, is_dir);
    let candidate = if is_dir {
        base.clone()
    } else {
        format!("{base};1")
    };
    if used.insert(candidate.clone()) {
        return candidate;
    }
    for n in 1..=99999usize {
        let suffix = format!("_{n}");
        let mut trimmed = base.clone();
        if !is_dir && let Some((stem, ext)) = trimmed.rsplit_once('.') {
            let max_stem = MAX_ISO_LEVEL2_NAME.saturating_sub(1 + ext.len() + suffix.len());
            let stem_t: String = stem.chars().take(max_stem).collect();
            trimmed = format!("{stem_t}{suffix}.{ext}");
        } else {
            let max_len = MAX_ISO_LEVEL2_NAME.saturating_sub(suffix.len());
            let base_t: String = trimmed.chars().take(max_len).collect();
            trimmed = format!("{base_t}{suffix}");
        }
        let cand = if is_dir {
            trimmed
        } else {
            format!("{trimmed};1")
        };
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    candidate
}

struct DirNode {
    name_iso: String,
    name_joliet: Vec<u8>,
    parent_idx: usize,
    dirs: Vec<usize>,
    files: Vec<FileNode>,
    pvd_lba: u32,
    pvd_size: u32,
    svd_lba: u32,
    svd_size: u32,
}

struct FileNode {
    path: PathBuf,
    size: u64,
    iso_name: String,
    joliet_name: Vec<u8>,
    lba: u32,
}

fn encode_dir_record(id: &[u8], lba: u32, size: u32, is_dir: bool, vol_seq: u16) -> Vec<u8> {
    let rec_len = 33 + id.len() + usize::from(id.len().is_multiple_of(2));
    debug_assert!(rec_len <= 255);
    let mut rec = vec![0u8; rec_len];
    rec[0] = rec_len as u8;
    rec[1] = 0; // ext attr len
    write_both_u32(&mut rec[2..10], lba);
    write_both_u32(&mut rec[10..18], size);
    // Recording date/time: 2026-01-01 00:00:00 UTC
    rec[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    rec[25] = if is_dir { 0x02 } else { 0x00 };
    rec[26] = 0; // file unit size
    rec[27] = 0; // interleave gap
    write_both_u16(&mut rec[28..32], vol_seq);
    rec[32] = id.len() as u8;
    rec[33..33 + id.len()].copy_from_slice(id);
    rec
}

fn layout_dir_records(records: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    for rec in records {
        if pos + rec.len() > SECTOR {
            out.resize(out.len() + (SECTOR - pos), 0);
            pos = 0;
        }
        out.extend_from_slice(rec);
        pos += rec.len();
    }
    if pos > 0 || out.is_empty() {
        out.resize(out.len() + (SECTOR - pos), 0);
    }
    out
}

fn build_dir_bytes(dirs: &[DirNode], idx: usize, joliet: bool) -> Vec<u8> {
    let node = &dirs[idx];
    let parent = &dirs[node.parent_idx];
    let mut records = Vec::with_capacity(2 + node.dirs.len() + node.files.len());
    let (self_lba, self_size, par_lba, par_size) = if joliet {
        (node.svd_lba, node.svd_size, parent.svd_lba, parent.svd_size)
    } else {
        (node.pvd_lba, node.pvd_size, parent.pvd_lba, parent.pvd_size)
    };
    records.push(encode_dir_record(&[0x00], self_lba, self_size, true, 1));
    records.push(encode_dir_record(&[0x01], par_lba, par_size, true, 1));
    for &child_idx in &node.dirs {
        let child = &dirs[child_idx];
        let id = if joliet {
            child.name_joliet.as_slice()
        } else {
            child.name_iso.as_bytes()
        };
        let (lba, size) = if joliet {
            (child.svd_lba, child.svd_size)
        } else {
            (child.pvd_lba, child.pvd_size)
        };
        records.push(encode_dir_record(id, lba, size, true, 1));
    }
    for file in &node.files {
        let id = if joliet {
            file.joliet_name.as_slice()
        } else {
            file.iso_name.as_bytes()
        };
        records.push(encode_dir_record(id, file.lba, file.size as u32, false, 1));
    }
    layout_dir_records(&records)
}

fn build_path_table(dirs: &[DirNode], order: &[usize], joliet: bool, big_endian: bool) -> Vec<u8> {
    let mut index_to_pt_num: BTreeMap<usize, u16> = BTreeMap::new();
    for (pos, &idx) in order.iter().enumerate() {
        index_to_pt_num.insert(idx, (pos + 1) as u16);
    }
    let mut out = Vec::new();
    for (pos, &idx) in order.iter().enumerate() {
        let node = &dirs[idx];
        let id = if pos == 0 {
            &[0x00][..]
        } else if joliet {
            node.name_joliet.as_slice()
        } else {
            node.name_iso.as_bytes()
        };
        let lba = if joliet { node.svd_lba } else { node.pvd_lba };
        let parent_num = index_to_pt_num[&node.parent_idx];
        out.push(id.len() as u8);
        out.push(0); // ext attr len
        if big_endian {
            out.extend_from_slice(&lba.to_be_bytes());
            out.extend_from_slice(&parent_num.to_be_bytes());
        } else {
            out.extend_from_slice(&lba.to_le_bytes());
            out.extend_from_slice(&parent_num.to_le_bytes());
        }
        out.extend_from_slice(id);
        if id.len() % 2 == 1 {
            out.push(0);
        }
    }
    out
}

fn write_pvd(
    total_sectors: u32,
    pt_size: u32,
    pt_l_lba: u32,
    pt_m_lba: u32,
    root: &DirNode,
) -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    s[0] = 1; // Primary Volume Descriptor
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1; // version
    write_padded_ascii(&mut s[8..40], "PINEZIP");
    write_padded_ascii(&mut s[40..72], "PINEZIP_ISO");
    write_both_u32(&mut s[80..88], total_sectors);
    write_both_u16(&mut s[120..124], 1); // volume set size
    write_both_u16(&mut s[124..128], 1); // volume seq number
    write_both_u16(&mut s[128..132], SECTOR as u16);
    write_both_u32(&mut s[132..140], pt_size);
    s[140..144].copy_from_slice(&pt_l_lba.to_le_bytes());
    s[148..152].copy_from_slice(&pt_m_lba.to_be_bytes());
    let root_rec = encode_dir_record(&[0x00], root.pvd_lba, root.pvd_size, true, 1);
    s[156..156 + root_rec.len()].copy_from_slice(&root_rec);
    write_padded_ascii(&mut s[190..318], "");
    write_padded_ascii(&mut s[318..446], "");
    write_padded_ascii(&mut s[446..574], "");
    write_padded_ascii(&mut s[574..702], "PINEZIP");
    write_padded_ascii(&mut s[702..739], "");
    write_padded_ascii(&mut s[739..776], "");
    write_padded_ascii(&mut s[776..813], "");
    s[813..830].copy_from_slice(b"2026010100000000\0");
    s[830..847].copy_from_slice(b"2026010100000000\0");
    s[847..864].copy_from_slice(b"0000000000000000\0");
    s[864..881].copy_from_slice(b"0000000000000000\0");
    s[881] = 1; // file structure version
    s
}

fn write_svd_joliet(
    total_sectors: u32,
    pt_size: u32,
    pt_l_lba: u32,
    pt_m_lba: u32,
    root: &DirNode,
) -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    s[0] = 2; // Supplementary Volume Descriptor
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1; // version
    write_padded_ucs2be(&mut s[8..40], "PINEZIP");
    write_padded_ucs2be(&mut s[40..72], "PINEZIP_ISO");
    write_both_u32(&mut s[80..88], total_sectors);
    // Joliet UCS-2 Level 3 escape sequence
    s[88..91].copy_from_slice(&[0x25, 0x2F, 0x45]);
    write_both_u16(&mut s[120..124], 1);
    write_both_u16(&mut s[124..128], 1);
    write_both_u16(&mut s[128..132], SECTOR as u16);
    write_both_u32(&mut s[132..140], pt_size);
    s[140..144].copy_from_slice(&pt_l_lba.to_le_bytes());
    s[148..152].copy_from_slice(&pt_m_lba.to_be_bytes());
    let root_rec = encode_dir_record(&[0x00], root.svd_lba, root.svd_size, true, 1);
    s[156..156 + root_rec.len()].copy_from_slice(&root_rec);
    write_padded_ucs2be(&mut s[190..318], "");
    write_padded_ucs2be(&mut s[318..446], "");
    write_padded_ucs2be(&mut s[446..574], "");
    write_padded_ucs2be(&mut s[574..702], "PINEZIP");
    s[813..830].copy_from_slice(b"2026010100000000\0");
    s[830..847].copy_from_slice(b"2026010100000000\0");
    s[847..864].copy_from_slice(b"0000000000000000\0");
    s[864..881].copy_from_slice(b"0000000000000000\0");
    s[881] = 1;
    s
}

fn write_terminator() -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    s[0] = 255;
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s
}

fn pad_to_sector(out: &mut File, bytes_written: usize) -> Result<()> {
    let rem = bytes_written % SECTOR;
    if rem != 0 {
        let pad = vec![0u8; SECTOR - rem];
        out.write_all(&pad).context(Status::Io)?;
    }
    Ok(())
}

pub fn write_iso_joliet(out: &mut File, base: &Path, cancel: &AtomicBool) -> Result<()> {
    let parent = base.parent().context("cannot pack a filesystem root")?;
    let mut dirs = vec![DirNode {
        name_iso: String::new(),
        name_joliet: vec![0x00],
        parent_idx: 0,
        dirs: Vec::new(),
        files: Vec::new(),
        pvd_lba: 0,
        pvd_size: 0,
        svd_lba: 0,
        svd_size: 0,
    }];
    let mut dir_map: BTreeMap<String, usize> = BTreeMap::new();
    dir_map.insert(String::new(), 0);
    let mut used_names: BTreeMap<usize, HashSet<String>> = BTreeMap::new();
    let mut total_items = 0usize;

    for entry in walkdir::WalkDir::new(base)
        .follow_links(false)
        .sort_by_file_name()
    {
        checkpoint(cancel)?;
        let entry = entry?;
        let rel = entry
            .path()
            .strip_prefix(parent)?
            .to_str()
            .context("non Unicode path")?
            .replace('\\', "/");
        let is_dir = entry.file_type().is_dir();
        policy!(is_dir || entry.file_type().is_file(), "拒绝链接和特殊文件");
        safe(&rel)?;
        total_items += 1;
        policy!(total_items <= MAX_ITEMS, "ISO 条目数超过上限");

        let (par_key, comp) = match rel.rsplit_once('/') {
            Some((p, c)) => (p.to_string(), c),
            None => (String::new(), rel.as_str()),
        };
        let parent_idx = *dir_map
            .get(&par_key)
            .context("ISO parent directory missing")?;
        let used = used_names.entry(parent_idx).or_default();
        let iso_name = unique_iso_name(comp, is_dir, used);
        let joliet_name = encode_joliet_name(comp, is_dir)?;

        if is_dir {
            let new_idx = dirs.len();
            dirs.push(DirNode {
                name_iso: iso_name,
                name_joliet: joliet_name,
                parent_idx,
                dirs: Vec::new(),
                files: Vec::new(),
                pvd_lba: 0,
                pvd_size: 0,
                svd_lba: 0,
                svd_size: 0,
            });
            dirs[parent_idx].dirs.push(new_idx);
            dir_map.insert(rel, new_idx);
        } else {
            let meta = entry.metadata().context(Status::Io)?;
            let size = meta.len();
            policy!(size <= MAX_ISO_FILE, "ISO 单文件大小不能超过 4 GiB");
            dirs[parent_idx].files.push(FileNode {
                path: entry.path().to_path_buf(),
                size,
                iso_name,
                joliet_name,
                lba: 0,
            });
        }
    }

    // Breadth-first order for ISO path tables
    let mut order = Vec::with_capacity(dirs.len());
    order.push(0usize);
    let mut head = 0usize;
    while head < order.len() {
        let idx = order[head];
        head += 1;
        for &child in &dirs[idx].dirs {
            order.push(child);
        }
    }
    policy!(order.len() <= u16::MAX as usize, "ISO 目录数超过 65535");

    // Pre-size directory extents (contents are independent of LBA until serialized)
    for &idx in &order {
        let pvd_bytes = build_dir_bytes(&dirs, idx, false);
        let svd_bytes = build_dir_bytes(&dirs, idx, true);
        dirs[idx].pvd_size = pvd_bytes.len() as u32;
        dirs[idx].svd_size = svd_bytes.len() as u32;
    }

    let pvd_pt_size = build_path_table(&dirs, &order, false, false).len() as u32;
    let svd_pt_size = build_path_table(&dirs, &order, true, false).len() as u32;
    let pvd_pt_sectors = pvd_pt_size.div_ceil(SECTOR as u32).max(1);
    let svd_pt_sectors = svd_pt_size.div_ceil(SECTOR as u32).max(1);

    let mut next_lba = 19u32;
    let pvd_pt_l_lba = next_lba;
    next_lba += pvd_pt_sectors;
    let pvd_pt_m_lba = next_lba;
    next_lba += pvd_pt_sectors;
    let svd_pt_l_lba = next_lba;
    next_lba += svd_pt_sectors;
    let svd_pt_m_lba = next_lba;
    next_lba += svd_pt_sectors;

    for &idx in &order {
        dirs[idx].pvd_lba = next_lba;
        next_lba += dirs[idx].pvd_size / SECTOR as u32;
    }
    for &idx in &order {
        dirs[idx].svd_lba = next_lba;
        next_lba += dirs[idx].svd_size / SECTOR as u32;
    }

    for &idx in &order {
        for file in &mut dirs[idx].files {
            file.lba = next_lba;
            let sectors = if file.size == 0 {
                0
            } else {
                file.size.div_ceil(SECTOR as u64)
            };
            let next = u64::from(next_lba)
                .checked_add(sectors)
                .context("ISO size overflow")?;
            policy!(next <= u64::from(u32::MAX), "ISO 镜像超过 8 TiB 上限");
            next_lba = next as u32;
        }
    }
    let total_sectors = next_lba;

    // Sectors 0..16: System Area (zeros)
    let zeros = [0u8; SECTOR];
    for _ in 0..16 {
        out.write_all(&zeros).context(Status::Io)?;
    }
    // 16: PVD, 17: SVD (Joliet), 18: Terminator
    out.write_all(&write_pvd(
        total_sectors,
        pvd_pt_size,
        pvd_pt_l_lba,
        pvd_pt_m_lba,
        &dirs[0],
    ))
    .context(Status::Io)?;
    out.write_all(&write_svd_joliet(
        total_sectors,
        svd_pt_size,
        svd_pt_l_lba,
        svd_pt_m_lba,
        &dirs[0],
    ))
    .context(Status::Io)?;
    out.write_all(&write_terminator()).context(Status::Io)?;

    // Path tables
    for (joliet, be) in [(false, false), (false, true), (true, false), (true, true)] {
        let pt = build_path_table(&dirs, &order, joliet, be);
        out.write_all(&pt).context(Status::Io)?;
        pad_to_sector(out, pt.len())?;
    }

    // PVD & SVD directory sectors
    for &idx in &order {
        let bytes = build_dir_bytes(&dirs, idx, false);
        out.write_all(&bytes).context(Status::Io)?;
    }
    for &idx in &order {
        let bytes = build_dir_bytes(&dirs, idx, true);
        out.write_all(&bytes).context(Status::Io)?;
    }

    // File extents (streamed in 64 KiB chunks)
    let mut buf = [0u8; 64 << 10];
    for &idx in &order {
        for file in &dirs[idx].files {
            if file.size == 0 {
                continue;
            }
            let mut f = File::open(&file.path).context(Status::Io)?;
            let mut written = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!(super::Cancelled));
                }
                let n = f.read(&mut buf).context(Status::Io)?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                policy!(written <= file.size, "源文件在打包期间变大");
                out.write_all(&buf[..n]).context(Status::Io)?;
            }
            policy!(written == file.size, "源文件在打包期间变小");
            pad_to_sector(out, (written % SECTOR as u64) as usize)?;
        }
    }
    out.flush().context(Status::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writes_valid_iso_joliet_image() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("光盘资料");
        fs::create_dir_all(src.join("子目录")).unwrap();
        fs::write(src.join("empty.txt"), b"").unwrap();
        fs::write(src.join("子目录").join("说明.txt"), b"hello iso joliet").unwrap();

        let out_path = tmp.path().join("test.iso");
        let mut out = File::create(&out_path).unwrap();
        let cancel = AtomicBool::new(false);
        write_iso_joliet(&mut out, &src, &cancel).unwrap();

        let data = fs::read(&out_path).unwrap();
        assert_eq!(data.len() % SECTOR, 0);
        assert!(data.len() >= 20 * SECTOR);

        let pvd = &data[16 * SECTOR..17 * SECTOR];
        assert_eq!(pvd[0], 1);
        assert_eq!(&pvd[1..6], b"CD001");
        assert_eq!(pvd[6], 1);
        let vol_blocks = u32::from_le_bytes(pvd[80..84].try_into().unwrap());
        assert_eq!(
            vol_blocks,
            u32::from_be_bytes(pvd[84..88].try_into().unwrap())
        );
        assert_eq!((vol_blocks as usize) * SECTOR, data.len());

        let svd = &data[17 * SECTOR..18 * SECTOR];
        assert_eq!(svd[0], 2);
        assert_eq!(&svd[1..6], b"CD001");
        assert_eq!(&svd[88..91], &[0x25, 0x2F, 0x45]);

        let term = &data[18 * SECTOR..19 * SECTOR];
        assert_eq!(term[0], 255);
        assert_eq!(&term[1..6], b"CD001");
    }

    #[test]
    fn rejects_non_bmp_joliet_name() {
        let err = encode_joliet_name("emoji_🌲.txt", false).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
    }

    #[test]
    fn rejects_overlong_joliet_name() {
        let long = format!("{}.txt", "a".repeat(61));
        let err = encode_joliet_name(&long, false).unwrap_err();
        assert_eq!(Status::classify(&err), Status::Policy);
    }
}
