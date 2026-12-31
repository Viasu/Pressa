//! Format selection is signature based on input. Output formats are selected explicitly by suffix.
use super::{Entry, Source, Status, index::Index, stream, tar_links::TarLinks};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};
use zip::ZipArchive;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    Zipx,
    Sfx,
    SevenZip,
    #[cfg(windows)]
    Rar,
    #[cfg(windows)]
    Rar4,
    #[cfg(windows)]
    Iso,
    #[cfg(windows)]
    Bz2,
    #[cfg(windows)]
    TarBz2,
    Zstd,
    #[cfg(windows)]
    Lz4,
    #[cfg(windows)]
    TarLz4,
    #[cfg(windows)]
    Cab,
    Lha,
    Gzip,
    Xz,
    Lz,
    Z,
    Uue,
    Deb,
    Rpm,
    Tar,
    TarGz,
    TarXz,
    TarLz,
    TarZstd,
    TarZ,
    Cpio,
    CpioGz,
    CpioXz,
    CpioLz,
    CpioZstd,
    TarPze,
    TarGzPze,
    Alz,
    Egg,
    Zpaq,
    Img,
    Udf,
    Isz,
    Daa,
    Wim,
    Dmg,
    Vhd,
    Hfs,
    Msi,
    Nsis,
    Ace,
    Arj,
    Bh,
    Pea,
    Pma,
    Bz,
    TarBz,
    Lzma,
    TarLzma,
}

pub struct Capability {
    pub format: Format,
    pub name: &'static str,
    pub suffixes: &'static [&'static str],
    pub single_file: bool,
    pub sequential: bool,
}

