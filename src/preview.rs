//! In-memory previews. Nested archives are never extracted or handed to another process.
use crate::{
    Archive, Entry, Status, checkpoint,
    index::{Index, MAX_ITEMS, MAX_TOTAL},
};
use anyhow::{Context, Result, ensure};
use image::{ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    sync::atomic::AtomicBool,
};
use zip::ZipArchive;
mod document;

#[derive(Default)]
struct ImagePreviewTimings {
    extract: Option<std::time::Duration>,
    decode: std::time::Duration,
    scale: std::time::Duration,
}

pub const PREVIEW_BYTES: u64 = 8 << 20;
pub const TEXT_BYTES: usize = 512 << 10;
pub const BINARY_PREVIEW_BYTES: usize = PREVIEW_BYTES as usize;
pub const MAX_NESTED_ITEMS: usize = 4096;
pub const MAX_NESTING: usize = 2;
pub const THUMBNAIL_MAX_SIDE: u32 = 160;
/// Display resolution only. The original dimensions are retained.
pub const IMAGE_PREVIEW_MAX_SIDE: u32 = 4096;

pub fn is_previewable_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".bmp", ".gif"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

pub enum Preview {
    Notice(String),
    PdfPage {
        pixels: RgbaImage,
        page: u32,
        count: u32,
    },
    Text(String),
    Binary {
        bytes: Vec<u8>,
        total_bytes: usize,
    },
    Picture {
        pixels: RgbaImage,
        original: [u32; 2],
    },
    Directory(Directory),
}

pub struct Directory {
    pub child_name: Option<String>,
    pub entries: Vec<Entry>,
    pub depth: usize,
    pub remaining_bytes: u64,
}

use crate::format::zip_signature;

/// Read exactly the declared output, including a final read to force CRC validation.
pub(crate) fn read_entry(
    input: impl Read,
    size: u64,
    cancel: &AtomicBool,
    nested_only: bool,
) -> Result<Vec<u8>> {
    read_entry_bounded(input, size, cancel, nested_only, PREVIEW_BYTES)
}

fn read_entry_bounded(
    mut input: impl Read,
    size: u64,
    cancel: &AtomicBool,
    nested_only: bool,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    policy!(
        size <= max_bytes && (!nested_only || size <= PREVIEW_BYTES),
        "文件超出预览大小限制"
    );
    checkpoint(cancel)?;
    let mut data = Vec::new();
    data.try_reserve_exact(usize::try_from(size).context(MEMORY_ERROR)?)
        .context(MEMORY_ERROR)?;
    let mut buf = [0u8; 32 << 10];
    loop {
        checkpoint(cancel)?;
        let limit = if nested_only && data.len() < 4 {
            4 - data.len()
        } else {
            buf.len()
        };
        let n = input.read(&mut buf[..limit]).context(Status::Corrupt)?;
        if n == 0 {
            break;
        }
        ensure!(
            data.len() + n <= size as usize,
            anyhow::anyhow!("preview size exceeded").context(Status::Corrupt)
        );
        data.extend_from_slice(&buf[..n]);
        if nested_only && data.len() >= 4 {
            policy!(zip_signature(&data), "嵌套目录只能继续浏览 ZIP");
        }
    }
    ensure!(
        data.len() == size as usize,
        anyhow::anyhow!("length mismatch").context(Status::Corrupt)
    );
    Ok(data)
}

const MEMORY_ERROR: &str = "内存不足，无法加载预览，请关闭其他程序后重试";
const DECODE_ERROR: &str = "图片解码失败，数据损坏或格式不受支持";

fn image_error(e: image::ImageError) -> anyhow::Error {
    match &e {
        image::ImageError::Limits(limit)
            if matches!(
                limit.kind(),
                image::error::LimitErrorKind::InsufficientMemory
            ) =>
        {
            anyhow::Error::new(e).context(MEMORY_ERROR)
        }
        _ => anyhow::Error::new(e)
            .context(Status::Corrupt)
            .context(DECODE_ERROR),
    }
}

fn image_limits() -> image::Limits {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut info = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: info is writable and dwLength matches the structure.
        if unsafe { GlobalMemoryStatusEx(&mut info) } != 0 {
            let mut limits = image::Limits::no_limits();
            limits.max_alloc = Some(info.ullAvailPageFile.min(info.ullAvailVirtual));
            return limits;
        }
    }
    image::Limits::no_limits()
}

