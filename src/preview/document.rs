use std::{
    io::{Cursor, Read},
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, ensure};

use super::{PREVIEW_BYTES, Preview, TEXT_BYTES, checkpoint};

#[derive(Clone, Copy)]
pub(super) enum Format {
    Markdown,
    Docx,
    Doc,
    Pdf,
}

impl Format {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(
            match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
                "md" | "markdown" => Self::Markdown,
                "docx" | "docm" => Self::Docx,
                "doc" => Self::Doc,
                "pdf" => Self::Pdf,
                _ => return None,
            },
        )
    }

    pub(super) fn error_message(self) -> &'static str {
        match self {
            Self::Markdown => "无法读取 Markdown 文本",
            Self::Docx | Self::Doc => "无法读取 Word 正文",
            Self::Pdf => "无法读取或渲染 PDF",
        }
    }

    pub(super) fn render(self, bytes: Vec<u8>, page: u32, cancel: &AtomicBool) -> Result<Preview> {
        let text = match self {
            Self::Markdown => {
                let text = decode_text(&bytes)?.into_owned();
                ensure!(
                    text.chars()
                        .all(|c| !c.is_control() || matches!(c, '\r' | '\n' | '\t')),
                    "Markdown 含有非文本字节"
                );
                text
            }
            Self::Docx => docx_body(bytes, cancel)?,
            Self::Doc => doc_body(bytes, cancel)?,
            Self::Pdf => return render_pdf(&bytes, page, cancel),
        };
        ensure!(text.len() <= TEXT_BYTES, "正文超过 512 KiB 的预览限制");
        Ok(Preview::Text(text))
    }
}

fn decode_text(bytes: &[u8]) -> Result<std::borrow::Cow<'_, str>> {
    let (encoding, offset) =
        encoding_rs::Encoding::for_bom(bytes).unwrap_or((encoding_rs::UTF_8, 0));
    encoding
        .decode_without_bom_handling_and_without_replacement(&bytes[offset..])
        .context("文本编码无效，支持 UTF-8 或带 BOM 的 UTF-16")
}

fn read_part(mut part: impl Read, cancel: &AtomicBool) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 32 << 10];
    loop {
        checkpoint(cancel)?;
        let count = part.read(&mut buffer)?;
        if count == 0 {
            return Ok(bytes);
        }
        ensure!(
            bytes.len() + count <= PREVIEW_BYTES as usize,
            "文档内部数据超过 8 MiB"
        );
        bytes.extend_from_slice(&buffer[..count]);
    }
}

fn docx_body(bytes: Vec<u8>, cancel: &AtomicBool) -> Result<String> {
    const NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    const STRICT: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";
    // Check the inner directory before allocating its index.
    super::preflight(&bytes, super::MAX_NESTED_ITEMS)?;
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let bytes = read_part(
        zip.by_name("word/document.xml")
            .context("缺少 Word 正文部件")?,
        cancel,
    )?;
    let xml = decode_text(&bytes)?;
    let doc = roxmltree::Document::parse_with_options(
        &xml,
        roxmltree::ParsingOptions {
            nodes_limit: 250_000,
            ..Default::default()
        },
    )?;
    let root = doc.root_element();
    let ns = root
        .tag_name()
        .namespace()
        .filter(|ns| matches!(*ns, NS | STRICT))
        .context("未知的 Word 正文命名空间")?;
    ensure!(root.has_tag_name((ns, "document")), "Word 正文结构无效");
    let body = root
        .children()
        .find(|node| node.has_tag_name((ns, "body")))
        .context("缺少 Word 正文")?;
    let mut text = String::new();
    for paragraph in body
        .descendants()
        .filter(|node| node.has_tag_name((ns, "p")))
    {
        checkpoint(cancel)?;
        let hidden = |node: roxmltree::Node<'_, '_>| {
            node.has_tag_name((ns, "del")) || node.has_tag_name((ns, "moveFrom"))
        };
        if paragraph.ancestors().any(hidden) {
            continue;
        }
        for node in paragraph
            .descendants()
            .filter(|node| node.is_element() && *node != paragraph)
        {
            let owner = node
                .ancestors()
                .skip(1)
                .find(|ancestor| hidden(*ancestor) || ancestor.has_tag_name((ns, "p")));
            if owner != Some(paragraph) {
                continue;
            }
            if node.has_tag_name((ns, "t")) {
                text.push_str(node.text().unwrap_or_default());
            } else if node.has_tag_name((ns, "tab")) {
                text.push('\t');
            } else if node.has_tag_name((ns, "br")) || node.has_tag_name((ns, "cr")) {
                text.push('\n');
            }
            ensure!(text.len() <= TEXT_BYTES, "正文超过 512 KiB 的预览限制");
        }
        text.push('\n');
        ensure!(text.len() <= TEXT_BYTES, "正文超过 512 KiB 的预览限制");
    }
    Ok(text)
}

