//! libarchive on Windows may accept a truncated end record or ignore a stored
//! member's CRC. Read only the fields needed for independent integrity checks.
use anyhow::{Context, Result, ensure};
use pinezip::Status;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::windows::io::AsHandle,
};

fn take<'a>(buf: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = buf.split_at_checked(n).context(Status::Corrupt)?;
    *buf = b;
    Ok(a)
}
fn word(buf: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(buf, 4)?.try_into().unwrap()))
}
fn vint(buf: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let b = take(buf, 1)?[0];
        ensure!(shift < 63 || b <= 1, Status::Corrupt);
        value |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(value);
        }
    }
    anyhow::bail!(Status::Corrupt)
}

struct Block {
    packed: u64,
    member: Option<Member>,
    end: bool,
}

#[derive(Default)]
pub struct Member {
    pub size: u64,
    pub crc: Option<u32>,
    pub digest: Option<[u8; 32]>,
    pub copy: Option<String>,
}

fn field<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = usize::try_from(vint(buf)?).context(Status::Corrupt)?;
    take(buf, n)
}

fn file5(mut h: &[u8], extra: usize, packed: u64) -> Result<Option<Member>> {
    let flags = vint(&mut h)?;
    ensure!(flags & 8 == 0, Status::Policy); // unknown unpacked size
    let size = vint(&mut h)?;
    vint(&mut h)?; // attributes
    if flags & 2 != 0 {
        word(&mut h)?;
    }
    let crc = if flags & 4 != 0 {
        Some(word(&mut h)?)
    } else {
        None
    };
    vint(&mut h)?; // compression
    vint(&mut h)?; // host OS
    field(&mut h)?; // libarchive supplies the display name, including version suffixes
    ensure!(h.len() == extra, Status::Corrupt);
    let mut member = Member {
        size,
        crc,
        ..Default::default()
    };
    while !h.is_empty() {
        let mut record = field(&mut h)?;
        match vint(&mut record)? {
            1 => anyhow::bail!(Status::Password),
            2 => {
                ensure!(vint(&mut record)? == 0, Status::Policy);
                ensure!(member.digest.is_none(), Status::Corrupt);
                member.digest = Some(record.try_into().context(Status::Corrupt)?);
            }
            5 => {
                // Only FILE_COPY. Never follow symbolic links, junctions or hard links.
                ensure!(
                    vint(&mut record)? == 5 && vint(&mut record)? == 0,
                    Status::Policy
                );
                ensure!(
                    flags & 1 == 0 && packed == 0 && member.copy.is_none(),
                    Status::Corrupt
                );
                let source = std::str::from_utf8(field(&mut record)?).context(Status::Corrupt)?;
                ensure!(
                    !source.is_empty() && source.len() <= 16384 && record.is_empty(),
                    Status::Corrupt
                );
                member.copy = Some(source.to_owned());
                // RAR writes zero in the CRC field when there is no separate payload.
                if member.crc == Some(0) {
                    member.crc = None;
                }
            }
            _ => {}
        }
    }
    if flags & 1 != 0 {
        ensure!(size == 0 && packed == 0, Status::Corrupt);
        return Ok(None);
    }
    ensure!(
        size == 0 || member.crc.is_some() || member.digest.is_some() || member.copy.is_some(),
        Status::Policy
    );
    Ok(Some(member))
}

fn rar5(f: &mut File) -> Result<Block> {
    let mut prefix = [0u8; 4];
    f.read_exact(&mut prefix)?;
    let mut bytes = Vec::new();
    loop {
        ensure!(bytes.len() < 3, Status::Corrupt);
        let mut b = [0];
        f.read_exact(&mut b)?;
        bytes.push(b[0]);
        if b[0] < 128 {
            break;
        }
    }
    let n = vint(&mut bytes.as_slice())?;
    ensure!(n <= 1 << 20, Status::Policy);
    let start = bytes.len();
    bytes.resize(start + n as usize, 0);
    f.read_exact(&mut bytes[start..])?;
    ensure!(
        crc32fast::hash(&bytes) == u32::from_le_bytes(prefix),
        Status::Corrupt
    );
    let mut h = &bytes[start..];
    let kind = vint(&mut h)?;
    let flags = vint(&mut h)?;
    ensure!(flags & 0x18 == 0, Status::Policy);
    let extra = if flags & 1 != 0 {
        usize::try_from(vint(&mut h)?).context(Status::Corrupt)?
    } else {
        0
    };
    let packed = if flags & 2 != 0 { vint(&mut h)? } else { 0 };
    let mut member = None;
    match kind {
        1 => ensure!(vint(&mut h)? & 1 == 0, Status::Policy),
        2 => member = file5(h, extra, packed)?,
        3 => {} // service record, not an extracted file
        4 => anyhow::bail!(Status::Password),
        5 => ensure!(vint(&mut h)? == 0 && packed == 0, Status::Corrupt),
        _ => anyhow::bail!(Status::Policy),
    }
    Ok(Block {
        packed,
        member,
        end: kind == 5,
    })
}