fn decode_image(
    bytes: Vec<u8>,
    format: ImageFormat,
    cancel: &AtomicBool,
) -> Result<(image::DynamicImage, [u32; 2])> {
    use image::{ColorType, DynamicImage, ImageBuffer};
    checkpoint(cancel)?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image_limits();
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    ensure!(width > 0 && height > 0, DECODE_ERROR);
    let size = decoder.total_bytes();
    limits.reserve(size).map_err(image_error)?;
    decoder.set_limits(limits).map_err(image_error)?;
    checkpoint(cancel)?;
    // DynamicImage::from_decoder uses an infallible allocation for the full frame.
    macro_rules! decode {
        ($sample:ty, $variant:ident) => {{
            let count = usize::try_from(size).context(MEMORY_ERROR)? / size_of::<$sample>();
            let mut samples = Vec::<$sample>::new();
            samples.try_reserve_exact(count).context(MEMORY_ERROR)?;
            samples.resize(count, 0);
            decoder
                .read_image(bytemuck::cast_slice_mut(&mut samples))
                .map_err(image_error)?;
            DynamicImage::$variant(
                ImageBuffer::from_raw(width, height, samples).context(DECODE_ERROR)?,
            )
        }};
    }
    let image = match decoder.color_type() {
        ColorType::L8 => decode!(u8, ImageLuma8),
        ColorType::La8 => decode!(u8, ImageLumaA8),
        ColorType::Rgb8 => decode!(u8, ImageRgb8),
        ColorType::Rgba8 => decode!(u8, ImageRgba8),
        ColorType::L16 => decode!(u16, ImageLuma16),
        ColorType::La16 => decode!(u16, ImageLumaA16),
        ColorType::Rgb16 => decode!(u16, ImageRgb16),
        ColorType::Rgba16 => decode!(u16, ImageRgba16),
        _ => anyhow::bail!(DECODE_ERROR),
    };
    checkpoint(cancel)?;
    Ok((image, [width, height]))
}

fn preview_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    let format = image::guess_format(bytes).ok()?;
    match format {
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif => Some(format),
        // The two-byte BMP signature alone also matches ordinary UTF-8 text.
        ImageFormat::Bmp if bytes.get(6..10) == Some(&[0; 4]) => Some(format),
        _ => None,
    }
}

fn render(
    bytes: Vec<u8>,
    cancel: &AtomicBool,
    timings: &mut ImagePreviewTimings,
) -> Result<Preview> {
    checkpoint(cancel)?;
    if let Some(format) = preview_image_format(&bytes) {
        let start = std::time::Instant::now();
        let (image, original) = decode_image(bytes, format, cancel)?;
        timings.decode = start.elapsed();
        let start = std::time::Instant::now();
        let pixels = if original[0].max(original[1]) > IMAGE_PREVIEW_MAX_SIDE {
            image
                .thumbnail(IMAGE_PREVIEW_MAX_SIDE, IMAGE_PREVIEW_MAX_SIDE)
                .into_rgba8()
        } else {
            image.into_rgba8()
        };
        timings.scale = start.elapsed();
        checkpoint(cancel)?;
        return Ok(Preview::Picture { pixels, original });
    }
    let bytes = match String::from_utf8(bytes) {
        Ok(text)
            if !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t')) =>
        {
            policy!(text.len() <= TEXT_BYTES, "UTF-8 文本预览最多 512 KiB");
            return Ok(Preview::Text(text));
        }
        Ok(text) => text.into_bytes(),
        Err(error) => error.into_bytes(),
    };
    let total_bytes = bytes.len();
    Ok(Preview::Binary { bytes, total_bytes })
}

// Bound the entry count before the ZIP backend allocates the directory.
// Nested previews accept a single, standard EOCD, not multi-disk or ZIP64 metadata.
fn preflight(bytes: &[u8], left: usize) -> Result<()> {
    let start = bytes.len().saturating_sub(22 + u16::MAX as usize);
    let pos = bytes[start..]
        .windows(22)
        .rposition(|w| w.starts_with(b"PK\x05\x06"))
        .context("缺少 ZIP 目录尾记录")
        .context(Status::Corrupt)?;
    let end = &bytes[start + pos..];
    let word = |i: usize| u16::from_le_bytes([end[i], end[i + 1]]) as usize;
    ensure!(
        end.len() == 22 + word(20),
        anyhow::anyhow!("invalid nested ZIP footer").context(Status::Corrupt)
    );
    policy!(
        word(4) == 0 && word(6) == 0 && word(8) == word(10),
        "嵌套目录不支持分卷"
    );
    policy!(word(10) <= left, "嵌套条目超出剩余额度");
    policy!(
        !(start + pos >= 20 && bytes[start + pos - 20..].starts_with(b"PK\x06\x07")),
        "嵌套目录暂不支持 ZIP64"
    );
    Ok(())
}

