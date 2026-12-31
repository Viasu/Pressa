//! Pure-Rust LHA Level 1 archive writer with `-lh7-` (64 KiB LZSS + canonical Huffman) compression.
use super::{Status, checkpoint, index::MAX_ITEMS, safe};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const DICBIT: usize = 16;
const WIN_SIZE: usize = 1 << DICBIT;
const MAX_DIST: usize = WIN_SIZE - 1;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 256;
const BLOCK_LIMIT: usize = 16_384;

const NC: usize = 256 + MAX_MATCH - MIN_MATCH + 1; // 510
const NP: usize = DICBIT + 1; // 17
const NT: usize = 19;
const CBIT: usize = 9;
const PBIT: usize = 5;
const TBIT: usize = 5;
const MAX_CODE_LEN: usize = 16;

const HASH_BITS: usize = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const HASH_MASK: usize = HASH_SIZE - 1;
const MAX_CHAIN: usize = 64;

const MAX_BASENAME_LEN: usize = 230; // 25 + 230 = 255 fits in Level 1 u8 header_size

/// CRC-16/ARC (reflected polynomial 0xA001, initial value 0x0000).
pub fn crc16_arc(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            acc: 0,
            bits: 0,
        }
    }

    fn put_bits(&mut self, n: u32, val: u32) {
        if n == 0 {
            return;
        }
        let masked = u64::from(val) & ((1u64 << n) - 1);
        self.acc = (self.acc << n) | masked;
        self.bits += n;
        while self.bits >= 8 {
            self.bits -= 8;
            self.out.push((self.acc >> self.bits) as u8);
            self.acc &= (1u64 << self.bits).wrapping_sub(1);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.acc << (8 - self.bits)) as u8);
            self.acc = 0;
            self.bits = 0;
        }
        self.out
    }
}

#[derive(Clone, Copy)]
enum Token {
    Literal(u8),
    Match { len: u16, off: u16 },
}

fn pos_code(off: u16) -> u8 {
    if off == 0 {
        0
    } else {
        (16 - off.leading_zeros()) as u8
    }
}

/// Build length-limited canonical Huffman bit lengths (`<= MAX_CODE_LEN`).
fn build_code_lengths(freq: &[u32]) -> Vec<u8> {
    let n = freq.len();
    let active: Vec<(u64, usize)> = freq
        .iter()
        .enumerate()
        .filter_map(|(i, &f)| (f > 0).then_some((u64::from(f), i)))
        .collect();
    if active.is_empty() {
        return vec![0; n];
    }
    if active.len() == 1 {
        let mut lens = vec![0; n];
        lens[active[0].1] = 1;
        return lens;
    }

    // Build Huffman tree using a simple sorted-node list (NC <= 510, tiny & fast).
    struct Node {
        freq: u64,
        sym: Option<usize>,
        left: Option<usize>,
        right: Option<usize>,
    }
    let mut nodes: Vec<Node> = active
        .iter()
        .map(|&(f, sym)| Node {
            freq: f,
            sym: Some(sym),
            left: None,
            right: None,
        })
        .collect();
    let mut queue: Vec<usize> = (0..nodes.len()).collect();
    while queue.len() > 1 {
        queue.sort_by_key(|&idx| (std::cmp::Reverse(nodes[idx].freq), std::cmp::Reverse(idx)));
        let a = queue.pop().unwrap();
        let b = queue.pop().unwrap();
        let parent_idx = nodes.len();
        nodes.push(Node {
            freq: nodes[a].freq + nodes[b].freq,
            sym: None,
            left: Some(a),
            right: Some(b),
        });
        queue.push(parent_idx);
    }

    let mut lens = vec![0u8; n];
    let mut stack = vec![(queue[0], 0usize)];
    let mut overflow = false;
    while let Some((idx, depth)) = stack.pop() {
        if let Some(sym) = nodes[idx].sym {
            let d = depth.max(1);
            if d > MAX_CODE_LEN {
                overflow = true;
                lens[sym] = MAX_CODE_LEN as u8;
            } else {
                lens[sym] = d as u8;
            }
        } else {
            if let Some(l) = nodes[idx].left {
                stack.push((l, depth + 1));
            }
            if let Some(r) = nodes[idx].right {
                stack.push((r, depth + 1));
            }
        }
    }

    if overflow {
        // Restore Kraft inequality sum <= 2^MAX_CODE_LEN while keeping all lengths <= MAX_CODE_LEN.
        let mut bl_count = [0i64; MAX_CODE_LEN + 1];
        for &l in &lens {
            if l > 0 {
                bl_count[l as usize] += 1;
            }
        }
        let max_sum = 1i64 << MAX_CODE_LEN;
        let kraft = |counts: &[i64; MAX_CODE_LEN + 1]| -> i64 {
            let mut s = 0i64;
            for (l, &count) in counts.iter().enumerate().take(MAX_CODE_LEN + 1).skip(1) {
                s += count * (1i64 << (MAX_CODE_LEN - l));
            }
            s
        };
        while kraft(&bl_count) > max_sum {
            if let Some(bits) = (1..MAX_CODE_LEN).rev().find(|&b| bl_count[b] > 0) {
                bl_count[bits] -= 1;
                bl_count[bits + 1] += 2;
                bl_count[MAX_CODE_LEN] -= 1;
            } else {
                break;
            }
        }
        // Reassign lengths sorted by frequency descending (shortest codes for highest freq).
        let mut syms: Vec<(u64, usize)> = active;
        syms.sort_by_key(|&(f, i)| (std::cmp::Reverse(f), i));
        let mut pos = 0usize;
        for (bits, &count) in bl_count.iter().enumerate().take(MAX_CODE_LEN + 1).skip(1) {
            for _ in 0..count {
                if pos < syms.len() {
                    lens[syms[pos].1] = bits as u8;
                    pos += 1;
                }
            }
        }
    }
    lens
}

