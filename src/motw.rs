//! Mark-of-the-Web (`Zone.Identifier` NTFS Alternate Data Stream) sanitization and propagation.
use anyhow::Result;
use std::path::Path;

const MAX_ZONE_BYTES: usize = 4096;
#[cfg(windows)]
const MAX_READ_BYTES: u64 = 64 * 1024;
#[cfg(windows)]
const FILE_NAMED_STREAMS: u32 = 0x0004_0000;

fn clean_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '\0')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn parse_zone_id(raw: &str) -> Option<u8> {
    let mut in_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = trimmed.eq_ignore_ascii_case("[ZoneTransfer]");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("ZoneId")
            && let Ok(id) = v.trim().parse::<u8>()
            && (1..=4).contains(&id)
        {
            return Some(id);
        }
    }
    None
}

/// Sanitize a raw `Zone.Identifier` payload into canonical `[ZoneTransfer]` form.
/// Returns `None` if no valid `ZoneId=1..=4` is present.
pub fn sanitize_zone(raw: &str) -> Option<String> {
    let mut in_section = false;
    let mut zone_id: Option<u8> = None;
    let mut referrer: Option<String> = None;
    let mut host: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.replace('\0', "");
        let trimmed = trimmed.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = trimmed.eq_ignore_ascii_case("[ZoneTransfer]");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim();
            let val = clean_value(v);
            if key.eq_ignore_ascii_case("ZoneId") {
                if let Ok(id) = val.parse::<u8>()
                    && (1..=4).contains(&id)
                {
                    zone_id = Some(id);
                }
            } else if key.eq_ignore_ascii_case("ReferrerUrl") && !val.is_empty() {
                referrer = Some(val);
            } else if key.eq_ignore_ascii_case("HostUrl") && !val.is_empty() {
                host = Some(val);
            }
        }
    }

    let id = zone_id?;
    let mut out = format!("[ZoneTransfer]\r\nZoneId={id}\r\n");
    if let Some(url) = referrer {
        let line = format!("ReferrerUrl={url}\r\n");
        if out.len() + line.len() <= MAX_ZONE_BYTES {
            out.push_str(&line);
        }
    }
    if let Some(url) = host {
        let line = format!("HostUrl={url}\r\n");
        if out.len() + line.len() <= MAX_ZONE_BYTES {
            out.push_str(&line);
        }
    }
    if out.len() > MAX_ZONE_BYTES {
        out = format!("[ZoneTransfer]\r\nZoneId={id}\r\n");
    }
    Some(out)
}

/// Choose the zone payload with the highest valid `ZoneId`.
pub fn highest_zone(zones: &[String]) -> Option<String> {
    zones
        .iter()
        .filter_map(|z| {
            let sanitized = sanitize_zone(z)?;
            let id = parse_zone_id(&sanitized)?;
            Some((id, sanitized))
        })
        .max_by_key(|(id, _)| *id)
        .map(|(_, s)| s)
}

#[cfg(windows)]
fn ads_path(path: &Path) -> std::ffi::OsString {
    let mut os = path.as_os_str().to_os_string();
    os.push(":Zone.Identifier");
    os
}

#[cfg(windows)]
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain([0]).collect()
}

/// Read and sanitize `:Zone.Identifier` from `path`.
#[cfg(windows)]
pub fn read_zone(path: &Path) -> Result<Option<String>> {
    use std::{fs::File, io::Read};
    let target = ads_path(path);
    let file = match File::open(&target) {
        Ok(f) => f,
        Err(e) => {
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::Unsupported
            ) || matches!(e.raw_os_error(), Some(2 | 3 | 87 | 123))
            {
                return Ok(None);
            }
            return Err(e.into());
        }
    };
    let mut buf = Vec::new();
    match file.take(MAX_READ_BYTES).read_to_end(&mut buf) {
        Ok(_) => {}
        Err(e) => {
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
            ) || matches!(e.raw_os_error(), Some(2 | 3 | 87 | 123))
            {
                return Ok(None);
            }
            return Err(e.into());
        }
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(sanitize_zone(&text))
}

#[cfg(not(windows))]
pub fn read_zone(_path: &Path) -> Result<Option<String>> {
    Ok(None)
}

/// Check whether the volume hosting `path` supports NTFS named alternate data streams.
#[cfg(windows)]
pub fn volume_supports_streams(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let query_path = if path.exists() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    let input = wide(query_path.as_os_str());
    let mut root = vec![0u16; 32768];
    // SAFETY: input is NUL-terminated and root has capacity root.len().
    if unsafe { GetVolumePathNameW(input.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return false;
    }
    let mut flags = 0u32;
    // SAFETY: root is NUL-terminated and flags is writable; optional outputs are null.
    if unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    } == 0
    {
        return false;
    }
    (flags & FILE_NAMED_STREAMS) != 0
}

#[cfg(not(windows))]
pub fn volume_supports_streams(_path: &Path) -> bool {
    true
}

/// Write a sanitized `:Zone.Identifier` stream to `path`.
/// Returns `Ok(false)` when the target volume does not support named streams.
pub fn write_zone(path: &Path, zone: &str) -> Result<bool> {
    write_zone_with_support(path, zone, volume_supports_streams(path))
}

pub(crate) fn write_zone_with_support(
    path: &Path,
    zone: &str,
    supports_streams: bool,
) -> Result<bool> {
    if !supports_streams {
        return Ok(false);
    }
    let Some(canonical) = sanitize_zone(zone) else {
        return Ok(false);
    };
    #[cfg(windows)]
    {
        use std::{fs::OpenOptions, io::Write};
        let target = ads_path(path);
        let mut file = match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&target)
        {
            Ok(f) => f,
            Err(e) => {
                if matches!(e.raw_os_error(), Some(1 | 5 | 50 | 123)) {
                    return Ok(false);
                }
                return Err(e.into());
            }
        };
        file.write_all(canonical.as_bytes())?;
        file.flush()?;
        Ok(true)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, canonical);
        Ok(true)
    }
}