fn part(bytes: &[u8], offset: usize, length: usize) -> Result<&[u8]> {
    bytes
        .get(offset..offset.saturating_add(length))
        .context("Word 二进制文档的正文位置无效")
}

fn word(bytes: &[u8], offset: usize) -> Result<usize> {
    Ok(u16::from_le_bytes(part(bytes, offset, 2)?.try_into()?) as usize)
}

fn dword(bytes: &[u8], offset: usize) -> Result<usize> {
    Ok(u32::from_le_bytes(part(bytes, offset, 4)?.try_into()?) as usize)
}

fn doc_body(bytes: Vec<u8>, cancel: &AtomicBool) -> Result<String> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes))?;
    let document = read_part(file.open_stream("/WordDocument")?, cancel)?;
    // MS-DOC FibBase, FibRgLw97 and FibRgFcLcb97.
    ensure!(
        word(&document, 0)? == 0xa5ec && word(&document, 2)? >= 0xc1,
        "仅支持 Word 97 及更新版本的 .doc"
    );
    let flags = word(&document, 10)?;
    ensure!(flags & 0x8100 == 0, "此 Word 文档受到加密保护");
    let table = read_part(
        file.open_stream(if flags & 0x0200 == 0 {
            "/0Table"
        } else {
            "/1Table"
        })?,
        cancel,
    )?;
    let longs = 34 + 2 * word(&document, 32)?;
    ensure!(word(&document, longs)? >= 4, "Word 正文计数缺失");
    let end = dword(&document, longs + 2 + 12)?;
    ensure!(end <= TEXT_BYTES, "正文超过 512 KiB 的预览限制");
    if end == 0 {
        return Ok(String::new());
    }
    let offsets = longs + 2 + 4 * word(&document, longs)?;
    ensure!(word(&document, offsets)? > 33, "Word 正文索引缺失");
    let clx = offsets + 2 + 33 * 8;
    let mut pieces = part(&table, dword(&document, clx)?, dword(&document, clx + 4)?)?;
    while pieces.first() == Some(&1) {
        checkpoint(cancel)?;
        pieces = pieces
            .get(3 + word(pieces, 1)?..)
            .context("Word 格式记录损坏")?;
    }
    ensure!(pieces.first() == Some(&2), "Word 正文分片表缺失");
    let pieces = part(pieces, 5, dword(pieces, 1)?)?;
    ensure!(
        pieces.len() >= 16 && (pieces.len() - 4) % 12 == 0 && dword(pieces, 0)? == 0,
        "Word 正文分片表损坏"
    );
    let count = (pieces.len() - 4) / 12;
    let mut units = Vec::new();
    for i in 0..count {
        checkpoint(cancel)?;
        let start = dword(pieces, i * 4)?;
        if start >= end {
            break;
        }
        let len = dword(pieces, (i + 1) * 4)?
            .min(end)
            .checked_sub(start)
            .filter(|len| *len > 0)
            .context("Word 正文分片顺序无效")?;
        let packed = dword(pieces, 4 * (count + 1) + 8 * i + 2)?;
        let offset = packed & 0x3fff_ffff;
        if packed & 0x4000_0000 == 0 {
            units.extend(
                part(&document, offset, len * 2)?
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]])),
            );
        } else {
            let (expanded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(part(
                &document,
                offset / 2,
                len,
            )?);
            units.extend(expanded.encode_utf16());
        }
    }
    ensure!(units.len() == end, "Word 正文不完整");
    let decoded = String::from_utf16(&units).context("Word 正文字符损坏")?;
    Ok(decoded
        .chars()
        .filter_map(|c| match c {
            '\r' | '\u{b}' | '\u{c}' => Some('\n'),
            '\u{7}' | '\t' => Some('\t'),
            c if !c.is_control() => Some(c),
            _ => None,
        })
        .collect())
}

