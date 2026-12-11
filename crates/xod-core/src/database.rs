use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};

use crate::codec::{parse_doc, Encoding};
use crate::crypto::{FileUnwrapper, PropertyDecrypter};
use crate::dom::Element;
use crate::error::{Result, XodError};
use crate::index::{norm_key, read_index, TableIndex};
use crate::schema::{parse_schema_manifest, ColumnType, DatabaseColumnTypes, TableColumnTypes};
use crate::storage::StorageBackend;

/// Options for opening a XOD database.
#[derive(Debug, Default, Clone)]
pub struct OpenOptions<'a> {
    /// Whole-database password (also used for password-protected `[Crypto(AES256)]` keys).
    pub password: Option<&'a str>,
    /// Application-managed property key for `[Crypto(AES256)]` when no database password is set.
    pub application_key: Option<&'a str>,
    /// When true, `[Crypto(AES256)]` properties that cannot be decrypted are stored as
    /// [`FieldValue::Locked`] instead of failing `Database::open` (used by SQL `XQ008`).
    pub allow_locked_properties: bool,
}

/// High-level summary of an opened database.
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseStats {
    pub root_file: String,
    pub encoding: Encoding,
    pub database_attrs: BTreeMap<String, String>,
    pub tables: BTreeMap<String, TableStats>,
    pub total_rows: usize,
    pub index_count: usize,
    pub secret_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableStats {
    pub rows: usize,
    pub pages: usize,
    pub has_schema_manifest: bool,
    pub indexed_properties: usize,
}

/// Result of verifying all `.xidx` files against page rows.
#[derive(Debug, Clone, Serialize)]
pub struct VerificationReport {
    pub total_rows: usize,
    pub index_entries: usize,
    pub index_versions: Vec<u8>,
    pub index_markers: Vec<i32>,
    pub problems: Vec<String>,
}

impl VerificationReport {
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Resolved reference target (`table` + zero-based `row` index within that table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRef {
    pub table: String,
    pub row_index: usize,
    pub keys: Vec<(String, String)>,
}

/// Decoded map field value, preserving optional `StoredComparer` attributes (PLAN-099).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapValue {
    pub entries: Vec<(String, Option<String>)>,
    pub comparer: Option<String>,
    pub culture: Option<String>,
    pub options: Option<String>,
}

/// Decoded value of one entity field element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Null,
    Scalar(String),
    Cdata(String),
    Encrypted {
        decrypted: String,
    },
    /// Encrypted `[Crypto(AES256)]` value opened without the key (`allow_locked_properties = true`).
    Locked,
    List(Vec<Option<String>>),
    Map(MapValue),
    SingleRef {
        ref_type: String,
        target: RowRef,
        host_prop: Option<String>,
    },
    MultiRef {
        ref_type: String,
        targets: Vec<RowRef>,
    },
}

/// One decoded row in a table.
#[derive(Debug, Clone)]
pub struct Row {
    pub code: String,
    pub element: String,
    pub attrs: Vec<(String, String)>,
    pub fields: Vec<(String, FieldValue)>,
}

/// Metadata for one `.xpag` page as recorded in a table's `.xtab` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageMeta {
    pub file: String,
    pub count: Option<usize>,
    /// Optional per-property `(min_key, max_key)` bounds recorded by XOD 2.1+ for page skipping.
    pub ranges: BTreeMap<String, (String, String)>,
}

/// One decoded table.
#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub pages: usize,
    pub page_metas: Vec<PageMeta>,
    pub rows: Vec<Row>,
    pub manifest: Option<TableColumnTypes>,
    code_to_index: HashMap<String, usize>,
}

impl Table {
    /// Looks up a row's zero-based index in `rows` by its `"page.row"` code in O(1).
    pub fn row_index_by_code(&self, code: &str) -> Option<usize> {
        self.code_to_index.get(code).copied()
    }
}

/// An opened, read-only XOD database.
#[derive(Debug)]
pub struct Database {
    pub root_file: String,
    pub encoding: Encoding,
    pub attrs: Vec<(String, String)>,
    pub tables: BTreeMap<String, Table>,
    pub indexes: BTreeMap<String, TableIndex>,
    pub secrets: Vec<String>,
}

