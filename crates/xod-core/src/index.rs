use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::codec::{
    parse_doc, read_i32_le, read_i64_le, read_leb128_str, write_i32_le, write_i64_le,
    write_leb128_str,
};
use crate::error::{Result, XodError};
use crate::schema::ColumnType;

const XIDX2_HEADER: &[u8] = b"XIDX2:<TableIndex>\n";

/// Storage form of a `.xidx` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexForm {
    Binary,
    Document,
}

/// Decoded contents of a single `<table>.xidx` file (PLAN-046 section 8).
#[derive(Debug, Clone)]
pub struct TableIndex {
    /// `property_name -> normalized_key -> set of row codes ("page.row")`.
    pub properties: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    pub form: IndexForm,
    /// Key normalization version: `1` (2.0.x) or `2` (2.1+).
    pub version: u8,
    pub zone: String,
    pub marker: Option<i32>,
}

/// UTF-16 code unit ordering, matching .NET `StringComparer.Ordinal` and JS `<`.
pub fn ordinal_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Reads and validates a decrypted `.xidx` file (binary `XIDX2` or document `TableIndex`/`TableIndex2`).
pub fn read_index(file: &str, raw: &[u8]) -> Result<TableIndex> {
    let idx_err = |msg: String| XodError::Index {
        file: file.to_string(),
        message: msg,
    };

    let mut properties: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();

    if !raw.starts_with(XIDX2_HEADER) {
        let (_, root_opt) = parse_doc(raw)?;
        let doc = root_opt.ok_or_else(|| idx_err("empty index document".to_string()))?;
        let version = match doc.name.as_str() {
            "TableIndex" => 1,
            "TableIndex2" => 2,
            other => {
                return Err(idx_err(format!(
                    "neither XIDX2 nor a TableIndex document (got <{other}>)"
                )));
            }
        };
        for pr in &doc.children {
            let prop_name = pr
                .attr("name")
                .ok_or_else(|| idx_err("index Property element missing name".to_string()))?
                .to_string();
            let bucket = properties.entry(prop_name).or_default();
            for entry in &pr.children {
                let key = entry
                    .attr("key")
                    .ok_or_else(|| idx_err("index entry missing key".to_string()))?
                    .to_string();
                let codes = entry.attr("codes").unwrap_or("");
                let set = bucket.entry(key).or_default();
                for code in codes.split(',') {
                    if !code.is_empty() {
                        set.insert(code.to_string());
                    }
                }
            }
        }
        return Ok(TableIndex {
            properties,
            form: IndexForm::Document,
            version,
            zone: doc.attr("zone").unwrap_or("").to_string(),
            marker: None,
        });
    }

    let mut pos = XIDX2_HEADER.len();
    let marker = read_i32_le(raw, &mut pos, "xidx2")?;
    if !(-5..=-2).contains(&marker) {
        return Err(idx_err(format!(
            "an unframed snapshot (marker {marker}, not produced by 2.0 or later)"
        )));
    }
    if marker == -5 {
        let generation = read_i64_le(raw, &mut pos, "xidx2")?;
        if generation == 0 {
            return Err(idx_err("a generation of 0".to_string()));
        }
    }
    let zone = if marker <= -4 {
        read_leb128_str(raw, &mut pos, "xidx2")?
    } else {
        String::new()
    };

    let prop_count = read_i32_le(raw, &mut pos, "xidx2")?;
    if prop_count < 0 {
        return Err(idx_err(format!("negative property count {prop_count}")));
    }
    for _ in 0..prop_count {
        let prop = read_leb128_str(raw, &mut pos, "xidx2")?;
        let entries = read_i32_le(raw, &mut pos, "xidx2")?;
        let min = read_leb128_str(raw, &mut pos, "xidx2")?;
        let max = read_leb128_str(raw, &mut pos, "xidx2")?;
        let len = read_i32_le(raw, &mut pos, "xidx2")?;
        if len < 0 {
            return Err(idx_err(format!("{prop}: negative block length {len}")));
        }
        let end = pos
            .checked_add(len as usize)
            .ok_or_else(|| idx_err(format!("{prop}: block length overflow")))?;
        if end > raw.len() {
            return Err(idx_err(format!("{prop}: block extends past EOF")));
        }

        let bucket = properties.entry(prop.clone()).or_default();
        let mut seen: i32 = 0;
        let mut lo: Option<String> = None;
        let mut hi: Option<String> = None;

        while pos < end {
            let k = read_leb128_str(raw, &mut pos, "xidx2")?;
            let code_count = read_i32_le(raw, &mut pos, "xidx2")?;
            if code_count < 0 {
                return Err(idx_err(format!("{prop}: negative code count {code_count}")));
            }
            let set = bucket.entry(k.clone()).or_default();
            for _ in 0..code_count {
                let code = read_leb128_str(raw, &mut pos, "xidx2")?;
                set.insert(code);
            }
            seen += 1;
            if lo
                .as_deref()
                .map_or(true, |cur| ordinal_cmp(&k, cur) == Ordering::Less)
            {
                lo = Some(k.clone());
            }
            if hi
                .as_deref()
                .map_or(true, |cur| ordinal_cmp(&k, cur) == Ordering::Greater)
            {
                hi = Some(k);
            }
        }
        if pos != end {
            return Err(idx_err(format!("{prop}: block did not end on boundary")));
        }
        if seen != entries
            || (entries > 0
                && (lo.as_deref() != Some(min.as_str()) || hi.as_deref() != Some(max.as_str())))
        {
            return Err(idx_err(format!(
                "{prop}: block header disagrees with its entries"
            )));
        }
    }

    let mut last_end = pos;
    while pos < raw.len() {
        let op = raw[pos];
        pos += 1;
        let prop = read_leb128_str(raw, &mut pos, "xidx2")?;
        let key = read_leb128_str(raw, &mut pos, "xidx2")?;
        let code = read_leb128_str(raw, &mut pos, "xidx2")?;
        match op {
            1 => {
                properties
                    .entry(prop)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .insert(code);
            }
            2 => {
                if !prop.is_empty() {
                    if let Some(bucket) = properties.get_mut(&prop) {
                        if let Some(set) = bucket.get_mut(&key) {
                            set.remove(&code);
                        }
                    }
                } else {
                    for bucket in properties.values_mut() {
                        for set in bucket.values_mut() {
                            set.remove(&code);
                        }
                    }
                }
            }
            3 => {
                last_end = pos;
            }
            other => return Err(idx_err(format!("unknown delta log op {other}"))),
        }
    }

    if marker != -2 && last_end != raw.len() {
        return Err(idx_err(
            "log not closed by an end-of-flush record".to_string(),
        ));
    }

    for bucket in properties.values_mut() {
        bucket.retain(|_, set| !set.is_empty());
    }

    Ok(TableIndex {
        properties,
        form: IndexForm::Binary,
        version: if marker <= -4 { 2 } else { 1 },
        zone,
        marker: Some(marker),
    })
}

