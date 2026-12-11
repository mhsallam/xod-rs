use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use crate::codec::{write_doc, write_i32_le, write_leb128_str, Encoding};
use crate::database::{Database, FieldValue, Row};
use crate::dom::Element;
use crate::error::Result;
use crate::index::{norm_key, ordinal_cmp, write_index_v2};
use crate::schema::{ColumnType, DatabaseColumnTypes, TableColumnTypes};
use crate::storage::WritableStorage;

/// Summary returned after writing a database.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WriteStats {
    pub encoding: Encoding,
    pub tables: usize,
    pub pages: usize,
    pub rows: usize,
    pub indexes: usize,
    pub bytes_written: usize,
}

/// Options for writing a database.
#[derive(Debug, Clone)]
pub struct WriteOptions {
    pub encoding: Encoding,
    pub page_size: usize,
    pub db_name: String,
    pub generation: i64,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            encoding: Encoding::Xml,
            page_size: 500,
            db_name: "app".to_string(),
            generation: 1,
        }
    }
}

/// Writes an opened [`Database`] into `target` in the chosen [`Encoding`] (`Xml`, `Json`, or `Binary`),
/// emitting `<Schema>` manifests and v2 `XIDX2` (`marker = -5`) index files.
pub fn write_database<W: WritableStorage>(
    db: &Database,
    target: &mut W,
    options: &WriteOptions,
    column_types: Option<&DatabaseColumnTypes>,
) -> Result<WriteStats> {
    let page_size = options.page_size.max(1);
    let mut bytes_written = 0usize;
    let mut total_pages = 0usize;
    let mut total_rows = 0usize;
    let mut total_indexes = 0usize;

    // Pre-assign stable page/row codes for every row so references stay valid even when re-paging.
    let mut row_codes: BTreeMap<(String, usize), String> = BTreeMap::new();
    let mut table_page_names: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (t_idx, (table_name, table)) in db.tables.iter().enumerate() {
        let mut pnames = Vec::new();
        let num_pages = table.rows.len().div_ceil(page_size);
        for p_idx in 0..num_pages {
            let page_code = format!("p{:04x}{:04x}", t_idx + 1, p_idx + 1);
            pnames.push(page_code.clone());
            let start = p_idx * page_size;
            let end = (start + page_size).min(table.rows.len());
            for (offset, r_idx) in (start..end).enumerate() {
                row_codes.insert(
                    (table_name.clone(), r_idx),
                    format!("{page_code}.r{}", offset + 1),
                );
            }
        }
        table_page_names.insert(table_name.clone(), pnames);
    }

    // 1. Write root <Database> document
    let mut db_root = Element::new("Database");
    db_root.set_attr("Format", options.encoding.format_attr());
    db_root.set_attr("Version", "2.2");
    for (k, v) in &db.attrs {
        if k != "Format" && k != "Version" {
            db_root.set_attr(k.clone(), v.clone());
        }
    }
    let root_filename = format!("{}.{}", options.db_name, options.encoding.root_extension());
    let db_bytes = write_doc(&db_root, options.encoding)?;
    bytes_written += db_bytes.len();
    target.write_file(&root_filename, &db_bytes)?;

    // 2. Write each table's .xtab, .xpag files, and .xidx (v2)
    for (table_name, table) in &db.tables {
        let mut table_root = Element::new("Table");
        let effective_types: Option<&TableColumnTypes> = column_types
            .and_then(|m| m.get(table_name))
            .or(table.manifest.as_ref());

        if let Some(types) = effective_types {
            table_root.children.push(build_schema_element(types));
        }

        let mut pages_el = Element::new("Pages");
        let pnames = &table_page_names[table_name];
        for (p_idx, page_code) in pnames.iter().enumerate() {
            let start = p_idx * page_size;
            let end = (start + page_size).min(table.rows.len());
            let page_file = format!("{page_code}.xpag");

            let mut page_ref = Element::new("Page");
            page_ref.set_attr("file", page_file.clone());
            page_ref.set_attr("count", (end - start).to_string());
            pages_el.children.push(page_ref);

            let mut page_doc = Element::new("TablePage");
            let mut rows_el = Element::new("Rows");
            for (offset, r_idx) in (start..end).enumerate() {
                let row = &table.rows[r_idx];
                let mut row_el = Element::new("Row");
                row_el.set_attr("code", format!("r{}", offset + 1));
                row_el
                    .children
                    .push(encode_row_entity(row, &row_codes));
                rows_el.children.push(row_el);
            }
            page_doc.children.push(rows_el);

            let page_bytes = write_doc(&page_doc, options.encoding)?;
            bytes_written += page_bytes.len();
            target.write_file(&page_file, &page_bytes)?;
            total_pages += 1;
            total_rows += end - start;
        }
        table_root.children.push(pages_el);

        let tab_bytes = write_doc(&table_root, options.encoding)?;
        bytes_written += tab_bytes.len();
        target.write_file(&format!("{table_name}.xtab"), &tab_bytes)?;

        // Write v2 XIDX2 index if this table had indexed properties and column types are known
        if let Some(orig_idx) = db.indexes.get(table_name) {
            if let Some(types) = effective_types {
                let mut props: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> =
                    BTreeMap::new();
                for prop_name in orig_idx.properties.keys() {
                    if let Some(col_type) = types.get(prop_name) {
                        let mut bucket: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                        for (r_idx, row) in table.rows.iter().enumerate() {
                            let val = extract_row_scalar(row, prop_name);
                            if let Some(k) = norm_key(col_type, val.as_deref(), 2)? {
                                let new_code = &row_codes[&(table_name.clone(), r_idx)];
                                bucket.entry(k).or_default().insert(new_code.clone());
                            }
                        }
                        props.insert(prop_name.clone(), bucket);
                    }
                }
                if !props.is_empty() {
                    let idx_bytes = write_index_v2(options.generation, "", &props);
                    bytes_written += idx_bytes.len();
                    target.write_file(&format!("{table_name}.xidx"), &idx_bytes)?;
                    total_indexes += 1;
                }
            }
        }
    }

    Ok(WriteStats {
        encoding: options.encoding,
        tables: db.tables.len(),
        pages: total_pages,
        rows: total_rows,
        indexes: total_indexes,
        bytes_written,
    })
}

