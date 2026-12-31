use std::io::{self, Read};

pub const Z_MAGIC: &[u8] = b"\x1f\x9d";

const CLEAR_CODE: usize = 256;

/// Streaming decoder for Unix `compress` (`.Z`) LZW streams (9..=16 bits, optional block mode).
pub struct ZReader<R: Read> {
    inner: R,
    max_bits: usize,
    max_code: usize,
    block_mode: bool,
    code_bits: usize,
    next_code: usize,
    clear_flag: bool,
    prev_code: Option<usize>,
    finchar: u8,
    eof: bool,
    prefix: Vec<u16>,
    suffix: Vec<u8>,
    stack: Vec<u8>,
    group_buf: [u8; 16],
    group_bit_limit: usize,
    bit_offset: usize,
}

impl<R: Read> ZReader<R> {
    pub fn new(mut inner: R) -> io::Result<Self> {
        let mut header = [0u8; 3];
        inner.read_exact(&mut header)?;
        if header[..2] != *Z_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Z magic",
            ));
        }
        let flags = header[2];
        if flags & 0x60 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Z flags",
            ));
        }
        let max_bits = usize::from(flags & 0x1f);
        if !(9..=16).contains(&max_bits) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Z max bits",
            ));
        }
        let block_mode = (flags & 0x80) != 0;
        let max_code = 1usize << max_bits;
        let mut suffix = vec![0u8; max_code];
        for (i, slot) in suffix.iter_mut().take(256).enumerate() {
            *slot = i as u8;
        }
        let first_free = if block_mode { 257 } else { 256 };
        Ok(Self {
            inner,
            max_bits,
            max_code,
            block_mode,
            code_bits: 9,
            next_code: first_free,
            clear_flag: false,
            prev_code: None,
            finchar: 0,
            eof: false,
            prefix: vec![0u16; max_code],
            suffix,
            stack: Vec::new(),
            group_buf: [0u8; 16],
            group_bit_limit: 0,
            bit_offset: 0,
        })
    }

    fn max_code_for_width(&self) -> usize {
        if self.code_bits < self.max_bits {
            (1usize << self.code_bits) - 1
        } else {
            self.max_code
        }
    }

    fn read_group(&mut self) -> io::Result<bool> {
        let mut filled = 0;
        while filled < self.code_bits {
            match self
                .inner
                .read(&mut self.group_buf[filled..self.code_bits])?
            {
                0 => break,
                n => filled += n,
            }
        }
        if filled == 0 {
            return Ok(false);
        }
        let total_bits = filled * 8;
        if total_bits < self.code_bits {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated Z code stream",
            ));
        }
        self.bit_offset = 0;
        self.group_bit_limit = total_bits - (self.code_bits - 1);
        Ok(true)
    }

    fn next_code(&mut self) -> io::Result<Option<usize>> {
        // The decoder has already added the previous phrase. Its next free
        // code must exceed the current width's largest representable code.
        let should_widen =
            self.code_bits < self.max_bits && self.next_code > self.max_code_for_width();
        let need_new_group =
            self.clear_flag || self.bit_offset >= self.group_bit_limit || should_widen;
        if need_new_group {
            if self.clear_flag {
                self.code_bits = 9;
                self.clear_flag = false;
            } else if should_widen {
                self.code_bits += 1;
            }
            if !self.read_group()? {
                return Ok(None);
            }
        }
        let byte_idx = self.bit_offset / 8;
        let bit_idx = self.bit_offset % 8;
        let mut val = u32::from(self.group_buf[byte_idx]) >> bit_idx;
        let mut bits_read = 8 - bit_idx;
        let mut next_byte = byte_idx + 1;
        while bits_read < self.code_bits {
            val |= u32::from(self.group_buf[next_byte]) << bits_read;
            bits_read += 8;
            next_byte += 1;
        }
        self.bit_offset += self.code_bits;
        let mask = (1u32 << self.code_bits) - 1;
        Ok(Some((val & mask) as usize))
    }

    fn refill(&mut self) -> io::Result<()> {
        while self.stack.is_empty() && !self.eof {
            let Some(code) = self.next_code()? else {
                self.eof = true;
                return Ok(());
            };
            if self.block_mode && code == CLEAR_CODE {
                self.next_code = 257;
                self.clear_flag = true;
                self.prev_code = None;
                continue;
            }
            if code > self.next_code {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid LZW code",
                ));
            }
            let mut cur = if code == self.next_code {
                let prev = self.prev_code.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid initial LZW code")
                })?;
                self.stack.push(self.finchar);
                prev
            } else {
                code
            };
            let mut steps = 0usize;
            while cur >= 256 {
                steps += 1;
                if steps > self.max_code {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZW dictionary cycle",
                    ));
                }
                self.stack.push(self.suffix[cur]);
                cur = usize::from(self.prefix[cur]);
            }
            let first = cur as u8;
            self.finchar = first;
            self.stack.push(first);
            if let Some(prev) = self.prev_code
                && self.next_code < self.max_code
            {
                self.prefix[self.next_code] = prev as u16;
                self.suffix[self.next_code] = first;
                self.next_code += 1;
            }
            self.prev_code = Some(code);
        }
        Ok(())
    }
}

