# Pressa

**A native Windows archive manager built in Rust.**

*Make room for what matters.*

Open faster. Pack smarter. Stay in control.

Pressa brings a little more clarity to everyday archive work: browse without extracting first, pack what you need, unpack only what you want. Native performance and a thoughtfully designed interface make the experience feel effortless, while integrity and safety remain part of every operation.

> **Status:** v0.1.0 source release · Windows x64 · English / 简体中文  
> This repository contains the first public source release. A prebuilt installer is not included.

## Why Pressa?

- **Rust at the core.** The archive engine and desktop application are written primarily in Rust, with native Windows rendering and selected system codecs and libraries.
- **Fast archive opening.** Browse the contents of archives without extracting them first. Optimized indexing and directory reading reduce unnecessary I/O.
- **High-throughput ZIP compression and extraction.** Multi-threaded ZIP processing, bounded buffering, and storage-aware I/O aim for high throughput while preserving safe completion and integrity checks.
- **A native, responsive desktop.** A clean light/dark interface, DPI-aware resizing, independent image viewing, document previews, and a configurable workspace.
- **Broad archive support.** 56 registered archive, compression, package and image format capabilities on Windows; 34 can be created and 22 are read-only.
- **Privacy and safety by design.** Local archive processing, optional recent-history recording, path validation, integrity checks, staged extraction, and isolated Windows reader processes for selected formats.

## Performance

Early development benchmarks compared working Pressa/PineZip builds with **Bandizip 7.44**. Pressa led in the following historical, workload-specific scenarios (these are not final-release benchmarks):

| Operation | Pressa development build | Bandizip 7.44 | Measured advantage |
| --- | ---: | ---: | ---: |
| Open a 128 MiB ZIP with 1,024 files | 116.25 ms | 224.55 ms | 48.2% less time |
| ZIP compression, 8 threads | 675.0 MiB/s | 534.2 MiB/s | 26.4% higher throughput |
| ZIP extraction, 8 requested threads | 2,296.8 MiB/s | 1,688.2 MiB/s | 36.1% higher throughput |

*Methodology:* archive opening used the same 128 MiB STORE ZIP with 1,024 root entries, reporting the median of six runs. The Smooth UI was a Debug build; application executables were on different drives, and system caches were not cleared. Smooth opening was observed by UI Automation file-list contents; Bandizip used archive title, window responsiveness and native list count. ZIP throughput used historical Release build f3fa08d against Bandizip 7.44 on the same NVMe SSD and synthetic workload, three runs per configuration; extracted contents matched by SHA-256. Bandizip extraction thread control was not fully verified. These are historical, workload-specific measurements, not a universal speed claim or an independent benchmark of the final release. Storage, file type, compression level, system load and software version affect the outcome. Final release measurements remain to be validated.

## Supported formats

The current Windows capability registry contains **56 format entries**, with the RAR4 and RAR5 variants counted separately (the current registry calls the latter RAR). Aliases such as .tgz and .tar.gz are not counted as separate formats.

| Create, open and extract — 34 entries | Open and extract only — 22 entries |
| --- | --- |
| ZIP, ZIPX, 7Z, SFX EXE, RAR5, RAR4 | ALZ, EGG, ZPAQ, ACE, ARJ, BH, PEA, PMA |
| TAR, TAR.GZ, TAR.XZ, TAR.LZ, TAR.ZST, TAR.Z, TAR.BZ2, TAR.LZ4 | IMG, UDF, ISZ, DAA, WIM, DMG, VHD, HFS |
| GZ, XZ, LZ, ZSTD, Z, BZ2, LZ4, UUE | MSI, NSIS |
| CAB, ISO (ISO 9660/Joliet), LHA/LZH, DEB, RPM | BZ (bzip1), TAR.BZ, LZMA, TAR.LZMA |
| CPIO, CPIO.GZ, CPIO.XZ, CPIO.LZ, CPIO.ZST | |
| TAR.PZE, TAR.GZ.PZE | |

**Compatibility matters:** Pressa detects valid file signatures, not merely filename extensions. At release-candidate validation, one valid synthetic sample of each registered format passed the homepage open route and archive test; creation and extraction passed for the 34 writable formats, and extraction CRC/size checks passed for the 22 read-only variants. This does not establish compatibility with every third-party archive, codec, encryption scheme or disk filesystem.

RAR4/5 creation currently uses the Store method; ISO creation uses ISO 9660/Joliet; LHA/LZH creation uses supported methods. Certain compressed or encrypted RAR, proprietary codecs, segmented disk images, and filesystem/installer variants are restricted. ISO validation checks structure/readability rather than establishing a cryptographic integrity guarantee for an original disk image. SFX is inspected as archive data, not executed.

## Features

- **Browse and preview:** open an archive, navigate folders, search, sort, view metadata and preview supported images, text and PDFs before extracting.
- **Create and extract:** configurable compression options, multi-threaded ZIP processing, selective extraction, drag-and-drop, and file/folder drag-out when supported.
- **Archive tools:** archive testing, ZIP editing and repair, split/join operations, and archive checksums.
- **Encryption:** WinZip AES-256 ZIP, AES-encrypted 7Z, and Pressa's authenticated PZE container for its supported TAR formats. Compatibility differs by format.
- **Windows integration:** file associations, classic context-menu integration and a Windows 11 modern context menu component. Installation and upgrade acceptance remain part of the release checklist.
- **Personalize:** light/dark themes, custom accents, adjustable columns and panels, recent-history privacy controls, and Chinese/English UI.

