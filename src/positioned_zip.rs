//! Independent logical readers over a shared archive file.
//!
//! Each read specifies its absolute offset. On Windows, seek_read may update
//! the handle's underlying file pointer; this reader never uses that pointer.
//! Buffering is intentionally supplied by the caller (one BufReader per worker).
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

pub(crate) struct PositionedReader {
    file: Arc<File>,
    position: u64,
}

impl PositionedReader {
    pub(crate) fn new(file: Arc<File>) -> io::Result<Self> {
        #[cfg(any(windows, unix))]
        {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "positioned reader requires a regular file",
                ));
            }
            Ok(Self { file, position: 0 })
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = file;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "positioned file reads are unavailable on this platform",
            ))
        }
    }

    fn offset(base: u64, delta: i64) -> io::Result<u64> {
        base.checked_add_signed(delta)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek position"))
    }
}

impl Read for PositionedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        // The supported operating systems use signed 64-bit file offsets.
        // An offset above that range is necessarily past a regular file's EOF.
        if self.position > i64::MAX as u64 {
            return Ok(0);
        }
        #[cfg(windows)]
        let count = {
            use std::os::windows::fs::FileExt;
            self.file.seek_read(buf, self.position)?
        };
        #[cfg(unix)]
        let count = {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buf, self.position)?
        };
        #[cfg(not(any(windows, unix)))]
        let count: usize = {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "positioned file reads are unavailable on this platform",
            ));
        };
        self.position = self
            .position
            .checked_add(count as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read position overflow"))?;
        Ok(count)
    }
}

impl Seek for PositionedReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => Self::offset(self.position, delta)?,
            SeekFrom::End(delta) => Self::offset(self.file.metadata()?.len(), delta)?,
        };
        self.position = position;
        Ok(position)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position)
    }
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn independent_reader_positions_and_eof() -> io::Result<()> {
        let mut fixture = tempfile::tempfile()?;
        fixture.write_all(b"0123456789")?;
        let shared = Arc::new(fixture);
        let mut first = PositionedReader::new(shared.clone())?;
        let mut second = PositionedReader::new(shared)?;
        let mut buf = [0; 2];

        first.seek(SeekFrom::Start(2))?;
        first.read_exact(&mut buf)?;
        assert_eq!(&buf, b"23");
        second.read_exact(&mut buf)?;
        assert_eq!(&buf, b"01");
        first.read_exact(&mut buf)?;
        assert_eq!(&buf, b"45");
        second.seek(SeekFrom::End(-2))?;
        second.read_exact(&mut buf)?;
        assert_eq!(&buf, b"89");
        assert_eq!(second.read(&mut buf)?, 0);
        assert_eq!(first.stream_position()?, 6);

        first.seek(SeekFrom::Start(100))?;
        assert_eq!(first.read(&mut buf)?, 0);
        first.seek(SeekFrom::Start(u64::MAX))?;
        assert!(first.seek(SeekFrom::Current(1)).is_err());
        assert_eq!(first.stream_position()?, u64::MAX);
        assert_eq!(first.read(&mut buf)?, 0);
        first.seek(SeekFrom::Start(0))?;
        assert!(first.seek(SeekFrom::Current(-1)).is_err());
        assert!(first.seek(SeekFrom::End(-11)).is_err());
        assert_eq!(first.stream_position()?, 0);
        Ok(())
    }
}