impl Database {
    /// Opens and decodes an entire XOD database from any [`StorageBackend`].
    pub fn open<S: StorageBackend>(storage: &S, options: OpenOptions<'_>) -> Result<Self> {
        let mut files = storage.list_files()?;
        files.sort();

        if storage.exists("transaction.xwal") {
            return Err(XodError::RecoveryRequired(
                "a journal (transaction.xwal) is present: recover first".to_string(),
            ));
        }
        if files.iter().any(|f| f.ends_with(".xpwlog")) {
            return Err(XodError::RecoveryRequired(
                "a password change record (.xpwlog) is present: recover first".to_string(),
            ));
        }

        let root_file = files
            .iter()
            .find(|f| is_db_root_file(f))
            .cloned()
            .ok_or_else(|| {
                XodError::InvalidDatabase("no .xod/.xodj/.xodb root file found".to_string())
            })?;

        let mut unwrapper = FileUnwrapper::new(options.password);
        let db_raw = storage.read_file(&root_file)?;
        let db_plain = unwrapper.unwrap(&db_raw)?;
        let (encoding, db_root_opt) = parse_doc(&db_plain)?;
        let db_root = db_root_opt.ok_or_else(|| {
            XodError::InvalidDatabase(format!("empty root document: {root_file}"))
        })?;
        if db_root.name != "Database" {
            return Err(XodError::InvalidDatabase(format!(
                "not a database file: {root_file} (root element <{}>)",
                db_root.name
            )));
        }

        let decrypter = PropertyDecrypter::from_database_root(
            &db_root,
            options.password,
            options.application_key,
        )?;

        // Phase 1: read all tables & raw page rows so every row code is known before resolving refs.
        struct RawRow {
            code: String,
            element: String,
            attrs: Vec<(String, String)>,
            field_elements: Vec<Element>,
        }
        struct RawTable {
            pages: usize,
            page_metas: Vec<PageMeta>,
            manifest: Option<TableColumnTypes>,
            rows: Vec<RawRow>,
            code_to_index: HashMap<String, usize>,
        }

        let mut raw_tables: Vec<(String, RawTable)> = Vec::new();

        for tf in files.iter().filter(|f| f.ends_with(".xtab")) {
            let table_name = tf.strip_suffix(".xtab").unwrap().to_string();

            let t_raw = storage.read_file(tf)?;
            let t_plain = unwrapper.unwrap(&t_raw)?;
            let (_, t_root_opt) = parse_doc(&t_plain)?;
            let t_root = t_root_opt.ok_or_else(|| {
                XodError::InvalidDatabase(format!("empty table document: {tf}"))
            })?;

            let manifest = t_root.child("Schema").map(parse_schema_manifest);
            let pages_elm = t_root.child("Pages").ok_or_else(|| {
                XodError::InvalidDatabase(format!("table {tf} missing <Pages>"))
            })?;

            let mut page_metas = Vec::with_capacity(pages_elm.children.len());
            let mut estimated_rows = 0usize;
            for page in &pages_elm.children {
                let pm = parse_page_meta(page);
                estimated_rows += pm.count.unwrap_or(0);
                page_metas.push(pm);
            }
            let page_count = page_metas.len();
            let mut rows = Vec::with_capacity(estimated_rows);
            let mut code_to_index = HashMap::with_capacity(estimated_rows);

            for pm in &page_metas {
                if pm.file.is_empty() {
                    return Err(XodError::InvalidDatabase(format!(
                        "table {tf} has <Page> without file attr"
                    )));
                }
                let page_file = pm.file.as_str();
                let page_code = page_file.strip_suffix(".xpag").unwrap_or(page_file);
                let p_raw = storage.read_file(page_file)?;
                let p_plain = unwrapper.unwrap(&p_raw)?;
                let (_, p_root_opt) = parse_doc(&p_plain)?;
                let p_root = p_root_opt.ok_or_else(|| {
                    XodError::InvalidDatabase(format!("empty page document: {page_file}"))
                })?;
                let rows_elm = p_root
                    .children
                    .into_iter()
                    .find(|c| c.name == "Rows")
                    .ok_or_else(|| {
                        XodError::InvalidDatabase(format!("page {page_file} missing <Rows>"))
                    })?;
                for row_elm in rows_elm.children {
                    let row_code = row_elm.attr("code").unwrap_or("");
                    let mut full_code = String::with_capacity(page_code.len() + 1 + row_code.len());
                    full_code.push_str(page_code);
                    full_code.push('.');
                    full_code.push_str(row_code);
                    let mut entity_iter = row_elm.children.into_iter();
                    let entity = entity_iter.next().ok_or_else(|| {
                        XodError::InvalidDatabase(format!(
                            "row {full_code} in {page_file} has no entity element"
                        ))
                    })?;
                    let idx = rows.len();
                    code_to_index.insert(full_code.clone(), idx);
                    rows.push(RawRow {
                        code: full_code,
                        element: entity.name,
                        attrs: entity.attrs,
                        field_elements: entity.children,
                    });
                }
            }

            raw_tables.push((
                table_name,
                RawTable {
                    pages: page_count,
                    page_metas,
                    manifest,
                    rows,
                    code_to_index,
                },
            ));
        }

        // Phase 2: decode all fields, decrypting properties and resolving references (by move, zero clones).
        // Separate per-table `code_to_index` maps first so ref resolution borrows them while rows are moved.
        let mut table_code_maps: Vec<(String, HashMap<String, usize>)> =
            Vec::with_capacity(raw_tables.len());
        let mut raw_rows_list = Vec::with_capacity(raw_tables.len());
        for (tname, rt) in raw_tables {
            table_code_maps.push((tname.clone(), rt.code_to_index));
            raw_rows_list.push((tname, rt.pages, rt.page_metas, rt.manifest, rt.rows));
        }

        let mut tables = BTreeMap::new();
        let mut secrets = Vec::new();
        let allow_locked = options.allow_locked_properties;
        let has_secret = options.password.is_some() || options.application_key.is_some();

        let mut decoded_all = Vec::with_capacity(raw_rows_list.len());
        for (table_name, pages, page_metas, manifest, raw_rows) in raw_rows_list {
            let mut decoded_rows = Vec::with_capacity(raw_rows.len());
            for rr in raw_rows {
                let mut fields = Vec::with_capacity(rr.field_elements.len());
                for f in rr.field_elements {
                    let (fname, val) = decode_field_owned(
                        f,
                        &table_code_maps,
                        &decrypter,
                        &mut secrets,
                        allow_locked,
                        has_secret,
                    )?;
                    fields.push((fname, val));
                }
                decoded_rows.push(Row {
                    code: rr.code,
                    element: rr.element,
                    attrs: rr.attrs,
                    fields,
                });
            }
            decoded_all.push((table_name, pages, page_metas, manifest, decoded_rows));
        }
        for ((table_name, pages, page_metas, manifest, decoded_rows), (_, code_to_index)) in
            decoded_all.into_iter().zip(table_code_maps.into_iter())
        {
            tables.insert(
                table_name.clone(),
                Table {
                    name: table_name,
                    pages,
                    page_metas,
                    rows: decoded_rows,
                    manifest,
                    code_to_index,
                },
            );
        }
        secrets.sort();

        // Phase 3: read all `.xidx` index files.
        let mut indexes = BTreeMap::new();
        for xf in files.iter().filter(|f| f.ends_with(".xidx")) {
            let table_name = xf.strip_suffix(".xidx").unwrap().to_string();
            let raw = storage.read_file(xf)?;
            let plain = unwrapper.unwrap(&raw)?;
            let idx = read_index(xf, &plain)?;
            indexes.insert(table_name, idx);
        }

        Ok(Self {
            root_file,
            encoding,
            attrs: db_root.attrs,
            tables,
            indexes,
            secrets,
        })
    }