impl<R: Read> Read for ZReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.stack.is_empty() {
            self.refill()?;
        }
        let mut written = 0;
        while written < buf.len() {
            let Some(byte) = self.stack.pop() else {
                break;
            };
            buf[written] = byte;
            written += 1;
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn encode_z(data: &[u8], max_bits: u8, block_mode: bool, clear_at: Option<usize>) -> Vec<u8> {
        let mut out = vec![0x1f, 0x9d, (if block_mode { 0x80 } else { 0 }) | max_bits];
        let mut dict: HashMap<(u16, u8), usize> = HashMap::new();
        let max_code = 1usize << usize::from(max_bits);
        let first_free = if block_mode { 257 } else { 256 };
        let mut next_code = first_free;
        let mut code_bits = 9usize;
        let mut group_bytes = [0u8; 16];
        let mut bit_off = 0usize;
        let mut codes_in_group = 0usize;

        let flush_eof =
            |out: &mut Vec<u8>, buf: &mut [u8; 16], bit_off: &mut usize, codes: &mut usize| {
                if *codes > 0 {
                    let bytes = (*bit_off).div_ceil(8);
                    out.extend_from_slice(&buf[..bytes]);
                    *buf = [0u8; 16];
                    *bit_off = 0;
                    *codes = 0;
                }
            };
        let flush_group = |out: &mut Vec<u8>,
                           buf: &mut [u8; 16],
                           bit_off: &mut usize,
                           codes: &mut usize,
                           bits: usize| {
            if *codes > 0 {
                out.extend_from_slice(&buf[..bits]);
                *buf = [0u8; 16];
                *bit_off = 0;
                *codes = 0;
            }
        };

        let emit = |code: usize,
                    code_bits: usize,
                    out: &mut Vec<u8>,
                    buf: &mut [u8; 16],
                    bit_off: &mut usize,
                    codes: &mut usize| {
            for b in 0..code_bits {
                if (code >> b) & 1 != 0 {
                    buf[(*bit_off) / 8] |= 1 << ((*bit_off) % 8);
                }
                *bit_off += 1;
            }
            *codes += 1;
            if *codes == 8 {
                flush_group(out, buf, bit_off, codes, code_bits);
            }
        };

        if data.is_empty() {
            return out;
        }
        let mut cur = u16::from(data[0]);
        let mut emitted = 0usize;
        for &byte in &data[1..] {
            if let Some(&next) = dict.get(&(cur, byte)) {
                cur = next as u16;
                continue;
            }
            emit(
                usize::from(cur),
                code_bits,
                &mut out,
                &mut group_bytes,
                &mut bit_off,
                &mut codes_in_group,
            );
            emitted += 1;
            if block_mode && clear_at == Some(emitted) {
                emit(
                    CLEAR_CODE,
                    code_bits,
                    &mut out,
                    &mut group_bytes,
                    &mut bit_off,
                    &mut codes_in_group,
                );
                flush_group(
                    &mut out,
                    &mut group_bytes,
                    &mut bit_off,
                    &mut codes_in_group,
                    code_bits,
                );
                dict.clear();
                next_code = 257;
                code_bits = 9;
                cur = u16::from(byte);
                continue;
            }
            if code_bits < usize::from(max_bits) && next_code >= (1usize << code_bits) {
                flush_group(
                    &mut out,
                    &mut group_bytes,
                    &mut bit_off,
                    &mut codes_in_group,
                    code_bits,
                );
                code_bits += 1;
            }
            if next_code < max_code {
                dict.insert((cur, byte), next_code);
                next_code += 1;
            }
            cur = u16::from(byte);
        }
        emit(
            usize::from(cur),
            code_bits,
            &mut out,
            &mut group_bytes,
            &mut bit_off,
            &mut codes_in_group,
        );
        flush_eof(
            &mut out,
            &mut group_bytes,
            &mut bit_off,
            &mut codes_in_group,
        );
        out
    }

    #[test]
    fn decodes_empty_and_short_ascii() -> io::Result<()> {
        let empty = encode_z(b"", 16, true, None);
        let mut out = Vec::new();
        ZReader::new(empty.as_slice())?.read_to_end(&mut out)?;
        assert!(out.is_empty());

        let msg = b"Hello, Unix compress (.Z) LZW!";
        let compressed = encode_z(msg, 12, true, None);
        out.clear();
        ZReader::new(compressed.as_slice())?.read_to_end(&mut out)?;
        assert_eq!(out, msg);
        Ok(())
    }

    #[test]
    fn decodes_repetitive_crossing_width_and_clear_reset() -> io::Result<()> {
        // Long pseudo-random-ish + repetitive payload to force 9->10 bit growth and KwKwK patterns.
        let mut payload = Vec::new();
        for i in 0..400u32 {
            payload.extend_from_slice(format!("block-{:03}-aaaaabbbbb-", i % 97).as_bytes());
        }
        let compressed_grow = encode_z(&payload, 12, false, None);
        let mut out = Vec::new();
        ZReader::new(compressed_grow.as_slice())
            .unwrap()
            .read_to_end(&mut out)
            .expect("compressed_grow failed");
        assert_eq!(out, payload);

        let compressed_clear = encode_z(&payload, 12, true, Some(300));
        out.clear();
        ZReader::new(compressed_clear.as_slice())
            .unwrap()
            .read_to_end(&mut out)
            .expect("compressed_clear failed");
        assert_eq!(out, payload);
        Ok(())
    }

    #[test]
    fn rejects_invalid_magic_flags_and_truncated_stream() {
        assert!(ZReader::new([0x1f, 0x8b, 0x90].as_slice()).is_err());
        assert!(ZReader::new([0x1f, 0x9d, 0x20 | 16].as_slice()).is_err());
        assert!(ZReader::new([0x1f, 0x9d, 0x80 | 8].as_slice()).is_err());
        assert!(ZReader::new([0x1f, 0x9d, 0x80 | 17].as_slice()).is_err());
        assert!(ZReader::new([0x1f, 0x9d].as_slice()).is_err());

        // Single trailing byte is shorter than a 9-bit code.
        let mut reader = ZReader::new([0x1f, 0x9d, 0x90, 0x41].as_slice()).unwrap();
        let mut out = Vec::new();
        assert!(reader.read_to_end(&mut out).is_err());
    }
}
