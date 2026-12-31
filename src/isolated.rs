//! Parent side of the isolated Windows reader. Treat all worker output as untrusted.
use super::{
    Entry, Format, Source, Status, checkpoint,
    index::{Index, MAX_FILE, MAX_RATIO, MAX_TOTAL},
    stream::checksum,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        atomic::AtomicBool,
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

fn is_lha_header(prefix: &[u8]) -> bool {
    if prefix.len() < 22 || prefix[20] > 2 {
        return false;
    }
    let method = &prefix[2..7];
    if !matches!(
        method,
        b"-lh0-"
            | b"-lh1-"
            | b"-lh2-"
            | b"-lh3-"
            | b"-lh4-"
            | b"-lh5-"
            | b"-lh6-"
            | b"-lh7-"
            | b"-lzs-"
            | b"-lz4-"
            | b"-lz5-"
            | b"-lhd-"
    ) {
        return false;
    }
    match prefix[20] {
        0 | 1 => {
            let hdr_len = prefix[0] as usize;
            if hdr_len < 20 || prefix.len() < hdr_len + 2 {
                return false;
            }
            let sum = prefix[2..hdr_len + 2]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            sum == prefix[1]
        }
        _ => true,
    }
}

pub fn detect(file: &mut File, prefix: &[u8], length: u64) -> Result<Option<Format>> {
    if prefix.starts_with(b"Rar!\x1a\x07") {
        ensure!(
            prefix.starts_with(b"Rar!\x1a\x07\x00") || prefix.starts_with(b"Rar!\x1a\x07\x01\x00"),
            Status::Corrupt
        );
        return Ok(Some(Format::Rar));
    }
    if prefix.len() >= 4 && prefix.starts_with(b"BZh") && matches!(prefix[3], b'1'..=b'9') {
        return Ok(Some(Format::Bz2));
    }
    if prefix.starts_with(b"\x28\xb5\x2f\xfd") {
        return Ok(Some(Format::Zstd));
    }
    if prefix.starts_with(b"\x04\x22\x4d\x18") {
        return Ok(Some(Format::Lz4));
    }
    if prefix.starts_with(b"MSCF\0\0\0\0") {
        return Ok(Some(Format::Cab));
    }
    if is_lha_header(prefix) {
        return Ok(Some(Format::Lha));
    }
    if length < 32775
        || super::format::zip_signature(prefix)
        || prefix.starts_with(b"\x1f\x8b")
        || prefix.starts_with(b"\xfd7zXZ\x00")
        || prefix.starts_with(b"LZIP")
        || prefix.starts_with(b"\x1f\x9d")
        || prefix.starts_with(b"!<arch>\n")
        || prefix.starts_with(b"\xed\xab\xee\xdb")
        || prefix.starts_with(b"070701")
        || prefix.starts_with(b"070702")
        || prefix.starts_with(b"070707")
        || prefix.starts_with(b"begin ")
        || prefix.starts_with(b"ALZ\x01")
        || prefix.starts_with(b"EGGA")
        || prefix.starts_with(b"7kSt")
        || prefix.starts_with(b"zPQ")
        || prefix.starts_with(b"MSWIM\0\0\0")
        || prefix.starts_with(b"WLPWM\0\0\0")
        || prefix.starts_with(b"IsZ!")
        || prefix.starts_with(b"DAA\0")
        || prefix.starts_with(b"BH\x05\x07")
        || prefix.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
        || (prefix.len() >= 4 && prefix.starts_with(b"BZ0") && matches!(prefix[3], b'1'..=b'9'))
        || (prefix.len() >= 4 && prefix.starts_with(b"BZh") && matches!(prefix[3], b'1'..=b'9'))
        || prefix.starts_with(b"\x28\xb5\x2f\xfd")
        || prefix.starts_with(b"\x04\x22\x4d\x18")
        || prefix.starts_with(b"MSCF\0\0\0\0")
        || is_lha_header(prefix)
    {
        return Ok(None);
    }
    let mut header = [0u8; 132];
    for sector in 16..32 {
        file.seek(SeekFrom::Start(sector * 2048))?;
        if file.read_exact(&mut header).is_err() || &header[1..6] != b"CD001" {
            break;
        }
        if header[0] == 1 {
            let blocks = u32::from_le_bytes(header[80..84].try_into().unwrap());
            let size = u16::from_le_bytes([header[128], header[129]]);
            ensure!(
                size == 2048
                    && header[6] == 1
                    && blocks == u32::from_be_bytes(header[84..88].try_into().unwrap())
                    && size == u16::from_be_bytes([header[130], header[131]])
                    && blocks >= 17
                    && u64::from(blocks) * 2048 <= length,
                Status::Corrupt
            );
            file.rewind()?;
            return Ok(Some(Format::Iso));
        }
    }
    file.rewind()?;
    Ok(None)
}

mod sandbox;
pub use sandbox::recover as recover_reader_profiles;

// A bounded pump keeps cancellation and deadlines effective even if the decoder stalls.
struct Pipe<'a> {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: io::Cursor<Vec<u8>>,
    check: &'a dyn Fn() -> Result<()>,
    failure: Option<anyhow::Error>,
    last: Instant,
}
impl Read for Pipe<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.chunk.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if let Err(e) = (self.check)() {
                self.failure = Some(e);
                return Err(io::Error::other("reader interrupted"));
            }
            match self.rx.recv_timeout(Duration::from_millis(40)) {
                Ok(data) => {
                    self.chunk = io::Cursor::new(data);
                    self.last = Instant::now();
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
                Err(RecvTimeoutError::Timeout) if self.last.elapsed() > Duration::from_secs(60) => {
                    self.failure =
                        Some(anyhow::anyhow!("隔离读取器无响应").context(Status::Policy));
                    return Err(io::Error::other("reader stalled"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

struct ChunkedReader<'a, R: Read> {
    inner: &'a mut R,
    remaining: usize,
    total: u64,
    limit: u64,
    done: bool,
}

impl<R: Read> Read for ChunkedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        while self.remaining == 0 {
            let mut len_buf = [0u8; 4];
            self.inner.read_exact(&mut len_buf)?;
            let chunk_len = u32::from_le_bytes(len_buf) as usize;
            if chunk_len == 0 {
                self.done = true;
                return Ok(0);
            }
            self.total = self.total.checked_add(chunk_len as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "stream size overflow")
            })?;
            if self.total > self.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stream size limit exceeded",
                ));
            }
            self.remaining = chunk_len;
        }
        let want = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunked stream",
            ));
        }
        self.remaining -= n;
        Ok(n)
    }
}