#[cfg(windows)]
fn render_pdf(bytes: &[u8], index: u32, cancel: &AtomicBool) -> Result<Preview> {
    use windows::{
        Data::Pdf::{PdfDocument, PdfPageRenderOptions},
        Graphics::Imaging::BitmapEncoder,
        Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream},
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let _apartment = Apartment;
    let input = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&input)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    input.Seek(0)?;
    let doc = PdfDocument::LoadFromStreamAsync(&input)?.join()?;
    checkpoint(cancel)?;
    let count = doc.PageCount()?;
    ensure!(index < count, "PDF 页码超出范围");
    let page = doc.GetPage(index)?;
    let size = page.Size()?;
    ensure!(
        size.Width.is_finite() && size.Width > 0. && size.Height.is_finite() && size.Height > 0.,
        "PDF 页面尺寸无效"
    );
    let scale = 1800. / size.Width.max(size.Height);
    let options = PdfPageRenderOptions::new()?;
    options.SetDestinationWidth((size.Width * scale).round().max(1.) as u32)?;
    options.SetDestinationHeight((size.Height * scale).round().max(1.) as u32)?;
    options.SetBitmapEncoderId(BitmapEncoder::PngEncoderId()?)?;
    let output = InMemoryRandomAccessStream::new()?;
    page.RenderWithOptionsToStreamAsync(&output, &options)?
        .join()?;
    checkpoint(cancel)?;
    let len = u32::try_from(output.Size()?)?;
    ensure!(len > 0 && len <= 16 << 20, "PDF 渲染结果大小无效");
    output.Seek(0)?;
    let reader = DataReader::CreateDataReader(&output)?;
    ensure!(reader.LoadAsync(len)?.join()? == len, "PDF 渲染结果不完整");
    let mut data = vec![0; len as usize];
    reader.ReadBytes(&mut data)?;
    let pixels = image::load_from_memory_with_format(&data, image::ImageFormat::Png)?.into_rgba8();
    Ok(Preview::PdfPage {
        pixels,
        page: index,
        count,
    })
}

#[cfg(not(windows))]
fn render_pdf(_: &[u8], _: u32, _: &AtomicBool) -> Result<Preview> {
    Ok(Preview::Notice("当前系统不支持 PDF 页面预览".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn docx_preserves_paragraphs_and_skips_deleted_text() -> Result<()> {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
        <w:p><w:r><w:t>正文 &amp; first</w:t><w:tab/><w:t>tab</w:t></w:r>
        <w:del><w:r><w:t>obsolete</w:t></w:r></w:del></w:p>
        <w:tbl><w:tr><w:tc><w:p><w:r><w:t>table body</w:t><w:br/><w:t>next line</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        </w:body></w:document>"#;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(xml.as_bytes())?;
        let cancel = AtomicBool::new(false);
        assert_eq!(
            docx_body(zip.finish()?.into_inner(), &cancel)?,
            "正文 & first\ttab\ntable body\nnext line\n"
        );
        Ok(())
    }

    #[test]
    fn binary_word_reads_unicode_and_compressed_pieces_from_main_story() -> Result<()> {
        let mut document = vec![0u8; 1024];
        let mut set16 =
            |offset, value: u16| document[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        set16(0, 0xa5ec);
        set16(2, 0x00c1);
        set16(32, 14);
        set16(62, 22);
        set16(152, 93);
        let mut set32 =
            |offset, value: u32| document[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        set32(76, 5);
        set32(0x1a2, 0);
        set32(0x1a6, 33);
        document[512..516].copy_from_slice(&[0x2d, 0x4e, 0x87, 0x65]);
        document[600..604].copy_from_slice(b"OK\rX");

        let mut table = vec![2];
        table.extend(28u32.to_le_bytes());
        for character in [0u32, 2, 6] {
            table.extend(character.to_le_bytes());
        }
        for offset in [512u32, 0x40000000 | (600 * 2)] {
            table.extend([0; 2]);
            table.extend(offset.to_le_bytes());
            table.extend([0; 2]);
        }
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new()))?;
        file.create_stream("/WordDocument")?.write_all(&document)?;
        file.create_stream("/0Table")?.write_all(&table)?;
        file.flush()?;
        assert_eq!(
            doc_body(file.into_inner().into_inner(), &AtomicBool::new(false))?,
            "中文OK\n"
        );
        Ok(())
    }

    #[test]
    fn markdown_accepts_utf16_bom_and_rejects_non_text() -> Result<()> {
        let mut bytes = vec![0xff, 0xfe];
        for unit in "# 标题\r\n**正文**".encode_utf16() {
            bytes.extend(unit.to_le_bytes());
        }
        let cancel = AtomicBool::new(false);
        assert!(
            matches!(Format::Markdown.render(bytes, 0, &cancel)?, Preview::Text(text) if text == "# 标题\r\n**正文**")
        );
        assert!(
            Format::Markdown
                .render(b"broken\0markdown".to_vec(), 0, &cancel)
                .is_err()
        );
        Ok(())
    }
}
