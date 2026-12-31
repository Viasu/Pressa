use crate::Status;
use anyhow::{Result, anyhow, ensure};
use encoding_rs::{BIG5, EUC_KR, GBK, SHIFT_JIS};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};
use zip::ZipArchive;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZipNameEncoding {
    #[default]
    Utf8,
    Gbk,
    Big5,
    ShiftJis,
    EucKr,
}

impl ZipNameEncoding {
    pub const ALL: [Self; 5] = [
        Self::Utf8,
        Self::Gbk,
        Self::Big5,
        Self::ShiftJis,
        Self::EucKr,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Gbk => "gbk",
            Self::Big5 => "big5",
            Self::ShiftJis => "shift_jis",
            Self::EucKr => "euc-kr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8（默认）",
            Self::Gbk => "GBK",
            Self::Big5 => "Big5",
            Self::ShiftJis => "Shift_JIS",
            Self::EucKr => "EUC-KR",
        }
    }

    pub fn from_mode(mode: &str) -> Result<Self> {
        match mode.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Ok(Self::Utf8),
            "gbk" => Ok(Self::Gbk),
            "big5" => Ok(Self::Big5),
            "shift_jis" | "shift-jis" | "sjis" => Ok(Self::ShiftJis),
            "euc-kr" | "euckr" => Ok(Self::EucKr),
            _ => Err(anyhow!("不支持的 ZIP 文件名编码: {mode}").context(Status::Input)),
        }
    }
}

pub fn encode_zip_name(name: &str, encoding: ZipNameEncoding) -> Result<Vec<u8>> {
    let enc = match encoding {
        ZipNameEncoding::Utf8 => return Ok(name.as_bytes().to_vec()),
        ZipNameEncoding::Gbk => GBK,
        ZipNameEncoding::Big5 => BIG5,
        ZipNameEncoding::ShiftJis => SHIFT_JIS,
        ZipNameEncoding::EucKr => EUC_KR,
    };
    let (encoded, _, had_errors) = enc.encode(name);
    let roundtrip = enc.decode_without_bom_handling_and_without_replacement(&encoded);
    if had_errors || encoded.contains(&0) || roundtrip.as_deref() != Some(name) {
        return Err(anyhow!(
            "文件名 {name:?} 无法用 {} 无损表示，请改用 UTF-8",
            encoding.id()
        )
        .context(Status::Policy));
    }
    Ok(encoded.into_owned())
}

fn clear_flag_bit(
    file: &mut File,
    header_start: u64,
    sig: &[u8; 4],
    flags_offset: u64,
) -> Result<()> {
    file.seek(SeekFrom::Start(header_start))?;
    let mut found_sig = [0u8; 4];
    file.read_exact(&mut found_sig)?;
    ensure!(&found_sig == sig, "ZIP 头签名无效");
    file.seek(SeekFrom::Start(header_start + flags_offset))?;
    let mut flag_bytes = [0u8; 2];
    file.read_exact(&mut flag_bytes)?;
    let flags = u16::from_le_bytes(flag_bytes) & !0x0800;
    file.seek(SeekFrom::Start(header_start + flags_offset))?;
    file.write_all(&flags.to_le_bytes())?;
    Ok(())
}