    /// Executes a XOD SQL `SELECT` (or `EXPLAIN SELECT`) query against this database (PLAN-045).
    pub fn query(
        &self,
        sql: &str,
        schema: Option<&crate::sql::types::DatabaseSqlSchema>,
    ) -> std::result::Result<crate::sql::SqlResult, crate::sql::SqlError> {
        crate::sql::execute_sql(self, sql, schema)
    }

    /// Executes a XOD SQL query with explicit [`QueryOptions`](crate::sql::QueryOptions)
    /// (bound parameters, schema override, clock).
    pub fn query_with_options(
        &self,
        sql: &str,
        options: crate::sql::QueryOptions<'_>,
    ) -> std::result::Result<crate::sql::SqlResult, crate::sql::SqlError> {
        crate::sql::execute_sql_with_options(self, sql, options)
    }

    /// Returns high-level statistics for this database.
    pub fn stats(&self) -> DatabaseStats {
        let mut tables_stats = BTreeMap::new();
        let mut total_rows = 0usize;
        for (name, table) in &self.tables {
            total_rows += table.rows.len();
            let indexed_properties = self
                .indexes
                .get(name)
                .map(|i| i.properties.len())
                .unwrap_or(0);
            tables_stats.insert(
                name.clone(),
                TableStats {
                    rows: table.rows.len(),
                    pages: table.pages,
                    has_schema_manifest: table.manifest.is_some(),
                    indexed_properties,
                },
            );
        }
        let database_attrs = self.attrs.iter().cloned().collect();
        DatabaseStats {
            root_file: self.root_file.clone(),
            encoding: self.encoding,
            database_attrs,
            tables: tables_stats,
            total_rows,
            index_count: self.indexes.len(),
            secret_count: self.secrets.len(),
        }
    }

