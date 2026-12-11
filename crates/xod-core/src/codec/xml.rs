use crate::dom::Element;
use crate::error::{Result, XodError};

/// Parses a XOD XML document (PLAN-046 section 4.2).
///
/// Deliberately not a strict XML 1.0 parser: XOD files may contain raw control
/// characters and numeric character references to them, and raw `\r` must be
/// preserved rather than normalized to `\n`. DTD declarations (`<!DOCTYPE`) are
/// refused.
pub fn parse_xml(input: &str) -> Result<Element> {
    let mut p = Parser::new(input);
    p.skip_bom();
    p.skip_ws_and_comments()?;
    if p.starts_with("<!DOCTYPE") {
        return Err(xml_err("a DTD is not allowed"));
    }
    if p.starts_with("<?xml") {
        p.skip_pi()?;
    }
    p.skip_ws_and_comments()?;
    if p.starts_with("<!DOCTYPE") {
        return Err(xml_err("a DTD is not allowed"));
    }
    p.parse_element()
}

fn xml_err(msg: impl Into<String>) -> XodError {
    XodError::Codec {
        encoding: "xml",
        message: msg.into(),
    }
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s,
            b: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_bom(&mut self) {
        if self.s.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
        }
    }

    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.rest().starts_with(pat)
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.b.len() {
            let b = self.b[self.pos];
            if b <= b' ' && matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else if b >= 0x80 {
                let ch = self.rest().chars().next().unwrap();
                if ch.is_whitespace() {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) -> Result<()> {
        loop {
            self.skip_ws();
            if self.starts_with("<!--") {
                let Some(end) = self.rest().find("-->") else {
                    return Err(xml_err("unterminated XML comment"));
                };
                self.pos += end + 3;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_pi(&mut self) -> Result<()> {
        let Some(end) = self.rest().find("?>") else {
            return Err(xml_err("unterminated processing instruction"));
        };
        self.pos += end + 2;
        Ok(())
    }

    fn read_name(&mut self) -> Result<&'a str> {
        let start = self.pos;
        while self.pos < self.b.len() {
            let byte = self.b[self.pos];
            if byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>' | b'=') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(xml_err(format!("expected name at byte {}", self.pos)));
        }
        Ok(&self.s[start..self.pos])
    }

    fn parse_element(&mut self) -> Result<Element> {
        if !self.starts_with("<") {
            return Err(xml_err(format!("expected '<' at byte {}", self.pos)));
        }
        self.pos += 1;
        let name = self.read_name()?.to_string();
        let mut el = Element::new(name);

        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.pos += 2;
                return Ok(el);
            }
            if self.starts_with(">") {
                self.pos += 1;
                break;
            }
            let attr_name = self.read_name()?.to_string();
            self.skip_ws();
            if !self.starts_with("=") {
                return Err(xml_err(format!(
                    "expected '=' after attribute '{attr_name}' at byte {}",
                    self.pos
                )));
            }
            self.pos += 1;
            self.skip_ws();
            let quote = match self.b.get(self.pos).copied() {
                Some(b'"') => b'"',
                Some(b'\'') => b'\'',
                _ => {
                    return Err(xml_err(format!(
                        "expected quote for attribute '{attr_name}' at byte {}",
                        self.pos
                    )));
                }
            };
            self.pos += 1;
            let val_start = self.pos;
            let Some(rel_end) = memchr::memchr(quote, &self.b[self.pos..]) else {
                return Err(xml_err(format!("unterminated attribute '{attr_name}'")));
            };
            let raw_val = &self.s[val_start..val_start + rel_end];
            self.pos = val_start + rel_end + 1;
            el.attrs.push((attr_name, unescape_entities(raw_val)?));
        }

        // Fast path for leaf elements with a single text chunk: `<Tag>text</Tag>`
        if self.pos < self.b.len() && self.b[self.pos] != b'<' {
            let Some(next_lt) = memchr::memchr(b'<', &self.b[self.pos..]) else {
                return Err(xml_err(format!("unclosed element <{}>", el.name)));
            };
            let after_lt = self.pos + next_lt;
            if after_lt + 1 < self.b.len() && self.b[after_lt + 1] == b'/' {
                let chunk = &self.s[self.pos..after_lt];
                self.pos = after_lt + 2;
                let Some(rel_end) = memchr::memchr(b'>', &self.b[self.pos..]) else {
                    return Err(xml_err(format!("unterminated end tag for <{}>", el.name)));
                };
                let close_name = self.s[self.pos..self.pos + rel_end].trim();
                if close_name != el.name {
                    return Err(xml_err(format!(
                        "mismatched end tag </{close_name}> for <{}>",
                        el.name
                    )));
                }
                self.pos += rel_end + 1;
                if !chunk.is_empty() {
                    el.text = Some(unescape_entities(chunk)?);
                }
                return Ok(el);
            }
        }

        let mut text = String::new();
        loop {
            if self.pos >= self.b.len() {
                return Err(xml_err(format!("unclosed element <{}>", el.name)));
            }
            if self.b[self.pos] == b'<' {
                if self.pos + 1 < self.b.len() && self.b[self.pos + 1] == b'/' {
                    self.pos += 2;
                    let Some(rel_end) = memchr::memchr(b'>', &self.b[self.pos..]) else {
                        return Err(xml_err(format!("unterminated end tag for <{}>", el.name)));
                    };
                    let close_name = self.s[self.pos..self.pos + rel_end].trim();
                    if close_name != el.name {
                        return Err(xml_err(format!(
                            "mismatched end tag </{close_name}> for <{}>",
                            el.name
                        )));
                    }
                    self.pos += rel_end + 1;
                    break;
                }
                if self.starts_with("<![CDATA[") {
                    self.pos += 9;
                    let Some(rel_end) = self.rest().find("]]>") else {
                        return Err(xml_err("unterminated CDATA section"));
                    };
                    text.push_str(&self.s[self.pos..self.pos + rel_end]);
                    el.cdata = true;
                    self.pos += rel_end + 3;
                    continue;
                }
                if self.starts_with("<!--") {
                    let Some(rel_end) = self.rest().find("-->") else {
                        return Err(xml_err("unterminated XML comment"));
                    };
                    self.pos += rel_end + 3;
                    continue;
                }
                el.children.push(self.parse_element()?);
                continue;
            }
            let Some(next_lt) = memchr::memchr(b'<', &self.b[self.pos..]) else {
                return Err(xml_err(format!("unclosed element <{}>", el.name)));
            };
            let chunk = &self.s[self.pos..self.pos + next_lt];
            if memchr::memchr(b'&', chunk.as_bytes()).is_none() {
                text.push_str(chunk);
            } else {
                text.push_str(&unescape_entities(chunk)?);
            }
            self.pos += next_lt;
        }

        // Whitespace beside child elements is padding (deleted rows); a leaf keeps its text.
        if el.children.is_empty() && (!text.is_empty() || el.cdata) {
            el.text = Some(text);
        } else if !text.trim().is_empty() {
            return Err(xml_err(format!("text beside elements in <{}>", el.name)));
        }

        Ok(el)
    }
}

#[inline]
fn unescape_entities(input: &str) -> Result<String> {
    if memchr::memchr(b'&', input.as_bytes()).is_none() {
        return Ok(input.to_string());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        match entity {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            s if s.starts_with("#x") || s.starts_with("#X") => {
                let hex = &s[2..];
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| xml_err(format!("invalid hex entity '&{entity};'")))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| xml_err(format!("invalid unicode scalar '&{entity};'")))?;
                out.push(ch);
            }
            s if s.starts_with('#') => {
                let dec = &s[1..];
                let code = dec
                    .parse::<u32>()
                    .map_err(|_| xml_err(format!("invalid decimal entity '&{entity};'")))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| xml_err(format!("invalid unicode scalar '&{entity};'")))?;
                out.push(ch);
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Serializes an [`Element`] tree to a XOD XML document (PLAN-046 section 4.2).
pub fn write_xml(root: &Element) -> String {
    let mut out = String::with_capacity(256);
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    write_element(root, &mut out);
    out
}

fn write_element(el: &Element, out: &mut String) {
    out.push('<');
    out.push_str(&el.name);
    for (k, v) in &el.attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        escape_xml_attr(v, out);
        out.push('"');
    }
    if el.children.is_empty() && el.text.is_none() && !el.cdata {
        out.push_str(" />");
        return;
    }
    out.push('>');
    if !el.children.is_empty() {
        for c in &el.children {
            write_element(c, out);
        }
    } else if el.cdata {
        let text = el.text.as_deref().unwrap_or("");
        out.push_str("<![CDATA[");
        out.push_str(&text.replace("]]>", "]]]]><![CDATA[>"));
        out.push_str("]]>");
    } else if let Some(ref text) = el.text {
        escape_xml_text(text, out);
    }
    out.push_str("</");
    out.push_str(&el.name);
    out.push('>');
}

fn escape_xml_attr(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#xD;"),
            '\n' => out.push_str("&#xA;"),
            '\t' => out.push_str("&#x9;"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "&#x{:X};", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn escape_xml_text(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => {
                use std::fmt::Write;
                let _ = write!(out, "&#x{:X};", c as u32);
            }
            c => out.push(c),
        }
    }
}
