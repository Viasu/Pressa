//! Authenticated outer encryption containers for PineZip:
//! - `PZE1`: PBKDF2-HMAC-SHA256 + AES-256-CBC (PKCS#7) + HMAC-SHA256 for TAR / TAR.GZ.
//! - `PZB1`: Same authenticated format for bounded Windows credential backups (<= 64 KiB).
use crate::{Format, Status, checkpoint};
use aes::Aes256;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use anyhow::{Result, ensure};
use hmac::{Hmac, KeyInit, Mac};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::atomic::AtomicBool,
};
use zeroize::Zeroizing;

pub const PZE_MAGIC: &[u8; 8] = b"PZE1\x00\x00\x00\x01";
pub const PZB_MAGIC: &[u8; 8] = b"PZB1\x00\x00\x00\x01";
pub const DEFAULT_ITERS: u32 = 200_000;
const MIN_ITERS: u32 = 100_000;
const MAX_ITERS: u32 = 2_000_000;
pub const HEADER_LEN: usize = 88;
pub const TRAILER_LEN: usize = 32;
pub const OVERHEAD: u64 = (HEADER_LEN + TRAILER_LEN) as u64;
const BLOCK: usize = 16;
const MAX_BACKUP_BYTES: u64 = 64 * 1024;
const CHUNK_SIZE: usize = 64 * 1024;
const CANCEL_STRIDE: u64 = 256 * 1024;

type HmacSha256 = Hmac<Sha256>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

fn corrupt(msg: &'static str) -> anyhow::Error {
    anyhow::anyhow!(msg).context(Status::Corrupt)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn derive_keys(
    secret: &[u8],
    salt: &[u8; 32],
    iters: u32,
    domain: &[u8],
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let mut master = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(secret, salt, iters, &mut *master);

    let mut enc_mac = HmacSha256::new_from_slice(&*master).expect("HMAC accepts any key size");
    enc_mac.update(domain);
    enc_mac.update(b"-enc");
    let mut enc_key = Zeroizing::new([0u8; 32]);
    enc_key.copy_from_slice(&enc_mac.finalize().into_bytes());

    let mut mac_mac = HmacSha256::new_from_slice(&*master).expect("HMAC accepts any key size");
    mac_mac.update(domain);
    mac_mac.update(b"-mac");
    let mut mac_key = Zeroizing::new([0u8; 32]);
    mac_key.copy_from_slice(&mac_mac.finalize().into_bytes());

    (enc_key, mac_key)
}

fn compute_key_tag(mac_key: &[u8; 32], header_prefix: &[u8]) -> [u8; 16] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key size");
    mac.update(header_prefix);
    let full = mac.finalize().into_bytes();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&full[..16]);
    tag
}

fn build_header(
    magic: &[u8; 8],
    kind: u8,
    iters: u32,
    salt: &[u8; 32],
    iv: &[u8; 16],
    cipher_len: u64,
    mac_key: &[u8; 32],
) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(magic);
    header[8] = kind;
    header[12..16].copy_from_slice(&iters.to_le_bytes());
    header[16..48].copy_from_slice(salt);
    header[48..64].copy_from_slice(iv);
    header[64..72].copy_from_slice(&cipher_len.to_le_bytes());
    let tag = compute_key_tag(mac_key, &header[0..72]);
    header[72..88].copy_from_slice(&tag);
    header
}

struct ParsedHeader {
    kind: u8,
    iters: u32,
    salt: [u8; 32],
    iv: [u8; 16],
    cipher_len: u64,
}

fn parse_header(
    header: &[u8; HEADER_LEN],
    expected_magic: &[u8; 8],
    file_len: u64,
) -> Result<ParsedHeader> {
    ensure!(&header[0..8] == expected_magic, corrupt("加密容器魔数无效"));
    ensure!(header[9..12] == [0u8; 3], corrupt("加密容器保留字段无效"));
    let kind = header[8];
    let iters = u32::from_le_bytes(header[12..16].try_into().unwrap());
    ensure!(
        (MIN_ITERS..=MAX_ITERS).contains(&iters),
        corrupt("加密容器迭代次数超出范围")
    );
    let mut salt = [0u8; 32];
    salt.copy_from_slice(&header[16..48]);
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&header[48..64]);
    let cipher_len = u64::from_le_bytes(header[64..72].try_into().unwrap());
    ensure!(
        cipher_len >= BLOCK as u64
            && cipher_len.is_multiple_of(BLOCK as u64)
            && file_len == cipher_len.saturating_add(OVERHEAD),
        corrupt("加密容器长度无效")
    );
    Ok(ParsedHeader {
        kind,
        iters,
        salt,
        iv,
        cipher_len,
    })
}

