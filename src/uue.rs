//! Pure-Rust streaming UUEncode decoder with O(1) memory usage.
use std::io::{self, Read};

const MAX_LINE: usize = 1024;
const MAX_LINE_BYTES: usize = 45;

pub struct UueHeader {
    pub raw_name: Vec<u8>,
    pub body_offset: usize,
}

pub fn uue_signature(buf: &[u8]) -> bool {
    parse_header(buf).is_some()
}

pub fn parse_header(buf: &[u8]) -> Option<UueHeader> {
    if !buf.starts_with(b"begin ") || buf.len() < 12 {
        return None;
    }
    if !buf[6..9].iter().all(|b| matches!(b, b'0'..=b'7')) || buf[9] != b' ' {
        return None;
    }
    let limit = buf.len().min(MAX_LINE);
    let nl = buf[10..limit].iter().position(|&b| b == b'\n')? + 10;
    let name_slice = buf[10..nl].strip_suffix(b"\r").unwrap_or(&buf[10..nl]);
    if name_slice.is_empty() || name_slice.contains(&0) {
        return None;
    }
    Some(UueHeader {
        raw_name: name_slice.to_vec(),
        body_offset: nl + 1,
    })
}

pub struct UueReader<R: Read> {
    inner: R,
    in_buf: [u8; 4096],
    in_pos: usize,
    in_len: usize,
    line_buf: Vec<u8>,
    out_buf: [u8; MAX_LINE_BYTES],
    out_pos: usize,
    out_len: usize,
    done: bool,
    eof: bool,
}

impl<R: Read> UueReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            in_buf: [0u8; 4096],
            in_pos: 0,
            in_len: 0,
            line_buf: Vec::with_capacity(128),
            out_buf: [0u8; MAX_LINE_BYTES],
            out_pos: 0,
            out_len: 0,
            done: false,
            eof: false,
        }
    }

    fn next_byte(&mut self) -> io::Result<Option<u8>> {
        if self.in_pos == self.in_len {
            if self.eof {
                return Ok(None);
            }
            let n = self.inner.read(&mut self.in_buf)?;
            if n == 0 {
                self.eof = true;
                return Ok(None);
            }
            self.in_pos = 0;
            self.in_len = n;
        }
        let b = self.in_buf[self.in_pos];
        self.in_pos += 1;
        Ok(Some(b))
    }

    fn read_line(&mut self) -> io::Result<bool> {
        self.line_buf.clear();
        let mut saw_any = false;
        while let Some(b) = self.next_byte()? {
            saw_any = true;
            if b == b'\n' {
                break;
            }
            if self.line_buf.len() >= MAX_LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "UUE line too long",
                ));
            }
            self.line_buf.push(b);
        }
        if self.line_buf.last() == Some(&b'\r') {
            self.line_buf.pop();
        }
        Ok(saw_any)
    }

    fn finish_and_expect_end(&mut self) -> io::Result<()> {
        let mut found_end = false;
        while self.read_line()? {
            if self.line_buf.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if self.line_buf == b"end" {
                found_end = true;
                break;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected UUE end marker",
            ));
        }
        if !found_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated UUE stream missing end marker",
            ));
        }
        while let Some(b) = self.next_byte()? {
            if !b.is_ascii_whitespace() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected trailing data after UUE end marker",
                ));
            }
        }
        self.done = true;
        Ok(())
    }

    fn decode_next_line(&mut self) -> io::Result<bool> {
        if !self.read_line()? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated UUE stream missing end marker",
            ));
        }
        if self.line_buf.is_empty() || self.line_buf == b"`" || self.line_buf == b" " {
            self.finish_and_expect_end()?;
            return Ok(false);
        }
        let first = self.line_buf[0];
        if !(32..=96).contains(&first) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UUE length character",
            ));
        }
        let n = ((first.wrapping_sub(32)) & 63) as usize;
        if n == 0 {
            self.finish_and_expect_end()?;
            return Ok(false);
        }
        if n > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "UUE decoded line length exceeds 45 bytes",
            ));
        }
        let groups = n.div_ceil(3);
        let expected_chars = 1 + groups * 4;
        if self.line_buf.len() < expected_chars {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated UUE data line",
            ));
        }
        let mut out_idx = 0usize;
        for g in 0..groups {
            let off = 1 + g * 4;
            let c0 = self.line_buf[off];
            let c1 = self.line_buf[off + 1];
            let c2 = self.line_buf[off + 2];
            let c3 = self.line_buf[off + 3];
            if !([c0, c1, c2, c3].iter().all(|c| (32..=96).contains(c))) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid UUE data character",
                ));
            }
            let v0 = c0.wrapping_sub(32) & 63;
            let v1 = c1.wrapping_sub(32) & 63;
            let v2 = c2.wrapping_sub(32) & 63;
            let v3 = c3.wrapping_sub(32) & 63;
            let b0 = (v0 << 2) | (v1 >> 4);
            let b1 = (v1 << 4) | (v2 >> 2);
            let b2 = (v2 << 6) | v3;
            if out_idx < n {
                self.out_buf[out_idx] = b0;
                out_idx += 1;
            }
            if out_idx < n {
                self.out_buf[out_idx] = b1;
                out_idx += 1;
            }
            if out_idx < n {
                self.out_buf[out_idx] = b2;
                out_idx += 1;
            }
        }
        self.out_pos = 0;
        self.out_len = n;
        Ok(true)
    }
}

