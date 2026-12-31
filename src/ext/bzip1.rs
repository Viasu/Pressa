//! Pure-Rust streaming decoder for legacy `bzip` (bzip1 / `BZ0`) archives.
//!
//! Format structure (per block, following the 4-byte `BZ0[1-9]` header):
//! - Adaptive arithmetic/range coded bitstream over:
//!   - 48-bit block magic `0x314159265359` (data block) or `0x177245385090` (end-of-stream)
//!   - Data block: 32-bit CRC, 24-bit `orig_ptr`, 256-bit `in_use` bitmap,
//!     and adaptive-modelled MTF + RUNA/RUNB symbols ending with EOB (`num_in_use + 1`).
//!   - Inverse Burrows-Wheeler Transform (`LF` mapping)
//!   - RLE1 decoding (runs of 4 identical bytes followed by repeat count `0..=255`).
//! - End-of-stream: 32-bit combined CRC (`combined = combined.rotate_left(1) ^ block_crc`).
use std::io::{self, Read};

pub const BZ1_MAGIC: &[u8] = b"BZ0";
pub(crate) const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
pub(crate) const EOS_MAGIC: u64 = 0x1772_4538_5090;
const RANGE_BITS: u32 = 31;
const RANGE_TOP: u64 = 1u64 << RANGE_BITS;
const RANGE_HALF: u64 = RANGE_TOP >> 1;
const RANGE_QUARTER: u64 = RANGE_TOP >> 2;
const RANGE_THREE_QUARTER: u64 = RANGE_QUARTER * 3;
const MAX_FREQ: u32 = 16_383;
const MAX_BLOCK_LEN: usize = 900_000;

struct BitReader<R: Read> {
    inner: R,
    buf: u8,
    bits_left: u8,
    eof: bool,
}

impl<R: Read> BitReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: 0,
            bits_left: 0,
            eof: false,
        }
    }

    fn read_bit(&mut self) -> io::Result<u64> {
        if self.bits_left == 0 {
            if self.eof {
                return Ok(0);
            }
            let mut b = [0u8; 1];
            match self.inner.read(&mut b)? {
                0 => {
                    self.eof = true;
                    return Ok(0);
                }
                _ => {
                    self.buf = b[0];
                    self.bits_left = 8;
                }
            }
        }
        self.bits_left -= 1;
        Ok(u64::from((self.buf >> self.bits_left) & 1))
    }
}

struct ArithModel {
    freqs: Vec<u32>,
    total: u32,
}

impl ArithModel {
    fn new(num_syms: usize) -> Self {
        Self {
            freqs: vec![1u32; num_syms],
            total: num_syms as u32,
        }
    }

    fn update(&mut self, sym: usize) {
        self.freqs[sym] += 1;
        self.total += 1;
        if self.total >= MAX_FREQ {
            let mut sum = 0u32;
            for f in &mut self.freqs {
                *f = (*f).div_ceil(2);
                sum += *f;
            }
            self.total = sum;
        }
    }

    #[cfg(test)]
    fn cum_range(&self, sym: usize) -> (u32, u32) {
        let mut lo = 0u32;
        for &f in &self.freqs[..sym] {
            lo += f;
        }
        (lo, lo + self.freqs[sym])
    }

    fn find_sym(&self, target: u32) -> (usize, u32, u32) {
        let mut cum = 0u32;
        for (i, &f) in self.freqs.iter().enumerate() {
            if target < cum + f {
                return (i, cum, cum + f);
            }
            cum += f;
        }
        let last = self.freqs.len() - 1;
        (last, self.total - self.freqs[last], self.total)
    }
}

struct ArithDecoder<R: Read> {
    bits: BitReader<R>,
    low: u64,
    high: u64,
    value: u64,
}

impl<R: Read> ArithDecoder<R> {
    fn new(mut bits: BitReader<R>) -> io::Result<Self> {
        let mut value = 0u64;
        for _ in 0..RANGE_BITS {
            value = (value << 1) | bits.read_bit()?;
        }
        Ok(Self {
            bits,
            low: 0,
            high: RANGE_TOP - 1,
            value,
        })
    }