    /// Verifies that every `.xidx` file agrees exactly with the table pages.
    ///
    /// Column types are taken from `override_types` first, falling back to each
    /// table's `<Schema>` manifest when present.
    pub fn verify_indexes(&self, override_types: Option<&DatabaseColumnTypes>) -> VerificationReport {
        let mut problems = Vec::new();
        let mut versions = BTreeSet::new();
        let mut markers = BTreeSet::new();
        let mut index_entries = 0usize;

        for (table_name, idx) in &self.indexes {
            versions.insert(idx.version);
            if let Some(m) = idx.marker {
                markers.insert(m);
            }
            let table = self.tables.get(table_name);
            for (prop, got) in &idx.properties {
                let col_type = override_types
                    .and_then(|m| m.get(table_name))
                    .and_then(|t| t.get(prop))
                    .or_else(|| {
                        table
                            .and_then(|t| t.manifest.as_ref())
                            .and_then(|m| m.get(prop))
                    });

                let Some(col_type) = col_type else {
                    problems.push(format!(
                        "{table_name}.{prop}: no column type in manifest or override types"
                    ));
                    continue;
                };

                let mut want: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                if let Some(table) = table {
                    for row in &table.rows {
                        let raw_val: Option<&str> = if let Some((_, fv)) =
                            row.fields.iter().find(|(k, _)| k == prop)
                        {
                            match fv {
                                FieldValue::Null | FieldValue::Locked => None,
                                FieldValue::Scalar(s) | FieldValue::Cdata(s) => Some(s.as_str()),
                                FieldValue::Encrypted { decrypted } => Some(decrypted.as_str()),
                                _ => Some(""),
                            }
                        } else {
                            row.attrs
                                .iter()
                                .find(|(k, _)| k == prop)
                                .map(|(_, v)| v.as_str())
                        };
                        match norm_key(col_type, raw_val, idx.version) {
                            Ok(Some(k)) => {
                                want.entry(k).or_default().insert(row.code.clone());
                            }
                            Ok(None) => {}
                            Err(e) => {
                                problems.push(format!("{table_name}.{prop}: {e}"));
                            }
                        }
                    }
                }

                if want != *got {
                    problems.push(format!(
                        "{table_name}.{prop}: index entries disagree with page rows (index has {} keys, pages have {} keys)",
                        got.len(),
                        want.len()
                    ));
                }
                index_entries += got.len();
            }
        }

        let total_rows = self.tables.values().map(|t| t.rows.len()).sum();
        VerificationReport {
            total_rows,
            index_entries,
            index_versions: versions.into_iter().collect(),
            index_markers: markers.into_iter().collect(),
            problems,
        }
    }

    /// Serializes the database content into the exact JSON schema used by
    /// `conformance/format/content*.json`.
    pub fn to_conformance_json(&self, override_types: Option<&DatabaseColumnTypes>) -> JsonValue {
        let mut root = JsonMap::new();
        for (table_name, table) in &self.tables {
            let mut rows_json = Vec::with_capacity(table.rows.len());
            for row in &table.rows {
                let mut attrs_map = JsonMap::new();
                for (k, v) in &row.attrs {
                    let col_type = self.resolve_col_type(table_name, k, override_types);
                    attrs_map.insert(k.clone(), JsonValue::String(canonical_scalar(col_type, v)));
                }
                let mut fields_map = JsonMap::new();
                for (k, v) in &row.fields {
                    let col_type = self.resolve_col_type(table_name, k, override_types);
                    fields_map.insert(k.clone(), field_to_conformance_json(col_type, v));
                }
                rows_json.push(json!({
                    "element": row.element,
                    "attrs": attrs_map,
                    "fields": fields_map,
                }));
            }
            root.insert(table_name.clone(), JsonValue::Array(rows_json));
        }
        JsonValue::Object(root)
    }

