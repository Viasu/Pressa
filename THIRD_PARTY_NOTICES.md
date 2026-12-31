# Third-party notices

## Pressa licensing

Pressa project source is distributed under the GNU General Public License, version 3 only (`GPL-3.0-only`), as provided in `LICENSE`, except where individual third-party components are identified with their own terms. The root GPL does not replace or remove the copyright or license notices on borrowed components. A corresponding source offer and applicable third-party notices must accompany any future binary redistribution in compliance with the relevant licenses.

## Included third-party source: Smooth

The `smooth-ui/compose`, `smooth-ui/motion` and `smooth-ui/shapes` Rust libraries are derived from Smooth 0.5.0, upstream commit [`54532c464760170e32c128003fa35e560bff170e`](https://github.com/fursonek/smooth/tree/54532c464760170e32c128003fa35e560bff170e), copyright (c) 2026 Smooth contributors. These libraries are offered by their upstream under `MIT OR Apache-2.0`. See the original `LICENSE-MIT` and `LICENSE-APACHE` files within each of the three library directories. Preserve those license notices and relevant original copyright notices when redistributing. Pressa has adapted the libraries to its Windows archive-manager interface; the upstream Smooth desktop shell is not included.

## External tools and operating system components

Pressa calls Windows APIs including Direct2D, DirectWrite, Windows Composition, the native file-dialog and Shell APIs. The optional isolated archive reader dynamically loads `archiveint.dll` from the installed Windows System32 directory; Microsoft's DLL is not redistributed in this source repository. Windows, Microsoft Visual Studio build tools/SDK, NSIS and Rust/Cargo are independently obtained tools/components, governed by their respective terms and licenses. Do not copy proprietary Windows system DLLs, Microsoft SDK libraries or installer-tool binaries into the repository. The Windows shell extension is built from the included project C++ source.

Format names and third-party product names identify supported formats or interoperability; no affiliation or endorsement is implied.

## Rust registry dependency inventory (Windows x64)

The following inventory is based on Cargo's locked offline metadata for the root package and alternate `smooth-ui` workspace, target `x86_64-pc-windows-msvc` (normal/build dependency closures; dev-only dependencies excluded). Registry crate source is fetched separately by Cargo; it is not vendored in this source release. The expressions shown are upstream Cargo package metadata verbatim, including some legacy dual-license spellings. The registry package sources and their original licenses govern their use; consult the pinned package for the actual license text and notices. `OR` permits a choice of licenses, while `AND` requires preservation of both applicable license terms. For binary releases collect the actual license texts/copyright notices for included dependencies, including native sources compiled by build scripts (e.g., vendored Zstandard C source inside `zstd-sys`). This inventory alone is not a substitute for that binary notice bundle.

| Package | Version | Upstream license declaration |
| --- | --- | --- |
| [adler2](https://crates.io/crates/adler2/2.0.1) | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| [aes](https://crates.io/crates/aes/0.9.4) | 0.9.4 | MIT OR Apache-2.0 |
| [anyhow](https://crates.io/crates/anyhow/1.0.105) | 1.0.105 | MIT OR Apache-2.0 |
| [arrayvec](https://crates.io/crates/arrayvec/0.7.9) | 0.7.9 | MIT OR Apache-2.0 |
| [autocfg](https://crates.io/crates/autocfg/1.5.2) | 1.5.2 | Apache-2.0 OR MIT |
| [bitflags](https://crates.io/crates/bitflags/2.13.2) | 2.13.2 | MIT OR Apache-2.0 |
| [blake2s_simd](https://crates.io/crates/blake2s_simd/1.0.5) | 1.0.5 | MIT |
| [block-buffer](https://crates.io/crates/block-buffer/0.12.3) | 0.12.3 | MIT OR Apache-2.0 |
| [block-padding](https://crates.io/crates/block-padding/0.4.2) | 0.4.2 | MIT OR Apache-2.0 |
| [bytemuck](https://crates.io/crates/bytemuck/1.25.2) | 1.25.2 | Zlib OR Apache-2.0 OR MIT |
| [byteorder-lite](https://crates.io/crates/byteorder-lite/0.1.0) | 0.1.0 | Unlicense OR MIT |
| [bzip2](https://crates.io/crates/bzip2/0.6.1) | 0.6.1 | MIT OR Apache-2.0 |
| [cbc](https://crates.io/crates/cbc/0.2.1) | 0.2.1 | MIT OR Apache-2.0 |
| [cc](https://crates.io/crates/cc/1.16.0) | 1.16.0 | MIT OR Apache-2.0 |
| [cfb](https://crates.io/crates/cfb/0.14.0) | 0.14.0 | MIT |
| [cfg-if](https://crates.io/crates/cfg-if/1.0.5) | 1.0.5 | MIT OR Apache-2.0 |
| [cipher](https://crates.io/crates/cipher/0.5.2) | 0.5.2 | MIT OR Apache-2.0 |
| [cmov](https://crates.io/crates/cmov/0.5.4) | 0.5.4 | Apache-2.0 OR MIT |
| [color_quant](https://crates.io/crates/color_quant/1.1.0) | 1.1.0 | MIT |
| [const-oid](https://crates.io/crates/const-oid/0.10.3) | 0.10.3 | Apache-2.0 OR MIT |
| [constant_time_eq](https://crates.io/crates/constant_time_eq/0.4.2) | 0.4.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 |
| [constant_time_eq](https://crates.io/crates/constant_time_eq/0.6.2) | 0.6.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 |
| [core_detect](https://crates.io/crates/core_detect/1.0.0) | 1.0.0 | MIT/Apache-2.0 |
| [cpubits](https://crates.io/crates/cpubits/0.1.1) | 0.1.1 | MIT OR Apache-2.0 |
| [cpufeatures](https://crates.io/crates/cpufeatures/0.3.2) | 0.3.2 | MIT OR Apache-2.0 |
| [crc32fast](https://crates.io/crates/crc32fast/1.5.6) | 1.5.6 | MIT OR Apache-2.0 |
| [crossbeam-deque](https://crates.io/crates/crossbeam-deque/0.8.8) | 0.8.8 | MIT OR Apache-2.0 |
| [crossbeam-epoch](https://crates.io/crates/crossbeam-epoch/0.9.21) | 0.9.21 | MIT OR Apache-2.0 |
| [crossbeam-utils](https://crates.io/crates/crossbeam-utils/0.8.23) | 0.8.23 | MIT OR Apache-2.0 |
| [crypto-common](https://crates.io/crates/crypto-common/0.2.2) | 0.2.2 | MIT OR Apache-2.0 |
| [ctrlc](https://crates.io/crates/ctrlc/3.5.4) | 3.5.4 | MIT OR Apache-2.0 |
| [ctutils](https://crates.io/crates/ctutils/0.4.9) | 0.4.9 | Apache-2.0 OR MIT |
| [digest](https://crates.io/crates/digest/0.11.3) | 0.11.3 | MIT OR Apache-2.0 |
| [either](https://crates.io/crates/either/1.19.0) | 1.19.0 | MIT OR Apache-2.0 |
| [encoding_rs](https://crates.io/crates/encoding_rs/0.8.44) | 0.8.44 | (Apache-2.0 OR MIT) AND BSD-3-Clause |
| [equivalent](https://crates.io/crates/equivalent/1.0.3) | 1.0.3 | Apache-2.0 OR MIT |
| [fastrand](https://crates.io/crates/fastrand/2.5.0) | 2.5.0 | Apache-2.0 OR MIT |
| [fdeflate](https://crates.io/crates/fdeflate/0.3.7) | 0.3.7 | MIT OR Apache-2.0 |
| [filetime](https://crates.io/crates/filetime/0.2.30) | 0.2.30 | MIT/Apache-2.0 |
| [find-msvc-tools](https://crates.io/crates/find-msvc-tools/0.1.18) | 0.1.18 | MIT OR Apache-2.0 |
| [flate2](https://crates.io/crates/flate2/1.1.11) | 1.1.11 | MIT OR Apache-2.0 |
| [fnv](https://crates.io/crates/fnv/1.0.7) | 1.0.7 | Apache-2.0 / MIT |
| [getrandom](https://crates.io/crates/getrandom/0.4.4) | 0.4.4 | MIT OR Apache-2.0 |
| [gif](https://crates.io/crates/gif/0.14.2) | 0.14.2 | MIT OR Apache-2.0 |
| [hashbrown](https://crates.io/crates/hashbrown/0.17.2) | 0.17.2 | MIT OR Apache-2.0 |
| [hmac](https://crates.io/crates/hmac/0.13.0) | 0.13.0 | MIT OR Apache-2.0 |
| [hybrid-array](https://crates.io/crates/hybrid-array/0.4.16) | 0.4.16 | MIT OR Apache-2.0 |
| [image](https://crates.io/crates/image/0.25.10) | 0.25.10 | MIT OR Apache-2.0 |
| [image-webp](https://crates.io/crates/image-webp/0.2.5) | 0.2.5 | MIT OR Apache-2.0 |
| [indexmap](https://crates.io/crates/indexmap/2.15.0) | 2.15.0 | Apache-2.0 OR MIT |
| [inout](https://crates.io/crates/inout/0.2.6) | 0.2.6 | MIT OR Apache-2.0 |
| [itoa](https://crates.io/crates/itoa/1.0.19) | 1.0.19 | MIT OR Apache-2.0 |
| [jobserver](https://crates.io/crates/jobserver/0.1.35) | 0.1.35 | MIT OR Apache-2.0 |
| [libbz2-rs-sys](https://crates.io/crates/libbz2-rs-sys/0.2.7) | 0.2.7 | bzip2-1.0.6 |
| [libloading](https://crates.io/crates/libloading/0.8.9) | 0.8.9 | ISC |
| [log](https://crates.io/crates/log/0.4.35) | 0.4.35 | MIT OR Apache-2.0 |
| [lz4_flex](https://crates.io/crates/lz4_flex/0.13.1) | 0.13.1 | MIT |
| [lzma-rust2](https://crates.io/crates/lzma-rust2/0.27.0) | 0.27.0 | Apache-2.0 |
| [memchr](https://crates.io/crates/memchr/2.8.4) | 2.8.4 | Unlicense OR MIT |
| [miniz_oxide](https://crates.io/crates/miniz_oxide/0.8.9) | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| [miniz_oxide](https://crates.io/crates/miniz_oxide/0.9.1) | 0.9.1 | MIT OR Zlib OR Apache-2.0 |
| [moxcms](https://crates.io/crates/moxcms/0.8.2) | 0.8.2 | BSD-3-Clause OR Apache-2.0 |
| [multiversion_no_op](https://crates.io/crates/multiversion_no_op/1.0.0) | 1.0.0 | Apache-2.0 OR MIT |
| [num-traits](https://crates.io/crates/num-traits/0.2.19) | 0.2.19 | MIT OR Apache-2.0 |
| [once_cell](https://crates.io/crates/once_cell/1.21.4) | 1.21.4 | MIT OR Apache-2.0 |
| [pbkdf2](https://crates.io/crates/pbkdf2/0.13.0) | 0.13.0 | MIT OR Apache-2.0 |
| [pkg-config](https://crates.io/crates/pkg-config/0.3.34) | 0.3.34 | MIT OR Apache-2.0 |
| [png](https://crates.io/crates/png/0.18.1) | 0.18.1 | MIT OR Apache-2.0 |
| [proc-macro2](https://crates.io/crates/proc-macro2/1.0.109) | 1.0.109 | MIT OR Apache-2.0 |
| [pxfm](https://crates.io/crates/pxfm/0.2.1) | 0.2.1 | BSD-3-Clause OR Apache-2.0 |
| [quick-error](https://crates.io/crates/quick-error/2.0.1) | 2.0.1 | MIT/Apache-2.0 |
| [quote](https://crates.io/crates/quote/1.0.47) | 1.0.47 | MIT OR Apache-2.0 |
| [raw-window-handle](https://crates.io/crates/raw-window-handle/0.6.2) | 0.6.2 | MIT OR Apache-2.0 OR Zlib |
| [rayon](https://crates.io/crates/rayon/1.12.0) | 1.12.0 | MIT OR Apache-2.0 |
| [rayon-core](https://crates.io/crates/rayon-core/1.13.0) | 1.13.0 | MIT OR Apache-2.0 |
| [rfd](https://crates.io/crates/rfd/0.18.0) | 0.18.0 | MIT |
| [roxmltree](https://crates.io/crates/roxmltree/0.21.3) | 0.21.3 | MIT OR Apache-2.0 |
| [rustversion](https://crates.io/crates/rustversion/1.0.23) | 1.0.23 | MIT OR Apache-2.0 |
| [same-file](https://crates.io/crates/same-file/1.0.6) | 1.0.6 | Unlicense/MIT |
| [scopeguard](https://crates.io/crates/scopeguard/1.2.0) | 1.2.0 | MIT OR Apache-2.0 |
| [serde](https://crates.io/crates/serde/1.0.230) | 1.0.230 | MIT OR Apache-2.0 |
| [serde_core](https://crates.io/crates/serde_core/1.0.230) | 1.0.230 | MIT OR Apache-2.0 |
| [serde_derive](https://crates.io/crates/serde_derive/1.0.230) | 1.0.230 | MIT OR Apache-2.0 |
| [serde_json](https://crates.io/crates/serde_json/1.0.157) | 1.0.157 | MIT OR Apache-2.0 |
| [sevenz-rust2](https://crates.io/crates/sevenz-rust2/0.30.0) | 0.30.0 | Apache-2.0 |
| [sha1](https://crates.io/crates/sha1/0.11.0) | 0.11.0 | MIT OR Apache-2.0 |
| [sha2](https://crates.io/crates/sha2/0.11.3) | 0.11.3 | MIT OR Apache-2.0 |
| [shlex](https://crates.io/crates/shlex/2.0.1) | 2.0.1 | MIT OR Apache-2.0 |
| [simd-adler32](https://crates.io/crates/simd-adler32/0.3.10) | 0.3.10 | MIT |
| [simdutf8](https://crates.io/crates/simdutf8/0.1.5) | 0.1.5 | MIT OR Apache-2.0 |
| [syn](https://crates.io/crates/syn/2.0.119) | 2.0.119 | MIT OR Apache-2.0 |
| [syn](https://crates.io/crates/syn/3.0.10) | 3.0.10 | MIT OR Apache-2.0 |
| [tar](https://crates.io/crates/tar/0.4.47) | 0.4.47 | MIT OR Apache-2.0 |
| [tempfile](https://crates.io/crates/tempfile/3.27.0) | 3.27.0 | MIT OR Apache-2.0 |
| [twox-hash](https://crates.io/crates/twox-hash/2.1.2) | 2.1.2 | MIT |
| [typed-path](https://crates.io/crates/typed-path/0.13.0) | 0.13.0 | MIT OR Apache-2.0 |
| [typenum](https://crates.io/crates/typenum/1.20.1) | 1.20.1 | MIT OR Apache-2.0 |
| [unicode-ident](https://crates.io/crates/unicode-ident/1.0.27) | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| [uuid](https://crates.io/crates/uuid/1.30.0) | 1.30.0 | Apache-2.0 OR MIT |
| [walkdir](https://crates.io/crates/walkdir/2.5.1) | 2.5.1 | Unlicense/MIT |
| [web-time](https://crates.io/crates/web-time/1.1.0) | 1.1.0 | MIT OR Apache-2.0 |
| [weezl](https://crates.io/crates/weezl/0.1.12) | 0.1.12 | MIT OR Apache-2.0 |
| [winapi-util](https://crates.io/crates/winapi-util/0.1.11) | 0.1.11 | Unlicense OR MIT |
| [windows](https://crates.io/crates/windows/0.52.0) | 0.52.0 | MIT OR Apache-2.0 |
| [windows](https://crates.io/crates/windows/0.62.2) | 0.62.2 | MIT OR Apache-2.0 |
| [windows_x86_64_msvc](https://crates.io/crates/windows_x86_64_msvc/0.52.6) | 0.52.6 | MIT OR Apache-2.0 |
| [windows-collections](https://crates.io/crates/windows-collections/0.3.2) | 0.3.2 | MIT OR Apache-2.0 |
| [windows-core](https://crates.io/crates/windows-core/0.52.0) | 0.52.0 | MIT OR Apache-2.0 |
| [windows-core](https://crates.io/crates/windows-core/0.62.2) | 0.62.2 | MIT OR Apache-2.0 |
| [windows-future](https://crates.io/crates/windows-future/0.3.2) | 0.3.2 | MIT OR Apache-2.0 |
| [windows-implement](https://crates.io/crates/windows-implement/0.60.2) | 0.60.2 | MIT OR Apache-2.0 |
| [windows-interface](https://crates.io/crates/windows-interface/0.59.3) | 0.59.3 | MIT OR Apache-2.0 |
| [windows-link](https://crates.io/crates/windows-link/0.2.1) | 0.2.1 | MIT OR Apache-2.0 |
| [windows-numerics](https://crates.io/crates/windows-numerics/0.3.1) | 0.3.1 | MIT OR Apache-2.0 |
| [windows-result](https://crates.io/crates/windows-result/0.4.1) | 0.4.1 | MIT OR Apache-2.0 |
| [windows-strings](https://crates.io/crates/windows-strings/0.5.1) | 0.5.1 | MIT OR Apache-2.0 |
| [windows-sys](https://crates.io/crates/windows-sys/0.61.2) | 0.61.2 | MIT OR Apache-2.0 |
| [windows-targets](https://crates.io/crates/windows-targets/0.52.6) | 0.52.6 | MIT OR Apache-2.0 |
| [windows-threading](https://crates.io/crates/windows-threading/0.2.1) | 0.2.1 | MIT OR Apache-2.0 |
| [zeroize](https://crates.io/crates/zeroize/1.9.2) | 1.9.2 | Apache-2.0 OR MIT |
| [zeroize_derive](https://crates.io/crates/zeroize_derive/1.5.0) | 1.5.0 | Apache-2.0 OR MIT |
| [zip](https://crates.io/crates/zip/9.9.0) | 9.9.0 | MIT |
| [zlib-rs](https://crates.io/crates/zlib-rs/0.6.10) | 0.6.10 | Zlib |
| [zmij](https://crates.io/crates/zmij/1.0.23) | 1.0.23 | MIT |
| [zstd](https://crates.io/crates/zstd/0.14.6) | 0.14.6 | BSD-3-Clause |
| [zstd-safe](https://crates.io/crates/zstd-safe/8.5.0) | 8.5.0 | BSD-3-Clause |
| [zstd-sys](https://crates.io/crates/zstd-sys/2.2.1+zstd.1.6.0) | 2.2.1+zstd.1.6.0 | BSD-3-Clause AND BSD-2-Clause |
| [zune-core](https://crates.io/crates/zune-core/0.5.4) | 0.5.4 | MIT OR Apache-2.0 OR Zlib |
| [zune-jpeg](https://crates.io/crates/zune-jpeg/0.5.15) | 0.5.15 | MIT OR Apache-2.0 OR Zlib |

For dependencies with multiple license obligations (notably `encoding_rs`, `unicode-ident`, and `zstd-sys`), preserve all mandatory notices, including WHATWG/BSD, Unicode and both applicable BSD license files. `libbz2-rs-sys` uses the bzip2-1.0.6 license. No external crate license is superseded by the project's root GPL notice.
