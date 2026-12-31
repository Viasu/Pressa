//! Explicit, archive-scoped Windows generic credentials. No plaintext fallback.
use super::{Archive, Format, RunOptions, Status, checkpoint};
use anyhow::{Context, Result, ensure};
use same_file::Handle;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    sync::atomic::AtomicBool,
};
use windows_sys::Win32::Security::Credentials::*;
use zeroize::{Zeroize, Zeroizing};

struct Binding {
    file: Handle,
    digest: [u8; 32],
    target: Vec<u16>,
}

impl Binding {
    fn new(path: &Path, cancel: &AtomicBool) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        policy!(meta.is_file(), "拒绝链接或特殊文件 {}", path.display());
        {
            use std::os::windows::fs::MetadataExt;
            policy!(meta.file_attributes() & 0x400 == 0, "拒绝重解析点");
        }
        // Deny write and delete sharing until the caller finishes using this binding.
        let mut file = File::options().read(true).share_mode(1).open(path)?;
        ensure!(file.metadata()?.is_file(), "请选择归档文件");
        let mut hash = Sha256::new();
        let mut buf = vec![0; 256 * 1024];
        loop {
            checkpoint(cancel)?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        let digest: [u8; 32] = hash.finalize().into();
        let target = format!("PineZip/v1/{}\0", super::digest_hex(digest))
            .encode_utf16()
            .collect();
        Ok(Self {
            file: Handle::from_file(file)?,
            digest,
            target,
        })
    }

    fn check(&self, archive: &Archive) -> Result<()> {
        archive.source.check()?;
        policy!(self.file == archive.source.handle, "归档已更换");
        Ok(())
    }
}

/// Keep the read lock until the caller verifies the actual archive handle.
pub struct Saved {
    binding: Binding,
    bytes: Zeroizing<Vec<u8>>,
}
impl Saved {
    pub fn secret(&self) -> &[u8] {
        &self.bytes
    }
    pub fn check(&self, archive: &Archive) -> Result<()> {
        self.binding.check(archive)
    }
}

fn error() -> anyhow::Error {
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(1168) {
        anyhow::anyhow!("此归档没有已保存的口令").context(Status::Password)
    } else {
        anyhow::Error::new(e)
            .context("Windows 凭据管理器不可用")
            .context(Status::Io)
    }
}

pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Saved> {
    let binding = Binding::new(path, cancel)?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: target is NUL terminated. On success Windows owns one allocation
    // containing both CREDENTIALW and its blob, freed exactly once below.
    if unsafe { CredReadW(binding.target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
        return Err(error());
    }
    // SAFETY: the successful call supplies the blob pointer and its byte length.
    let bytes = unsafe {
        let c = &*raw;
        let n = c.CredentialBlobSize as usize;
        let value = if !c.CredentialBlob.is_null() && (1..=1024).contains(&n) {
            let blob = std::slice::from_raw_parts_mut(c.CredentialBlob, n);
            let copy = Zeroizing::new(blob.to_vec());
            blob.zeroize();
            Some(copy)
        } else {
            None
        };
        CredFree(raw.cast());
        value
    }
    .context("无效的 Pressa 凭据")?;
    Ok(Saved { binding, bytes })
}

pub fn save(path: &Path, secret: &[u8], cancel: &AtomicBool) -> Result<()> {
    ensure!((1..=1024).contains(&secret.len()), Status::Input);
    let mut binding = Binding::new(path, cancel)?;
    let mut z =
        Archive::open_with_7z_password(path, "auto", &Default::default(), cancel, Some(secret))?;
    binding.check(&z)?;
    let zip_secret = match z.format() {
        Format::Zip => Some(secret),
        Format::SevenZip => {
            // A plaintext 7Z also opens with an arbitrary key. Require evidence
            // of encryption before persisting anything.
            match Archive::open_cancellable(path, "auto", &Default::default(), cancel) {
                Err(e) if Status::classify(&e) == Status::Password => {}
                Err(e) => return Err(e),
                Ok(_) => anyhow::bail!("不能为未加密的归档保存口令"),
            }
            None
        }
        Format::TarPze | Format::TarGzPze => None,
        _ => anyhow::bail!("仅支持加密 ZIP、7Z、TAR.PZE 和 TAR.GZ.PZE"),
    };
    z.run_with_password(None, cancel, &RunOptions::default(), zip_secret, |_| {})?;
    binding.check(&z)?;
    checkpoint(cancel)?;
    let mut blob = Zeroizing::new(secret.to_vec());
    let mut username: Vec<u16> = "PineZip\0".encode_utf16().collect();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: binding.target.as_mut_ptr(),
        UserName: username.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: both strings and the exact-sized blob outlive this synchronous call.
    if unsafe { CredWriteW(&cred, 0) } == 0 {
        return Err(error());
    }
    Ok(())
}

pub fn forget(path: &Path, cancel: &AtomicBool) -> Result<()> {
    let binding = Binding::new(path, cancel)?;
    checkpoint(cancel)?;
    // SAFETY: the name is generated locally from the locked file, not user-supplied.
    if unsafe { CredDeleteW(binding.target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        return Err(error());
    }
    Ok(())
}

fn check_passphrase(passphrase: &[u8]) -> Result<()> {
    ensure!(
        (1..=1024).contains(&passphrase.len())
            && !passphrase.contains(&0)
            && !passphrase.contains(&b'\r')
            && !passphrase.contains(&b'\n'),
        Status::Input
    );
    Ok(())
}

fn check_regular_no_reparse(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    policy!(meta.is_file(), "拒绝链接或特殊文件 {}", path.display());
    {
        use std::os::windows::fs::MetadataExt;
        policy!(meta.file_attributes() & 0x400 == 0, "拒绝重解析点");
    }
    Ok(())
}

/// Export a saved Windows credential for `archive` into a new `PZB1` encrypted backup file.
pub fn export_backup(
    archive: &Path,
    backup: &Path,
    passphrase: &[u8],
    cancel: &AtomicBool,
) -> Result<()> {
    use std::io::Write;
    checkpoint(cancel)?;
    check_passphrase(passphrase)?;
    let backup_name = backup
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效的备份文件名")?;
    super::safe(backup_name)?;
    policy!(!backup.try_exists()?, "目标备份文件已存在");
    let parent = backup
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let target = parent.join(backup_name);
    let saved = load(archive, cancel)?;
    let secret = saved.secret();
    let len = u16::try_from(secret.len()).context("口令长度超限")?;
    let mut payload = Zeroizing::new(Vec::with_capacity(32 + 2 + secret.len()));
    payload.extend_from_slice(&saved.binding.digest);
    payload.extend_from_slice(&len.to_le_bytes());
    payload.extend_from_slice(secret);
    let sealed =
        super::container::seal_bytes(super::container::PZB_MAGIC, 1, &payload, passphrase)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    tmp.write_all(&sealed)?;
    tmp.as_file().sync_all()?;
    checkpoint(cancel)?;
    tmp.persist_noclobber(&target)?;
    Ok(())
}

/// Verify a `PZB1` backup file, confirm it matches `archive`'s SHA-256, and save the credential.
pub fn restore_backup(
    archive: &Path,
    backup: &Path,
    passphrase: &[u8],
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    check_passphrase(passphrase)?;
    check_regular_no_reparse(backup)?;
    let f = File::options().read(true).share_mode(1).open(backup)?;
    let mut raw = Vec::new();
    f.take(65536 + 1).read_to_end(&mut raw)?;
    policy!(raw.len() <= 65536, "备份文件过大");
    let binding = Binding::new(archive, cancel)?;
    let payload = super::container::open_bytes(super::container::PZB_MAGIC, 1, &raw, passphrase)?;
    ensure!(
        payload.len() >= 34,
        anyhow::anyhow!("备份载荷过短").context(Status::Corrupt)
    );
    let backup_sha: &[u8; 32] = payload[..32].try_into().unwrap();
    let secret_len = u16::from_le_bytes([payload[32], payload[33]]) as usize;
    ensure!(
        (1..=1024).contains(&secret_len) && payload.len() == 34 + secret_len,
        anyhow::anyhow!("备份载荷长度无效").context(Status::Corrupt)
    );
    policy!(backup_sha == &binding.digest, "备份文件与当前归档不匹配");
    let secret = Zeroizing::new(payload[34..].to_vec());
    drop(binding);
    save(archive, &secret, cancel)
}
