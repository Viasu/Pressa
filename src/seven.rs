//! Decode one solid block at a time. Only the common transaction owns output paths.
use super::{
    Entry, Source, Status, checkpoint,
    index::{Index, MAX_ITEMS, MAX_RATIO},
};
use anyhow::{Result, ensure};
use sevenz_rust2::{Archive, BlockDecoder, Error, Password};
use std::{fs::File, io::Read, sync::atomic::AtomicBool};

const MEMORY_KIB: usize = 128 * 1024;

fn classify(e: Error) -> anyhow::Error {
    let status = match &e {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => Status::Password,
        Error::MaxMemLimited { .. }
        | Error::EntryLimitExceeded { .. }
        | Error::TotalSizeLimitExceeded { .. }
        | Error::UnsupportedCompressionMethod(_)
        | Error::UnsupportedVersion { .. }
        | Error::Unsupported(_)
        | Error::ExternalUnsupported => Status::Policy,
        Error::Io(err, _) => Status::read_error(err),
        _ => Status::Corrupt,
    };
    anyhow::Error::new(e).context(status)
}

pub fn password(secret: Option<&[u8]>) -> Result<Password> {
    match secret {
        None => Ok(Password::empty()),
        Some(bytes) => {
            ensure!(!bytes.is_empty(), Status::Input);
            Ok(Password::new(
                std::str::from_utf8(bytes).map_err(|_| anyhow::anyhow!(Status::Input))?,
            ))
        }
    }
}

pub fn open(
    file: &mut File,
    length: u64,
    cancel: &AtomicBool,
    password: &Password,
) -> Result<(Archive, Index)> {
    let a = Archive::read_with_memory_limit(file, password, MEMORY_KIB).map_err(classify)?;
    policy!(a.files.len() <= MAX_ITEMS, "7Z entry limit");
    let mut index = Index::default();
    for (i, f) in a.files.iter().enumerate() {
        checkpoint(cancel)?;
        if password.is_empty() && a.is_file_encrypted(i) {
            return Err(classify(Error::PasswordRequired));
        }
        let attr = f.windows_attributes;
        let kind = (attr >> 16) & 0xf000;
        policy!(
            !f.is_anti_item
                && (!f.has_windows_attributes
                    || (attr & 0x400 == 0
                        && (kind == 0 || kind == if f.is_directory { 0x4000 } else { 0x8000 }))),
            "7Z 拒绝删除标记、链接与特殊文件"
        );
        policy!(f.size == 0 || f.has_crc, "7Z 非空条目缺少 CRC32");
        let mut name = f.name.replace('\\', "/");
        if f.is_directory && name.ends_with('/') {
            name.pop();
        }
        index.push(Entry {
            raw_name: f.name.as_bytes().into(),
            name,
            enc: "utf-16le",
            size: f.size,
            dir: f.is_directory,
            crc: f.crc as u32,
            zip_method: None,
        })?;
    }
    policy!(
        index.total <= length.saturating_mul(MAX_RATIO),
        "7Z compression ratio limit"
    );
    index.check_parents()?;
    Ok((a, index))
}

pub fn visit(
    a: &Archive,
    password: &Password,
    source: &Source,
    only: Option<usize>,
    check: &dyn Fn() -> Result<()>,
    mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut file = source.handle.as_file().try_clone()?;

    let map = &a.stream_map;
    let mut count = 0;
    // An empty member needs no decoder. For a preview seek directly to its block.
    let blocks = if let Some(i) = only {
        let Some(block) = map.file_block_index[i] else {
            check()?;
            return accept(i, &mut std::io::empty());
        };
        block..block + 1
    } else {
        // Empty files outside blocks never appear in a block decoder's callbacks.
        for (i, b) in map.file_block_index.iter().enumerate() {
            if b.is_none() {
                check()?;
                accept(i, &mut std::io::empty())?;
                count += 1;
            }
        }
        0..a.blocks.len()
    };
    for block in blocks {
        check()?;
        let decoder =
            BlockDecoder::new_with_memory_limit(1, MEMORY_KIB, block, a, password, &mut file);
        let mut i = map.block_first_file_index[block];
        let mut failure = None;
        let result = decoder.for_each_entries(&mut |_, r| {
            let current = i;
            i += 1;
            let mut process = || -> Result<bool> {
                check()?;
                if only.is_none_or(|n| n == current) {
                    accept(current, r)?;
                    count += 1;
                    return Ok(only.is_none());
                }
                // Explicitly consume predecessors so cancellation works inside large solid blocks.
                let mut buf = [0u8; 64 << 10];
                loop {
                    check()?;
                    if r.read(&mut buf).map_err(|e| classify(e.into()))? == 0 {
                        break;
                    }
                }
                Ok(true)
            };
            match process() {
                Ok(next) => Ok(next),
                Err(e) => {
                    failure = Some(e);
                    Ok(false)
                }
            }
        });
        if let Some(e) = failure {
            return Err(e);
        }
        result.map_err(classify)?;
    }
    ensure!(
        count == only.map_or(a.files.len(), |_| 1),
        anyhow::anyhow!("missing 7Z entry").context(Status::Corrupt)
    );
    Ok(())
}