fn rar4(f: &mut File) -> Result<Block> {
    let mut base = [0; 7];
    f.read_exact(&mut base)?;
    let kind = base[2];
    let flags = u16::from_le_bytes([base[3], base[4]]);
    let size = u16::from_le_bytes([base[5], base[6]]) as usize;
    ensure!(size >= 7, Status::Corrupt);
    // Legacy embedded comments have different header CRC coverage.
    ensure!(kind != 0x73 || flags & 2 == 0, Status::Policy);
    let mut header = base.to_vec();
    header.resize(size, 0);
    f.read_exact(&mut header[7..])?;
    ensure!(
        crc32fast::hash(&header[2..]) as u16 == u16::from_le_bytes([base[0], base[1]]),
        Status::Corrupt
    );
    let mut h = &header[7..];
    let mut packed = if flags & 0x8000 != 0 {
        u64::from(word(&mut h)?)
    } else {
        0
    };
    let mut member = None;
    match kind {
        0x73 => {
            ensure!(flags & 0x80 == 0, Status::Password);
            ensure!(flags & 1 == 0, Status::Policy);
        }
        0x74 => {
            ensure!(flags & 4 == 0, Status::Password);
            ensure!(flags & 3 == 0 && flags & 0x8000 != 0, Status::Policy);
            let mut length = u64::from(word(&mut h)?);
            take(&mut h, 1)?;
            let hash = word(&mut h)?;
            if flags & 0x100 != 0 {
                take(&mut h, 12)?;
                packed |= u64::from(word(&mut h)?) << 32;
                length |= u64::from(word(&mut h)?) << 32;
            }
            if flags & 0xe0 != 0xe0 {
                member = Some(Member {
                    size: length,
                    crc: Some(hash),
                    ..Default::default()
                });
            }
        }
        0x7b => ensure!(flags & 1 == 0 && packed == 0, Status::Corrupt),
        _ => {}
    }
    Ok(Block {
        packed,
        member,
        end: kind == 0x7b,
    })
}

pub fn members() -> Result<Vec<Member>> {
    let mut f = File::from(io::stdin().as_handle().try_clone_to_owned()?);
    let length = f.metadata()?.len();
    let mut sig = [0u8; 8];
    f.read_exact(&mut sig)?;
    let five = sig == *b"Rar!\x1a\x07\x01\x00";
    ensure!(five || sig[..7] == *b"Rar!\x1a\x07\x00", Status::Corrupt);
    if !five {
        f.seek(SeekFrom::Start(7))?;
    }
    let mut files = vec![];
    let mut copy_names = 0;
    for _ in 0..200_002 {
        let b = if five { rar5(&mut f) } else { rar4(&mut f) }?;
        if let Some(member) = b.member {
            copy_names += member.copy.as_ref().map_or(0, String::len);
            ensure!(
                copy_names <= 16 << 20 && files.len() < 100_000,
                Status::Policy
            );
            files.push(member);
        }
        let next = f
            .stream_position()?
            .checked_add(b.packed)
            .context(Status::Corrupt)?;
        ensure!(next <= length, Status::Corrupt);
        if b.end {
            ensure!(next == length, Status::Corrupt);
            f.rewind()?;
            return Ok(files);
        }
        f.seek(SeekFrom::Start(next))?;
    }
    anyhow::bail!(Status::Policy)
}

// Only keep earlier, verified regular members referenced by FILE_COPY records.
// Archive names are opaque keys. Never open a reference as a filesystem path.
pub struct CopyCache {
    entries: std::collections::HashMap<String, Option<Vec<u8>>>,
    remaining: u64,
}