/// Writes a v2 `XIDX2` binary index (`marker = -5`, PLAN-046 section 8.1).
///
/// `generation` must be non-zero. Every property block is framed with exact `entries`,
/// `min`, `max`, and byte length, and the file ends with an op-3 end-of-flush record.
pub fn write_index_v2(
    generation: i64,
    zone: &str,
    properties: &BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
) -> Vec<u8> {
    let generation = if generation == 0 { 1 } else { generation };
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(XIDX2_HEADER);
    write_i32_le(&mut out, -5);
    write_i64_le(&mut out, generation);
    write_leb128_str(&mut out, zone);
    write_i32_le(&mut out, properties.len() as i32);

    for (prop, bucket) in properties {
        let mut keys: Vec<&String> = bucket
            .iter()
            .filter(|(_, codes)| !codes.is_empty())
            .map(|(k, _)| k)
            .collect();
        keys.sort_by(|a, b| ordinal_cmp(a, b));

        let mut block = Vec::new();
        for k in &keys {
            let codes = &bucket[*k];
            write_leb128_str(&mut block, k);
            write_i32_le(&mut block, codes.len() as i32);
            for code in codes {
                write_leb128_str(&mut block, code);
            }
        }

        let min = keys.first().map(|s| s.as_str()).unwrap_or("");
        let max = keys.last().map(|s| s.as_str()).unwrap_or("");

        write_leb128_str(&mut out, prop);
        write_i32_le(&mut out, keys.len() as i32);
        write_leb128_str(&mut out, min);
        write_leb128_str(&mut out, max);
        write_i32_le(&mut out, block.len() as i32);
        out.extend_from_slice(&block);
    }

    // End-of-flush record (op = 3, empty prop/key/code)
    out.push(3u8);
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    out
}