fn build_schema_element(types: &TableColumnTypes) -> Element {
    let mut schema = Element::new("Schema");
    for (col_name, ct) in types {
        let mut col = Element::new("Column");
        col.set_attr("name", col_name.clone());
        match ct {
            ColumnType::Int => col.set_attr("type", "int64"),
            ColumnType::Decimal => col.set_attr("type", "decimal"),
            ColumnType::Double => col.set_attr("type", "float64"),
            ColumnType::Float => col.set_attr("type", "float32"),
            ColumnType::Bool => col.set_attr("type", "bool"),
            ColumnType::Char => col.set_attr("type", "char"),
            ColumnType::Text => col.set_attr("type", "text"),
            ColumnType::Uuid => col.set_attr("type", "uuid"),
            ColumnType::Enum(members) => {
                col.set_attr("type", "enum");
                for (mn, mv) in members {
                    let mut m = Element::new("Member");
                    m.set_attr("name", mn.clone());
                    m.set_attr("value", mv.to_string());
                    col.children.push(m);
                }
            }
            ColumnType::Other(s) => col.set_attr("type", s.clone()),
        }
        schema.children.push(col);
    }
    schema
}

fn encode_row_entity(row: &Row, row_codes: &BTreeMap<(String, usize), String>) -> Element {
    let mut entity = Element::new(row.element.clone());
    entity.attrs = row.attrs.clone();
    for (fname, fval) in &row.fields {
        let mut fe = Element::new(fname.clone());
        match fval {
            FieldValue::Null => {
                fe.set_attr("nil", "true");
            }
            FieldValue::Scalar(s) => {
                if !s.is_empty() {
                    fe.text = Some(s.clone());
                }
            }
            FieldValue::Cdata(s) => {
                fe.cdata = true;
                fe.text = Some(s.clone());
            }
            FieldValue::Encrypted { decrypted } => {
                if !decrypted.is_empty() {
                    fe.text = Some(decrypted.clone());
                }
            }
            FieldValue::Locked => {
                fe.set_attr("nil", "true");
            }
            FieldValue::List(items) => {
                fe.set_attr("collType", "list");
                for item in items {
                    let mut ie = Element::new("Item");
                    match item {
                        Some(s) if !s.is_empty() => ie.text = Some(s.clone()),
                        Some(_) => {}
                        None => ie.set_attr("nil", "true"),
                    }
                    fe.children.push(ie);
                }
            }
            FieldValue::Map(m) => {
                fe.set_attr("collType", "dictionary");
                if let Some(ref c) = m.comparer {
                    fe.set_attr("comparer", c.clone());
                }
                if let Some(ref c) = m.culture {
                    fe.set_attr("culture", c.clone());
                }
                if let Some(ref o) = m.options {
                    fe.set_attr("options", o.clone());
                }
                for (k, v) in &m.entries {
                    let mut ee = Element::new("Entry");
                    ee.set_attr("key", k.clone());
                    match v {
                        Some(s) if !s.is_empty() => ee.text = Some(s.clone()),
                        Some(_) => {}
                        None => ee.set_attr("nil", "true"),
                    }
                    fe.children.push(ee);
                }
            }
            FieldValue::SingleRef {
                ref_type,
                target,
                host_prop,
            } => {
                fe.set_attr("refType", ref_type.clone());
                if let Some(hp) = host_prop {
                    fe.set_attr("hostProp", hp.clone());
                }
                for (k, v) in &target.keys {
                    fe.set_attr(k.clone(), v.clone());
                }
                let code = &row_codes[&(target.table.clone(), target.row_index)];
                fe.text = Some(code.clone());
            }
            FieldValue::MultiRef { ref_type, targets } => {
                fe.set_attr("refType", ref_type.clone());
                fe.set_attr("collType", "list");
                for tgt in targets {
                    let mut ie = Element::new("Item");
                    for (k, v) in &tgt.keys {
                        ie.set_attr(k.clone(), v.clone());
                    }
                    let code = &row_codes[&(tgt.table.clone(), tgt.row_index)];
                    ie.text = Some(code.clone());
                    fe.children.push(ie);
                }
            }
        }
        entity.children.push(fe);
    }
    entity
}