fn strip_pkcs7(block: &[u8; BLOCK]) -> Result<usize> {
    let pad = block[BLOCK - 1] as usize;
    let valid = (1..=BLOCK).contains(&pad);
    let mut mismatch = u8::from(!valid);
    for (i, &b) in block.iter().enumerate() {
        let in_pad = i >= BLOCK.saturating_sub(pad);
        if in_pad {
            mismatch |= b ^ (pad as u8);
        }
    }
    ensure!(mismatch == 0, corrupt("加密容器填充无效"));
    Ok(BLOCK - pad)
}

pub fn probe_pze(prefix: &[u8]) -> Option<Format> {
    if prefix.len() < 9 || !prefix.starts_with(PZE_MAGIC) {
        return None;
    }
    match prefix[8] {
        1 => Some(Format::TarPze),
        2 => Some(Format::TarGzPze),
        _ => None,
    }
}

pub struct ContainerKey {
    pub(crate) enc_key: Zeroizing<[u8; 32]>,
    pub(crate) iv: [u8; 16],
    pub(crate) cipher_len: u64,
    pub inner_format: Format,
}

pub struct EncryptWriter<'a, W: Write + Seek> {
    out: W,
    magic: &'static [u8; 8],
    kind: u8,
    iters: u32,
    salt: [u8; 32],
    iv: [u8; 16],
    cipher: Aes256CbcEnc,
    mac_key: Zeroizing<[u8; 32]>,
    file_mac: HmacSha256,
    pending: [u8; BLOCK],
    pending_len: usize,
    cipher_len: u64,
    cancel: &'a AtomicBool,
}

impl<'a, W: Write + Seek> EncryptWriter<'a, W> {
    pub fn new(
        mut out: W,
        magic: &'static [u8; 8],
        kind: u8,
        secret: &[u8],
        cancel: &'a AtomicBool,
    ) -> Result<Self> {
        checkpoint(cancel)?;
        ensure!(
            !secret.is_empty(),
            anyhow::anyhow!("需要提供口令").context(Status::Password)
        );
        let mut salt = [0u8; 32];
        let mut iv = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("无法生成随机盐: {e}"))?;
        getrandom::fill(&mut iv).map_err(|e| anyhow::anyhow!("无法生成随机 IV: {e}"))?;
        let (enc_key, mac_key) = derive_keys(secret, &salt, DEFAULT_ITERS, magic);
        let cipher = Aes256CbcEnc::new((&*enc_key).into(), (&iv).into());
        let file_mac = HmacSha256::new_from_slice(&*mac_key).expect("HMAC accepts any key size");
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&[0u8; HEADER_LEN])?;
        Ok(Self {
            out,
            magic,
            kind,
            iters: DEFAULT_ITERS,
            salt,
            iv,
            cipher,
            mac_key,
            file_mac,
            pending: [0u8; BLOCK],
            pending_len: 0,
            cipher_len: 0,
            cancel,
        })
    }

    fn encrypt_block(&mut self, block: &mut [u8; BLOCK]) -> io::Result<()> {
        self.cipher.encrypt_block(block.into());
        self.file_mac.update(block);
        self.out.write_all(block)?;
        self.cipher_len += BLOCK as u64;
        Ok(())
    }

    pub fn finish(mut self) -> Result<W> {
        checkpoint(self.cancel)?;
        let pad = BLOCK - self.pending_len;
        for b in &mut self.pending[self.pending_len..] {
            *b = pad as u8;
        }
        let mut last = self.pending;
        self.encrypt_block(&mut last)?;
        let header = build_header(
            self.magic,
            self.kind,
            self.iters,
            &self.salt,
            &self.iv,
            self.cipher_len,
            &self.mac_key,
        );
        self.file_mac.update(&header);
        let mac = self.file_mac.finalize().into_bytes();
        self.out.write_all(&mac)?;
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&header)?;
        Ok(self.out)
    }
}

