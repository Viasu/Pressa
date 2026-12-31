use anyhow::{Context, Result, ensure};
use std::io::{Read, Seek, SeekFrom};

pub(crate) struct Header {
    pub raw: Vec<u8>,
    pub utf8: bool,
    pub method: u16,
    pub encrypted: bool,
    pub aes: Option<[u8; 7]>,
    pub unicode: Option<String>,
}

impl Header {
    pub fn read(file: &mut (impl Read + Seek), start: u64, central: bool) -> Result<Self> {
        let (len, flags, names, magic) = if central {
            (46, 8, 28, b"PK\x01\x02")
        } else {
            (30, 6, 26, b"PK\x03\x04")
        };
        file.seek(SeekFrom::Start(start))?;
        let mut buf = [0; 46];
        file.read_exact(&mut buf[..len])?;
        ensure!(&buf[..4] == magic, "invalid ZIP header");
        let word = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]) as usize;
        let method = word(flags + 2) as u16;
        let utf8 = word(flags) & 0x800 != 0;
        let mut raw = vec![0; word(names)];
        ensure!(!raw.is_empty(), "empty ZIP name");
        file.read_exact(&mut raw)?;
        let mut extra = vec![0; word(names + 2)];
        file.read_exact(&mut extra)?;
        let mut fields = extra.as_slice();
        let mut unicode = None;
        let mut aes = None;
        while !fields.is_empty() {
            ensure!(fields.len() >= 4, "truncated extra header");
            let id = u16::from_le_bytes([fields[0], fields[1]]);
            let size = u16::from_le_bytes([fields[2], fields[3]]) as usize;
            let (field, tail) = fields[4..]
                .split_at_checked(size)
                .context("truncated extra field")?;
            fields = tail;
            if id == 0x9901 {
                ensure!(
                    aes.is_none()
                        && size == 7
                        && matches!(field[0], 1 | 2)
                        && field[1..4] == *b"\0AE"
                        && matches!(field[4], 1..=3),
                    "invalid AES metadata"
                );
                aes = Some(field.try_into()?);
                continue;
            }
            if id != 0x7075 {
                continue;
            }
            ensure!(
                unicode.is_none() && size > 5 && field[0] == 1,
                "invalid Unicode Path version, length or duplicate"
            );
            ensure!(
                field[1..5] == crc32fast::hash(&raw).to_le_bytes(),
                "Unicode Path CRC mismatch"
            );
            let name = std::str::from_utf8(&field[5..])?;
            ensure!(
                !utf8 || name.as_bytes() == raw,
                "conflicting UTF-8 and Unicode Path"
            );
            unicode = Some(name.to_owned());
        }
        if utf8 {
            std::str::from_utf8(&raw)?;
        }
        let encrypted = word(flags) & 1 != 0;
        ensure!(
            (method == 99) == aes.is_some() && (method != 99 || encrypted),
            "inconsistent AES metadata"
        );
        Ok(Self {
            encrypted,
            aes,
            raw,
            utf8,
            method,
            unicode,
        })
    }

    pub fn name(&self, mode: &str) -> Result<(String, &'static str)> {
        self.name_with_prior(mode, None)
    }

    pub fn name_with_prior(
        &self,
        mode: &str,
        prior: Option<&'static str>,
    ) -> Result<(String, &'static str)> {
        if !self.utf8
            && let Some(s) = &self.unicode
        {
            return Ok((s.clone(), "unicode-path"));
        }
        super::decode_with_prior(&self.raw, self.utf8, mode, prior)
    }
}