struct Budget {
    bytes: u64,
    items: usize,
    declared: u64,
}

impl Budget {
    fn list(
        &mut self,
        bytes: &[u8],
        path: &[usize],
        depth: usize,
        cancel: &AtomicBool,
    ) -> Result<Directory> {
        checkpoint(cancel)?;
        policy!(zip_signature(bytes), "嵌套目录只能继续浏览 ZIP");
        policy!(bytes.len() as u64 <= self.bytes, "嵌套预览累计超过 8 MiB");
        self.bytes -= bytes.len() as u64;
        preflight(bytes, self.items)?;
        let mut zip = ZipArchive::new(Cursor::new(bytes))?;
        policy!(zip.len() <= self.items, "嵌套条目超出剩余额度");
        self.items -= zip.len();
        let index = Index::zip(
            &mut zip,
            &mut Cursor::new(bytes),
            "auto",
            &HashMap::new(),
            cancel,
        )?;
        policy!(index.total <= self.declared, "嵌套声明大小超出剩余额度");
        self.declared -= index.total;
        let Some((&i, tail)) = path.split_first() else {
            return Ok(Directory {
                child_name: None,
                entries: index.items,
                depth,
                remaining_bytes: self.bytes,
            });
        };
        policy!(depth < MAX_NESTING, "嵌套预览最多两层");
        let entry = index.items.get(i).context("invalid nested index")?;
        policy!(
            !entry.dir && entry.size <= self.bytes,
            "嵌套预览累计超过 8 MiB 或选择了目录"
        );
        let child = read_entry(zip.by_index(i)?, entry.size, cancel, true)?;
        let mut child_dir = self.list(&child, tail, depth + 1, cancel)?;
        child_dir.child_name = Some(entry.name.clone());
        Ok(child_dir)
    }
}

impl Archive {
    pub fn inspect_for_viewer(
        &mut self,
        path: &[usize],
        page: u32,
        cancel: &AtomicBool,
        password: Option<&[u8]>,
    ) -> Result<Preview> {
        if let [index] = path
            && let Some(entry) = self.items.get(*index)
            && let Some(format) = document::Format::from_name(&entry.name)
        {
            let bytes = self.preview_with_password(*index, cancel, password, false)?;
            let preview = format
                .render(bytes, page, cancel)
                .context(format.error_message())?;
            checkpoint(cancel)?;
            self.source.check()?;
            return Ok(preview);
        }
        match self.inspect_with_password(path, cancel, password)? {
            Preview::Binary { .. } => Ok(Preview::Notice("暂不支持此文件格式的预览".into())),
            preview => Ok(preview),
        }
    }
    /// Recheck the backing file before presenting cached image content.
    pub fn validate_preview_source(&self) -> Result<()> {
        self.source.check()
    }

    pub fn preview(&mut self, i: usize) -> Result<Vec<u8>> {
        self.preview_cancellable(i, &AtomicBool::new(false))
    }

    pub fn preview_cancellable(&mut self, i: usize, cancel: &AtomicBool) -> Result<Vec<u8>> {
        self.preview_with_password(i, cancel, None, false)
    }
    fn preview_with_password(
        &mut self,
        i: usize,
        cancel: &AtomicBool,
        password: Option<&[u8]>,
        allow_large_picture: bool,
    ) -> Result<Vec<u8>> {
        checkpoint(cancel)?;
        self.source.check()?;
        let e = self.items.get(i).context("invalid index")?;
        let max_bytes = if allow_large_picture && is_previewable_image_name(&e.name) {
            e.size
        } else {
            PREVIEW_BYTES
        };
        policy!(
            !e.dir && !self.is_link(i) && e.size <= max_bytes,
            "请选择不超过预览大小限制的文件（普通文件 8 MiB）"
        );
        let mut bytes = None;
        self.backend.visit(
            &self.source,
            &self.items,
            Some(i),
            password,
            &|| checkpoint(cancel),
            |_, reader| {
                let data = read_entry_bounded(reader, e.size, cancel, false, max_bytes)?;
                ensure!(
                    e.zip_method.is_some() || crc32fast::hash(&data) == e.crc,
                    anyhow::anyhow!("preview CRC changed").context(Status::Corrupt)
                );
                bytes = Some(data);
                Ok(())
            },
        )?;
        let bytes = bytes.context("missing preview entry")?;
        self.source.check()?;
        Ok(bytes)
    }