pub const FORMATS: &[Capability] = &[
    #[cfg(windows)]
    Capability {
        format: Format::Rar,
        name: "RAR",
        suffixes: &["rar"],
        single_file: false,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::Rar4,
        name: "RAR4",
        suffixes: &["rar4", "rar"],
        single_file: false,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::Iso,
        name: "ISO",
        suffixes: &["iso"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Zip,
        name: "ZIP",
        suffixes: &["zip"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Zipx,
        name: "ZIPX",
        suffixes: &["zipx"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Sfx,
        name: "SFX EXE",
        suffixes: &["exe"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::SevenZip,
        name: "7Z",
        suffixes: &["7z"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarGzPze,
        name: "TAR.GZ.PZE",
        suffixes: &["tar.gz.pze", "tgz.pze"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarPze,
        name: "TAR.PZE",
        suffixes: &["tar.pze"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarGz,
        name: "TAR.GZ",
        suffixes: &["tar.gz", "tgz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarXz,
        name: "TAR.XZ",
        suffixes: &["tar.xz", "txz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarLz,
        name: "TAR.LZ",
        suffixes: &["tar.lz", "tlz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarZstd,
        name: "TAR.ZST",
        suffixes: &["tar.zst", "tar.zstd", "tzst"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarZ,
        name: "TAR.Z",
        suffixes: &["tar.z"],
        single_file: false,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::TarBz2,
        name: "TAR.BZ2",
        suffixes: &["tar.bz2", "tbz2", "tbz"],
        single_file: false,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::Bz2,
        name: "BZ2",
        suffixes: &["bz2"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Zstd,
        name: "ZSTD",
        suffixes: &["zst", "zstd"],
        single_file: true,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::TarLz4,
        name: "TAR.LZ4",
        suffixes: &["tar.lz4"],
        single_file: false,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::Lz4,
        name: "LZ4",
        suffixes: &["lz4"],
        single_file: true,
        sequential: true,
    },
    #[cfg(windows)]
    Capability {
        format: Format::Cab,
        name: "CAB",
        suffixes: &["cab"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Lha,
        name: "LHA",
        suffixes: &["lha", "lzh"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Deb,
        name: "DEB",
        suffixes: &["deb"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Rpm,
        name: "RPM",
        suffixes: &["rpm"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::CpioGz,
        name: "CPIO.GZ",
        suffixes: &["cpio.gz", "cpgz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::CpioXz,
        name: "CPIO.XZ",
        suffixes: &["cpio.xz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::CpioLz,
        name: "CPIO.LZ",
        suffixes: &["cpio.lz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::CpioZstd,
        name: "CPIO.ZST",
        suffixes: &["cpio.zst", "cpio.zstd"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Cpio,
        name: "CPIO",
        suffixes: &["cpio"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Tar,
        name: "TAR",
        suffixes: &["tar"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Gzip,
        name: "GZ",
        suffixes: &["gz", "gzip"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Xz,
        name: "XZ",
        suffixes: &["xz"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Lz,
        name: "LZ",
        suffixes: &["lz"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Z,
        name: "Z",
        suffixes: &["z"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Uue,
        name: "UUE",
        suffixes: &["uue", "uu"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::Alz,
        name: "ALZ",
        suffixes: &["alz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Egg,
        name: "EGG",
        suffixes: &["egg"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Zpaq,
        name: "ZPAQ",
        suffixes: &["zpaq"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Udf,
        name: "UDF",
        suffixes: &["udf"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Hfs,
        name: "HFS",
        suffixes: &["hfs", "hfsx"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Isz,
        name: "ISZ",
        suffixes: &["isz"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Daa,
        name: "DAA",
        suffixes: &["daa"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Wim,
        name: "WIM",
        suffixes: &["wim", "esd"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Dmg,
        name: "DMG",
        suffixes: &["dmg"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Vhd,
        name: "VHD",
        suffixes: &["vhd"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Img,
        name: "IMG",
        suffixes: &["img"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Msi,
        name: "MSI",
        suffixes: &["msi", "msp", "mst"],
        single_file: false,
        sequential: false,
    },
    Capability {
        format: Format::Nsis,
        name: "NSIS",
        suffixes: &["nsis"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Ace,
        name: "ACE",
        suffixes: &["ace"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Arj,
        name: "ARJ",
        suffixes: &["arj"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Bh,
        name: "BH",
        suffixes: &["bh"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Pea,
        name: "PEA",
        suffixes: &["pea"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Pma,
        name: "PMA",
        suffixes: &["pma"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::TarBz,
        name: "TAR.BZ",
        suffixes: &["tar.bz", "tbz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Bz,
        name: "BZ",
        suffixes: &["bz"],
        single_file: true,
        sequential: true,
    },
    Capability {
        format: Format::TarLzma,
        name: "TAR.LZMA",
        suffixes: &["tar.lzma", "tlz"],
        single_file: false,
        sequential: true,
    },
    Capability {
        format: Format::Lzma,
        name: "LZMA",
        suffixes: &["lzma"],
        single_file: true,
        sequential: true,
    },
];

impl Format {
    pub fn requires_password(self) -> bool {
        matches!(self, Self::TarPze | Self::TarGzPze)
    }
    pub fn supports_encryption(self) -> bool {
        matches!(
            self,
            Self::Zip | Self::Sfx | Self::SevenZip | Self::TarPze | Self::TarGzPze
        )
    }
    pub fn probe_encrypted(path: &Path) -> Option<Format> {
        let mut f = File::open(path).ok()?;
        let mut buf = [0u8; 9];
        let n = f.read(&mut buf).ok()?;
        let slice = &buf[..n];
        if let Some(fmt) = super::container::probe_pze(slice) {
            return Some(fmt);
        }
        if slice.starts_with(b"7z\xbc\xaf\x27\x1c") {
            return Some(Format::SevenZip);
        }
        None
    }
    pub fn read_only(self) -> bool {
        matches!(
            self,
            Self::Alz
                | Self::Egg
                | Self::Zpaq
                | Self::Img
                | Self::Udf
                | Self::Isz
                | Self::Daa
                | Self::Wim
                | Self::Dmg
                | Self::Vhd
                | Self::Hfs
                | Self::Msi
                | Self::Nsis
                | Self::Ace
                | Self::Arj
                | Self::Bh
                | Self::Pea
                | Self::Pma
                | Self::Bz
                | Self::TarBz
                | Self::Lzma
                | Self::TarLzma
        )
    }
    pub fn fixed_names(self) -> bool {
        #[cfg(windows)]
        if matches!(self, Self::Rar | Self::Rar4) {
            return true;
        }
        self == Self::SevenZip
    }

    pub fn capability(self) -> &'static Capability {
        FORMATS
            .iter()
            .find(|c| c.format == self)
            .expect("format capability")
    }
    pub fn for_output(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid output name")?
            .to_ascii_lowercase();
        FORMATS
            .iter()
            .rev()
            .filter(|c| !c.format.read_only())
            .flat_map(|c| c.suffixes.iter().map(move |suffix| (c.format, *suffix)))
            .filter(|(_, suffix)| {
                name.strip_suffix(*suffix)
                    .is_some_and(|base| base.ends_with('.'))
            })
            // Keep the first registration for shared suffixes such as .rar.
            .max_by_key(|(_, suffix)| suffix.len())
            .map(|(format, _)| format)
            .context("请使用支持创建的格式扩展名，可运行 bz formats 查看")
    }

    pub fn accepts_output_name(self, path: &Path) -> bool {
        let format = Self::for_output(path).ok();
        #[cfg(windows)]
        if self == Self::Rar4 {
            return matches!(format, Some(Self::Rar4 | Self::Rar));
        }
        format == Some(self)
    }
}

pub(crate) fn zip_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x06\x06")
}

pub(crate) enum Backend {
    Zip(Box<ZipArchive<File>>),
    Seven(Box<sevenz_rust2::Archive>, sevenz_rust2::Password),
    Container(Format, Box<super::container::ContainerKey>, Arc<TarLinks>),
    Pkg(Format, super::pkg::PayloadSlice, Arc<TarLinks>),
    #[cfg(windows)]
    Isolated(Format),
    Stream(Format, Arc<TarLinks>),
    Ext(Box<super::ext::ExtArchive>),
}

pub(super) enum ZipEntryReader<'a, R: Read + Seek> {
    Standard(zip::read::ZipFile<'a, R>),
    Decoded {
        inner: Box<dyn Read + 'a>,
        crc: crc32fast::Hasher,
        expected_crc: u32,
        done: bool,
    },
}

impl<R: Read + Seek> Read for ZipEntryReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Standard(file) => file.read(buf),
            Self::Decoded {
                inner,
                crc,
                expected_crc,
                done,
            } => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let n = inner.read(buf)?;
                if n > 0 {
                    crc.update(&buf[..n]);
                } else if !*done {
                    *done = true;
                    if crc.clone().finalize() != *expected_crc {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "Invalid checksum",
                        ));
                    }
                }
                Ok(n)
            }
        }
    }
}

pub(super) fn zip_entry<'a, R: Read + Seek + 'a>(
    zip: &'a mut ZipArchive<R>,
    index: usize,
    entry: &Entry,
    password: Option<&[u8]>,
) -> Result<ZipEntryReader<'a, R>> {
    if entry.zip_method == Some(99) {
        let file = zip.by_index_decrypt(index, password.context(Status::Password)?)?;
        ensure!(
            file.encrypted()
                && matches!(
                    file.compression(),
                    zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
                ),
            Status::Policy
        );
        return Ok(ZipEntryReader::Standard(file));
    }
    if entry.zip_method == Some(14) {
        let mut raw = zip.by_index_raw(index)?;
        ensure!(!raw.encrypted(), Status::Policy);
        let expected_crc = raw.crc32();
        let mut hdr = [0u8; 4];
        raw.read_exact(&mut hdr).context(Status::Corrupt)?;
        ensure!(
            u16::from_le_bytes([hdr[2], hdr[3]]) == 5,
            anyhow::anyhow!("invalid ZIP LZMA properties length").context(Status::Corrupt)
        );
        let mut props = [0u8; 5];
        raw.read_exact(&mut props).context(Status::Corrupt)?;
        let props_byte = props[0];
        let dict_size = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
        let need_kb = lzma_rust2::lzma_get_memory_usage_by_props(dict_size, props_byte)
            .context(Status::Corrupt)?;
        policy!(need_kb <= 128 * 1024, "ZIP LZMA memory limit exceeded");
        let mut reader =
            lzma_rust2::LzmaReader::new_with_props(raw, entry.size, props_byte, dict_size, None)
                .context(Status::Corrupt)?;
        reader.set_relaxed_end_condition(true);
        return Ok(ZipEntryReader::Decoded {
            inner: Box::new(reader),
            crc: crc32fast::Hasher::new(),
            expected_crc,
            done: false,
        });
    }
    if matches!(entry.zip_method, Some(93 | 95)) {
        let raw = zip.by_index_raw(index)?;
        ensure!(!raw.encrypted(), Status::Policy);
        let expected_crc = raw.crc32();
        let inner: Box<dyn Read + 'a> = if entry.zip_method == Some(93) {
            Box::new(stream::zstd_decoder(std::io::BufReader::new(raw))?)
        } else {
            Box::new(lzma_rust2::XzReader::new_mem_limit(raw, false, 128 * 1024))
        };
        return Ok(ZipEntryReader::Decoded {
            inner,
            crc: crc32fast::Hasher::new(),
            expected_crc,
            done: false,
        });
    }
    if let Some(id) = entry.zip_method
        && !matches!(id, 0 | 8)
    {
        return Err(anyhow::anyhow!("不支持的 ZIP 压缩方法 {id}").context(Status::Policy));
    }
    Ok(ZipEntryReader::Standard(zip.by_index(index)?))
}

impl Backend {
    pub fn open(
        file: &mut File,
        source: &Source,
        mode: &str,
        overrides: &HashMap<usize, String>,
        cancel: &AtomicBool,
        secret: Option<&[u8]>,
    ) -> Result<(Self, Index)> {
        let prefix = stream::prefix(file)?;
        let zstd = stream::zstd_signature(&prefix);
        file.rewind()?;
        if prefix.starts_with(super::container::PZE_MAGIC) {
            let key = super::container::open_pze(file, source.length, cancel, secret)?;
            let format = match key.inner_format {
                Format::Tar => Format::TarPze,
                Format::TarGz => Format::TarGzPze,
                _ => return Err(anyhow::anyhow!("不支持的加密容器子格式").context(Status::Corrupt)),
            };
            let dec = super::container::DecryptReader::new(file.try_clone()?, &key, cancel)?;
            let (inner_reader, compression): (Box<dyn Read>, stream::Compression) =
                if format == Format::TarGzPze {
                    let gz = flate2::bufread::MultiGzDecoder::new(
                        std::io::BufReader::with_capacity(128 << 10, dec),
                    );
                    (Box::new(gz), stream::Compression::Gzip)
                } else {
                    (Box::new(dec), stream::Compression::None)
                };
            let (_, mut index) = stream::scan_reader(
                source,
                inner_reader,
                compression,
                key.cipher_len,
                mode,
                overrides,
                cancel,
            )?;
            let links = Arc::new(std::mem::take(&mut index.tar_links));
            return Ok((Self::Container(format, Box::new(key), links), index));
        }
        if prefix.starts_with(b"7z\xbc\xaf\x27\x1c") {
            ensure!(
                overrides.is_empty(),
                "7Z 文件名使用 Unicode，不支持逐项编码"
            );
            let password = super::seven::password(secret)?;
            let (archive, index) = super::seven::open(file, source.length, cancel, &password)?;
            return Ok((Self::Seven(Box::new(archive), password), index));
        }
        if super::pkg::ar_signature(&prefix) {
            let slice = super::pkg::deb_data_payload(file, source.length, cancel)?;
            let reader = open_pkg_reader(file.try_clone()?, slice)?;
            let compression = pkg_compression_to_stream(slice.compression);
            let (_, mut index) = stream::scan_reader(
                source,
                reader,
                compression,
                slice.size,
                mode,
                overrides,
                cancel,
            )?;
            let links = Arc::new(std::mem::take(&mut index.tar_links));
            return Ok((Self::Pkg(Format::Deb, slice, links), index));
        }
        if super::pkg::rpm_signature(&prefix) {
            let offset = super::pkg::rpm_payload_offset(file, source.length)?;
            let mut magic = [0u8; 8];
            std::io::Seek::seek(file, std::io::SeekFrom::Start(offset))?;
            let n = file.read(&mut magic).context(Status::Corrupt)?;
            let head = &magic[..n];
            let compression = if head.starts_with(b"\x1f\x8b") {
                super::pkg::PayloadCompression::Gzip
            } else if head.starts_with(stream::XZ_MAGIC) {
                super::pkg::PayloadCompression::Xz
            } else if head.starts_with(stream::LZIP_MAGIC) {
                super::pkg::PayloadCompression::Lzip
            } else if stream::zstd_signature(head) {
                super::pkg::PayloadCompression::Zstd
            } else if stream::cpio::cpio_signature(head) {
                super::pkg::PayloadCompression::None
            } else {
                return Err(anyhow::anyhow!("不支持的 RPM 载荷压缩格式").context(Status::Policy));
            };
            let slice = super::pkg::PayloadSlice {
                compression,
                offset,
                size: source.length - offset,
            };
            let reader = open_pkg_reader(file.try_clone()?, slice)?;
            let index =
                stream::scan_cpio_reader(source, reader, slice.size, mode, overrides, cancel)?;
            return Ok((Self::Pkg(Format::Rpm, slice, Arc::default()), index));
        }
        #[cfg(windows)]
        if prefix.starts_with(stream::LZ4_MAGIC) {
            let (format, mut index) =
                stream::scan(source, stream::Compression::Lz4, mode, overrides, cancel)?;
            let links = Arc::new(std::mem::take(&mut index.tar_links));
            return Ok((Self::Stream(format, links), index));
        }
        if let Some((ext, index)) =
            super::ext::try_open_magic(file, source, &prefix, mode, overrides, cancel)?
        {
            return Ok((Self::Ext(Box::new(ext)), index));
        }
        if prefix.len() >= 4
            && prefix.starts_with(super::ext::bzip1::BZ1_MAGIC)
            && matches!(prefix[3], b'1'..=b'9')
        {
            let (format, mut index) =
                stream::scan(source, stream::Compression::Bz1, mode, overrides, cancel)?;
            let links = Arc::new(std::mem::take(&mut index.tar_links));
            return Ok((Self::Stream(format, links), index));
        }
        file.rewind()?;
        #[cfg(windows)]
        if !zstd && let Some(format) = super::isolated::detect(file, &prefix, source.length)? {
            ensure!(
                format != Format::Rar || overrides.is_empty(),
                "RAR 不支持逐项编码"
            );
            let index = super::isolated::scan(source, format, mode, overrides, cancel)?;
            return Ok((Self::Isolated(format), index));
        }
        file.rewind()?;
        if let Some((ext, index)) =
            super::ext::try_open_post_iso(file, source, &prefix, mode, overrides, cancel)?
        {
            return Ok((Self::Ext(Box::new(ext)), index));
        }
        file.rewind()?;
        if zip_signature(&prefix) {
            let mut zip = ZipArchive::new(file.try_clone()?)?;
            let index = Index::zip(&mut zip, file, mode, overrides, cancel)?;
            return Ok((Self::Zip(Box::new(zip)), index));
        }
        if prefix.starts_with(b"\x1f\x8b")
            || prefix.starts_with(stream::XZ_MAGIC)
            || prefix.starts_with(stream::LZIP_MAGIC)
            || zstd
            || prefix.starts_with(super::lzw::Z_MAGIC)
            || stream::cpio::cpio_signature(&prefix)
            || stream::uue::uue_signature(&prefix)
            || stream::tar_signature(&prefix, true)
        {
            let compression = if prefix.starts_with(b"\x1f\x8b") {
                stream::Compression::Gzip
            } else if prefix.starts_with(stream::XZ_MAGIC) {
                stream::Compression::Xz
            } else if prefix.starts_with(stream::LZIP_MAGIC) {
                stream::Compression::Lzip
            } else if zstd {
                stream::Compression::Zstd
            } else if prefix.starts_with(super::lzw::Z_MAGIC) {
                stream::Compression::Z
            } else {
                stream::Compression::None
            };
            let (format, mut index) = stream::scan(source, compression, mode, overrides, cancel)?;
            let links = Arc::new(std::mem::take(&mut index.tar_links));
            return Ok((Self::Stream(format, links), index));
        }
        // Preserve ZIPs with a preamble without ever executing that preamble.
        if let Ok(mut zip) = ZipArchive::new(file.try_clone()?) {
            let index = Index::zip(&mut zip, file, mode, overrides, cancel)?;
            return Ok((Self::Zip(Box::new(zip)), index));
        }
        file.rewind()?;
        if let Some((ext, index)) =
            super::ext::try_open_post_zip(file, source, &prefix, mode, overrides, cancel)?
        {
            return Ok((Self::Ext(Box::new(ext)), index));
        }
        if stream::lzma_alone_header_valid(&prefix, source.length) {
            let has_lzma_ext = source
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| {
                    let lower = n.to_ascii_lowercase();
                    lower.ends_with(".lzma") || lower.ends_with(".tar.lzma")
                });
            match stream::scan(source, stream::Compression::Lzma, mode, overrides, cancel) {
                Ok((format, mut index)) => {
                    let links = Arc::new(std::mem::take(&mut index.tar_links));
                    return Ok((Self::Stream(format, links), index));
                }
                Err(e) if has_lzma_ext => return Err(e),
                Err(_) => {}
            }
        }
        if prefix.starts_with(b"PK")
            || prefix.starts_with(&[0x1f])
            || prefix.starts_with(b"\xfd7z")
            || prefix.starts_with(b"LZ")
        {
            return Err(anyhow::anyhow!("归档头损坏或不完整").context(Status::Corrupt));
        }
        Err(anyhow::anyhow!("不支持的归档签名").context(Status::Policy))
    }

    pub fn format(&self) -> Format {
        match self {
            Self::Zip(_) => Format::Zip,
            Self::Seven(..) => Format::SevenZip,
            Self::Container(format, ..) | Self::Pkg(format, ..) => *format,
            #[cfg(windows)]
            Self::Isolated(format) => *format,
            Self::Stream(format, _) => *format,
            Self::Ext(ext) => ext.format(),
        }
    }

    pub fn tar_links(&self) -> Option<&Arc<TarLinks>> {
        match self {
            Self::Container(_, _, links) | Self::Pkg(_, _, links) | Self::Stream(_, links) => {
                Some(links)
            }
            _ => None,
        }
    }

    pub fn visit(
        &mut self,
        source: &Source,
        items: &[Entry],
        only: Option<usize>,
        password: Option<&[u8]>,
        check: &dyn Fn() -> Result<()>,
        mut accept: impl FnMut(usize, &mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        check()?;
        if let Some(i) = only {
            ensure!(i < items.len(), "invalid entry index");
        }
        match self {
            Self::Zip(zip) => {
                let range = only.map_or(0..items.len(), |i| i..i + 1);
                for i in range {
                    check()?;
                    accept(i, &mut zip_entry(zip, i, &items[i], password)?)?;
                }
                Ok(())
            }
            Self::Seven(archive, key) => {
                super::seven::visit(archive, key, source, only, check, accept)
            }
            Self::Container(format, key, links) => {
                let cancel = AtomicBool::new(false);
                let dec = super::container::DecryptReader::new(
                    source.handle.as_file().try_clone()?,
                    key,
                    &cancel,
                )?;
                let inner_reader: Box<dyn Read> = if *format == Format::TarGzPze {
                    let gz = flate2::bufread::MultiGzDecoder::new(
                        std::io::BufReader::with_capacity(128 << 10, dec),
                    );
                    Box::new(gz)
                } else {
                    Box::new(dec)
                };
                stream::visit_reader(inner_reader, items, links, only, check, accept)
            }
            Self::Pkg(format, slice, links) => {
                let reader = open_pkg_reader(source.handle.as_file().try_clone()?, *slice)?;
                if *format == Format::Rpm {
                    stream::visit_cpio_reader(reader, items, only, check, accept)
                } else {
                    stream::visit_reader(reader, items, links, only, check, accept)
                }
            }
            #[cfg(windows)]
            Self::Isolated(format) => {
                super::isolated::visit(source, *format, items, only, check, accept)
            }
            Self::Stream(format, links) => {
                stream::visit(source, *format, items, links, only, check, accept)
            }
            Self::Ext(ext) => ext.visit(source, items, only, check, accept),
        }
    }
}

fn pkg_compression_to_stream(c: super::pkg::PayloadCompression) -> stream::Compression {
    match c {
        super::pkg::PayloadCompression::None => stream::Compression::None,
        super::pkg::PayloadCompression::Gzip => stream::Compression::Gzip,
        super::pkg::PayloadCompression::Xz => stream::Compression::Xz,
        super::pkg::PayloadCompression::Lzip => stream::Compression::Lzip,
        super::pkg::PayloadCompression::Zstd => stream::Compression::Zstd,
    }
}

fn open_pkg_reader(mut file: File, slice: super::pkg::PayloadSlice) -> Result<Box<dyn Read>> {
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(slice.offset))?;
    let bounded = std::io::BufReader::with_capacity(128 << 10, file.take(slice.size));
    match slice.compression {
        super::pkg::PayloadCompression::None => Ok(Box::new(bounded)),
        super::pkg::PayloadCompression::Zstd => Ok(Box::new(stream::zstd_decoder(bounded)?)),
        super::pkg::PayloadCompression::Gzip => {
            Ok(Box::new(flate2::bufread::MultiGzDecoder::new(bounded)))
        }
        super::pkg::PayloadCompression::Xz => Ok(Box::new(lzma_rust2::XzReader::new_mem_limit(
            bounded,
            true,
            128 * 1024,
        ))),
        super::pkg::PayloadCompression::Lzip => {
            let mut hdr = [0u8; 6];
            let mut f = bounded.into_inner().into_inner();
            std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(slice.offset))?;
            f.read_exact(&mut hdr).context(Status::Corrupt)?;
            ensure!(
                &hdr[..4] == stream::LZIP_MAGIC && hdr[4] == 1,
                anyhow::anyhow!("invalid LZIP header").context(Status::Corrupt)
            );
            let ds = hdr[5];
            let base = 1u64 << (ds & 0x1f);
            let dict = base - (base / 16) * u64::from((ds >> 5) & 0x7);
            policy!(dict <= (128 << 20), "LZIP dictionary size limit exceeded");
            std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(slice.offset))?;
            let bounded = std::io::BufReader::with_capacity(128 << 10, f.take(slice.size));
            Ok(Box::new(lzma_rust2::LzipReader::new(bounded)))
        }
    }
}