/// One incremental mutation record for an `XIDX2` delta log (PLAN-046 section 8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexDeltaOp {
    /// op = 1: add `(prop, normalized_key, row_code)`.
    Add {
        prop: String,
        key: String,
        code: String,
    },
    /// op = 2: remove `(prop, normalized_key, row_code)`.
    Remove {
        prop: String,
        key: String,
        code: String,
    },
    /// op = 2 with empty prop: remove `row_code` from every bucket in the table index.
    RemoveAllForCode { code: String },
}

/// Encodes incremental delta records followed by a closing op-3 end-of-flush record,
/// suitable for appending directly onto an existing `XIDX2` (`marker = -5`) index file.
pub fn encode_index_delta(ops: &[IndexDeltaOp]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ops.len() * 32 + 4);
    for op in ops {
        match op {
            IndexDeltaOp::Add { prop, key, code } => {
                out.push(1u8);
                write_leb128_str(&mut out, prop);
                write_leb128_str(&mut out, key);
                write_leb128_str(&mut out, code);
            }
            IndexDeltaOp::Remove { prop, key, code } => {
                out.push(2u8);
                write_leb128_str(&mut out, prop);
                write_leb128_str(&mut out, key);
                write_leb128_str(&mut out, code);
            }
            IndexDeltaOp::RemoveAllForCode { code } => {
                out.push(2u8);
                write_leb128_str(&mut out, "");
                write_leb128_str(&mut out, "");
                write_leb128_str(&mut out, code);
            }
        }
    }
    // Closing end-of-flush record (op = 3)
    out.push(3u8);
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    out
}

/// Normalizes a scalar property value into its index key (PLAN-046 section 8.3).
pub fn norm_key(col_type: &ColumnType, text: Option<&str>, version: u8) -> Result<Option<String>> {
    let Some(text) = text else {
        return Ok(None);
    };
    if version == 2 {
        key_v2(col_type, text)
    } else {
        key_v1(col_type, text)
    }
}

const TWO_63: i128 = 1i128 << 63;