    /// Decode and scale an unencrypted supported image entry into an RGBA thumbnail.
    pub fn thumbnail(
        &mut self,
        index: usize,
        max_side: u32,
        cancel: &AtomicBool,
    ) -> Result<(RgbaImage, [u32; 2])> {
        let bytes = self.preview_with_password(index, cancel, None, true)?;
        checkpoint(cancel)?;
        let format = preview_image_format(&bytes)
            .context("仅支持 PNG、JPEG、WebP、BMP 和 GIF 缩略图")
            .context(Status::Policy)?;
        let (image, original) = decode_image(bytes, format, cancel)?;
        let side = max_side.clamp(16, IMAGE_PREVIEW_MAX_SIDE);
        let pixels = image.thumbnail(side, side).into_rgba8();
        checkpoint(cancel)?;
        self.source.check()?;
        Ok((pixels, original))
    }

    /// The first index addresses the outer archive. A second index may only open a ZIP directory.
    pub fn inspect(&mut self, path: &[usize], cancel: &AtomicBool) -> Result<Preview> {
        self.inspect_with_password(path, cancel, None)
    }
    pub fn inspect_with_password(
        &mut self,
        path: &[usize],
        cancel: &AtomicBool,
        password: Option<&[u8]>,
    ) -> Result<Preview> {
        let (&i, tail) = path.split_first().context("missing entry index")?;
        policy!(path.len() <= MAX_NESTING, "嵌套预览最多两层");
        let trace = std::env::var_os("PINEZIP_PREVIEW_TIMINGS").is_some();
        let start = trace.then(std::time::Instant::now);
        let picture = tail.is_empty()
            && self
                .items
                .get(i)
                .is_some_and(|e| is_previewable_image_name(&e.name));
        let bytes = self
            .preview_with_password(i, cancel, password, tail.is_empty())
            .map_err(|error| {
                if picture {
                    error.context("图片读取失败")
                } else {
                    error
                }
            })?;
        if picture {
            ensure!(preview_image_format(&bytes).is_some(), DECODE_ERROR);
        }
        let mut timings = ImagePreviewTimings {
            extract: start.map(|start| start.elapsed()),
            ..Default::default()
        };
        let result = if zip_signature(&bytes) || !tail.is_empty() {
            let mut budget = Budget {
                bytes: PREVIEW_BYTES,
                items: MAX_NESTED_ITEMS.min(MAX_ITEMS - self.items.len()),
                declared: MAX_TOTAL - self.total,
            };
            Preview::Directory(budget.list(&bytes, tail, 1, cancel)?)
        } else {
            render(bytes, cancel, &mut timings)?
        };
        checkpoint(cancel)?;
        self.source.check()?;
        if let Some(extract) = timings.extract
            && let Preview::Picture { pixels, original } = &result
        {
            eprintln!(
                "PINEZIP_PREVIEW extract_ms={:.3} decode_ms={:.3} scale_ms={:.3} original={}x{} display={}x{}",
                extract.as_secs_f64() * 1000.,
                timings.decode.as_secs_f64() * 1000.,
                timings.scale.as_secs_f64() * 1000.,
                original[0],
                original[1],
                pixels.width(),
                pixels.height(),
            );
        }
        Ok(result)
    }
}

pub fn is_previewable_document_name(name: &str) -> bool {
    document::Format::from_name(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_render_retains_original_dimensions() -> Result<()> {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::new(5000, 20));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png)?;
        let Preview::Picture { pixels, original } = render(
            bytes.into_inner(),
            &AtomicBool::new(false),
            &mut Default::default(),
        )?
        else {
            panic!("expected picture")
        };
        assert_eq!(original, [5000, 20]);
        assert_eq!(pixels.width(), IMAGE_PREVIEW_MAX_SIDE);
        assert!(pixels.height() <= IMAGE_PREVIEW_MAX_SIDE);
        Ok(())
    }

    #[test]
    fn image_preview_does_not_raise_nested_or_raw_budget() -> Result<()> {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::new(2000, 1500));
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Bmp)?;
        let encoded = encoded.into_inner();
        let size = encoded.len() as u64;
        assert!(size > PREVIEW_BYTES);
        let flag = AtomicBool::new(false);
        assert!(read_entry(Cursor::new(&encoded), size, &flag, false).is_err());
        assert!(read_entry_bounded(Cursor::new(&encoded), size, &flag, true, size).is_err());
        let data = read_entry_bounded(Cursor::new(encoded), size, &flag, false, size)?;
        assert!(matches!(
            render(data, &flag, &mut Default::default())?,
            Preview::Picture {
                original: [2000, 1500],
                ..
            }
        ));
        assert!(read_entry_bounded(Cursor::new([]), u64::MAX, &flag, false, u64::MAX).is_err());
        Ok(())
    }
}
