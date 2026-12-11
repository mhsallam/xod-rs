use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::codec::{parse_doc, Encoding};
use crate::crypto::{FileUnwrapper, PropertyDecrypter};
use crate::database::{parse_page_meta, OpenOptions, PageMeta};
use crate::dom::Element;
use crate::error::{Result, XodError};
use crate::index::{norm_key, ordinal_cmp, read_index, TableIndex};
use crate::schema::{parse_schema_manifest, TableColumnTypes};
use crate::storage::StorageBackend;

/// Decoded scalar/raw row returned by [`LazyDatabase`] without loading unrelated pages.
#[derive(Debug, Clone)]
pub struct LazyRow {
    pub code: String,
    pub element: String,
    pub attrs: Vec<(String, String)>,
    pub fields: Vec<(String, Option<String>)>,
}

impl LazyRow {
    pub fn get(&self, col: &str) -> Option<&str> {
        if let Some((_, v)) = self
            .fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(col))
        {
            return v.as_deref();
        }
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(col))
            .map(|(_, v)| v.as_str())
    }
}

/// On-demand, page-skipping XOD reader that reads only `.xod` + `.xtab` + `.xidx` at open time
/// and loads individual `.xpag` files lazily as needed (PLAN-045 §10).
///
/// Ideal for large databases where point or range lookups touch only 1 or a few pages.
pub struct LazyDatabase<S: StorageBackend> {
    storage: S,
    unwrapper: RefCell<FileUnwrapper>,
    decrypter: PropertyDecrypter,
    allow_locked: bool,
    has_secret: bool,
    pub root_file: String,
    pub encoding: Encoding,
    pub tables: BTreeMap<String, LazyTableMeta>,
    pub indexes: BTreeMap<String, TableIndex>,
    page_cache: RefCell<BTreeMap<String, Vec<LazyRow>>>,
    pages_loaded_count: RefCell<usize>,
}

#[derive(Debug, Clone)]
pub struct LazyTableMeta {
    pub name: String,
    pub pages: Vec<PageMeta>,
    pub manifest: Option<TableColumnTypes>,
}

impl<S: StorageBackend> LazyDatabase<S> {
    /// Opens a database lazily: reads only the root document, `.xtab` manifests/page tables,
    /// and `.xidx` indexes — zero `.xpag` page files are read until queried.
    pub fn open(storage: S, options: OpenOptions<'_>) -> Result<Self> {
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
            .find(|f| {
                let l = f.to_ascii_lowercase();
                l.ends_with(".xod") || l.ends_with(".xodj") || l.ends_with(".xodb")
            })
            .cloned()
            .ok_or_else(|| {
                XodError::InvalidDatabase("no .xod/.xodj/.xodb root file found".to_string())
            })?;

        let mut unwrapper = FileUnwrapper::new(options.password);
        let db_raw = storage.read_file(&root_file)?;
        let db_plain = unwrapper.unwrap(&db_raw)?;
        let (encoding, db_root_opt) = parse_doc(&db_plain)?;
        let db_root = db_root_opt
            .ok_or_else(|| XodError::InvalidDatabase(format!("empty root: {root_file}")))?;
        if db_root.name != "Database" {
            return Err(XodError::InvalidDatabase(format!(
                "not a database file: {root_file}"
            )));
        }

        let decrypter = PropertyDecrypter::from_database_root(
            &db_root,
            options.password,
            options.application_key,
        )?;

        let mut tables = BTreeMap::new();
        for tf in files.iter().filter(|f| f.ends_with(".xtab")) {
            let name = tf.strip_suffix(".xtab").unwrap().to_string();
            let raw = storage.read_file(tf)?;
            let plain = unwrapper.unwrap(&raw)?;
            let (_, root_opt) = parse_doc(&plain)?;
            let root = root_opt
                .ok_or_else(|| XodError::InvalidDatabase(format!("empty table: {tf}")))?;
            let manifest = root.child("Schema").map(parse_schema_manifest);
            let pages_el = root
                .child("Pages")
                .ok_or_else(|| XodError::InvalidDatabase(format!("table {tf} missing <Pages>")))?;
            let pages = pages_el.children.iter().map(parse_page_meta).collect();
            tables.insert(
                name.clone(),
                LazyTableMeta {
                    name,
                    pages,
                    manifest,
                },
            );
        }

        let mut indexes = BTreeMap::new();
        for xf in files.iter().filter(|f| f.ends_with(".xidx")) {
            let name = xf.strip_suffix(".xidx").unwrap().to_string();
            let raw = storage.read_file(xf)?;
            let plain = unwrapper.unwrap(&raw)?;
            indexes.insert(name, read_index(xf, &plain)?);
        }

        Ok(Self {
            storage,
            unwrapper: RefCell::new(unwrapper),
            decrypter,
            allow_locked: options.allow_locked_properties,
            has_secret: options.password.is_some() || options.application_key.is_some(),
            root_file,
            encoding,
            tables,
            indexes,
            page_cache: RefCell::new(BTreeMap::new()),
            pages_loaded_count: RefCell::new(0),
        })
    }