impl<W: Write + Seek> Write for EncryptWriter<'_, W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other(crate::Cancelled));
        }
        let total = buf.len();
        if self.pending_len > 0 {
            let take = (BLOCK - self.pending_len).min(buf.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&buf[..take]);
            self.pending_len += take;
            buf = &buf[take..];
            if self.pending_len == BLOCK {
                let mut block = self.pending;
                self.pending_len = 0;
                self.encrypt_block(&mut block)?;
            }
        }
        let mut written_since_check = 0u64;
        while buf.len() >= BLOCK {
            if written_since_check >= CANCEL_STRIDE {
                if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(io::Error::other(crate::Cancelled));
                }
                written_since_check = 0;
            }
            let mut block: [u8; BLOCK] = buf[..BLOCK].try_into().unwrap();
            buf = &buf[BLOCK..];
            self.encrypt_block(&mut block)?;
            written_since_check += BLOCK as u64;
        }
        if !buf.is_empty() {
            self.pending[..buf.len()].copy_from_slice(buf);
            self.pending_len = buf.len();
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub fn open_pze(
    file: &mut File,
    file_len: u64,
    cancel: &AtomicBool,
    secret: Option<&[u8]>,
) -> Result<ContainerKey> {
    checkpoint(cancel)?;
    ensure!(file_len >= OVERHEAD + BLOCK as u64, corrupt("加密容器过短"));
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header)
        .map_err(|_| corrupt("加密容器头不完整"))?;
    let ParsedHeader {
        kind,
        iters,
        salt,
        iv,
        cipher_len,
    } = parse_header(&header, PZE_MAGIC, file_len)?;
    let inner_format = match kind {
        1 => Format::Tar,
        2 => Format::TarGz,
        _ => return Err(corrupt("不支持的加密容器子格式")),
    };
    let secret = secret
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("此加密容器需要口令").context(Status::Password))?;
    let (enc_key, mac_key) = derive_keys(secret, &salt, iters, PZE_MAGIC);
    let expected_tag = compute_key_tag(&mac_key, &header[0..72]);
    ensure!(
        constant_time_eq(&expected_tag, &header[72..88]),
        anyhow::anyhow!("加密容器口令错误").context(Status::Password)
    );

    let mut mac = HmacSha256::new_from_slice(&*mac_key).expect("HMAC accepts any key size");
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut left = cipher_len;
    let mut since_check = 0u64;
    while left > 0 {
        if since_check >= CANCEL_STRIDE {
            checkpoint(cancel)?;
            since_check = 0;
        }
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])
            .map_err(|_| corrupt("加密容器数据被截断"))?;
        mac.update(&buf[..n]);
        left -= n as u64;
        since_check += n as u64;
    }
    mac.update(&header);
    let mut stored_mac = [0u8; TRAILER_LEN];
    file.read_exact(&mut stored_mac)
        .map_err(|_| corrupt("加密容器校验尾被截断"))?;
    let computed_mac = mac.finalize().into_bytes();
    ensure!(
        constant_time_eq(&computed_mac, &stored_mac),
        corrupt("加密容器完整性校验失败")
    );
    Ok(ContainerKey {
        enc_key,
        iv,
        cipher_len,
        inner_format,
    })
}

pub struct DecryptReader<'a> {
    file: File,
    cipher: Aes256CbcDec,
    remaining: u64,
    out_buf: Vec<u8>,
    out_pos: usize,
    out_len: usize,
    eof: bool,
    cancel: &'a AtomicBool,
}

impl<'a> DecryptReader<'a> {
    pub fn new(mut file: File, key: &ContainerKey, cancel: &'a AtomicBool) -> Result<Self> {
        file.seek(SeekFrom::Start(HEADER_LEN as u64))?;
        let cipher = Aes256CbcDec::new((&*key.enc_key).into(), (&key.iv).into());
        Ok(Self {
            file,
            cipher,
            remaining: key.cipher_len,
            out_buf: vec![0u8; CHUNK_SIZE],
            out_pos: 0,
            out_len: 0,
            eof: false,
            cancel,
        })
    }