    fn decode_sym(&mut self, model: &mut ArithModel) -> io::Result<usize> {
        let range = self.high - self.low + 1;
        let total = u64::from(model.total);
        let scaled = (((self.value - self.low + 1) * total - 1) / range) as u32;
        let (sym, sym_lo, sym_hi) = model.find_sym(scaled.min(model.total - 1));
        self.high = self.low + (range * u64::from(sym_hi)) / total - 1;
        self.low += (range * u64::from(sym_lo)) / total;
        loop {
            if self.high < RANGE_HALF {
                // Both in lower half
            } else if self.low >= RANGE_HALF {
                self.value -= RANGE_HALF;
                self.low -= RANGE_HALF;
                self.high -= RANGE_HALF;
            } else if self.low >= RANGE_QUARTER && self.high < RANGE_THREE_QUARTER {
                self.value -= RANGE_QUARTER;
                self.low -= RANGE_QUARTER;
                self.high -= RANGE_QUARTER;
            } else {
                break;
            }
            self.low <<= 1;
            self.high = (self.high << 1) | 1;
            self.value = (self.value << 1) | self.bits.read_bit()?;
        }
        model.update(sym);
        Ok(sym)
    }

    fn decode_bits(&mut self, model: &mut ArithModel, n: usize) -> io::Result<u64> {
        let mut out = 0u64;
        for _ in 0..n {
            out = (out << 1) | (self.decode_sym(model)? as u64);
        }
        Ok(out)
    }
}

pub struct Bz1Reader<R: Read> {
    dec: ArithDecoder<R>,
    max_block: usize,
    combined_crc: u32,
    out_buf: Vec<u8>,
    out_pos: usize,
    eof: bool,
    bit_model: ArithModel,
}

impl<R: Read> Bz1Reader<R> {
    pub fn new(mut inner: R) -> io::Result<Self> {
        let mut hdr = [0u8; 4];
        inner.read_exact(&mut hdr)?;
        if &hdr[..3] != BZ1_MAGIC || !matches!(hdr[3], b'1'..=b'9') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BZ0 header",
            ));
        }
        let max_block = (usize::from(hdr[3] - b'0') * 100_000).min(MAX_BLOCK_LEN);
        let dec = ArithDecoder::new(BitReader::new(inner))?;
        Ok(Self {
            dec,
            max_block,
            combined_crc: 0,
            out_buf: Vec::new(),
            out_pos: 0,
            eof: false,
            bit_model: ArithModel::new(2),
        })
    }

    fn read_next_block(&mut self) -> io::Result<()> {
        let magic = self.dec.decode_bits(&mut self.bit_model, 48)?;
        if magic == EOS_MAGIC {
            let expected_combined = self.dec.decode_bits(&mut self.bit_model, 32)? as u32;
            if expected_combined != self.combined_crc {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BZ0 combined CRC mismatch",
                ));
            }
            self.eof = true;
            return Ok(());
        }
        if magic != BLOCK_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BZ0 block magic",
            ));
        }

        let block_crc = self.dec.decode_bits(&mut self.bit_model, 32)? as u32;
        let orig_ptr = self.dec.decode_bits(&mut self.bit_model, 24)? as usize;

        let mut in_use = [false; 256];
        let mut seq_to_unseq = Vec::with_capacity(256);
        for (i, slot) in in_use.iter_mut().enumerate() {
            if self.dec.decode_sym(&mut self.bit_model)? != 0 {
                *slot = true;
                seq_to_unseq.push(i as u8);
            }
        }
        let num_in_use = seq_to_unseq.len();
        let eob = num_in_use + 1;
        let mut mtf_model = ArithModel::new(eob + 1);
        let mut mtf = seq_to_unseq;

        let mut bwt_last = Vec::new();
        let mut run_power = 0u32;
        let mut run_len = 0usize;
        let flush_run = |bwt_last: &mut Vec<u8>,
                         mtf: &[u8],
                         run_len: &mut usize,
                         max: usize|
         -> io::Result<()> {
            if *run_len > 0 {
                if mtf.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 empty alphabet",
                    ));
                }
                if bwt_last.len().saturating_add(*run_len) > max {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 block too large",
                    ));
                }
                bwt_last.resize(bwt_last.len() + *run_len, mtf[0]);
                *run_len = 0;
            }
            Ok(())
        };

        loop {
            let sym = self.dec.decode_sym(&mut mtf_model)?;
            if sym == 0 {
                run_len = run_len.saturating_add(1usize << run_power);
                run_power = run_power.saturating_add(1);
                if run_power > 20 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 run overflow",
                    ));
                }
            } else if sym == 1 {
                run_len = run_len.saturating_add(2usize << run_power);
                run_power = run_power.saturating_add(1);
                if run_power > 20 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 run overflow",
                    ));
                }
            } else {
                flush_run(&mut bwt_last, &mtf, &mut run_len, self.max_block)?;
                run_power = 0;
                if sym == eob {
                    break;
                }
                let idx = sym - 1;
                if idx >= mtf.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 invalid MTF index",
                    ));
                }
                let byte = mtf.remove(idx);
                mtf.insert(0, byte);
                if bwt_last.len() >= self.max_block {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "BZ0 block too large",
                    ));
                }
                bwt_last.push(byte);
            }
        }

        let rle1 = inverse_bwt(&bwt_last, orig_ptr)?;
        let decoded = decode_rle1(&rle1, self.max_block * 4)?;
        let actual_crc = crc32fast::hash(&decoded);
        if actual_crc != block_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "BZ0 block CRC mismatch",
            ));
        }
        self.combined_crc = self.combined_crc.rotate_left(1) ^ block_crc;
        self.out_buf = decoded;
        self.out_pos = 0;
        Ok(())
    }
}