    fn resolve_col_type<'a>(
        &'a self,
        table_name: &str,
        col_name: &str,
        override_types: Option<&'a DatabaseColumnTypes>,
    ) -> Option<&'a ColumnType> {
        override_types
            .and_then(|m| m.get(table_name))
            .and_then(|t| t.get(col_name))
            .or_else(|| {
                self.tables
                    .get(table_name)
                    .and_then(|t| t.manifest.as_ref())
                    .and_then(|m| m.get(col_name))
            })
    }
}

pub(crate) fn parse_page_meta(page: &Element) -> PageMeta {
    let file = page.attr("file").unwrap_or("").to_string();
    let count = page.attr("count").and_then(|s| s.parse::<usize>().ok());
    let mut ranges = BTreeMap::new();
    for r in page.children_named("Range") {
        if let (Some(prop), Some(min), Some(max)) = (
            r.attr("prop").or_else(|| r.attr("name")),
            r.attr("min"),
            r.attr("max"),
        ) {
            ranges.insert(prop.to_string(), (min.to_string(), max.to_string()));
        }
    }
    PageMeta {
        file,
        count,
        ranges,
    }
}

fn is_db_root_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xod") || lower.ends_with(".xodj") || lower.ends_with(".xodb")
}

fn resolve_ref(
    code: &str,
    keys: Vec<(String, String)>,
    table_code_maps: &[(String, HashMap<String, usize>)],
) -> Result<RowRef> {
    for (table, map) in table_code_maps {
        if let Some(&row_index) = map.get(code) {
            return Ok(RowRef {
                table: table.clone(),
                row_index,
                keys,
            });
        }
    }
    Err(XodError::DanglingReference(code.to_string()))
}

fn decode_field_owned(
    f: Element,
    table_code_maps: &[(String, HashMap<String, usize>)],
    decrypter: &PropertyDecrypter,
    secrets: &mut Vec<String>,
    allow_locked: bool,
    has_secret: bool,
) -> Result<(String, FieldValue)> {
    // Fast path: plain scalar element with no attributes (the overwhelming majority of fields!)
    if f.attrs.is_empty() {
        let text = f.text.unwrap_or_default();
        if f.cdata {
            return Ok((f.name, FieldValue::Cdata(text)));
        }
        if text.starts_with("enc:aes256") {
            if allow_locked {
                if !has_secret {
                    return Ok((f.name, FieldValue::Locked));
                }
                return match decrypter.decrypt(&text) {
                    Ok(decrypted) => {
                        secrets.push(decrypted.clone());
                        Ok((f.name, FieldValue::Encrypted { decrypted }))
                    }
                    Err(_) => Ok((f.name, FieldValue::Locked)),
                };
            }
            let decrypted = decrypter.decrypt(&text)?;
            secrets.push(decrypted.clone());
            return Ok((f.name, FieldValue::Encrypted { decrypted }));
        }
        return Ok((f.name, FieldValue::Scalar(text)));
    }

    if let Some(ref_type) = f.attr("refType").map(str::to_string) {
        if f.attr("collType").is_some() {
            let mut targets = Vec::with_capacity(f.children.len());
            for child in f.children {
                let code = child.text.as_deref().unwrap_or("");
                targets.push(resolve_ref(code, child.attrs, table_code_maps)?);
            }
            return Ok((
                f.name,
                FieldValue::MultiRef { ref_type, targets },
            ));
        }
        let host_prop = f.attr("hostProp").map(str::to_string);
        let keys: Vec<(String, String)> = f
            .attrs
            .into_iter()
            .filter(|(k, _)| k != "refType" && k != "hostProp")
            .collect();
        let code = f.text.as_deref().unwrap_or("");
        let target = resolve_ref(code, keys, table_code_maps)?;
        return Ok((
            f.name,
            FieldValue::SingleRef {
                ref_type,
                target,
                host_prop,
            },
        ));
    }

    if let Some(coll_type) = f.attr("collType") {
        let is_dict = coll_type == "dictionary";
        let comparer = f.attr("comparer").map(str::to_string);
        let culture = f.attr("culture").map(str::to_string);
        let options = f.attr("options").map(str::to_string);
        if is_dict {
            let mut entries = Vec::with_capacity(f.children.len());
            for c in f.children {
                let is_nil = c.attr("nil") == Some("true");
                let key = c.attr("key").unwrap_or("").to_string();
                let val = if is_nil {
                    None
                } else {
                    Some(c.text.unwrap_or_default())
                };
                entries.push((key, val));
            }
            return Ok((
                f.name,
                FieldValue::Map(MapValue {
                    entries,
                    comparer,
                    culture,
                    options,
                }),
            ));
        }
        let items = f
            .children
            .into_iter()
            .map(|c| {
                if c.attr("nil") == Some("true") {
                    None
                } else {
                    Some(c.text.unwrap_or_default())
                }
            })
            .collect();
        return Ok((f.name, FieldValue::List(items)));
    }

    if f.attr("nil") == Some("true") {
        return Ok((f.name, FieldValue::Null));
    }

    let text = f.text.unwrap_or_default();
    if f.cdata {
        return Ok((f.name, FieldValue::Cdata(text)));
    }
    if text.starts_with("enc:aes256") {
        if allow_locked {
            if !has_secret {
                return Ok((f.name, FieldValue::Locked));
            }
            return match decrypter.decrypt(&text) {
                Ok(decrypted) => {
                    secrets.push(decrypted.clone());
                    Ok((f.name, FieldValue::Encrypted { decrypted }))
                }
                Err(_) => Ok((f.name, FieldValue::Locked)),
            };
        }
        let decrypted = decrypter.decrypt(&text)?;
        secrets.push(decrypted.clone());
        return Ok((f.name, FieldValue::Encrypted { decrypted }));
    }

    Ok((f.name, FieldValue::Scalar(text)))
}