fn build_canonical_codes(lens: &[u8]) -> Vec<u16> {
    let mut bl_count = [0u32; MAX_CODE_LEN + 1];
    for &l in lens {
        if l > 0 {
            bl_count[l as usize] += 1;
        }
    }
    let mut next_code = [0u32; MAX_CODE_LEN + 1];
    let mut code = 0u32;
    for bits in 1..=MAX_CODE_LEN {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u16; lens.len()];
    for (sym, &l) in lens.iter().enumerate() {
        if l > 0 {
            codes[sym] = next_code[l as usize] as u16;
            next_code[l as usize] += 1;
        }
    }
    codes
}

fn write_pt_len(bw: &mut BitWriter, lens: &[u8], n: usize, nbit: u32, i_special: Option<usize>) {
    let active: Vec<usize> = (0..n).filter(|&i| lens[i] > 0).collect();
    if active.is_empty() {
        bw.put_bits(nbit, 0);
        bw.put_bits(nbit, 0);
        return;
    }
    if active.len() == 1 {
        bw.put_bits(nbit, 0);
        bw.put_bits(nbit, active[0] as u32);
        return;
    }
    let used = active.last().copied().unwrap() + 1;
    bw.put_bits(nbit, used as u32);
    let mut i = 0;
    while i < used {
        if Some(i) == i_special {
            let mut zeros = 0u32;
            while zeros < 3 && i + (zeros as usize) < used && lens[i + zeros as usize] == 0 {
                zeros += 1;
            }
            bw.put_bits(2, zeros);
            i += zeros as usize;
            if i >= used {
                break;
            }
        }
        let l = lens[i];
        if l < 7 {
            bw.put_bits(3, u32::from(l));
        } else {
            bw.put_bits(3, 7);
            for _ in 0..(l - 7) {
                bw.put_bits(1, 1);
            }
            bw.put_bits(1, 0);
        }
        i += 1;
    }
}

enum CLenSym {
    Sym(usize),
    Run1(u32), // 4-bit extra
    Run2(u32), // 9-bit extra
}

fn encode_c_len_rle(c_len: &[u8], used: usize) -> (Vec<CLenSym>, [u32; NT]) {
    let mut ops = Vec::new();
    let mut t_freq = [0u32; NT];
    let mut i = 0;
    while i < used {
        let l = c_len[i];
        if l == 0 {
            let mut count = 0usize;
            while i + count < used && c_len[i + count] == 0 {
                count += 1;
            }
            i += count;
            while count > 0 {
                if count <= 2 {
                    ops.push(CLenSym::Sym(0));
                    t_freq[0] += 1;
                    count -= 1;
                } else if count <= 18 {
                    ops.push(CLenSym::Run1((count - 3) as u32));
                    t_freq[1] += 1;
                    count = 0;
                } else if count == 19 {
                    ops.push(CLenSym::Sym(0));
                    t_freq[0] += 1;
                    ops.push(CLenSym::Run1(15));
                    t_freq[1] += 1;
                    count = 0;
                } else {
                    let chunk = count.min(531);
                    ops.push(CLenSym::Run2((chunk - 20) as u32));
                    t_freq[2] += 1;
                    count -= chunk;
                }
            }
        } else {
            let sym = (l as usize) + 2;
            ops.push(CLenSym::Sym(sym));
            t_freq[sym] += 1;
            i += 1;
        }
    }
    (ops, t_freq)
}