fn format_mode(format: Format) -> &'static str {
    match format {
        Format::Iso => "iso",
        Format::Rar => "rar",
        Format::Bz2 => "bz2",
        Format::Zstd => "zstd",
        Format::Lz4 => "lz4",
        Format::Cab => "cab",
        Format::Lha => "lha",
        _ => "iso",
    }
}

fn walk(
    source: &Source,
    format: Format,
    check: &dyn Fn() -> Result<()>,
    mut consume: impl FnMut(Entry, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    check()?;
    let mut input = source.handle.as_file().try_clone()?;
    input.rewind()?;
    let exe = std::env::current_exe()?.with_file_name("pinezip-reader.exe");
    ensure!(
        exe.is_file(),
        anyhow::anyhow!("缺少同目录 pinezip-reader.exe").context(Status::Io)
    );
    let (mut worker, mut stdout) = sandbox::launch(&exe, format_mode(format), &input)
        .context("无法启动受限读取器")
        .context(Status::Policy)?;
    let (tx, rx) = mpsc::sync_channel(2);
    std::thread::Builder::new().spawn(move || {
        loop {
            let mut data = vec![0; 128 << 10];
            let Ok(n) = stdout.read(&mut data) else {
                break;
            };
            data.truncate(n);
            if n == 0 || tx.send(data).is_err() {
                break;
            }
        }
    })?;
    let mut pipe = Pipe {
        rx,
        chunk: io::Cursor::default(),
        check,
        failure: None,
        last: Instant::now(),
    };
    let result = (|| -> Result<()> {
        loop {
            check()?;
            let mut tag = [0];
            pipe.read_exact(&mut tag).context(Status::Corrupt)?;
            if tag[0] == 0 {
                break;
            }
            if tag[0] == 5 && matches!(format, Format::Bz2 | Format::Zstd | Format::Lz4) {
                let mut len_buf = [0u8; 2];
                pipe.read_exact(&mut len_buf).context(Status::Corrupt)?;
                let n = u16::from_le_bytes(len_buf);
                let mut raw = vec![0; n as usize];
                pipe.read_exact(&mut raw).context(Status::Corrupt)?;
                let mut body = ChunkedReader {
                    inner: &mut pipe,
                    remaining: 0,
                    total: 0,
                    limit: MAX_FILE,
                    done: false,
                };
                consume(
                    Entry {
                        raw_name: raw.into(),
                        name: String::new(),
                        dir: false,
                        size: u64::MAX,
                        crc: 0,
                        enc: "raw",
                        zip_method: None,
                    },
                    &mut body,
                )?;
                while !body.done {
                    let mut drain = [0u8; 8192];
                    if body.read(&mut drain).context(Status::Corrupt)? == 0 {
                        break;
                    }
                }
                continue;
            }
            ensure!(
                matches!(tag[0], 1..=2) || (format != Format::Rar && matches!(tag[0], 3..=4)),
                Status::Corrupt
            );
            let mut header = [0; 10];
            pipe.read_exact(&mut header).context(Status::Corrupt)?;
            let n = u16::from_le_bytes([header[0], header[1]]);
            let size = u64::from_le_bytes(header[2..].try_into().unwrap());
            let mut raw = vec![0; n as usize];
            pipe.read_exact(&mut raw).context(Status::Corrupt)?;
            let dir = tag[0].is_multiple_of(2);
            let mut body = (&mut pipe).take(size);
            consume(
                Entry {
                    raw_name: raw.into(),
                    name: String::new(),
                    dir,
                    size,
                    crc: 0,
                    enc: if tag[0] > 2 { "raw" } else { "Unicode" },
                    zip_method: None,
                },
                &mut body,
            )?;
            ensure!(body.limit() == 0, Status::Corrupt);
        }
        ensure!(pipe.read(&mut [0])? == 0, Status::Corrupt);
        Ok(())
    })();
    if let Some(e) = pipe.failure {
        return Err(e);
    }
    if let Err(e) = &result
        && Status::classify(e) != Status::Corrupt
    {
        return result;
    }
    // Never wait indefinitely after EOF, including if the helper closed stdout early.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        check()?;
        if let Some(status) = worker.try_wait()? {
            match status {
                0 => return result,
                3 => anyhow::bail!(Status::Password),
                0xc0000142 | 0xc0000135 | 0xc0000022 => {
                    return Err(
                        anyhow::anyhow!("Windows 无法初始化隔离读取器 ({status:#x})")
                            .context(Status::Policy),
                    );
                }
                4 => {
                    return Err(anyhow::anyhow!("读取器受限、系统组件缺失或条目不支持")
                        .context(Status::Policy));
                }
                _ => {
                    return Err(anyhow::anyhow!(
                        "隔离读取失败，归档损坏或进程异常退出 ({status:#x})"
                    )
                    .context(Status::Corrupt));
                }
            }
        }
        ensure!(Instant::now() < deadline, Status::Corrupt);
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn scan(
    source: &Source,
    format: Format,
    mode: &str,
    overrides: &std::collections::HashMap<usize, String>,
    cancel: &AtomicBool,
) -> Result<Index> {
    let check = || checkpoint(cancel);
    let mut index = Index::default();
    let limit = source.length.saturating_mul(MAX_RATIO).min(MAX_TOTAL);
    let mut names = 0usize;
    let local = super::MODES[super::locale()];
    walk(source, format, &check, |mut entry, r| {
        let selected = overrides
            .get(&index.items.len())
            .map(String::as_str)
            .unwrap_or(mode);
        let unknown_size = entry.size == u64::MAX;
        if unknown_size
            && entry.raw_name.as_ref() == b"data"
            && let Some(stem) = source.path.file_stem().and_then(|v| v.to_str())
        {
            entry.raw_name = stem.as_bytes().to_vec().into_boxed_slice();
        }
        // Rock Ridge stores bytes. Prefer UTF-8, then the local CJK code page
        // for the entire path so a child does not silently switch its parent name.
        let raw = entry.enc == "raw";
        let (name, enc) = if raw
            && selected == "auto"
            && local != "auto"
            && std::str::from_utf8(&entry.raw_name).is_err()
            && let Ok(decoded) = super::decode(&entry.raw_name, false, local)
        {
            decoded
        } else {
            super::decode(&entry.raw_name, !raw, selected)?
        };
        entry.enc = enc;
        entry.name = name.replace('\\', "/");
        if entry.dir && entry.name.ends_with('/') {
            entry.name.pop();
        }
        names += entry.raw_name.len();
        policy!(names <= 16 << 20, "归档文件名总长超限");
        if unknown_size {
            let (actual, crc) = checksum(r, limit.min(MAX_FILE), &check)?;
            entry.size = actual;
            entry.crc = crc;
            index.push(entry)?;
            policy!(index.total <= limit, "归档压缩比超限");
        } else {
            let size = entry.size;
            index.push(entry)?;
            policy!(index.total <= limit, "归档压缩比超限");
            let (actual, crc) = checksum(r, size, &check)?;
            ensure!(actual == size, Status::Corrupt);
            index.items.last_mut().unwrap().crc = crc;
        }
        Ok(())
    })?;
    ensure!(
        overrides.keys().all(|i| *i < index.items.len()),
        "编码索引超出范围"
    );

    index.check_parents()?;
    Ok(index)
}

pub fn visit(
    source: &Source,
    format: Format,
    items: &[Entry],
    only: Option<usize>,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut i = 0;
    walk(source, format, check, |entry, r| {
        let expected = items.get(i).context(Status::Corrupt)?;
        let unknown_size = entry.size == u64::MAX;
        let name_ok = entry.raw_name == expected.raw_name
            || (unknown_size
                && entry.raw_name.as_ref() == b"data"
                && source
                    .path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .is_some_and(|stem| stem.as_bytes() == expected.raw_name.as_ref()));
        ensure!(
            name_ok && (unknown_size || entry.size == expected.size) && entry.dir == expected.dir,
            Status::Corrupt
        );
        if only.is_none_or(|n| n == i) {
            accept(i, r)?;
        } else {
            ensure!(
                checksum(r, expected.size, check)? == (expected.size, expected.crc),
                Status::Corrupt
            );
        }
        i += 1;
        Ok(())
    })?;
    ensure!(i == items.len(), Status::Corrupt);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stalled_pipe_stops_for_cancellation_and_timeout() {
        for cancel in [true, false] {
            let (_tx, rx) = mpsc::sync_channel(1);
            let flag = AtomicBool::new(cancel);
            let mut pipe = Pipe {
                rx,
                chunk: io::Cursor::default(),
                check: &|| checkpoint(&flag),
                failure: None,
                last: Instant::now() - Duration::from_secs(61),
            };
            pipe.read_exact(&mut [0]).unwrap_err();
            assert_eq!(
                Status::classify(&pipe.failure.unwrap()),
                if cancel {
                    Status::Cancelled
                } else {
                    Status::Policy
                }
            );
        }
    }
}
