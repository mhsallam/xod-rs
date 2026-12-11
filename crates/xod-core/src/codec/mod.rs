pub mod binary;
pub mod json;
pub mod xml;

use crate::dom::Element;
use crate::error::{Result, XodError};

/// Wire encoding of a single XOD document file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    Xml,
    Json,
    Binary,
}

impl Encoding {
    pub fn format_attr(self) -> &'static str {
        match self {
            Self::Xml => "Xml",
            Self::Json => "Json",
            Self::Binary => "Binary",
        }
    }

    pub fn root_extension(self) -> &'static str {
        match self {
            Self::Xml => "xod",
            Self::Json => "xodj",
            Self::Binary => "xodb",
        }
    }
}

/// Detects the encoding of a decrypted XOD document buffer (PLAN-046 section 3).
pub fn detect(buf: &[u8]) -> Encoding {
    if buf.len() >= 5 && &buf[0..4] == b"XODB" {
        return Encoding::Binary;
    }
    let mut i = 0;
    if buf.starts_with(&[0xef, 0xbb, 0xbf]) {
        i = 3;
    }
    while i < buf.len() {
        match buf[i] {
            0x20 | 0x09 | 0x0d | 0x0a => i += 1,
            b'{' => return Encoding::Json,
            _ => return Encoding::Xml,
        }
    }
    Encoding::Xml
}

/// Parses a decrypted XOD document buffer into its encoding and root [`Element`].
pub fn parse_doc(buf: &[u8]) -> Result<(Encoding, Option<Element>)> {
    let encoding = detect(buf);
    let root = match encoding {
        Encoding::Binary => binary::parse_binary(buf)?,
        Encoding::Json => json::parse_json(buf)?,
        Encoding::Xml => {
            let text = std::str::from_utf8(buf)?;
            Some(xml::parse_xml(text)?)
        }
    };
    Ok((encoding, root))
}

/// Encodes a root [`Element`] into bytes using the given [`Encoding`].
#[cfg(feature = "write")]
pub fn write_doc(root: &Element, encoding: Encoding) -> Result<Vec<u8>> {
    match encoding {
        Encoding::Xml => Ok(xml::write_xml(root).into_bytes()),
        Encoding::Json => json::write_json(root),
        Encoding::Binary => binary::write_binary(root),
    }
}

/// Writes a .NET `BinaryWriter.Write(string)` (7-bit LEB128 byte length + UTF-8 bytes).
pub fn write_leb128_str(out: &mut Vec<u8>, s: &str) {
    let mut len = s.len();
    loop {
        let mut byte = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(s.as_bytes());
}

/// Writes a little-endian `i32`.
pub fn write_i32_le(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Writes a little-endian `i64`.
pub fn write_i64_le(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Reads a .NET `BinaryWriter.Write(string)` (7-bit LEB128 byte length + UTF-8 bytes).
pub fn read_leb128_str(buf: &[u8], pos: &mut usize, context: &'static str) -> Result<String> {
    let mut len: usize = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= buf.len() {
            return Err(XodError::Codec {
                encoding: context,
                message: "unexpected EOF while reading string length".to_string(),
            });
        }
        let byte = buf[*pos];
        *pos += 1;
        if shift >= 35 {
            return Err(XodError::Codec {
                encoding: context,
                message: "LEB128 string length overflow".to_string(),
            });
        }
        len |= ((byte & 0x7f) as usize) << shift;
        shift += 7;
        if (byte & 0x80) == 0 {
            break;
        }
    }
    let end = pos.checked_add(len).ok_or_else(|| XodError::Codec {
        encoding: context,
        message: "string length overflow".to_string(),
    })?;
    if end > buf.len() {
        return Err(XodError::Codec {
            encoding: context,
            message: format!(
                "unexpected EOF while reading {len}-byte string at offset {}",
                *pos
            ),
        });
    }
    let s = std::str::from_utf8(&buf[*pos..end])?.to_string();
    *pos = end;
    Ok(s)
}

/// Reads a little-endian `i32` from `buf` at `*pos`.
pub fn read_i32_le(buf: &[u8], pos: &mut usize, context: &'static str) -> Result<i32> {
    if *pos + 4 > buf.len() {
        return Err(XodError::Codec {
            encoding: context,
            message: "unexpected EOF while reading i32".to_string(),
        });
    }
    let bytes: [u8; 4] = buf[*pos..*pos + 4].try_into().unwrap();
    *pos += 4;
    Ok(i32::from_le_bytes(bytes))
}

/// Reads a little-endian `i64` from `buf` at `*pos`.
pub fn read_i64_le(buf: &[u8], pos: &mut usize, context: &'static str) -> Result<i64> {
    if *pos + 8 > buf.len() {
        return Err(XodError::Codec {
            encoding: context,
            message: "unexpected EOF while reading i64".to_string(),
        });
    }
    let bytes: [u8; 8] = buf[*pos..*pos + 8].try_into().unwrap();
    *pos += 8;
    Ok(i64::from_le_bytes(bytes))
}