fn compress_lh7(data: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>> {
    let mut bw = BitWriter::new(data.len() / 2 + 64);
    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; WIN_SIZE];
    let hash3 = |pos: usize| -> usize {
        (((data[pos] as usize) << 10) ^ ((data[pos + 1] as usize) << 5) ^ (data[pos + 2] as usize))
            & HASH_MASK
    };

    let mut pos = 0usize;
    while pos < data.len() {
        checkpoint(cancel)?;
        let mut tokens = Vec::with_capacity(BLOCK_LIMIT.min(data.len() - pos));
        let mut c_freq = [0u32; NC];
        let mut p_freq = [0u32; NP];

        while pos < data.len() && tokens.len() < BLOCK_LIMIT {
            if tokens.len() % 1024 == 0 {
                checkpoint(cancel)?;
            }
            let mut best_len = 0usize;
            let mut best_dist = 0usize;
            if pos + MIN_MATCH <= data.len() {
                let h = hash3(pos);
                let mut cand = head[h];
                let mut steps = 0usize;
                let max_len = MAX_MATCH.min(data.len() - pos);
                while cand != u32::MAX && steps < MAX_CHAIN {
                    let cpos = cand as usize;
                    if pos <= cpos || pos - cpos > MAX_DIST {
                        break;
                    }
                    let mut mlen = 0usize;
                    while mlen < max_len && data[cpos + mlen] == data[pos + mlen] {
                        mlen += 1;
                    }
                    if mlen > best_len && mlen >= MIN_MATCH {
                        best_len = mlen;
                        best_dist = pos - cpos;
                        if best_len == max_len {
                            break;
                        }
                    }
                    let nxt = prev[cpos & (WIN_SIZE - 1)];
                    if nxt == cand || nxt as usize >= cpos {
                        break;
                    }
                    cand = nxt;
                    steps += 1;
                }
                prev[pos & (WIN_SIZE - 1)] = head[h];
                head[h] = pos as u32;
            }

            if best_len >= MIN_MATCH {
                let off = (best_dist - 1) as u16;
                let c_sym = 256 + (best_len - MIN_MATCH);
                let p_sym = pos_code(off) as usize;
                c_freq[c_sym] += 1;
                p_freq[p_sym] += 1;
                tokens.push(Token::Match {
                    len: best_len as u16,
                    off,
                });
                for step in 1..best_len {
                    let ip = pos + step;
                    if ip + MIN_MATCH <= data.len() {
                        let h = hash3(ip);
                        prev[ip & (WIN_SIZE - 1)] = head[h];
                        head[h] = ip as u32;
                    }
                }
                pos += best_len;
            } else {
                let b = data[pos];
                c_freq[b as usize] += 1;
                tokens.push(Token::Literal(b));
                pos += 1;
            }
        }

        let c_active: Vec<usize> = (0..NC).filter(|&i| c_freq[i] > 0).collect();
        let c_len = build_code_lengths(&c_freq);
        let c_code = build_canonical_codes(&c_len);
        let p_len = build_code_lengths(&p_freq);
        let p_code = build_canonical_codes(&p_len);

        // 1. block_size (16 bits)
        bw.put_bits(16, tokens.len() as u32);

        // 2 & 3. t_len + c_len
        if c_active.is_empty() {
            write_pt_len(&mut bw, &[0; NT], NT, TBIT as u32, Some(3));
            bw.put_bits(CBIT as u32, 0);
            bw.put_bits(CBIT as u32, 0);
        } else if c_active.len() == 1 {
            write_pt_len(&mut bw, &[0; NT], NT, TBIT as u32, Some(3));
            bw.put_bits(CBIT as u32, 0);
            bw.put_bits(CBIT as u32, c_active[0] as u32);
        } else {
            let c_used = c_active.last().copied().unwrap() + 1;
            let (ops, t_freq) = encode_c_len_rle(&c_len, c_used);
            let t_len = build_code_lengths(&t_freq);
            let t_code = build_canonical_codes(&t_len);
            let t_active: Vec<usize> = (0..NT).filter(|&i| t_freq[i] > 0).collect();

            write_pt_len(&mut bw, &t_len, NT, TBIT as u32, Some(3));
            bw.put_bits(CBIT as u32, c_used as u32);
            for op in ops {
                match op {
                    CLenSym::Sym(s) => {
                        if t_active.len() > 1 {
                            bw.put_bits(u32::from(t_len[s]), u32::from(t_code[s]));
                        }
                    }
                    CLenSym::Run1(extra) => {
                        if t_active.len() > 1 {
                            bw.put_bits(u32::from(t_len[1]), u32::from(t_code[1]));
                        }
                        bw.put_bits(4, extra);
                    }
                    CLenSym::Run2(extra) => {
                        if t_active.len() > 1 {
                            bw.put_bits(u32::from(t_len[2]), u32::from(t_code[2]));
                        }
                        bw.put_bits(9, extra);
                    }
                }
            }
        }

        // 4. p_len
        write_pt_len(&mut bw, &p_len, NP, PBIT as u32, None);

        // 5. tokens
        let p_single = (0..NP).filter(|&i| p_freq[i] > 0).count() <= 1;
        for tok in tokens {
            match tok {
                Token::Literal(b) => {
                    if c_active.len() > 1 {
                        bw.put_bits(u32::from(c_len[b as usize]), u32::from(c_code[b as usize]));
                    }
                }
                Token::Match { len, off } => {
                    let cs = 256 + (len as usize - MIN_MATCH);
                    if c_active.len() > 1 {
                        bw.put_bits(u32::from(c_len[cs]), u32::from(c_code[cs]));
                    }
                    let p = pos_code(off);
                    if !p_single {
                        bw.put_bits(u32::from(p_len[p as usize]), u32::from(p_code[p as usize]));
                    }
                    if p >= 2 {
                        let extra_bits = u32::from(p - 1);
                        bw.put_bits(extra_bits, u32::from(off) & ((1u32 << extra_bits) - 1));
                    }
                }
            }
        }
    }
    Ok(bw.finish())
}