fn key_v2(col_type: &ColumnType, text: &str) -> Result<Option<String>> {
    match col_type {
        ColumnType::Int => {
            let v: i128 = text.parse().map_err(|_| XodError::Index {
                file: "norm_key".to_string(),
                message: format!("invalid integer '{text}'"),
            })?;
            let shifted = v + TWO_63;
            Ok(Some(format!("{shifted:020}")))
        }
        ColumnType::Char => {
            let mut units = text.encode_utf16();
            let first = units.next();
            if first.is_none() || units.next().is_some() {
                return Err(XodError::Index {
                    file: "norm_key".to_string(),
                    message: format!("a char of {} UTF-16 units: {text:?}", text.encode_utf16().count()),
                });
            }
            let shifted = (first.unwrap() as i128) + TWO_63;
            Ok(Some(format!("{shifted:020}")))
        }
        ColumnType::Enum(map) => {
            let mut v: i128 = 0;
            for part in text.split(',').map(str::trim) {
                if let Ok(n) = part.parse::<i128>() {
                    v |= n;
                } else if let Some(&mv) = map.get(part) {
                    v |= mv as i128;
                } else {
                    return Err(XodError::Index {
                        file: "norm_key".to_string(),
                        message: format!("enum value '{part}' is not in column types"),
                    });
                }
            }
            let shifted = v + TWO_63;
            Ok(Some(format!("{shifted:020}")))
        }
        ColumnType::Decimal => Ok(Some(decimal_key_v2(text))),
        ColumnType::Double | ColumnType::Float => {
            let mut d: f64 = if *col_type == ColumnType::Float {
                let f: f32 = text.parse().map_err(|_| XodError::Index {
                    file: "norm_key".to_string(),
                    message: format!("invalid float '{text}'"),
                })?;
                f as f64
            } else {
                text.parse().map_err(|_| XodError::Index {
                    file: "norm_key".to_string(),
                    message: format!("invalid double '{text}'"),
                })?
            };
            if d.is_nan() {
                return Ok(None);
            }
            if d == 0.0 {
                d = 0.0; // -0.0 -> +0.0
            }
            let bits = d.to_bits();
            let flipped = if (bits & (1u64 << 63)) != 0 {
                !bits
            } else {
                bits | (1u64 << 63)
            };
            Ok(Some(format!("{flipped:020}")))
        }
        ColumnType::Text | ColumnType::Uuid => Ok(Some(text.to_string())),
        ColumnType::Bool => Ok(Some(
            if text.eq_ignore_ascii_case("true") {
                "1"
            } else {
                "0"
            }
            .to_string(),
        )),
        other => Err(XodError::Index {
            file: "norm_key".to_string(),
            message: format!("no v2 key rule for type {other:?}"),
        }),
    }
}

fn decimal_key_v2(text: &str) -> String {
    let (neg, rest) = match text.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, text),
    };
    let (ip, fp) = rest.split_once('.').unwrap_or((rest, ""));
    let mut all = String::with_capacity(ip.len() + fp.len());
    all.push_str(ip);
    all.push_str(fp);
    let Some(lead) = all.bytes().position(|b| (b'1'..=b'9').contains(&b)) else {
        return "1".to_string();
    };
    let digits = all[lead..].trim_end_matches('0');
    let e = (ip.len() as i32) - (lead as i32) - 1;
    if !neg {
        format!("2{:02}{digits}", e + 50)
    } else {
        let comp: String = digits
            .bytes()
            .map(|b| (b'0' + (9 - (b - b'0'))) as char)
            .collect();
        format!("0{:02}{comp}~", 50 - e)
    }
}

fn key_v1(col_type: &ColumnType, text: &str) -> Result<Option<String>> {
    match col_type {
        ColumnType::Enum(_)
        | ColumnType::Text
        | ColumnType::Uuid
        | ColumnType::Char
        | ColumnType::Bool => Ok(Some(text.to_string())),
        ColumnType::Int | ColumnType::Decimal => {
            let (neg, rest) = match text.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, text),
            };
            let (ip, fp) = rest.split_once('.').unwrap_or((rest, ""));
            let mut scaled_str = String::with_capacity(ip.len() + 8);
            scaled_str.push_str(ip);
            let fp_bytes = fp.as_bytes();
            for i in 0..8 {
                let ch = fp_bytes.get(i).copied().unwrap_or(b'0') as char;
                scaled_str.push(ch);
            }
            let mut scaled: i128 = scaled_str.parse().map_err(|_| XodError::Index {
                file: "norm_key".to_string(),
                message: format!("invalid v1 number '{text}'"),
            })?;
            if fp_bytes.len() > 8 && fp_bytes[8] >= b'5' {
                scaled += 1;
            }
            if neg {
                scaled = -scaled;
            }
            const SHIFT: i128 = 100_000_000_000_000_000_000_000_000; // 10^26
            let shifted = SHIFT + scaled;
            let digits = format!("{shifted:027}");
            Ok(Some(format!("{}.{}", &digits[..19], &digits[19..])))
        }
        other => Err(XodError::Index {
            file: "norm_key".to_string(),
            message: format!("no v1 key rule for type {other:?}"),
        }),
    }
}