impl<R: Read> Read for UueReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        while self.out_pos == self.out_len {
            if !self.decode_next_line()? {
                return Ok(0);
            }
        }
        let avail = self.out_len - self.out_pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.out_buf[self.out_pos..self.out_pos + n]);
        self.out_pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_uue(name: &str, data: &[u8], crlf: bool, backtick_end: bool) -> Vec<u8> {
        let nl = if crlf { "\r\n" } else { "\n" };
        let mut out = format!("begin 644 {name}{nl}").into_bytes();
        for chunk in data.chunks(45) {
            out.push((chunk.len() as u8) + 32);
            for grp in chunk.chunks(3) {
                let b0 = grp[0];
                let b1 = *grp.get(1).unwrap_or(&0);
                let b2 = *grp.get(2).unwrap_or(&0);
                let v = [
                    b0 >> 2,
                    ((b0 & 0x03) << 4) | (b1 >> 4),
                    ((b1 & 0x0f) << 2) | (b2 >> 6),
                    b2 & 0x3f,
                ];
                for x in v {
                    out.push(x + 32);
                }
            }
            out.extend_from_slice(nl.as_bytes());
        }
        out.extend_from_slice(if backtick_end { b"`" } else { b" " });
        out.extend_from_slice(nl.as_bytes());
        out.extend_from_slice(b"end");
        out.extend_from_slice(nl.as_bytes());
        out
    }

    #[test]
    fn decodes_empty_normal_binary_crlf_and_backtick() {
        for (name, data, crlf, bt) in [
            ("empty.bin", &b""[..], false, false),
            ("cat.txt", b"Cat\n", false, true),
            ("crlf.txt", b"Hello, UUEncode world!", true, false),
        ] {
            let encoded = encode_uue(name, data, crlf, bt);
            let hdr = parse_header(&encoded).unwrap();
            assert_eq!(hdr.raw_name, name.as_bytes());
            let mut r = UueReader::new(Cursor::new(&encoded[hdr.body_offset..]));
            let mut got = Vec::new();
            r.read_to_end(&mut got).unwrap();
            assert_eq!(got, data);
        }

        let binary: Vec<u8> = (0u8..=255).collect();
        let encoded = encode_uue("allbytes.bin", &binary, false, true);
        let hdr = parse_header(&encoded).unwrap();
        let mut r = UueReader::new(Cursor::new(&encoded[hdr.body_offset..]));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, binary);
    }

    #[test]
    fn rejects_truncated_and_invalid_chars() {
        let mut encoded = encode_uue("a.txt", b"hello", false, true);
        encoded.truncate(encoded.len() - 5);
        let hdr = parse_header(&encoded).unwrap();
        let mut r = UueReader::new(Cursor::new(&encoded[hdr.body_offset..]));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err());

        let bad = b"begin 644 bad.txt\n#\x7f\x7f\x7f\x7f\n`\nend\n";
        let hdr = parse_header(bad).unwrap();
        let mut r = UueReader::new(Cursor::new(&bad[hdr.body_offset..]));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err());
    }
}