fn write_level1_header(
    out: &mut File,
    method: &[u8; 5],
    basename: &[u8],
    dir_components: &[&str],
    original_size: u32,
    compressed_data: &[u8],
    crc16: u16,
) -> Result<()> {
    let mut ext_hdr = if dir_components.is_empty() {
        Vec::new()
    } else {
        let mut payload = Vec::new();
        for comp in dir_components {
            payload.extend_from_slice(comp.as_bytes());
            payload.push(0xFF);
        }
        let ext_size = (1 + payload.len() + 2) as u16;
        let mut ext = Vec::with_capacity(ext_size as usize);
        ext.push(0x02); // directory extended header
        ext.extend_from_slice(&payload);
        ext.extend_from_slice(&0u16.to_le_bytes()); // next extended header size
        ext
    };
    let mut first_ext_size = ext_hdr.len() as u16;
    if !basename.is_ascii() || dir_components.iter().any(|part| !part.is_ascii()) {
        let mut codepage = vec![0x46];
        codepage.extend_from_slice(&65001u32.to_le_bytes());
        codepage.extend_from_slice(&(ext_hdr.len() as u16).to_le_bytes());
        first_ext_size = codepage.len() as u16;
        codepage.extend_from_slice(&ext_hdr);
        ext_hdr = codepage;
    }
    let skip_size = (compressed_data.len() as u32)
        .checked_add(ext_hdr.len() as u32)
        .context("LHA skip_size overflow")?;

    let header_size = 25 + basename.len();
    let mut hdr = Vec::with_capacity(2 + header_size + ext_hdr.len());
    hdr.push(header_size as u8);
    hdr.push(0); // checksum placeholder
    hdr.extend_from_slice(method);
    hdr.extend_from_slice(&skip_size.to_le_bytes());
    hdr.extend_from_slice(&original_size.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes()); // DOS timestamp
    hdr.push(0x20); // fixed attr
    hdr.push(0x01); // level 1 header
    hdr.push(basename.len() as u8);
    hdr.extend_from_slice(basename);
    hdr.extend_from_slice(&crc16.to_le_bytes());
    hdr.push(b'U'); // OS ID
    hdr.extend_from_slice(&first_ext_size.to_le_bytes());
    let sum = hdr[2..2 + header_size]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    hdr[1] = sum;
    hdr.extend_from_slice(&ext_hdr);

    out.write_all(&hdr).context(Status::Io)?;
    if !compressed_data.is_empty() {
        out.write_all(compressed_data).context(Status::Io)?;
    }
    Ok(())
}