    fn refill(&mut self) -> io::Result<()> {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other(crate::Cancelled));
        }
        if self.remaining == 0 {
            self.eof = true;
            return Ok(());
        }
        let max_len = self.out_buf.len() - (self.out_buf.len() % BLOCK);
        let to_read = self.remaining.min(max_len as u64) as usize;
        self.file.read_exact(&mut self.out_buf[..to_read])?;
        self.remaining -= to_read as u64;
        for block in self.out_buf[..to_read].as_chunks_mut::<BLOCK>().0 {
            self.cipher.decrypt_block(block.into());
        }
        let mut valid_len = to_read;
        if self.remaining == 0 {
            let last: &[u8; BLOCK] = self.out_buf[to_read - BLOCK..to_read].try_into().unwrap();
            let keep =
                strip_pkcs7(last).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            valid_len = to_read - BLOCK + keep;
            self.eof = true;
        }
        self.out_pos = 0;
        self.out_len = valid_len;
        Ok(())
    }
}

impl Read for DecryptReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.out_pos == self.out_len {
            if self.eof {
                return Ok(0);
            }
            self.refill()?;
        }
        let avail = self.out_len - self.out_pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.out_buf[self.out_pos..self.out_pos + n]);
        self.out_pos += n;
        Ok(n)
    }
}

pub fn seal_bytes(
    magic: &'static [u8; 8],
    kind: u8,
    plaintext: &[u8],
    secret: &[u8],
) -> Result<Vec<u8>> {
    policy!(plaintext.len() as u64 <= MAX_BACKUP_BYTES, "备份内容过大");
    let cancel = AtomicBool::new(false);
    let mut cursor = io::Cursor::new(Vec::with_capacity(plaintext.len() + OVERHEAD as usize + 16));
    let mut writer = EncryptWriter::new(&mut cursor, magic, kind, secret, &cancel)?;
    writer.write_all(plaintext)?;
    writer.finish()?;
    Ok(cursor.into_inner())
}

pub fn open_bytes(
    magic: &[u8; 8],
    expected_kind: u8,
    bytes: &[u8],
    secret: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    policy!(bytes.len() as u64 <= MAX_BACKUP_BYTES, "备份文件过大");
    ensure!(
        bytes.len() as u64 >= OVERHEAD + BLOCK as u64,
        corrupt("备份文件过短")
    );
    let header: &[u8; HEADER_LEN] = bytes[..HEADER_LEN].try_into().unwrap();
    let ParsedHeader {
        kind,
        iters,
        salt,
        iv,
        cipher_len,
    } = parse_header(header, magic, bytes.len() as u64)?;
    ensure!(kind == expected_kind, corrupt("备份文件类型不匹配"));
    ensure!(
        !secret.is_empty(),
        anyhow::anyhow!("需要提供备份口令").context(Status::Password)
    );
    let (enc_key, mac_key) = derive_keys(secret, &salt, iters, magic);
    let expected_tag = compute_key_tag(&mac_key, &header[0..72]);
    ensure!(
        constant_time_eq(&expected_tag, &header[72..88]),
        anyhow::anyhow!("备份口令错误").context(Status::Password)
    );
    let ct_start = HEADER_LEN;
    let ct_end = HEADER_LEN + cipher_len as usize;
    let ct = &bytes[ct_start..ct_end];
    let stored_mac = &bytes[ct_end..ct_end + TRAILER_LEN];
    let mut mac = HmacSha256::new_from_slice(&*mac_key).expect("HMAC accepts any key size");
    mac.update(ct);
    mac.update(header);
    ensure!(
        constant_time_eq(&mac.finalize().into_bytes(), stored_mac),
        corrupt("备份文件完整性校验失败")
    );
    let mut cipher = Aes256CbcDec::new((&*enc_key).into(), (&iv).into());
    let mut out = Zeroizing::new(ct.to_vec());
    for block in out.as_chunks_mut::<BLOCK>().0 {
        cipher.decrypt_block(block.into());
    }
    let last: &[u8; BLOCK] = out[out.len() - BLOCK..].try_into().unwrap();
    let keep = strip_pkcs7(last)?;
    let len = out.len() - BLOCK + keep;
    out.truncate(len);
    Ok(out)
}