fn extract_row_scalar(row: &Row, prop: &str) -> Option<String> {
    if let Some((_, fv)) = row.fields.iter().find(|(k, _)| k == prop) {
        return match fv {
            FieldValue::Null | FieldValue::Locked => None,
            FieldValue::Scalar(s) | FieldValue::Cdata(s) => Some(s.clone()),
            FieldValue::Encrypted { decrypted } => Some(decrypted.clone()),
            _ => None,
        };
    }
    row.attrs
        .iter()
        .find(|(k, _)| k == prop)
        .map(|(_, v)| v.clone())
}

/// Programmatic builder for creating new XOD databases directly in Rust (XML, JSON, or Binary)
/// with `<Schema>` manifests and v2 `XIDX2` indexes.
pub struct DatabaseBuilder {
    tables: BTreeMap<String, BuilderTable>,
}

struct BuilderTable {
    entity_name: String,
    schema: TableColumnTypes,
    indexed: Vec<String>,
    rows: Vec<Vec<(String, Option<String>)>>,
}

impl Default for DatabaseBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseBuilder {
    pub fn new() -> Self {
        Self {
            tables: BTreeMap::new(),
        }
    }

    pub fn define_table(
        &mut self,
        table_name: impl Into<String>,
        entity_name: impl Into<String>,
        schema: TableColumnTypes,
        indexed: Vec<String>,
    ) {
        self.tables.insert(
            table_name.into(),
            BuilderTable {
                entity_name: entity_name.into(),
                schema,
                indexed,
                rows: Vec::new(),
            },
        );
    }

    pub fn insert_row(&mut self, table_name: &str, fields: Vec<(String, Option<String>)>) {
        if let Some(t) = self.tables.get_mut(table_name) {
            t.rows.push(fields);
        }
    }