## Getting started

This is a source-only release. No prebuilt installer is provided. Build locally using the instructions below.

For development, use Windows x64, the Rust MSVC toolchain supporting Edition 2024, and Visual Studio Build Tools with the C++ workload and Windows SDK. Build from the repository root:

```powershell
cargo build --locked --release --bins
.\target\release\pinezip.exe
```

Keep the companion reader and SFX stub next to the main executable. The optional native Explorer integration can be built using `modern\build.cmd`; packaging sources are provided under `packaging/`. Selected Windows decoding paths require a compatible system archive library and the isolated reader; unsupported systems fail safely. Internal binary names are retained for compatibility.

### Command line

```powershell
.\target\release\bz.exe formats
.\target\release\bz.exe a example.zip .\sample
.\target\release\bz.exe l example.zip
.\target\release\bz.exe t example.zip
.\target\release\bz.exe x example.zip .\output
```

## Quick tutorial

### 1. Open an archive

1. Launch Pressa and select **Choose archive**, or drag a real archive file into the home window.
2. Review its file list, file sizes and format. This opens the directory without extracting the entire archive.
3. Click the Pressa logo to enter the advanced workspace for folder navigation, search, column sorting, tabs and detailed preview.

### 2. Create a compressed archive

- For an ordinary ZIP, select **Compress file** or **Compress folder** on the home page.
- For other writable formats, select **More compression options** (or **New** in the workspace).
- Add the source files, select a supported output format, choose a destination and adjust supported compression settings.
- For supported encrypted formats, enter and confirm a password. Keep the password separately; Pressa cannot recover a forgotten one.
- Start the operation and wait for completion. Review the resulting archive with **Test**.

### 3. Extract all files or just what you need

- Home page: select **Extract all** to unpack the archive.
- Workspace: select individual files or folders with Ctrl/Shift and choose **Extract selected**.
- Choose a destination, review the conflict and security options, then confirm. Wait for completion; do not interrupt published extraction output.
- Alternatively, drag supported archive entries or folders into File Explorer to extract the selection.

### 4. Preview and browse images

Select a file and use the right-side **Preview** tab. Supported text, image and PDF files can be inspected without extracting the entire archive. Select the **Open preview** / enlarge icon for the detached image viewer; use the arrow keys to move to adjacent images, the wheel to zoom and Esc to close it. Supported content and limits depend on file type.

### 5. Verify an archive

Select **Test** before extraction to check readability and the integrity information available for that format. No extracted output is written by this operation. An archive directory opening successfully is not the same as a completed integrity check.

### 6. Personalize your workspace

Open **Settings** to switch Chinese/English, change appearance and accent colors, manage recent-history recording or clear it, and adjust layout preferences. Drag table-header dividers to resize columns; drag a window corner to reflow the workspace without changing its base text size.

## Development and security

Pressa combines Rust archive processing with DirectWrite, Direct2D and Windows Composition. Selected non-Rust codecs or native Windows components are used where needed.

Safety mechanisms are designed to reject malformed or unsafe input, preserve the source archive, and avoid publishing incomplete extraction output. Archive formats are complex; no archive manager can guarantee that every untrusted archive is safe. Keep security software enabled and treat unknown files cautiously.

Pressa is distributed under the GNU General Public License v3.0 only (GPL-3.0-only). See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). The bundled Smooth components retain their original MIT or Apache-2.0 licenses.

## 中文简介

**Pressa 是一款以 Rust 为核心开发的 Windows 原生压缩与归档管理软件。**

*为重要的事，留出更多空间。*

打开更快，压缩更聪明，文件始终由你掌控。

Pressa 让日常归档回归简单：无需解压即可查看内容，需要什么就解出什么。我们追求原生性能、细腻的操作体验和克制的设计，同时保留完整性检查与安全写入的必要保护。

- 在此前同样本对比中，打开 128 MiB ZIP 的耗时比 Bandizip 7.44 缩短约 48.2%；指定的 8 线程 ZIP 压缩与解压测试分别取得约 26.4% 与 36.1% 的吞吐量优势。测试条件和局限见上表。
- Windows 版本登记 56 种归档与镜像格式能力，其中 34 种可创建、22 种仅支持读取与解压；合成样本已逐项验证，第三方格式组合仍有兼容性边界。
- 提供预览、沉浸式看图、归档修复、分卷、加密、Windows 右键菜单、深浅主题、隐私设置及中英文界面。

### 快速上手

1. **打开**：将有效压缩包拖到首页，或点击「选择压缩包」；点击 Pressa Logo 进入高级工作区。
2. **压缩**：首页选择「压缩文件／压缩文件夹」即可创建 ZIP；点击「更多压缩选项」选择其他可写格式、压缩等级与密码。
3. **解压**：选择「全部解压」，或在工作区选中文件与目录后点击「解压所选」，指定输出目录并确认。
4. **预览**：选中文件后，在右侧预览区域查看内容；点击放大进入独立看图窗口，用方向键切换图片、滚轮缩放、Esc 退出。
5. **校验**：点击「测试」验证归档的可读性及可用完整性信息，不会自动解压文件。
6. **个性化**：在设置中切换语言、主题、颜色、历史记录；拖动表头分隔线调整列宽。

## Credits

Developed by **Alan** & **Samantha (AI)**.

Contact: [viasun@outlook.com](mailto:viasun@outlook.com)

*Pressa was previously developed under the name PineZip.*