impl<R: Read> Read for Bz1Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.out_pos >= self.out_buf.len() {
            if self.eof {
                return Ok(0);
            }
            self.read_next_block()?;
        }
        let avail = self.out_buf.len() - self.out_pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.out_buf[self.out_pos..self.out_pos + n]);
        self.out_pos += n;
        Ok(n)
    }
}

fn inverse_bwt(last: &[u8], orig_ptr: usize) -> io::Result<Vec<u8>> {
    let n = last.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    if orig_ptr >= n {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "BZ0 orig_ptr out of bounds",
        ));
    }
    let mut counts = [0usize; 256];
    for &b in last {
        counts[usize::from(b)] += 1;
    }
    let mut base = [0usize; 256];
    let mut sum = 0usize;
    for i in 0..256 {
        base[i] = sum;
        sum += counts[i];
    }
    let mut lf = vec![0usize; n];
    for (i, &b) in last.iter().enumerate() {
        let slot = usize::from(b);
        lf[base[slot]] = i;
        base[slot] += 1;
    }
    let mut out = Vec::with_capacity(n);
    let mut pos = lf[orig_ptr];
    for _ in 0..n {
        out.push(last[pos]);
        pos = lf[pos];
    }
    Ok(out)
}

fn decode_rle1(input: &[u8], max_out: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        let mut run = 1usize;
        while i + run < input.len() && run < 4 && input[i + run] == b {
            run += 1;
        }
        if out.len().saturating_add(run) > max_out {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "BZ0 RLE1 overflow",
            ));
        }
        out.resize(out.len() + run, b);
        i += run;
        if run == 4 {
            if i >= input.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BZ0 truncated RLE1 count",
                ));
            }
            let extra = usize::from(input[i]);
            i += 1;
            if out.len().saturating_add(extra) > max_out {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BZ0 RLE1 overflow",
                ));
            }
            out.resize(out.len() + extra, b);
        }
    }
    Ok(out)
}