    pub fn write_to<W: WritableStorage>(
        &self,
        target: &mut W,
        options: &WriteOptions,
    ) -> Result<WriteStats> {
        let page_size = options.page_size.max(1);
        let mut bytes_written = 0usize;
        let mut total_pages = 0usize;
        let mut total_rows = 0usize;
        let mut total_indexes = 0usize;

        let mut db_root = Element::new("Database");
        db_root.set_attr("Format", options.encoding.format_attr());
        db_root.set_attr("Version", "2.2");
        let root_filename = format!("{}.{}", options.db_name, options.encoding.root_extension());
        let db_bytes = write_doc(&db_root, options.encoding)?;
        bytes_written += db_bytes.len();
        target.write_file(&root_filename, &db_bytes)?;

        for (t_idx, (table_name, table)) in self.tables.iter().enumerate() {
            let mut table_root = Element::new("Table");
            if !table.schema.is_empty() {
                table_root.children.push(build_schema_element(&table.schema));
            }
            let mut pages_el = Element::new("Pages");

            let mut idx_props: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> =
                BTreeMap::new();
            for prop in &table.indexed {
                idx_props.insert(prop.clone(), BTreeMap::new());
            }

            let num_pages = table.rows.len().div_ceil(page_size);
            let mut page_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
            let mut bin_raw: Vec<u8> = Vec::with_capacity(64 * 1024);

            for p_idx in 0..num_pages {
                let start = p_idx * page_size;
                let end = (start + page_size).min(table.rows.len());
                let page_code = format!("p{:04x}{:04x}", t_idx + 1, p_idx + 1);
                let page_file = format!("{page_code}.xpag");

                let mut page_ref = Element::new("Page");
                page_ref.set_attr("file", page_file.clone());
                page_ref.set_attr("count", (end - start).to_string());

                let mut page_ranges: BTreeMap<String, (String, String)> = BTreeMap::new();
                let slice = &table.rows[start..end];

                // Update indexes and per-page min/max ranges
                for (offset, row_fields) in slice.iter().enumerate() {
                    let full_code = format!("{page_code}.r{}", offset + 1);
                    for (k, v) in row_fields {
                        if let Some(bucket) = idx_props.get_mut(k) {
                            if let Some(ct) = table.schema.get(k) {
                                if let Some(nk) = norm_key(ct, v.as_deref(), 2)? {
                                    page_ranges
                                        .entry(k.clone())
                                        .and_modify(|(lo, hi)| {
                                            if ordinal_cmp(&nk, lo) == std::cmp::Ordering::Less {
                                                *lo = nk.clone();
                                            }
                                            if ordinal_cmp(&nk, hi) == std::cmp::Ordering::Greater {
                                                *hi = nk.clone();
                                            }
                                        })
                                        .or_insert_with(|| (nk.clone(), nk.clone()));
                                    bucket.entry(nk).or_default().insert(full_code.clone());
                                }
                            }
                        }
                    }
                }
                for (prop, (lo, hi)) in page_ranges {
                    let mut r_el = Element::new("Range");
                    r_el.set_attr("prop", prop);
                    r_el.set_attr("min", lo);
                    r_el.set_attr("max", hi);
                    page_ref.children.push(r_el);
                }
                pages_el.children.push(page_ref);

                // Zero-DOM streaming page serialization directly into reusable buffer!
                page_buf.clear();
                match options.encoding {
                    Encoding::Xml => {
                        stream_page_xml(&table.entity_name, slice, &mut page_buf);
                    }
                    Encoding::Json => {
                        stream_page_json(&table.entity_name, slice, &mut page_buf);
                    }
                    Encoding::Binary => {
                        bin_raw.clear();
                        stream_page_binary_raw(&table.entity_name, slice, &mut bin_raw);
                        page_buf.extend_from_slice(b"XODB");
                        page_buf.push(2u8);
                        {
                            let mut comp =
                                brotli::CompressorWriter::new(&mut page_buf, 4096, 4, 22);
                            comp.write_all(&bin_raw).map_err(|e| {
                                crate::error::XodError::Codec {
                                    encoding: "binary",
                                    message: format!("brotli compression failed: {e}"),
                                }
                            })?;
                            comp.flush().map_err(|e| crate::error::XodError::Codec {
                                encoding: "binary",
                                message: format!("brotli flush failed: {e}"),
                            })?;
                        }
                    }
                }

                bytes_written += page_buf.len();
                target.write_file(&page_file, &page_buf)?;
                total_pages += 1;
                total_rows += end - start;
            }
            table_root.children.push(pages_el);

            let tab_bytes = write_doc(&table_root, options.encoding)?;
            bytes_written += tab_bytes.len();
            target.write_file(&format!("{table_name}.xtab"), &tab_bytes)?;

            if !idx_props.is_empty() {
                let idx_bytes = write_index_v2(options.generation, "", &idx_props);
                bytes_written += idx_bytes.len();
                target.write_file(&format!("{table_name}.xidx"), &idx_bytes)?;
                total_indexes += 1;
            }
        }

        Ok(WriteStats {
            encoding: options.encoding,
            tables: self.tables.len(),
            pages: total_pages,
            rows: total_rows,
            indexes: total_indexes,
            bytes_written,
        })
    }
}

fn stream_page_xml(entity_name: &str, rows: &[Vec<(String, Option<String>)>], out: &mut Vec<u8>) {
    out.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<TablePage><Rows>");
    for (offset, row_fields) in rows.iter().enumerate() {
        let _ = write!(out, "<Row code=\"r{}\"><{entity_name}>", offset + 1);
        for (k, v) in row_fields {
            match v {
                None => {
                    out.push(b'<');
                    out.extend_from_slice(k.as_bytes());
                    out.extend_from_slice(b" nil=\"true\" />");
                }
                Some(s) if s.is_empty() => {
                    out.push(b'<');
                    out.extend_from_slice(k.as_bytes());
                    out.extend_from_slice(b" />");
                }
                Some(s) => {
                    out.push(b'<');
                    out.extend_from_slice(k.as_bytes());
                    out.push(b'>');
                    write_xml_escaped_bytes(s, out);
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(k.as_bytes());
                    out.push(b'>');
                }
            }
        }
        out.extend_from_slice(b"</");
        out.extend_from_slice(entity_name.as_bytes());
        out.extend_from_slice(b"></Row>");
    }
    out.extend_from_slice(b"</Rows></TablePage>");
}

