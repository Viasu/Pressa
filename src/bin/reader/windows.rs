//! Windows-only decoder. stdin is an already-open read-only file, stdout is a framed pipe.
//! No output paths, extraction functions, archive filenames or shell commands are used.
#[path = "rar.rs"]
mod rar;
use anyhow::{Context, Result, ensure};
use libloading::os::windows::Library;
use pinezip::Status;
use std::{
    ffi::c_void,
    io::{self, Write},
    ptr::null_mut,
};
use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;
#[path = "../../isolated/guard.rs"]
mod guard;

type Ptr = *mut c_void;
type Unary = unsafe extern "C" fn(Ptr) -> i32;
const ARCHIVE_FORMAT_EMPTY: i32 = 0x60000;
const ARCHIVE_FILTER_BZIP2: i32 = 2;

pub fn run() -> Result<()> {
    guard::verify()
        .context("无法限制读取器")
        .context(Status::Policy)?;
    let mode = std::env::args()
        .nth(1)
        .context("expected iso, rar, bz2, zstd, lz4, cab or lha")?;
    let mut members = if mode == "rar" {
        Some(
            rar::members()
                .map_err(|e| {
                    if e.is::<Status>() {
                        e
                    } else {
                        e.context(Status::Corrupt)
                    }
                })?
                .into_iter(),
        )
    } else {
        None
    };
    let mut copies = rar::CopyCache::new(members.as_ref().map_or(&[], |v| v.as_slice()));
    let mut out = io::BufWriter::with_capacity(128 << 10, io::stdout().lock());
    // SAFETY: load only the system DLL. Signatures below follow libarchive's C ABI.
    // Archive and borrowed entry strings never escape this single-use process.
    unsafe {
        let lib = Library::load_with_flags("archiveint.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
            .context(Status::Policy)?;
        macro_rules! api {
            ($name:ident,$ty:ty) => {
                *lib.get::<$ty>(stringify!($name).as_bytes())
                    .context(Status::Policy)?
            };
        }
        let new = api!(archive_read_new, unsafe extern "C" fn() -> Ptr);
        let open = api!(
            archive_read_open_fd,
            unsafe extern "C" fn(Ptr, i32, usize) -> i32
        );
        let error_string = api!(archive_error_string, unsafe extern "C" fn(Ptr) -> *const i8);
        let next = api!(
            archive_read_next_header,
            unsafe extern "C" fn(Ptr, *mut Ptr) -> i32
        );
        let read = api!(
            archive_read_data,
            unsafe extern "C" fn(Ptr, Ptr, usize) -> isize
        );
        let size = api!(archive_entry_size, unsafe extern "C" fn(Ptr) -> i64);
        let size_is_set = api!(archive_entry_size_is_set, Unary);
        let narrow = api!(
            archive_entry_pathname,
            unsafe extern "C" fn(Ptr) -> *const i8
        );
        let path = api!(
            archive_entry_pathname_w,
            unsafe extern "C" fn(Ptr) -> *const u16
        );
        let kind = api!(archive_entry_filetype, unsafe extern "C" fn(Ptr) -> u32);
        let hard = api!(archive_entry_hardlink_w, unsafe extern "C" fn(Ptr) -> Ptr);
        let sym = api!(archive_entry_symlink_w, unsafe extern "C" fn(Ptr) -> Ptr);
        let encrypted = api!(archive_entry_is_encrypted, Unary);
        let encrypted_archive = api!(archive_read_has_encrypted_entries, Unary);
        let free = api!(archive_read_free, Unary);
        let archive = new();
        ensure!(!archive.is_null(), Status::Policy);
        let empty_format = if mode == "bz2"
            && let Ok(enable) = lib.get::<Unary>(b"archive_read_support_format_empty")
            && let Ok(format) = lib.get::<Unary>(b"archive_format")
        {
            ensure!(enable(archive) == 0, Status::Policy);
            Some(*format)
        } else {
            None
        };
        match mode.as_str() {
            "iso" => ensure!(
                api!(archive_read_support_format_iso9660, Unary)(archive) == 0,
                Status::Policy
            ),
            "rar" => {
                ensure!(
                    api!(archive_read_support_format_rar, Unary)(archive) == 0,
                    Status::Policy
                );
                ensure!(
                    api!(archive_read_support_format_rar5, Unary)(archive) == 0,
                    Status::Policy
                );
            }
            "bz2" | "zstd" | "lz4" => {
                let filter_rc = match mode.as_str() {
                    "bz2" => api!(archive_read_support_filter_bzip2, Unary)(archive),
                    "zstd" => api!(archive_read_support_filter_zstd, Unary)(archive),
                    "lz4" => api!(archive_read_support_filter_lz4, Unary)(archive),
                    _ => unreachable!(),
                };
                ensure!(filter_rc == 0, Status::Policy);
                ensure!(
                    api!(archive_read_support_format_tar, Unary)(archive) == 0,
                    Status::Policy
                );
                ensure!(
                    api!(archive_read_support_format_gnutar, Unary)(archive) == 0,
                    Status::Policy
                );
                ensure!(
                    api!(archive_read_support_format_cpio, Unary)(archive) == 0,
                    Status::Policy
                );
                ensure!(
                    api!(archive_read_support_format_raw, Unary)(archive) == 0,
                    Status::Policy
                );
            }
            "cab" => ensure!(
                api!(archive_read_support_format_cab, Unary)(archive) == 0,
                Status::Policy
            ),
            "lha" => ensure!(
                api!(archive_read_support_format_lha, Unary)(archive) == 0,
                Status::Policy
            ),
            _ => anyhow::bail!(Status::Input),
        }
        ensure!(open(archive, 0, 64 << 10) == 0, Status::Corrupt);
        if mode == "bz2" {
            // A bad Bzip2 stream can otherwise be accepted as an unfiltered raw file.
            let filter = api!(archive_filter_code, unsafe extern "C" fn(Ptr, i32) -> i32);
            ensure!(filter(archive, 0) == ARCHIVE_FILTER_BZIP2, Status::Corrupt);
        }
        let mut buf = vec![0u8; 128 << 10];
        loop {
            let mut entry = null_mut();
            let rc = next(archive, &mut entry);
            if rc == 1 {
                if empty_format.is_some_and(|format| format(archive) == ARCHIVE_FORMAT_EMPTY) {
                    // A valid empty compressed stream still represents one raw file.
                    out.write_all(&[5, 4, 0, b'd', b'a', b't', b'a', 0, 0, 0, 0])?;
                }
                break;
            }
            if rc != 0 && encrypted_archive(archive) > 0 {
                anyhow::bail!(Status::Password);
            }
            if rc != 0 && mode == "rar" {
                let message = error_string(archive);
                if !message.is_null()
                    && std::ffi::CStr::from_ptr(message).to_bytes()
                        == b"RAR solid archive support unavailable"
                {
                    anyhow::bail!(Status::Policy);
                }
            }
            ensure!(rc == 0 && !entry.is_null(), Status::Corrupt);
            ensure!(encrypted(entry) == 0, Status::Password);
            ensure!(
                hard(entry).is_null() && sym(entry).is_null(),
                Status::Policy
            );
            let dir = match kind(entry) & 0xf000 {
                0x4000 => true,
                0x8000 => false,
                _ => anyhow::bail!(Status::Policy),
            };
            let name = path(entry);
            ensure!(!name.is_null(), Status::Corrupt);
            let len = (0..=32767)
                .find(|&i| *name.add(i) == 0)
                .context(Status::Policy)?;
            let name = String::from_utf16(std::slice::from_raw_parts(name, len))
                .context(Status::Corrupt)?;
            if mode != "rar" && dir && (name == "." || name == "./") {
                continue;
            }
            if matches!(mode.as_str(), "bz2" | "zstd" | "lz4") && !dir && size_is_set(entry) == 0 {
                let encoded = name.as_bytes();
                let n = u16::try_from(encoded.len()).context(Status::Policy)?;
                out.write_all(&[5])?;
                out.write_all(&n.to_le_bytes())?;
                out.write_all(encoded)?;
                loop {
                    let got = read(archive, buf.as_mut_ptr().cast(), buf.len());
                    let chunk = usize::try_from(got).context(Status::Corrupt)?;
                    if chunk == 0 {
                        out.write_all(&0u32.to_le_bytes())?;
                        break;
                    }
                    let chunk_len = u32::try_from(chunk).context(Status::Policy)?;
                    out.write_all(&chunk_len.to_le_bytes())?;
                    out.write_all(&buf[..chunk])?;
                }
                continue;
            }
            let length = u64::try_from(size(entry)).context(Status::Corrupt)?;
            // Preserve byte names when the Windows library widened them without
            // decoding. The parent decodes these before checking path safety.
            let bytes = narrow(entry);
            let legacy = if matches!(mode.as_str(), "iso" | "lha" | "bz2")
                && !bytes.is_null()
                && !name.is_ascii()
            {
                let raw = std::ffi::CStr::from_ptr(bytes).to_bytes();
                name.chars()
                    .eq(raw.iter().map(|&b| char::from(b)))
                    .then_some(raw)
            } else {
                None
            };
            let tag = if dir { 2 } else { 1 };
            let encoded = legacy.unwrap_or(name.as_bytes());
            let n = u16::try_from(encoded.len()).context(Status::Policy)?;
            let member = if !dir && let Some(files) = &mut members {
                Some(files.next().context(Status::Corrupt)?)
            } else {
                None
            };
            let source = member.as_ref().and_then(|m| m.copy.as_deref());
            let logical = member.as_ref().map_or(length, |m| m.size);
            ensure!(
                logical == length || (source.is_some() && length == 0),
                Status::Corrupt
            );
            out.write_all(&[if legacy.is_some() { tag + 2 } else { tag }])?;
            out.write_all(&n.to_le_bytes())?;
            out.write_all(&if dir { 0u64 } else { logical }.to_le_bytes())?;
            out.write_all(encoded)?;
            if dir {
                continue;
            }
            copies.stream(
                &name,
                member.as_ref(),
                length,
                &mut buf,
                &mut out,
                |chunk| {
                    let got = read(archive, chunk.as_mut_ptr().cast(), chunk.len());
                    usize::try_from(got).context(Status::Corrupt)
                },
            )?;
        }
        ensure!(members.is_none_or(|v| v.len() == 0), Status::Corrupt);
        ensure!(free(archive) == 0, Status::Corrupt);
    }
    out.write_all(&[0])?;
    out.flush()?;
    Ok(())
}
