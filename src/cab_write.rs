//! Single-cabinet MSZIP writer. CFHEADER, CFFOLDER, CFFILE and CFDATA follow [MS-CAB].
use super::{
    checkpoint,
    write_stream::{Input, walk_many},
};
use anyhow::{Result, ensure};
use flate2::{Compression, write::DeflateEncoder};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::atomic::AtomicBool,
};

const BLOCK_SIZE: usize = 32 * 1024;
const MAX_FOLDER_SIZE: u64 = BLOCK_SIZE as u64 * u16::MAX as u64;
const FILE_TABLE_OFFSET: u64 = 36 + 8;

struct CabinetFile {
    path: PathBuf,
    name: String,
    length: u32,
    offset: u32,
}

pub(crate) fn write_cab(
    out: &mut File,
    bases: &[PathBuf],
    exclude: &[String],
    cancel: &AtomicBool,
) -> Result<()> {
    let mut files = Vec::new();
    let mut empty_directories = HashSet::new();
    let mut folder_size = 0;
    let mut data_start = FILE_TABLE_OFFSET;
    walk_many(bases, exclude, cancel, |entry, name, data, size| {
        if data.is_none() {
            empty_directories.insert(name);
            return Ok(());
        }
        ensure!(name.len() < 256, "CAB 文件名须少于 256 个 UTF-8 字节");
        ensure!(files.len() < u16::MAX as usize, "CAB 文件数超过 65535");
        ensure!(
            folder_size + size <= MAX_FOLDER_SIZE,
            "CAB 未压缩数据超过单柜上限"
        );
        let mut relative = name.as_str();
        while let Some((parent, _)) = relative.rsplit_once('/') {
            empty_directories.remove(parent);
            relative = parent;
        }
        data_start += 16 + name.len() as u64 + 1;
        files.push(CabinetFile {
            path: entry.path().to_owned(),
            name: name.replace('/', "\\"),
            length: size as u32,
            offset: folder_size as u32,
        });
        folder_size += size;
        Ok(())
    })?;
    ensure!(empty_directories.is_empty(), "CAB 不能保存空文件夹");
    ensure!(!files.is_empty(), "CAB 至少需要一个文件");

    out.write_all(b"MSCF")?;
    out.write_all(&[0; 12])?; // reserved, cabinet size (patched below), reserved
    out.write_all(&(FILE_TABLE_OFFSET as u32).to_le_bytes())?;
    out.write_all(&[0; 4])?; // reserved
    out.write_all(&[3, 1])?; // version 1.3
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&(files.len() as u16).to_le_bytes())?;
    out.write_all(&[0; 6])?; // flags, set ID, cabinet number
    out.write_all(&(data_start as u32).to_le_bytes())?;
    out.write_all(&(folder_size.div_ceil(BLOCK_SIZE as u64) as u16).to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?; // MSZIP

    for file in &files {
        checkpoint(cancel)?;
        out.write_all(&file.length.to_le_bytes())?;
        out.write_all(&file.offset.to_le_bytes())?;
        out.write_all(&0u16.to_le_bytes())?; // folder index
        out.write_all(&0x21u16.to_le_bytes())?; // 1980-01-01
        out.write_all(&0u16.to_le_bytes())?;
        let attributes = if file.name.is_ascii() { 0x20u16 } else { 0xa0 };
        out.write_all(&attributes.to_le_bytes())?;
        out.write_all(file.name.as_bytes())?;
        out.write_all(&[0])?;
    }

    let mut writer = FolderWriter {
        out,
        block: Vec::with_capacity(BLOCK_SIZE),
    };
    for file in files {
        let mut input = Input::open(&file.path, cancel)?;
        ensure!(
            io::copy(&mut input, &mut writer)? == u64::from(file.length),
            "源文件大小在创建 CAB 时发生变化"
        );
    }
    writer.flush_block()?;
    let end = writer.out.stream_position()?;
    ensure!(end <= 0x7fff_ffff, "CAB 输出超过单柜大小上限");
    writer.out.seek(SeekFrom::Start(8))?;
    writer.out.write_all(&(end as u32).to_le_bytes())?;
    writer.out.seek(SeekFrom::Start(end))?;
    Ok(())
}

struct FolderWriter<'a> {
    out: &'a mut File,
    block: Vec<u8>,
}

impl FolderWriter<'_> {
    fn flush_block(&mut self) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let mut encoder = DeflateEncoder::new(b"CK".to_vec(), Compression::default());
        encoder.write_all(&self.block)?;
        let mut packed = encoder.finish()?;
        if packed.len() > self.block.len() + 7 {
            // A single uncompressed RFC 1951 block is sufficient for <=32 KiB.
            let length = self.block.len() as u16;
            packed.clear();
            packed.extend_from_slice(b"CK\x01");
            packed.extend_from_slice(&length.to_le_bytes());
            packed.extend_from_slice(&(!length).to_le_bytes());
            packed.extend_from_slice(&self.block);
        }
        let raw_size = self.block.len() as u16;
        let packed_size = packed.len() as u16;
        let checksum = cab_checksum(&packed) ^ u32::from(packed_size) ^ (u32::from(raw_size) << 16);
        self.out.write_all(&checksum.to_le_bytes())?;
        self.out.write_all(&packed_size.to_le_bytes())?;
        self.out.write_all(&raw_size.to_le_bytes())?;
        self.out.write_all(&packed)?;
        self.block.clear();
        Ok(())
    }
}

impl Write for FolderWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(BLOCK_SIZE - self.block.len());
        self.block.extend_from_slice(&data[..count]);
        if self.block.len() == BLOCK_SIZE {
            self.flush_block()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn cab_checksum(bytes: &[u8]) -> u32 {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    let remainder = remainder
        .iter()
        .fold(0, |sum, byte| (sum << 8) | u32::from(*byte));
    chunks
        .iter()
        .fold(remainder, |sum, chunk| sum ^ u32::from_le_bytes(*chunk))
}