    /// Number of `.xpag` page files actually read from storage so far.
    pub fn pages_loaded(&self) -> usize {
        *self.pages_loaded_count.borrow()
    }

    /// Clears the in-memory page cache to bound memory usage.
    pub fn clear_cache(&self) {
        self.page_cache.borrow_mut().clear();
    }

    /// Point lookup on an indexed property: reads ONLY the `.xpag` file(s) containing matching rows.
    pub fn find_by_index(
        &self,
        table_name: &str,
        prop: &str,
        value_text: &str,
    ) -> Result<Vec<LazyRow>> {
        let full_name = self.resolve_table(table_name)?;
        let meta = &self.tables[&full_name];
        if let (Some(idx), Some(manifest)) = (self.indexes.get(&full_name), meta.manifest.as_ref())
        {
            if let (Some((prop_key, bucket)), Some(col_type)) = (
                idx.properties
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(prop)),
                manifest
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(prop))
                    .map(|(_, t)| t),
            ) {
                let _ = prop_key;
                if let Some(nk) = norm_key(col_type, Some(value_text), idx.version)? {
                    if let Some(codes) = bucket.get(&nk) {
                        return self.load_rows_by_codes(codes);
                    }
                    return Ok(Vec::new());
                }
            }
        }
        // Fallback: scan only pages whose `.xtab` range does not exclude `value_text`.
        self.scan_table_filtered(&full_name, prop, Some(value_text), Some(value_text))
    }

    /// Inclusive range lookup `[min_text, max_text]` on an indexed or range-tracked property,
    /// skipping every `.xpag` file that cannot contain a match.
    pub fn range_by_index(
        &self,
        table_name: &str,
        prop: &str,
        min_text: Option<&str>,
        max_text: Option<&str>,
    ) -> Result<Vec<LazyRow>> {
        let full_name = self.resolve_table(table_name)?;
        let meta = &self.tables[&full_name];
        if let (Some(idx), Some(manifest)) = (self.indexes.get(&full_name), meta.manifest.as_ref())
        {
            if let (Some((_, bucket)), Some(col_type)) = (
                idx.properties
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(prop)),
                manifest
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(prop))
                    .map(|(_, t)| t),
            ) {
                let lo = match min_text {
                    Some(s) => norm_key(col_type, Some(s), idx.version)?,
                    None => None,
                };
                let hi = match max_text {
                    Some(s) => norm_key(col_type, Some(s), idx.version)?,
                    None => None,
                };
                let mut codes = BTreeSet::new();
                for (k, set) in bucket {
                    if lo
                        .as_deref()
                        .is_some_and(|l| ordinal_cmp(k, l) == Ordering::Less)
                    {
                        continue;
                    }
                    if hi
                        .as_deref()
                        .is_some_and(|h| ordinal_cmp(k, h) == Ordering::Greater)
                    {
                        continue;
                    }
                    codes.extend(set.iter().cloned());
                }
                return self.load_rows_by_codes(&codes);
            }
        }
        self.scan_table_filtered(&full_name, prop, min_text, max_text)
    }

    fn resolve_table(&self, name: &str) -> Result<String> {
        if let Some(k) = self.tables.keys().find(|k| k.eq_ignore_ascii_case(name)) {
            return Ok(k.clone());
        }
        let matches: Vec<&String> = self
            .tables
            .keys()
            .filter(|k| {
                k.rsplit('.')
                    .next()
                    .unwrap_or(k.as_str())
                    .eq_ignore_ascii_case(name)
            })
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => Err(XodError::InvalidDatabase(format!("no table named '{name}'"))),
            _ => Err(XodError::InvalidDatabase(format!(
                "ambiguous table '{name}'"
            ))),
        }
    }

    fn scan_table_filtered(
        &self,
        table_name: &str,
        prop: &str,
        min_text: Option<&str>,
        max_text: Option<&str>,
    ) -> Result<Vec<LazyRow>> {
        let meta = &self.tables[table_name];
        let col_type = meta.manifest.as_ref().and_then(|m| {
            m.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(prop))
                .map(|(_, t)| t)
        });
        let lo_key = match (col_type, min_text) {
            (Some(ct), Some(s)) => norm_key(ct, Some(s), 2)?,
            _ => None,
        };
        let hi_key = match (col_type, max_text) {
            (Some(ct), Some(s)) => norm_key(ct, Some(s), 2)?,
            _ => None,
        };

        let mut out = Vec::new();
        for pm in &meta.pages {
            // Skip page if `.xtab` carries a `<Range>` for `prop` that does not overlap `[lo_key, hi_key]`.
            if let Some((pmin, pmax)) = pm.ranges.get(prop) {
                if hi_key
                    .as_deref()
                    .is_some_and(|h| ordinal_cmp(pmin, h) == Ordering::Greater)
                {
                    continue;
                }
                if lo_key
                    .as_deref()
                    .is_some_and(|l| ordinal_cmp(pmax, l) == Ordering::Less)
                {
                    continue;
                }
            }
            for row in self.load_page(&pm.file)? {
                let raw = row.get(prop);
                let ok = match (col_type, raw) {
                    (Some(ct), Some(v)) => {
                        let k = norm_key(ct, Some(v), 2)?;
                        let ge = lo_key.as_deref().map_or(true, |l| {
                            k.as_deref()
                                .is_some_and(|kv| ordinal_cmp(kv, l) != Ordering::Less)
                        });
                        let le = hi_key.as_deref().map_or(true, |h| {
                            k.as_deref()
                                .is_some_and(|kv| ordinal_cmp(kv, h) != Ordering::Greater)
                        });
                        ge && le
                    }
                    (_, Some(v)) => {
                        let ge = min_text.map_or(true, |l| ordinal_cmp(v, l) != Ordering::Less);
                        let le = max_text.map_or(true, |h| ordinal_cmp(v, h) != Ordering::Greater);
                        ge && le
                    }
                    _ => false,
                };
                if ok {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    fn load_rows_by_codes(&self, codes: &BTreeSet<String>) -> Result<Vec<LazyRow>> {
        // Group requested codes by `.xpag` filename so each needed page is read at most once.
        let mut by_page: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for code in codes {
            if let Some((page_code, _)) = code.split_once('.') {
                by_page
                    .entry(format!("{page_code}.xpag"))
                    .or_default()
                    .insert(code.as_str());
            }
        }
        let mut out = Vec::with_capacity(codes.len());
        for (page_file, wanted) in by_page {
            for row in self.load_page(&page_file)? {
                if wanted.contains(row.code.as_str()) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    /// Loads (and caches) a single `.xpag` file.
    pub fn load_page(&self, page_file: &str) -> Result<Vec<LazyRow>> {
        if let Some(cached) = self.page_cache.borrow().get(page_file) {
            return Ok(cached.clone());
        }
        let page_code = page_file.strip_suffix(".xpag").unwrap_or(page_file);
        let raw = self.storage.read_file(page_file)?;
        let plain = self.unwrapper.borrow_mut().unwrap(&raw)?;
        let (_, root_opt) = parse_doc(&plain)?;
        let root = root_opt
            .ok_or_else(|| XodError::InvalidDatabase(format!("empty page: {page_file}")))?;
        let rows_el = root
            .child("Rows")
            .ok_or_else(|| XodError::InvalidDatabase(format!("page {page_file} missing <Rows>")))?;

        let mut rows = Vec::with_capacity(rows_el.children.len());
        for row_el in &rows_el.children {
            let row_code = row_el.attr("code").unwrap_or("");
            let Some(ent) = row_el.children.first() else {
                continue;
            };
            let mut fields = Vec::with_capacity(ent.children.len());
            for f in &ent.children {
                fields.push((f.name.clone(), self.decode_lazy_scalar(f)?));
            }
            rows.push(LazyRow {
                code: format!("{page_code}.{row_code}"),
                element: ent.name.clone(),
                attrs: ent.attrs.clone(),
                fields,
            });
        }
        *self.pages_loaded_count.borrow_mut() += 1;
        self.page_cache
            .borrow_mut()
            .insert(page_file.to_string(), rows.clone());
        Ok(rows)
    }

    fn decode_lazy_scalar(&self, f: &Element) -> Result<Option<String>> {
        if f.attr("nil") == Some("true") {
            return Ok(None);
        }
        let text = f.text.clone().unwrap_or_default();
        if text.starts_with("enc:aes256") {
            if self.allow_locked {
                if !self.has_secret {
                    return Ok(None);
                }
                return Ok(self.decrypter.decrypt(&text).ok());
            }
            return Ok(Some(self.decrypter.decrypt(&text)?));
        }
        Ok(Some(text))
    }
}