fn write_xml_escaped_bytes(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let needs_escape = bytes
        .iter()
        .any(|&b| b == b'&' || b == b'<' || b == b'>' || b == b'\r' || (b < 0x20 && b != b'\n' && b != b'\t'));
    if !needs_escape {
        out.extend_from_slice(bytes);
        return;
    }
    for ch in s.chars() {
        match ch {
            '&' => out.extend_from_slice(b"&amp;"),
            '<' => out.extend_from_slice(b"&lt;"),
            '>' => out.extend_from_slice(b"&gt;"),
            '\r' => out.extend_from_slice(b"&#xD;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => {
                let _ = write!(out, "&#x{:X};", c as u32);
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
}

fn stream_page_json(entity_name: &str, rows: &[Vec<(String, Option<String>)>], out: &mut Vec<u8>) {
    out.extend_from_slice(
        b"{\"$root\":{\"$name\":\"TablePage\",\"$children\":[{\"$name\":\"Rows\",\"$children\":[",
    );
    for (offset, row_fields) in rows.iter().enumerate() {
        if offset > 0 {
            out.push(b',');
        }
        let _ = write!(
            out,
            "{{\"$name\":\"Row\",\"$attrs\":{{\"code\":\"r{}\"}},\"$children\":[{{\"$name\":",
            offset + 1
        );
        write_json_str(entity_name, out);
        out.extend_from_slice(b",\"$children\":[");
        for (fi, (k, v)) in row_fields.iter().enumerate() {
            if fi > 0 {
                out.push(b',');
            }
            out.extend_from_slice(b"{\"$name\":");
            write_json_str(k, out);
            match v {
                None => out.extend_from_slice(b",\"$attrs\":{\"nil\":\"true\"}}"),
                Some(s) if s.is_empty() => out.push(b'}'),
                Some(s) => {
                    out.extend_from_slice(b",\"$value\":");
                    write_json_str(s, out);
                    out.push(b'}');
                }
            }
        }
        out.extend_from_slice(b"]}]}");
    }
    out.extend_from_slice(b"]}]}}");
}

fn write_json_str(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    let bytes = s.as_bytes();
    if !bytes.iter().any(|&b| b == b'"' || b == b'\\' || b < 0x20) {
        out.extend_from_slice(bytes);
        out.push(b'"');
        return;
    }
    for ch in s.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

fn stream_page_binary_raw(
    entity_name: &str,
    rows: &[Vec<(String, Option<String>)>],
    out: &mut Vec<u8>,
) {
    out.push(1u8); // has_root
    write_leb128_str(out, "TablePage");
    write_i32_le(out, 0);
    write_i32_le(out, 1); // 1 child: Rows
    write_leb128_str(out, "Rows");
    write_i32_le(out, 0);
    write_i32_le(out, rows.len() as i32);

    let mut code_buf = String::with_capacity(16);
    for (offset, row_fields) in rows.iter().enumerate() {
        write_leb128_str(out, "Row");
        write_i32_le(out, 1); // 1 attr: code
        write_leb128_str(out, "code");
        code_buf.clear();
        {
            use std::fmt::Write as _;
            let _ = write!(&mut code_buf, "r{}", offset + 1);
        }
        write_leb128_str(out, &code_buf);
        write_i32_le(out, 1); // 1 child: entity

        write_leb128_str(out, entity_name);
        write_i32_le(out, 0);
        write_i32_le(out, row_fields.len() as i32);
        for (k, v) in row_fields {
            write_leb128_str(out, k);
            match v {
                None => {
                    write_i32_le(out, 1);
                    write_leb128_str(out, "nil");
                    write_leb128_str(out, "true");
                    write_i32_le(out, 0);
                    out.push(0u8); // empty
                }
                Some(s) if s.is_empty() => {
                    write_i32_le(out, 0);
                    write_i32_le(out, 0);
                    out.push(0u8); // empty
                }
                Some(s) => {
                    write_i32_le(out, 0);
                    write_i32_le(out, 0);
                    out.push(1u8); // text
                    write_leb128_str(out, s);
                }
            }
        }
    }
}