pub fn write_lzh(out: &mut File, base: &Path, cancel: &AtomicBool) -> Result<()> {
    let parent = base.parent().context("cannot pack a filesystem root")?;
    let mut count = 0usize;
    for entry in walkdir::WalkDir::new(base)
        .follow_links(false)
        .sort_by_file_name()
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!(super::Cancelled));
        }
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
        count += 1;
        policy!(count <= MAX_ITEMS, "LHA 条目数超过上限");

        let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        ensure!(!parts.is_empty(), Status::Policy);
        let (dir_components, basename_str) = if is_dir {
            (parts.as_slice(), "")
        } else {
            (&parts[..parts.len() - 1], parts[parts.len() - 1])
        };
        let basename = basename_str.as_bytes();
        policy!(
            basename.len() <= MAX_BASENAME_LEN,
            "LHA 文件名超过 230 字节上限"
        );

        if is_dir {
            write_level1_header(out, b"-lhd-", b"", dir_components, 0, &[], 0)?;
        } else {
            let meta = entry.metadata().context(Status::Io)?;
            let size = meta.len();
            policy!(size <= u32::MAX as u64, "LHA 单文件大小不能超过 4 GiB");
            if size == 0 {
                write_level1_header(out, b"-lh0-", basename, dir_components, 0, &[], 0)?;
            } else {
                let raw = fs::read(entry.path()).context(Status::Io)?;
                policy!(raw.len() as u64 == size, "源文件在打包期间发生变化");
                let crc = crc16_arc(&raw);
                let compressed = compress_lh7(&raw, cancel)?;
                if compressed.len() < raw.len() {
                    write_level1_header(
                        out,
                        b"-lh7-",
                        basename,
                        dir_components,
                        raw.len() as u32,
                        &compressed,
                        crc,
                    )?;
                } else {
                    write_level1_header(
                        out,
                        b"-lh0-",
                        basename,
                        dir_components,
                        raw.len() as u32,
                        &raw,
                        crc,
                    )?;
                }
            }
        }
    }
    out.write_all(&[0x00]).context(Status::Io)?;
    out.flush().context(Status::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_arc_check_value() {
        assert_eq!(crc16_arc(b"123456789"), 0xBB3D);
    }

    #[test]
    fn writes_lzh_with_dirs_empty_compressible_and_incompressible() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("pkg");
        fs::create_dir_all(src.join("empty_dir")).unwrap();
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("empty.txt"), b"").unwrap();
        fs::write(
            src.join("nested").join("text.txt"),
            "hello lha lh7 compression! ".repeat(200),
        )
        .unwrap();
        // Deterministic pseudo-random incompressible bytes (LCG)
        let mut x = 0x1234_5678u32;
        let random: Vec<u8> = (0..1024)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect();
        fs::write(src.join("rand.bin"), &random).unwrap();

        let out_path = tmp.path().join("out.lzh");
        let mut out = File::create(&out_path).unwrap();
        let cancel = AtomicBool::new(false);
        write_lzh(&mut out, &src, &cancel).unwrap();

        let data = fs::read(&out_path).unwrap();
        assert_eq!(*data.last().unwrap(), 0x00);

        // Parse Level 1 headers to verify checksums, methods, and sizes.
        let mut pos = 0usize;
        let mut saw_dir = false;
        let mut saw_empty = false;
        let mut saw_lh7 = false;
        let mut saw_rand = false;
        while pos < data.len() && data[pos] != 0 {
            let hlen = data[pos] as usize;
            let csum = data[pos + 1];
            let calc = data[pos + 2..pos + 2 + hlen]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b));
            assert_eq!(csum, calc);
            let method = &data[pos + 2..pos + 7];
            let skip = u32::from_le_bytes(data[pos + 7..pos + 11].try_into().unwrap()) as usize;
            let orig = u32::from_le_bytes(data[pos + 11..pos + 15].try_into().unwrap());
            assert_eq!(data[pos + 20], 0x01);
            let nlen = data[pos + 21] as usize;
            let name = std::str::from_utf8(&data[pos + 22..pos + 22 + nlen]).unwrap();
            match method {
                b"-lhd-" => saw_dir = true,
                b"-lh0-" if name == "empty.txt" && orig == 0 => saw_empty = true,
                b"-lh7-" if name == "text.txt" => saw_lh7 = true,
                b"-lh0-" | b"-lh7-" if name == "rand.bin" => saw_rand = true,
                _ => {}
            }
            pos += 2 + hlen + skip;
        }
        assert_eq!(pos, data.len() - 1);
        assert!(saw_dir && saw_empty && saw_lh7 && saw_rand);
    }
}
