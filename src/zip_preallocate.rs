//! Bounded, best-effort allocation hint for new transactional ZIP files.
//! This never publishes an archive or changes its logical length.

use std::fs::File;
use std::io;

const MAX_INITIAL_RESERVATION: u64 = 64 * 1024 * 1024;

/// Reserve at most 64 MiB for an already-created, empty regular staging file.
/// `bytes` is a caller's initial estimate, not the expected final ZIP length.
/// No source scan is performed. Returns true only if the OS accepted the hint;
/// unsupported filesystems or insufficient allocation space use ordinary writes.
pub(crate) fn reserve_archive(file: &File, bytes: u64) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ZIP reservation requires a newly created, empty regular staging file",
        ));
    }

    let requested = bytes.min(MAX_INITIAL_RESERVATION);
    if requested == 0 {
        return Ok(false);
    }

    let accepted = reserve_storage(file, requested);
    // FileAllocationInfo extends allocated space without extending logical EOF.
    // An unexpected EOF change is not a performance fallback: abort the
    // staged transaction instead of truncating or publishing it.
    if file.metadata()?.len() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ZIP reservation unexpectedly changed staging file length",
        ));
    }
    Ok(accepted)
}

#[cfg(windows)]
fn reserve_storage(file: &File, bytes: u64) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
    };

    let Ok(size) = i64::try_from(bytes) else {
        return false;
    };
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: size,
    };

    // An allocation hint is sent only to the caller-supplied, safe staging
    // handle. This operation does not require reopening the file or a raw disk,
    // adjusting privileges, using valid-data-length, or setting EOF.
    // Any rejection (including lack of support or space) falls back to normal
    // writes; real archive write/flush errors remain the caller's errors.
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            FileAllocationInfo,
            (&raw const info).cast(),
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        ) != 0
    }
}

#[cfg(not(windows))]
fn reserve_storage(_file: &File, _bytes: u64) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn reservation_leaves_eof_and_contents_unchanged() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        let _ = reserve_archive(&file, 1024 * 1024)?;
        assert_eq!(file.metadata()?.len(), 0);
        assert_eq!(file.stream_position()?, 0);
        file.write_all(b"exact zip bytes")?;
        file.flush()?;
        assert_eq!(file.metadata()?.len(), 15);
        file.seek(SeekFrom::Start(0))?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        assert_eq!(contents, b"exact zip bytes");
        Ok(())
    }

    #[test]
    fn nonempty_file_is_rejected_without_truncation() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"retain me")?;
        file.flush()?;
        let err = reserve_archive(&file, 1).expect_err("nonempty file must not be reserved");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        file.seek(SeekFrom::Start(0))?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        assert_eq!(contents, b"retain me");
        Ok(())
    }

    #[test]
    fn zero_reservation_is_a_noop() -> io::Result<()> {
        let file = tempfile::tempfile()?;
        assert!(!reserve_archive(&file, 0)?);
        assert_eq!(file.metadata()?.len(), 0);
        Ok(())
    }
}