/// Test/fixture encoder matching `Bz1Reader`.
#[cfg(test)]
pub(crate) fn encode_bz1(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = vec![b'B', b'Z', b'0', b'0' + level.clamp(1, 9)];
    let mut enc = ArithEncoder::new();
    let mut bit_model = ArithModel::new(2);
    let max_block = (usize::from(level.clamp(1, 9)) * 100_000).min(MAX_BLOCK_LEN);
    let mut combined_crc = 0u32;

    if !data.is_empty() {
        for chunk in data.chunks(max_block.max(1)) {
            let block_crc = crc32fast::hash(chunk);
            combined_crc = combined_crc.rotate_left(1) ^ block_crc;
            let rle1 = encode_rle1(chunk);
            let (last, orig_ptr) = forward_bwt(&rle1);

            enc.encode_bits(&mut bit_model, BLOCK_MAGIC, 48);
            enc.encode_bits(&mut bit_model, u64::from(block_crc), 32);
            enc.encode_bits(&mut bit_model, orig_ptr as u64, 24);

            let mut in_use = [false; 256];
            for &b in &last {
                in_use[usize::from(b)] = true;
            }
            let mut mtf = Vec::new();
            for (i, &u) in in_use.iter().enumerate() {
                enc.encode_sym(&mut bit_model, usize::from(u));
                if u {
                    mtf.push(i as u8);
                }
            }
            let eob = mtf.len() + 1;
            let mut mtf_model = ArithModel::new(eob + 1);
            let mut zero_run = 0usize;
            let emit_zero_run =
                |enc: &mut ArithEncoder, model: &mut ArithModel, run: &mut usize| {
                    let mut z = *run;
                    while z > 0 {
                        z -= 1;
                        enc.encode_sym(model, z & 1);
                        z >>= 1;
                    }
                    *run = 0;
                };
            for &b in &last {
                let idx = mtf.iter().position(|&x| x == b).unwrap();
                if idx == 0 {
                    zero_run += 1;
                } else {
                    emit_zero_run(&mut enc, &mut mtf_model, &mut zero_run);
                    let val = mtf.remove(idx);
                    mtf.insert(0, val);
                    enc.encode_sym(&mut mtf_model, idx + 1);
                }
            }
            emit_zero_run(&mut enc, &mut mtf_model, &mut zero_run);
            enc.encode_sym(&mut mtf_model, eob);
        }
    }

    enc.encode_bits(&mut bit_model, EOS_MAGIC, 48);
    enc.encode_bits(&mut bit_model, u64::from(combined_crc), 32);
    out.extend_from_slice(&enc.finish());
    out
}

#[cfg(test)]
struct ArithEncoder {
    low: u64,
    high: u64,
    pending: usize,
    out: Vec<u8>,
    cur: u8,
    bits_used: u8,
}

#[cfg(test)]
impl ArithEncoder {
    fn new() -> Self {
        Self {
            low: 0,
            high: RANGE_TOP - 1,
            pending: 0,
            out: Vec::new(),
            cur: 0,
            bits_used: 0,
        }
    }

    fn emit_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bits_used += 1;
        if self.bits_used == 8 {
            self.out.push(self.cur);
            self.cur = 0;
            self.bits_used = 0;
        }
    }

    fn emit_with_pending(&mut self, bit: u8) {
        self.emit_bit(bit);
        let opp = bit ^ 1;
        while self.pending > 0 {
            self.emit_bit(opp);
            self.pending -= 1;
        }
    }

    fn encode_sym(&mut self, model: &mut ArithModel, sym: usize) {
        let range = self.high - self.low + 1;
        let total = u64::from(model.total);
        let (sym_lo, sym_hi) = model.cum_range(sym);
        self.high = self.low + (range * u64::from(sym_hi)) / total - 1;
        self.low += (range * u64::from(sym_lo)) / total;
        loop {
            if self.high < RANGE_HALF {
                self.emit_with_pending(0);
            } else if self.low >= RANGE_HALF {
                self.emit_with_pending(1);
                self.low -= RANGE_HALF;
                self.high -= RANGE_HALF;
            } else if self.low >= RANGE_QUARTER && self.high < RANGE_THREE_QUARTER {
                self.pending += 1;
                self.low -= RANGE_QUARTER;
                self.high -= RANGE_QUARTER;
            } else {
                break;
            }
            self.low <<= 1;
            self.high = (self.high << 1) | 1;
        }
        model.update(sym);
    }

    fn encode_bits(&mut self, model: &mut ArithModel, value: u64, n: usize) {
        for i in (0..n).rev() {
            self.encode_sym(model, ((value >> i) & 1) as usize);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.pending += 1;
        if self.low < RANGE_QUARTER {
            self.emit_with_pending(0);
        } else {
            self.emit_with_pending(1);
        }
        if self.bits_used > 0 {
            self.out.push(self.cur << (8 - self.bits_used));
        }
        self.out
    }
}