fn canonical_scalar(col_type: Option<&ColumnType>, value: &str) -> String {
    if matches!(col_type, Some(ColumnType::Bool)) {
        value.to_ascii_lowercase()
    } else {
        value.to_string()
    }
}

fn ref_to_json(r: &RowRef) -> JsonValue {
    let mut keys = JsonMap::new();
    for (k, v) in &r.keys {
        keys.insert(k.clone(), JsonValue::String(v.clone()));
    }
    json!({
        "table": r.table,
        "row": r.row_index,
        "keys": keys,
    })
}

fn field_to_conformance_json(col_type: Option<&ColumnType>, val: &FieldValue) -> JsonValue {
    match val {
        FieldValue::Null => JsonValue::Null,
        FieldValue::Scalar(s) => JsonValue::String(canonical_scalar(col_type, s)),
        FieldValue::Cdata(s) => json!({ "cdata": s }),
        FieldValue::Encrypted { .. } | FieldValue::Locked => {
            JsonValue::String("enc:aes256:<ciphertext>".to_string())
        }
        FieldValue::List(items) => {
            let arr: Vec<JsonValue> = items
                .iter()
                .map(|o| match o {
                    Some(s) => JsonValue::String(s.clone()),
                    None => JsonValue::Null,
                })
                .collect();
            json!({ "list": arr })
        }
        FieldValue::Map(m) => {
            let mut map = JsonMap::new();
            for (k, v) in &m.entries {
                map.insert(
                    k.clone(),
                    match v {
                        Some(s) => JsonValue::String(s.clone()),
                        None => JsonValue::Null,
                    },
                );
            }
            json!({ "map": map })
        }
        FieldValue::SingleRef {
            ref_type,
            target,
            host_prop,
        } => {
            let mut obj = JsonMap::new();
            obj.insert(ref_type.clone(), ref_to_json(target));
            if let Some(hp) = host_prop {
                obj.insert("hostProp".to_string(), JsonValue::String(hp.clone()));
            }
            JsonValue::Object(obj)
        }
        FieldValue::MultiRef { ref_type, targets } => {
            let mut obj = JsonMap::new();
            obj.insert(
                ref_type.clone(),
                JsonValue::Array(targets.iter().map(ref_to_json).collect()),
            );
            JsonValue::Object(obj)
        }
    }
}