pub fn clear_utf8_flags_in_zip(file: &mut File) -> Result<()> {
    file.rewind()?;
    let mut offsets = Vec::new();
    {
        let mut zip = ZipArchive::new(file.try_clone()?)?;
        offsets.reserve(zip.len());
        for i in 0..zip.len() {
            let entry = zip.by_index_raw(i)?;
            offsets.push((entry.header_start(), entry.central_header_start()));
        }
    }
    for (local_start, central_start) in offsets {
        clear_flag_bit(file, local_start, b"PK\x03\x04", 6)?;
        clear_flag_bit(file, central_start, b"PK\x01\x02", 8)?;
    }
    file.rewind()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_mode_accepts_known_and_rejects_auto_or_unknown() -> Result<()> {
        assert_eq!(ZipNameEncoding::from_mode("utf-8")?, ZipNameEncoding::Utf8);
        assert_eq!(ZipNameEncoding::from_mode("GBK")?, ZipNameEncoding::Gbk);
        assert_eq!(ZipNameEncoding::from_mode("big5")?, ZipNameEncoding::Big5);
        assert_eq!(
            ZipNameEncoding::from_mode("Shift_JIS")?,
            ZipNameEncoding::ShiftJis
        );
        assert_eq!(
            ZipNameEncoding::from_mode("euc-kr")?,
            ZipNameEncoding::EucKr
        );
        for bad in ["auto", "latin1", ""] {
            let err = ZipNameEncoding::from_mode(bad).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Input, "mode {bad:?}");
        }
        Ok(())
    }

    #[test]
    fn encode_zip_name_round_trips_losslessly() -> Result<()> {
        assert_eq!(
            encode_zip_name("图片.txt", ZipNameEncoding::Utf8)?,
            "图片.txt".as_bytes()
        );
        let gbk = encode_zip_name("图片.txt", ZipNameEncoding::Gbk)?;
        assert_eq!(
            GBK.decode_without_bom_handling_and_without_replacement(&gbk)
                .as_deref(),
            Some("图片.txt")
        );
        let big5 = encode_zip_name("資料.txt", ZipNameEncoding::Big5)?;
        assert_eq!(
            BIG5.decode_without_bom_handling_and_without_replacement(&big5)
                .as_deref(),
            Some("資料.txt")
        );
        let sjis = encode_zip_name("表.txt", ZipNameEncoding::ShiftJis)?;
        assert_eq!(
            SHIFT_JIS
                .decode_without_bom_handling_and_without_replacement(&sjis)
                .as_deref(),
            Some("表.txt")
        );
        let euckr = encode_zip_name("한글.txt", ZipNameEncoding::EucKr)?;
        assert_eq!(
            EUC_KR
                .decode_without_bom_handling_and_without_replacement(&euckr)
                .as_deref(),
            Some("한글.txt")
        );
        Ok(())
    }

    #[test]
    fn encode_zip_name_rejects_unrepresentable_chars_with_policy() {
        let cases = [
            ("🌲.txt", ZipNameEncoding::Gbk),
            ("한글.txt", ZipNameEncoding::Gbk),
            ("한글.txt", ZipNameEncoding::Big5),
            ("한글.txt", ZipNameEncoding::ShiftJis),
        ];
        for (name, enc) in cases {
            let err = encode_zip_name(name, enc).unwrap_err();
            assert_eq!(Status::classify(&err), Status::Policy, "{name:?} / {enc:?}");
        }
    }

    #[test]
    fn clear_utf8_flags_clears_bit_11_in_local_and_central_headers() -> Result<()> {
        let raw_name = encode_zip_name("图片.txt", ZipNameEncoding::Gbk)?;
        let data = b"hello";
        let crc = crc32fast::hash(data);
        let mut buf = Vec::new();

        // Local file header (with UTF-8 bit 11 intentionally set)
        buf.extend_from_slice(b"PK\x03\x04");
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0x0800u16.to_le_bytes()); // flags: bit 11 set
        buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(&raw_name);
        buf.extend_from_slice(data);

        // Central directory header (with UTF-8 bit 11 intentionally set)
        let cd_start = buf.len() as u32;
        buf.extend_from_slice(b"PK\x01\x02");
        buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0x0800u16.to_le_bytes()); // flags: bit 11 set
        buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
        buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        buf.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        buf.extend_from_slice(&raw_name);
        let cd_size = buf.len() as u32 - cd_start;

        // End of central directory
        buf.extend_from_slice(b"PK\x05\x06");
        buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        buf.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        buf.extend_from_slice(&1u16.to_le_bytes()); // entries on disk
        buf.extend_from_slice(&1u16.to_le_bytes()); // total entries
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_start.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // comment len

        let mut file = tempfile::tempfile()?;
        file.write_all(&buf)?;
        file.rewind()?;

        clear_utf8_flags_in_zip(&mut file)?;

        let mut after = Vec::new();
        file.read_to_end(&mut after)?;
        let local_flags = u16::from_le_bytes([after[6], after[7]]);
        let central_flags =
            u16::from_le_bytes([after[cd_start as usize + 8], after[cd_start as usize + 9]]);
        assert_eq!(local_flags & 0x0800, 0);
        assert_eq!(central_flags & 0x0800, 0);
        // Verify raw GBK filename bytes are untouched.
        let cd_name_start = cd_start as usize + 46;
        assert_eq!(
            &after[cd_name_start..cd_name_start + raw_name.len()],
            raw_name.as_slice()
        );
        Ok(())
    }
}