#[cfg(test)]
fn encode_rle1(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        let mut run = 1;
        while i + run < input.len() && run < 259 && input[i + run] == b {
            run += 1;
        }
        if run >= 4 {
            out.extend_from_slice(&[b, b, b, b, (run - 4) as u8]);
        } else {
            out.resize(out.len() + run, b);
        }
        i += run;
    }
    out
}

#[cfg(test)]
fn forward_bwt(input: &[u8]) -> (Vec<u8>, usize) {
    let n = input.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| {
        for k in 0..n {
            let ca = input[(a + k) % n];
            let cb = input[(b + k) % n];
            if ca != cb {
                return ca.cmp(&cb);
            }
        }
        std::cmp::Ordering::Equal
    });
    let orig_ptr = idx.iter().position(|&p| p == 0).unwrap();
    let last = idx.iter().map(|&p| input[(p + n - 1) % n]).collect();
    (last, orig_ptr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_empty_ascii_and_rle1_runs() {
        for data in [
            b"".as_slice(),
            b"hello legacy bzip1 BZ0!".as_slice(),
            b"AAAAAAABBBBBBBBBBBCCCCDDDDDDDDDDDDDDxyz".as_slice(),
        ] {
            let encoded = encode_bz1(data, 1);
            let mut decoded = Vec::new();
            Bz1Reader::new(encoded.as_slice())
                .unwrap()
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn rejects_invalid_header_and_corrupt_crc() {
        assert!(Bz1Reader::new(b"BZh9".as_slice()).is_err());
        let mut encoded = encode_bz1(b"verify crc check", 1);
        if let Some(last) = encoded.last_mut() {
            *last ^= 0xff;
        }
        let mut out = Vec::new();
        assert!(
            Bz1Reader::new(encoded.as_slice())
                .unwrap()
                .read_to_end(&mut out)
                .is_err()
        );
    }

    #[test]
    fn archive_open_bz_and_tar_bz_roundtrip() {
        use crate::{Archive, Format};
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let payload = b"hello legacy bzip1 via Archive::open!";

        let bz_path = dir.path().join("note.txt.bz");
        fs::write(&bz_path, encode_bz1(payload, 1)).unwrap();
        let mut arch = Archive::open(&bz_path, "auto").unwrap();
        assert_eq!(arch.format(), Format::Bz);
        assert!(arch.format().read_only());
        assert_eq!(arch.items()[0].name, "note.txt");
        assert_eq!(arch.preview(0).unwrap(), payload);
        arch.run(None, |_| {}).unwrap();

        let mut tar_buf = Vec::new();
        {
            let mut tb = tar::Builder::new(&mut tar_buf);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(payload.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            tb.append_data(&mut hdr, "inner.txt", payload.as_slice())
                .unwrap();
            tb.finish().unwrap();
        }
        let tar_bz_path = dir.path().join("pack.tar.bz");
        fs::write(&tar_bz_path, encode_bz1(&tar_buf, 1)).unwrap();
        let mut arch = Archive::open(&tar_bz_path, "auto").unwrap();
        assert_eq!(arch.format(), Format::TarBz);
        assert!(arch.format().read_only());
        assert_eq!(arch.root(), "pack");
        assert_eq!(arch.items()[0].name, "inner.txt");
        assert_eq!(arch.preview(0).unwrap(), payload);
        arch.run(None, |_| {}).unwrap();
    }
}
