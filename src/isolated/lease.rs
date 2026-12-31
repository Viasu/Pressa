//! A locked, per-user recovery record outlives an abrupt parent exit.
//! Never enumerate or remove directories in the Windows Packages tree.
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE},
    Security::Isolation::DeleteAppContainerProfile,
    Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
        FileDispositionInfo, SetFileInformationByHandle,
    },
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
};

const PREFIX: &str = "PineZip.Reader.";
const VERSION: &str = "pinezip-lpac-v1\n";
fn valid(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

pub(super) fn directory() -> io::Result<PathBuf> {
    let mut wide = null_mut();
    // SAFETY: Windows returns a task-allocated, nul-terminated path on success.
    let root = unsafe {
        let hr = SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, null_mut(), &mut wide);
        if hr < 0 {
            return Err(io::Error::other(format!("LocalAppData: {hr:#x}")));
        }
        let mut n = 0;
        while *wide.add(n) != 0 {
            n += 1;
        }
        let path = OsString::from_wide(std::slice::from_raw_parts(wide, n));
        CoTaskMemFree(wide.cast());
        PathBuf::from(path)
    };
    Ok(root.join("PineZip.ReaderLeases"))
}

fn regular_dir(dir: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(dir)?;
    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("invalid reader lease directory"));
    }
    Ok(())
}

fn open(path: &Path, create: bool) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .create_new(create)
        .open(path)
}

// Delete the opened record, not a path looked up again after releasing the lock.
fn retire(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the handle is exclusively held and info lives for the whole call.
    super::check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    })
}

pub(super) struct Lease {
    file: File,
    pub name: Vec<u16>,
}
impl Lease {
    pub fn create(name: &str) -> io::Result<Self> {
        if !valid(name) {
            return Err(io::Error::other("invalid profile identity"));
        }
        let dir = directory()?;
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        regular_dir(&dir)?;
        let mut file = open(&dir.join(name), true)?;
        if let Err(e) = write!(file, "{VERSION}{name}").and_then(|_| file.sync_all()) {
            let _ = retire(&file);
            return Err(e);
        }
        Ok(Self {
            file,
            name: name.encode_utf16().chain([0]).collect(),
        })
    }
    pub fn discard(&self) -> io::Result<()> {
        retire(&self.file)
    }
    pub fn cleanup(&mut self) -> io::Result<()> {
        if self.name.is_empty() {
            return Ok(());
        }
        // SAFETY: name is validated and nul-terminated. The OS removes only
        // this user's named profile. Failed removal leaves the record for retry.
        let hr = unsafe { DeleteAppContainerProfile(self.name.as_ptr()) };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "DeleteAppContainerProfile: {hr:#x}"
            )));
        }
        self.discard()?;
        self.name.clear();
        Ok(())
    }
}

fn recover_one(path: &Path, name: &str) -> io::Result<()> {
    let mut file = match open(path, false) {
        Err(e)
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
                || e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(());
        }
        other => other?,
    };
    let m = file.metadata()?;
    if !m.is_file()
        || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || m.len() != (VERSION.len() + name.len()) as u64
    {
        return Ok(());
    }
    let mut bytes = vec![0; m.len() as usize];
    file.read_exact(&mut bytes)?;
    if bytes != format!("{VERSION}{name}").as_bytes() {
        return Ok(());
    }
    Lease {
        file,
        name: name.encode_utf16().chain([0]).collect(),
    }
    .cleanup()
}

pub fn recover() -> io::Result<()> {
    recover_dir(&directory()?)
}

fn recover_dir(dir: &Path) -> io::Result<()> {
    match regular_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    let mut first = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && valid(name)
            && let Err(e) = recover_one(&entry.path(), name)
        {
            first.get_or_insert(e);
        }
    }
    first.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejects_unowned_and_mismatched_records() -> std::io::Result<()> {
        use super::*;
        let tmp = tempfile::tempdir()?;
        let first = format!("{PREFIX}{}", "a".repeat(32));
        let second = format!("{PREFIX}{}", "b".repeat(32));
        let cases = [
            (first.clone(), format!("{VERSION}{second}")),
            (second.clone(), String::from("partial")),
            (format!("{first}.old"), format!("{VERSION}{first}.old")),
            ("NotPineZip".to_owned(), format!("{VERSION}NotPineZip")),
        ];
        for (name, data) in &cases {
            fs::write(tmp.path().join(name), data)?;
        }
        recover_dir(tmp.path())?;
        for (name, data) in cases {
            assert_eq!(fs::read_to_string(tmp.path().join(name))?, data);
        }
        Ok(())
    }
}
