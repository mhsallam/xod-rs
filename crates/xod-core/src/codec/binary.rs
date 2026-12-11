use std::io::Read;

use crate::codec::{read_i32_le, read_leb128_str};
use crate::dom::Element;
use crate::error::{Result, XodError};

/// Parses a XOD Binary (`XODB\x02` + Brotli) document (PLAN-046 section 4.4).
pub fn parse_binary(buf: &[u8]) -> Result<Option<Element>> {
    if buf.len() < 5 || &buf[0..4] != b"XODB" {
        return Err(bin_err("missing XODB header"));
    }
    if buf[4] != 2 {
        return Err(bin_err(format!("unsupported XODB version {}", buf[4])));
    }

    let mut decompressed = Vec::new();
    let mut reader = brotli_decompressor::Decompressor::new(&buf[5..], 4096);
    reader
        .read_to_end(&mut decompressed)
        .map_err(|e| bin_err(format!("brotli decompression failed: {e}")))?;

    let mut pos = 0usize;
    if pos >= decompressed.len() {
        return Err(bin_err("empty decompressed stream"));
    }
    let has_root = decompressed[pos];
    pos += 1;

    let root = match has_root {
        0 => None,
        1 => Some(read_element(&decompressed, &mut pos)?),
        other => return Err(bin_err(format!("invalid has_root marker {other}"))),
    };

    if pos != decompressed.len() {
        return Err(bin_err(format!(
            "{} trailing bytes after root element",
            decompressed.len() - pos
        )));
    }
    Ok(root)
}

fn read_element(buf: &[u8], pos: &mut usize) -> Result<Element> {
    let name = read_leb128_str(buf, pos, "binary")?;
    let mut el = Element::new(name);

    let attr_count = read_i32_le(buf, pos, "binary")?;
    if attr_count < 0 {
        return Err(bin_err(format!("negative attr count {attr_count}")));
    }
    el.attrs.reserve(attr_count as usize);
    for _ in 0..attr_count {
        let k = read_leb128_str(buf, pos, "binary")?;
        let v = read_leb128_str(buf, pos, "binary")?;
        el.attrs.push((k, v));
    }

    let child_count = read_i32_le(buf, pos, "binary")?;
    if child_count < 0 {
        return Err(bin_err(format!("negative child count {child_count}")));
    }
    if child_count > 0 {
        el.children.reserve(child_count as usize);
        for _ in 0..child_count {
            el.children.push(read_element(buf, pos)?);
        }
    } else {
        if *pos >= buf.len() {
            return Err(bin_err("unexpected EOF reading leaf node kind"));
        }
        let kind = buf[*pos];
        *pos += 1;
        match kind {
            0 => {}
            1 => el.text = Some(read_leb128_str(buf, pos, "binary")?),
            2 => {
                el.text = Some(read_leb128_str(buf, pos, "binary")?);
                el.cdata = true;
            }
            other => return Err(bin_err(format!("invalid node kind {other}"))),
        }
    }

    Ok(el)
}

fn bin_err(msg: impl Into<String>) -> XodError {
    XodError::Codec {
        encoding: "binary",
        message: msg.into(),
    }
}
