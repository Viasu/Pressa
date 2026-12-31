//! Private extraction-output adapter for newly created staging files.
//! Publication, cancellation and explicit flushing remain caller responsibilities.

use std::fs::File;
use std::io::{self, BufWriter, Write};

/// Accepts only a newly created, empty staging file supplied by the extraction
/// safety layer. Preallocation is a best-effort performance hint, not an EOF
/// change or a substitute for the caller's capacity checks.
pub(crate) fn staged_output(
    file: File,
    size: u64,
    buffered: bool,
    preallocate: bool,
) -> io::Result<Box<dyn Write>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "extraction staging output must be an empty regular file",
        ));
    }

    if preallocate && size > 0 {
        preallocate_storage(&file, size);
        // FileAllocationInfo changes allocated space, not logical file length,
        // when extending a new file. Refuse an unexpected EOF change rather
        // than resetting length or publishing a potentially incorrect file.
        if file.metadata()?.len() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "preallocation unexpectedly changed staging file length",
            ));
        }
    }

    if buffered {
        let capacity = size.clamp(4096, 1024 * 1024) as usize;
        Ok(Box::new(BufWriter::with_capacity(capacity, file)))
    } else {
        Ok(Box::new(file))
    }
}

#[cfg(windows)]
fn preallocate_storage(file: &File, size: u64) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
    };

    let Ok(allocation_size) = i64::try_from(size) else {
        return;
    };
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: allocation_size,
    };

    // This uses only the provided staging handle. No second open, raw disk
    // handle, set_len, privilege adjustment, or sparse-file manipulation.
    // If a filesystem/driver rejects the hint, normal sequential writes
    // continue; actual write errors still propagate through Write.
    let _ = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            FileAllocationInfo,
            (&raw const info).cast(),
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    };
}

#[cfg(not(windows))]
fn preallocate_storage(_file: &File, _size: u64) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn empty_staging_output_keeps_eof_and_writes_exact_bytes() -> io::Result<()> {
        for buffered in [false, true] {
            for preallocate in [false, true] {
                let file = tempfile::tempfile()?;
                let mut reader = file.try_clone()?;
                let mut out = staged_output(file, 128 * 1024, buffered, preallocate)?;
                assert_eq!(reader.metadata()?.len(), 0);
                out.write_all(b"abc")?;
                out.flush()?;
                assert_eq!(reader.metadata()?.len(), 3);
                drop(out);
                reader.seek(SeekFrom::Start(0))?;
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes)?;
                assert_eq!(bytes, b"abc");
            }
        }
        Ok(())
    }

    #[test]
    fn refuses_nonempty_staging_handle_without_modifying_it() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"retained")?;
        file.flush()?;
        let mut reader = file.try_clone()?;
        let err = staged_output(file, 1, true, true)
            .err()
            .expect("nonempty file");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        reader.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"retained");
        Ok(())
    }
}