impl CopyCache {
    pub fn new(members: &[Member]) -> Self {
        Self {
            entries: members
                .iter()
                .filter_map(|m| m.copy.clone().map(|key| (key, None)))
                .collect(),
            remaining: 32 << 20,
        }
    }

    pub fn stream(
        &mut self,
        name: &str,
        member: Option<&Member>,
        length: u64,
        buf: &mut [u8],
        out: &mut impl io::Write,
        mut read: impl FnMut(&mut [u8]) -> Result<usize>,
    ) -> Result<()> {
        let source = member.and_then(|m| m.copy.as_deref());
        let mut crc = crc32fast::Hasher::new();
        let mut digest = member
            .and_then(|m| m.digest)
            .map(|_| blake2s_simd::blake2sp::State::new());
        let mut save = if source.is_none() && self.entries.contains_key(name) {
            self.remaining = self.remaining.checked_sub(length).context(Status::Policy)?;
            Some(Vec::with_capacity(length as usize))
        } else {
            None
        };
        let mut emit = |chunk: &[u8]| -> Result<()> {
            if member.is_some_and(|m| m.crc.is_some()) {
                crc.update(chunk);
            }
            if let Some(hash) = &mut digest {
                hash.update(chunk);
            }
            if let Some(bytes) = &mut save {
                bytes.extend_from_slice(chunk);
            }
            out.write_all(chunk)?;
            Ok(())
        };
        if let Some(key) = source {
            let data = self
                .entries
                .get(key)
                .and_then(Option::as_ref)
                .context(Status::Policy)?;
            ensure!(
                Some(data.len() as u64) == member.map(|m| m.size),
                Status::Corrupt
            );
            ensure!(read(buf)? == 0, Status::Corrupt);
            emit(data)?;
        } else {
            let mut left = length;
            loop {
                let n = read(buf)?;
                ensure!(n <= buf.len() && n as u64 <= left, Status::Corrupt);
                if n == 0 {
                    break;
                }
                emit(&buf[..n])?;
                left -= n as u64;
            }
            ensure!(left == 0, Status::Corrupt);
        }
        if let Some(expected) = member {
            if let Some(value) = expected.crc {
                ensure!(value == crc.finalize(), Status::Corrupt);
            }
            if let Some(value) = expected.digest {
                ensure!(
                    digest.context(Status::Corrupt)?.finalize().as_bytes() == value,
                    Status::Corrupt
                );
            }
        }
        if let Some(bytes) = save {
            let slot = self.entries.get_mut(name).context(Status::Corrupt)?;
            ensure!(slot.is_none(), Status::Policy);
            *slot = Some(bytes);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_budget_precedes_input_and_failed_crc_never_seeds_copy() {
        let reference = Member {
            size: 3,
            copy: Some("base".into()),
            ..Default::default()
        };
        let mut cache = CopyCache::new(std::slice::from_ref(&reference));
        let mut buf = [0; 8];
        let mut out = Vec::new();
        let too_big = cache.remaining + 1;
        let error = cache
            .stream("base", None, too_big, &mut buf, &mut out, |_| {
                panic!("over budget read")
            })
            .unwrap_err();
        assert_eq!(Status::classify(&error), Status::Policy);
        assert!(out.is_empty());

        let base = Member {
            size: 3,
            crc: Some(1),
            ..Default::default()
        };
        let mut input = &b"abc"[..];
        let error = cache
            .stream("base", Some(&base), 3, &mut buf, &mut out, |b| {
                Ok(input.read(b)?)
            })
            .unwrap_err();
        assert_eq!(Status::classify(&error), Status::Corrupt);
        out.clear();
        let error = cache
            .stream("other", Some(&reference), 0, &mut buf, &mut out, |_| Ok(0))
            .unwrap_err();
        assert_eq!(Status::classify(&error), Status::Policy);
        assert!(out.is_empty());
    }

    #[test]
    fn truncated_or_overflowing_vint_rejected() -> Result<()> {
        assert_eq!(vint(&mut &[0x82, 1][..])?, 130);
        assert_eq!(
            vint(&mut &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1][..])?,
            u64::MAX
        );
        for bytes in [
            &[0x80][..],
            &[0xff; 10][..],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2][..],
        ] {
            assert_eq!(
                Status::classify(&vint(&mut &bytes[..]).unwrap_err()),
                Status::Corrupt
            );
        }
        Ok(())
    }
}
