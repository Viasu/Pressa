//! Conservative storage-media hint. Failed or ambiguous detection never enables
//! rotational-media-specific scheduling.
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Media {
    Rotational,
    NonRotational,
    Unknown,
}

pub(crate) fn classify(path: &Path) -> Media {
    #[cfg(windows)]
    {
        win::classify(path).unwrap_or(Media::Unknown)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Media::Unknown
    }
}

#[cfg(windows)]
mod win {
    use super::Media;
    use std::io::ErrorKind;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    // winioctl.h / ntddstor.h: both IOCTLs have FILE_ANY_ACCESS.
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
    const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
    const PROPERTY_STANDARD_QUERY: u32 = 0;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    struct Handle(HANDLE);

    impl Handle {
        fn open(path: &[u16]) -> Option<Self> {
            // Zero desired access: query metadata only, never open raw media for
            // reading/writing data, lock, or dismount.
            let h = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE || h.is_null() {
                None
            } else {
                Some(Self(h))
            }
        }

        fn query(&self, control: u32, input: &[u8], output: &mut [u8]) -> Option<usize> {
            let input_ptr = if input.is_empty() {
                null()
            } else {
                input.as_ptr().cast()
            };
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.0,
                    control,
                    input_ptr,
                    u32::try_from(input.len()).ok()?,
                    output.as_mut_ptr().cast(),
                    u32::try_from(output.len()).ok()?,
                    &mut returned,
                    null_mut(),
                )
            };
            let returned = usize::try_from(returned).ok()?;
            (ok != 0 && returned <= output.len()).then_some(returned)
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    // Keep the Windows native ABI for DISK_EXTENT and VOLUME_DISK_EXTENTS.
    // LARGE_INTEGER has 8-byte alignment in the Windows ABI.
    #[repr(C, align(8))]
    struct DiskExtent {
        disk_number: u32,
        starting_offset: i64,
        extent_length: i64,
    }

    #[repr(C)]
    struct VolumeDiskExtents {
        number_of_extents: u32,
        extent: DiskExtent,
    }

    fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
        ))
    }

    fn read_i64(bytes: &[u8], offset: usize) -> Option<i64> {
        Some(i64::from_le_bytes(
            bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
        ))
    }

    fn nul_terminated(mut path: Vec<u16>) -> Option<Vec<u16>> {
        if path.contains(&0) {
            return None;
        }
        path.push(0);
        Some(path)
    }

    fn existing_ancestor(path: &Path) -> Option<std::path::PathBuf> {
        // Output filenames may not yet exist. Resolve existing ancestors to
        // account for directory mount points and junctions; never substitute a
        // parent after permission failures or other ambiguous errors.
        let absolute = std::path::absolute(path).ok()?;
        for ancestor in absolute.ancestors() {
            match std::fs::canonicalize(ancestor) {
                Ok(resolved) => return Some(resolved),
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(_) => return None,
            }
        }
        None
    }

    pub(super) fn classify(path: &Path) -> Option<Media> {
        let resolved = existing_ancestor(path)?;
        let path = nul_terminated(resolved.as_os_str().encode_wide().collect())?;
        let mut root = vec![0u16; 32_768];
        if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        if !matches!(
            unsafe { GetDriveTypeW(root.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE
        ) {
            return None;
        }

        let mut volume = vec![0u16; 128];
        if unsafe {
            GetVolumeNameForVolumeMountPointW(
                root.as_ptr(),
                volume.as_mut_ptr(),
                volume.len() as u32,
            )
        } == 0
        {
            return None;
        }
        let end = volume.iter().position(|&c| c == 0)?;
        // The volume naming API returns a trailing slash; a volume device
        // handle requires it to be removed (not an open of the root directory).
        if end == 0 || volume.get(end - 1) != Some(&(b'\\' as u16)) {
            return None;
        }
        volume.truncate(end - 1);
        let volume = Handle::open(&nul_terminated(volume)?)?;
        let mut extents = [0u8; 1024];
        let returned = volume.query(IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut extents)?;
        let e = &extents[..returned];
        // Refuse spanning, striping, or even ambiguous multi-extent volumes.
        if e.len() < std::mem::size_of::<VolumeDiskExtents>() || read_u32(e, 0)? != 1 {
            return None;
        }
        let start = std::mem::offset_of!(VolumeDiskExtents, extent);
        let disk = read_u32(e, start + std::mem::offset_of!(DiskExtent, disk_number))?;
        let offset = read_i64(e, start + std::mem::offset_of!(DiskExtent, starting_offset))?;
        let length = read_i64(e, start + std::mem::offset_of!(DiskExtent, extent_length))?;
        if offset < 0 || length <= 0 || offset.checked_add(length).is_none() {
            return None;
        }

        let device = format!(r"\\.\PhysicalDrive{disk}");
        let physical = Handle::open(&nul_terminated(device.encode_utf16().collect())?)?;
        // STORAGE_PROPERTY_QUERY has two 32-bit enums and one trailing byte,
        // padded to 12 bytes. DEVICE_SEEK_PENALTY_DESCRIPTOR contains a version
        // and a size (DWORDs) followed by one BOOLEAN at offset 8.
        let mut query = [0u8; 12];
        query[0..4].copy_from_slice(&STORAGE_DEVICE_SEEK_PENALTY_PROPERTY.to_le_bytes());
        query[4..8].copy_from_slice(&PROPERTY_STANDARD_QUERY.to_le_bytes());
        let mut descriptor = [0u8; 256];
        let returned = physical.query(IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut descriptor)?;
        let d = &descriptor[..returned];
        let version = usize::try_from(read_u32(d, 0)?).ok()?;
        let size = usize::try_from(read_u32(d, 4)?).ok()?;
        if version < 9 || size < version || size > d.len() {
            return None;
        }
        match d.get(8)? {
            1 => Some(Media::Rotational),
            0 => Some(Media::NonRotational),
            _ => None,
        }
    }
}
