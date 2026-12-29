use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::{Arc, RwLock};

use crate::codec::{
    parse_doc, read_i32_le, read_i64_le, read_leb128_str, write_doc, write_i32_le, write_i64_le,
    write_leb128_str, Encoding,
};
use crate::database::{FieldValue, Row};
use crate::dom::Element;
use crate::engine::{DurabilityMode, TableSpec};
use crate::entity::XodEntity;
use crate::error::{Result, XodError};
use crate::index::{encode_index_delta, norm_key, ordinal_cmp, IndexDeltaOp};
use crate::schema::ColumnType;
use crate::storage::{StorageBackend, WritableStorage};

const XIDX2_HEADER: &[u8] = b"XIDX2:<TableIndex>\n";
const TWO_63: i128 = 1i128 << 63;

/// Compact 8-byte pointer to a row inside a [`PagedEngine`] table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowLoc {
    pub page_idx: u32,
    pub row_num: u32,
}

/// Decoded row stored inside a [`PagedEngine`] page, with column values ordered by [`TableSpec::columns`].
#[derive(Debug, Clone)]
pub struct PagedRow {
    pub row_num: u32,
    pub values: Vec<Option<String>>,
}

impl PagedRow {
    #[inline]
    pub fn get(&self, col_idx: usize) -> Option<&str> {
        self.values.get(col_idx).and_then(|v| v.as_deref())
    }
}

/// Configuration for [`PagedEngine`].
#[derive(Debug, Clone)]
pub struct PagedOptions {
    pub db_name: String,
    pub encoding: Encoding,
    /// Target uncompressed page size in bytes (default 512 KB, matching .NET XOD's `DatabaseOptions.PageSize`).
    pub page_size_bytes: usize,
    pub durability: DurabilityMode,
}

impl Default for PagedOptions {
    fn default() -> Self {
        Self {
            db_name: "app".to_string(),
            encoding: Encoding::Xml,
            page_size_bytes: 524_288,
            durability: DurabilityMode::Buffered,
        }
    }
}

struct LoadedPage {
    rows: Vec<PagedRow>,
    by_num: HashMap<u32, usize>,
}

struct PageSlot {
    page_code: String,
    file: String,
    row_count: usize,
    approx_bytes: usize,
    next_row_num: u32,
    loaded: Option<LoadedPage>,
    dirty: bool,
}

enum IndexBucket {
    IntUnique(HashMap<i64, RowLoc>),
    IntMulti(HashMap<i64, Vec<RowLoc>>),
    StrUnique(HashMap<String, RowLoc>),
    StrMulti(HashMap<String, Vec<RowLoc>>),
}

struct ColumnIndex {
    col_idx: usize,
    col_name: String,
    col_type: ColumnType,
    bucket: IndexBucket,
}

struct PagedTable {
    table_id: u32,
    spec: TableSpec,
    pk_col_idx: Option<usize>,
    pk_is_int: bool,
    autonumber: i64,
    pages: Vec<Arc<RwLock<PageSlot>>>,
    page_code_to_idx: HashMap<String, u32>,
    next_page_num: u32,
    indexes: Vec<ColumnIndex>,
    col_to_index_pos: HashMap<usize, usize>,
    has_xidx_on_disk: bool,
    needs_full_xidx_rewrite: bool,
    pending_deltas: Vec<IndexDeltaOp>,
    tab_dirty: bool,
    /// Raw `.xidx` bytes kept on open until `register_table` supplies the `TableSpec`.
    deferred_xidx_raw: Option<Vec<u8>>,
}

/// Lazy-loading, page-cached, multi-reader / single-writer XOD storage engine.
///
/// Opens existing databases by reading only the root document, `.xtab` table manifests,
/// and binary `XIDX2` indexes — individual `.xpag` files are loaded on demand and cached
/// behind per-page `RwLock`s so concurrent readers never block each other or contend with
/// updates on other pages.
pub struct PagedEngine<S: StorageBackend + WritableStorage + Send + Sync> {
    storage: RwLock<S>,
    options: PagedOptions,
    root_file: String,
    root_dirty: RwLock<bool>,
    tables: RwLock<HashMap<String, Arc<RwLock<PagedTable>>>>,
    next_table_id: RwLock<u32>,
}

impl<S: StorageBackend + WritableStorage + Send + Sync> PagedEngine<S> {
    /// Opens an existing database lazily (without parsing `.xpag` files) or initializes a new one.
    pub fn open_or_create(storage: S, mut options: PagedOptions) -> Result<Self> {
        let files = storage.list_files()?;
        let existing_root = files
            .iter()
            .find(|f| {
                let l = f.to_ascii_lowercase();
                l.ends_with(".xod") || l.ends_with(".xodj") || l.ends_with(".xodb")
            })
            .cloned();

        if let Some(root_file) = existing_root {
            let db_raw = storage.read_file(&root_file)?;
            let (detected_enc, db_root_opt) = parse_doc(&db_raw)?;
            options.encoding = detected_enc;
            let db_root = db_root_opt
                .ok_or_else(|| XodError::InvalidDatabase(format!("empty root: {root_file}")))?;
            if db_root.name != "Database" {
                return Err(XodError::InvalidDatabase(format!(
                    "not a database file: {root_file}"
                )));
            }

            let mut tables_map = HashMap::new();
            let mut next_tid = 1u32;
            let mut sorted_files = files;
            sorted_files.sort();

            for tf in sorted_files.iter().filter(|f| f.ends_with(".xtab")) {
                let table_name = tf.strip_suffix(".xtab").unwrap().to_string();
                let t_raw = storage.read_file(tf)?;
                let (_, t_root_opt) = parse_doc(&t_raw)?;
                let t_root = t_root_opt
                    .ok_or_else(|| XodError::InvalidDatabase(format!("empty table: {tf}")))?;

                let autonumber = t_root
                    .child("Autonumber")
                    .and_then(|a| a.attr("value"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);

                let pages_el = t_root.child("Pages").ok_or_else(|| {
                    XodError::InvalidDatabase(format!("table {tf} missing <Pages>"))
                })?;

                let mut pages = Vec::with_capacity(pages_el.children.len());
                let mut page_code_to_idx = HashMap::with_capacity(pages_el.children.len());
                let mut max_page_num = 0u32;
                let mut parsed_table_id = next_tid;

                for (idx, page_ref) in pages_el.children.iter().enumerate() {
                    let file = page_ref.attr("file").unwrap_or("").to_string();
                    let page_code = file.strip_suffix(".xpag").unwrap_or(&file).to_string();
                    let count = page_ref
                        .attr("count")
                        .and_then(|c| c.parse::<usize>().ok())
                        .unwrap_or(0);

                    if page_code.len() == 9 && page_code.starts_with('p') {
                        if let Ok(tid) = u32::from_str_radix(&page_code[1..5], 16) {
                            parsed_table_id = tid;
                        }
                        if let Ok(pnum) = u32::from_str_radix(&page_code[5..9], 16) {
                            max_page_num = max_page_num.max(pnum);
                        }
                    } else {
                        max_page_num = max_page_num.max((idx + 1) as u32);
                    }

                    page_code_to_idx.insert(page_code.clone(), idx as u32);
                    pages.push(Arc::new(RwLock::new(PageSlot {
                        page_code,
                        file,
                        row_count: count,
                        approx_bytes: 0,
                        next_row_num: (count as u32) + 1,
                        loaded: None,
                        dirty: false,
                    })));
                }

                let xidx_name = format!("{table_name}.xidx");
                let deferred_xidx_raw = if storage.exists(&xidx_name) {
                    Some(storage.read_file(&xidx_name)?)
                } else {
                    None
                };
                let has_xidx = deferred_xidx_raw.is_some();

                let tid = parsed_table_id.max(1);
                next_tid = next_tid.max(tid + 1);

                let entity_name = table_name
                    .rsplit('.')
                    .next()
                    .unwrap_or(&table_name)
                    .to_string();

                let ptable = PagedTable {
                    table_id: tid,
                    spec: TableSpec {
                        table_name: table_name.clone(),
                        entity_name,
                        columns: Vec::new(),
                        cascades: Vec::new(),
                    },
                    pk_col_idx: None,
                    pk_is_int: false,
                    autonumber,
                    pages,
                    page_code_to_idx,
                    next_page_num: max_page_num + 1,
                    indexes: Vec::new(),
                    col_to_index_pos: HashMap::new(),
                    has_xidx_on_disk: has_xidx,
                    needs_full_xidx_rewrite: false,
                    pending_deltas: Vec::new(),
                    tab_dirty: false,
                    deferred_xidx_raw,
                };
                tables_map.insert(table_name, Arc::new(RwLock::new(ptable)));
            }

            Ok(Self {
                storage: RwLock::new(storage),
                options,
                root_file,
                root_dirty: RwLock::new(false),
                tables: RwLock::new(tables_map),
                next_table_id: RwLock::new(next_tid),
            })
        } else {
            let root_file = format!("{}.{}", options.db_name, options.encoding.root_extension());
            let engine = Self {
                storage: RwLock::new(storage),
                options,
                root_file,
                root_dirty: RwLock::new(true),
                tables: RwLock::new(HashMap::new()),
                next_table_id: RwLock::new(1),
            };
            engine.flush()?;
            Ok(engine)
        }
    }

    /// Registers a table schema and indexes. If the table already exists on disk, hydrates its
    /// compact in-memory indexes directly from the `.xidx` file without loading `.xpag` files.
    pub fn register_table(&self, spec: TableSpec) -> Result<()> {
        let tname = spec.table_name.clone();
        let mut tables = self.tables.write().unwrap();

        let (pk_col_idx, pk_is_int, indexes, col_to_index_pos) = build_table_indexes(&spec);

        if let Some(existing_arc) = tables.get(&tname).cloned() {
            let mut tbl = existing_arc.write().unwrap();
            tbl.spec = spec;
            tbl.pk_col_idx = pk_col_idx;
            tbl.pk_is_int = pk_is_int;
            tbl.indexes = indexes;
            tbl.col_to_index_pos = col_to_index_pos;

            if let Some(raw) = tbl.deferred_xidx_raw.take() {
                let page_map = tbl.page_code_to_idx.clone();
                parse_xidx_into_table(&raw, &page_map, &mut tbl.indexes)?;
            }
            return Ok(());
        }

        let mut next_tid = self.next_table_id.write().unwrap();
        let tid = *next_tid;
        *next_tid += 1;

        let has_indexes = !indexes.is_empty();
        let ptable = PagedTable {
            table_id: tid,
            spec,
            pk_col_idx,
            pk_is_int,
            autonumber: 0,
            pages: Vec::new(),
            page_code_to_idx: HashMap::new(),
            next_page_num: 1,
            indexes,
            col_to_index_pos,
            has_xidx_on_disk: false,
            needs_full_xidx_rewrite: has_indexes,
            pending_deltas: Vec::new(),
            tab_dirty: true,
            deferred_xidx_raw: None,
        };
        tables.insert(tname, Arc::new(RwLock::new(ptable)));
        Ok(())
    }

    fn get_table_arc(&self, table: &str) -> Result<Arc<RwLock<PagedTable>>> {
        let tables = self.tables.read().unwrap();
        tables
            .get(table)
            .cloned()
            .ok_or_else(|| XodError::InvalidDatabase(format!("table '{table}' not registered")))
    }

    /// Ensures the table for entity `T` exists and has its schema & indexes hydrated.
    ///
    /// - Fast path (already registered & hydrated): acquires only shared read locks.
    /// - Existing table on disk: hydrates its `.xidx` indexes lazily without loading `.xpag` files.
    /// - New table: registers `T::table_spec()`.
    fn ensure_entity_table<T: XodEntity>(&self) -> Result<Arc<RwLock<PagedTable>>> {
        let tname = T::table_name();
        {
            let tables = self.tables.read().unwrap();
            if let Some(arc) = tables.get(tname) {
                if !arc.read().unwrap().spec.columns.is_empty() {
                    return Ok(arc.clone());
                }
            }
        }

        let spec = T::table_spec();
        let mut tables = self.tables.write().unwrap();
        if let Some(existing_arc) = tables.get(tname).cloned() {
            let mut tbl = existing_arc.write().unwrap();
            if !tbl.spec.columns.is_empty() {
                return Ok(existing_arc.clone());
            }
            self.hydrate_table_locked(&mut tbl, spec)?;
            return Ok(existing_arc.clone());
        }

        let (pk_col_idx, pk_is_int, indexes, col_to_index_pos) = build_table_indexes(&spec);
        let mut next_tid = self.next_table_id.write().unwrap();
        let tid = *next_tid;
        *next_tid += 1;

        let has_indexes = !indexes.is_empty();
        let arc = Arc::new(RwLock::new(PagedTable {
            table_id: tid,
            spec,
            pk_col_idx,
            pk_is_int,
            autonumber: 0,
            pages: Vec::new(),
            page_code_to_idx: HashMap::new(),
            next_page_num: 1,
            indexes,
            col_to_index_pos,
            has_xidx_on_disk: false,
            needs_full_xidx_rewrite: has_indexes,
            pending_deltas: Vec::new(),
            tab_dirty: true,
            deferred_xidx_raw: None,
        }));
        tables.insert(tname.to_string(), arc.clone());
        Ok(arc)
    }

    /// Returns the table for entity `T` if it already exists, hydrating its schema & indexes lazily
    /// on first access without creating a new table when absent.
    fn get_or_hydrate_entity_table<T: XodEntity>(&self) -> Result<Option<Arc<RwLock<PagedTable>>>> {
        let tname = T::table_name();
        {
            let tables = self.tables.read().unwrap();
            let Some(arc) = tables.get(tname) else {
                return Ok(None);
            };
            if !arc.read().unwrap().spec.columns.is_empty() {
                return Ok(Some(arc.clone()));
            }
        }

        let spec = T::table_spec();
        let tables = self.tables.read().unwrap();
        let Some(existing_arc) = tables.get(tname).cloned() else {
            return Ok(None);
        };
        drop(tables);

        let mut tbl = existing_arc.write().unwrap();
        if tbl.spec.columns.is_empty() {
            self.hydrate_table_locked(&mut tbl, spec)?;
        }
        Ok(Some(existing_arc.clone()))
    }

    fn hydrate_table_locked(&self, tbl: &mut PagedTable, spec: TableSpec) -> Result<()> {
        let (pk_col_idx, pk_is_int, indexes, col_to_index_pos) = build_table_indexes(&spec);
        tbl.spec = spec;
        tbl.pk_col_idx = pk_col_idx;
        tbl.pk_is_int = pk_is_int;
        tbl.indexes = indexes;
        tbl.col_to_index_pos = col_to_index_pos;

        if let Some(raw) = tbl.deferred_xidx_raw.take() {
            let page_map = tbl.page_code_to_idx.clone();
            parse_xidx_into_table(&raw, &page_map, &mut tbl.indexes)?;
        } else if !tbl.has_xidx_on_disk && !tbl.pages.is_empty() && !tbl.indexes.is_empty() {
            // Legacy table without an .xidx file: rebuild indexes from existing pages.
            let encoding = self.options.encoding;
            let pages = tbl.pages.clone();
            for (pidx, page_arc) in pages.iter().enumerate() {
                self.ensure_page_loaded(page_arc, &tbl.spec, encoding)?;
                let slot = page_arc.read().unwrap();
                if let Some(lp) = &slot.loaded {
                    for row in &lp.rows {
                        let loc = RowLoc {
                            page_idx: pidx as u32,
                            row_num: row.row_num,
                        };
                        for idx in &mut tbl.indexes {
                            if let Some(val) = row.values.get(idx.col_idx).and_then(|v| v.as_deref())
                            {
                                insert_into_bucket(
                                    &mut idx.bucket,
                                    &idx.col_type,
                                    val,
                                    loc,
                                    &idx.col_name,
                                )?;
                            }
                        }
                    }
                }
            }
            tbl.needs_full_xidx_rewrite = true;
        }
        Ok(())
    }

    // =========================================================================
    // Typed XodEntity API (auto-registering, interior-mutable, thread-safe)
    // =========================================================================

    /// Inserts a strongly-typed [`XodEntity`], auto-registering its table on first use.
    ///
    /// Returns the assigned row code (`"<page>.r<row>"`), matching [`crate::XodEngine::insert`].
    pub fn insert<T: XodEntity>(&self, entity: &T) -> Result<String> {
        let tbl_arc = self.ensure_entity_table::<T>()?;
        let values = {
            let tbl = tbl_arc.read().unwrap();
            entity_to_values(&tbl.spec, entity)
        };
        let (_, code) = self.insert_one_inner(&tbl_arc, values, true)?;
        Ok(code)
    }

    /// Bulk-inserts a slice of strongly-typed [`XodEntity`] values, auto-registering the table on
    /// first use. Returns the number of inserted rows.
    ///
    /// Constraint checks (`[required]`, `[key]`/`[unique]`) run atomically across the batch before
    /// any page or index is mutated.
    pub fn insert_range<T: XodEntity>(&self, entities: &[T]) -> Result<usize> {
        let tbl_arc = self.ensure_entity_table::<T>()?;
        if entities.is_empty() {
            return Ok(0);
        }
        let rows: Vec<Vec<Option<String>>> = {
            let tbl = tbl_arc.read().unwrap();
            entities
                .iter()
                .map(|e| entity_to_values(&tbl.spec, e))
                .collect()
        };
        let ids = self.insert_batch_inner(&tbl_arc, rows, true)?;
        Ok(ids.len())
    }

    /// Updates a strongly-typed [`XodEntity`] matched by its `[key]` primary key column.
    ///
    /// Loads only the single page containing the target row and updates both page data and any
    /// modified secondary indexes (recording incremental `XIDX2` deltas).
    pub fn update<T: XodEntity>(&self, entity: &T) -> Result<bool> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(false);
        };
        let encoding = self.options.encoding;
        let mut tbl = tbl_arc.write().unwrap();

        let pk_idx = tbl.pk_col_idx.ok_or_else(|| {
            XodError::InvalidDatabase(format!(
                "entity '{}' has no [key] column for update",
                T::table_name()
            ))
        })?;
        let new_values = entity_to_values(&tbl.spec, entity);
        let pk_val = new_values
            .get(pk_idx)
            .and_then(|v| v.as_deref())
            .ok_or_else(|| {
                XodError::InvalidDatabase(format!(
                    "entity '{}' key column '{}' is null",
                    T::table_name(),
                    tbl.spec.columns[pk_idx].name
                ))
            })?;

        validate_required(&tbl.spec, &new_values)?;

        let Some(&pk_ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
            return Ok(false);
        };
        let loc = lookup_pk_loc(&tbl.indexes[pk_ipos], pk_val)?;
        let Some(loc) = loc else {
            return Ok(false);
        };

        check_unique_constraints(&tbl, &new_values, Some(loc))?;

        let page_arc = tbl.pages[loc.page_idx as usize].clone();
        self.ensure_page_loaded(&page_arc, &tbl.spec, encoding)?;

        let new_est = estimate_row_bytes(&tbl.spec, &new_values);
        let (old_values, page_code) = {
            let mut slot = page_arc.write().unwrap();
            let Some(lp) = slot.loaded.as_mut() else {
                return Ok(false);
            };
            let Some(&rpos) = lp.by_num.get(&loc.row_num) else {
                return Ok(false);
            };
            let old_est = estimate_row_bytes(&tbl.spec, &lp.rows[rpos].values);
            let old = std::mem::replace(&mut lp.rows[rpos].values, new_values.clone());
            slot.approx_bytes = slot.approx_bytes.saturating_sub(old_est) + new_est;
            slot.dirty = true;
            (old, slot.page_code.clone())
        };

        let full_code = format!("{page_code}.r{}", loc.row_num);
        let record_delta = tbl.has_xidx_on_disk && !tbl.needs_full_xidx_rewrite;
        let mut deltas = Vec::new();

        for idx in &mut tbl.indexes {
            let old_val = old_values.get(idx.col_idx).and_then(|v| v.as_deref());
            let new_val = new_values.get(idx.col_idx).and_then(|v| v.as_deref());
            if old_val == new_val {
                continue;
            }
            if let Some(old_s) = old_val {
                remove_from_bucket(&mut idx.bucket, &idx.col_type, old_s, loc);
                if record_delta {
                    if let Some(nk) = norm_key(&idx.col_type, Some(old_s), 2)? {
                        deltas.push(IndexDeltaOp::Remove {
                            prop: idx.col_name.clone(),
                            key: nk,
                            code: full_code.clone(),
                        });
                    }
                }
            }
            if let Some(new_s) = new_val {
                insert_into_bucket(&mut idx.bucket, &idx.col_type, new_s, loc, &idx.col_name)?;
                if record_delta {
                    if let Some(nk) = norm_key(&idx.col_type, Some(new_s), 2)? {
                        deltas.push(IndexDeltaOp::Add {
                            prop: idx.col_name.clone(),
                            key: nk,
                            code: full_code.clone(),
                        });
                    }
                }
            }
        }
        tbl.pending_deltas.extend(deltas);
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }
        Ok(true)
    }

    /// Deletes a strongly-typed [`XodEntity`] matched by its `[key]` primary key column.
    ///
    /// Returns the number of rows deleted from the entity's table (`1` if found, `0` if absent),
    /// cascading through any registered [`crate::CascadeRule`]s.
    pub fn delete<T: XodEntity>(&self, entity: &T) -> Result<usize> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(0);
        };
        let (pk_val, pk_is_int) = {
            let tbl = tbl_arc.read().unwrap();
            let pk_idx = tbl.pk_col_idx.ok_or_else(|| {
                XodError::InvalidDatabase(format!(
                    "entity '{}' has no [key] column for delete",
                    T::table_name()
                ))
            })?;
            let fields = entity.to_fields();
            let col_name = &tbl.spec.columns[pk_idx].name;
            let val = fields
                .get(col_name)
                .and_then(|v| v.as_deref())
                .ok_or_else(|| {
                    XodError::InvalidDatabase(format!(
                        "entity '{}' key column '{}' is null",
                        T::table_name(),
                        col_name
                    ))
                })?
                .to_string();
            (val, tbl.pk_is_int)
        };

        if pk_is_int {
            let pk_int = pk_val.parse::<i64>().map_err(|_| {
                XodError::InvalidDatabase(format!(
                    "invalid integer primary key '{pk_val}' for '{}'",
                    T::table_name()
                ))
            })?;
            return self.delete_by_int_pks(T::table_name(), &[pk_int]);
        }

        self.delete_by_str_pk(&tbl_arc, &pk_val)
    }

    /// Fast O(1) indexed primary-key lookup by string key (also parses integer keys cleanly).
    ///
    /// Loads **only** the single target `.xpag` page if not already cached.
    pub fn find_by_pk<T: XodEntity>(&self, pk: &str) -> Result<Option<T>> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(None);
        };
        let encoding = self.options.encoding;

        let (loc, page_arc, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(pk_idx) = tbl.pk_col_idx else {
                return Ok(None);
            };
            let Some(&ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
                return Ok(None);
            };
            let Some(loc) = lookup_pk_loc(&tbl.indexes[ipos], pk)? else {
                return Ok(None);
            };
            (
                loc,
                tbl.pages[loc.page_idx as usize].clone(),
                tbl.spec.clone(),
            )
        };

        self.load_entity_at::<T>(&page_arc, loc.row_num, &spec, encoding)
    }

    /// Fast O(1) indexed primary-key lookup by 64-bit integer key.
    ///
    /// Loads **only** the single target `.xpag` page if not already cached, and uses shared read
    /// locks once warm so concurrent reader threads never block each other.
    pub fn find_by_int_pk<T: XodEntity>(&self, pk: i64) -> Result<Option<T>> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(None);
        };
        let encoding = self.options.encoding;

        let (loc, page_arc, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(pk_idx) = tbl.pk_col_idx else {
                return Ok(None);
            };
            let Some(&ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
                return Ok(None);
            };
            let loc = match &tbl.indexes[ipos].bucket {
                IndexBucket::IntUnique(map) => map.get(&pk).copied(),
                _ => None,
            };
            let Some(loc) = loc else {
                return Ok(None);
            };
            (
                loc,
                tbl.pages[loc.page_idx as usize].clone(),
                tbl.spec.clone(),
            )
        };

        self.load_entity_at::<T>(&page_arc, loc.row_num, &spec, encoding)
    }

    /// Reads all rows of entity `T` as strongly-typed Rust structs.
    pub fn select<T: XodEntity>(&self) -> Result<Vec<T>> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(Vec::new());
        };
        let encoding = self.options.encoding;
        let (pages, spec, total) = {
            let tbl = tbl_arc.read().unwrap();
            let total: usize = tbl.pages.iter().map(|p| p.read().unwrap().row_count).sum();
            (tbl.pages.clone(), tbl.spec.clone(), total)
        };

        let mut out = Vec::with_capacity(total);
        for page_arc in &pages {
            self.ensure_page_loaded(page_arc, &spec, encoding)?;
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                for row in &lp.rows {
                    out.push(paged_row_to_entity::<T>(&spec, &slot.page_code, row)?);
                }
            }
        }
        Ok(out)
    }

    /// Filters rows of entity `T` with a Rust closure predicate.
    pub fn query<T: XodEntity, F: FnMut(&T) -> bool>(&self, mut pred: F) -> Result<Vec<T>> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(Vec::new());
        };
        let encoding = self.options.encoding;
        let (pages, spec) = {
            let tbl = tbl_arc.read().unwrap();
            (tbl.pages.clone(), tbl.spec.clone())
        };

        let mut out = Vec::new();
        for page_arc in &pages {
            self.ensure_page_loaded(page_arc, &spec, encoding)?;
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                for row in &lp.rows {
                    let item = paged_row_to_entity::<T>(&spec, &slot.page_code, row)?;
                    if pred(&item) {
                        out.push(item);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Returns the first row of entity `T` matching `pred`, stopping as soon as a match is found
    /// so later pages are never loaded.
    pub fn find<T: XodEntity, F: FnMut(&T) -> bool>(&self, mut pred: F) -> Result<Option<T>> {
        let Some(tbl_arc) = self.get_or_hydrate_entity_table::<T>()? else {
            return Ok(None);
        };
        let encoding = self.options.encoding;
        let (pages, spec) = {
            let tbl = tbl_arc.read().unwrap();
            (tbl.pages.clone(), tbl.spec.clone())
        };

        for page_arc in &pages {
            self.ensure_page_loaded(page_arc, &spec, encoding)?;
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                for row in &lp.rows {
                    let item = paged_row_to_entity::<T>(&spec, &slot.page_code, row)?;
                    if pred(&item) {
                        return Ok(Some(item));
                    }
                }
            }
        }
        Ok(None)
    }

    /// O(1) typed row count for entity `T` read from page metadata without loading `.xpag` files.
    ///
    /// Returns `0` if the table has not been created yet.
    pub fn count_entities<T: XodEntity>(&self) -> usize {
        let tables = self.tables.read().unwrap();
        let Some(tbl_arc) = tables.get(T::table_name()) else {
            return 0;
        };
        let tbl = tbl_arc.read().unwrap();
        tbl.pages.iter().map(|p| p.read().unwrap().row_count).sum()
    }

    /// Number of `.xpag` pages currently loaded in memory across all tables.
    pub fn pages_loaded(&self) -> usize {
        let tables = self.tables.read().unwrap();
        tables
            .values()
            .map(|tbl_arc| {
                let tbl = tbl_arc.read().unwrap();
                tbl.pages
                    .iter()
                    .filter(|p| p.read().unwrap().loaded.is_some())
                    .count()
            })
            .sum()
    }

    /// Total number of `.xpag` pages tracked for `table`, or `0` if the table does not exist.
    pub fn table_page_count(&self, table: &str) -> usize {
        let tables = self.tables.read().unwrap();
        let Some(tbl_arc) = tables.get(table) else {
            return 0;
        };
        let count = tbl_arc.read().unwrap().pages.len();
        count
    }

    fn load_entity_at<T: XodEntity>(
        &self,
        page_arc: &Arc<RwLock<PageSlot>>,
        row_num: u32,
        spec: &TableSpec,
        encoding: Encoding,
    ) -> Result<Option<T>> {
        // Fast path: page already cached -> shared read lock only.
        {
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                return match lp.by_num.get(&row_num) {
                    Some(&idx) => Ok(Some(paged_row_to_entity::<T>(
                        spec,
                        &slot.page_code,
                        &lp.rows[idx],
                    )?)),
                    None => Ok(None),
                };
            }
        }

        // Cold page miss: load only this single page.
        self.ensure_page_loaded(page_arc, spec, encoding)?;
        let slot = page_arc.read().unwrap();
        match slot
            .loaded
            .as_ref()
            .and_then(|lp| lp.by_num.get(&row_num).map(|&idx| &lp.rows[idx]))
        {
            Some(row) => Ok(Some(paged_row_to_entity::<T>(spec, &slot.page_code, row)?)),
            None => Ok(None),
        }
    }

    fn delete_by_str_pk(&self, tbl_arc: &Arc<RwLock<PagedTable>>, pk: &str) -> Result<usize> {
        let encoding = self.options.encoding;
        let mut tbl = tbl_arc.write().unwrap();

        let Some(pk_idx) = tbl.pk_col_idx else {
            return Ok(0);
        };
        let Some(&pk_ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
            return Ok(0);
        };
        let Some(loc) = lookup_pk_loc(&tbl.indexes[pk_ipos], pk)? else {
            return Ok(0);
        };

        let page_arc = tbl.pages[loc.page_idx as usize].clone();
        self.ensure_page_loaded(&page_arc, &tbl.spec, encoding)?;

        let removed = {
            let mut slot = page_arc.write().unwrap();
            let page_code = slot.page_code.clone();
            let Some(lp) = slot.loaded.as_mut() else {
                return Ok(0);
            };
            let Some(rpos) = lp.by_num.remove(&loc.row_num) else {
                return Ok(0);
            };
            let row = lp.rows.remove(rpos);
            let removed_est = estimate_row_bytes(&tbl.spec, &row.values);
            for (idx, r) in lp.rows.iter().enumerate().skip(rpos) {
                lp.by_num.insert(r.row_num, idx);
            }
            slot.row_count = lp.rows.len();
            slot.approx_bytes = slot.approx_bytes.saturating_sub(removed_est);
            slot.dirty = true;
            (page_code, row.values)
        };

        let (page_code, values) = removed;
        let full_code = format!("{page_code}.r{}", loc.row_num);
        let record_delta = tbl.has_xidx_on_disk && !tbl.needs_full_xidx_rewrite;
        let mut deltas = Vec::new();
        for idx in &mut tbl.indexes {
            if let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) {
                remove_from_bucket(&mut idx.bucket, &idx.col_type, val, loc);
                if record_delta {
                    if let Some(nk) = norm_key(&idx.col_type, Some(val), 2)? {
                        deltas.push(IndexDeltaOp::Remove {
                            prop: idx.col_name.clone(),
                            key: nk,
                            code: full_code.clone(),
                        });
                    }
                }
            }
        }
        tbl.pending_deltas.extend(deltas);
        tbl.tab_dirty = true;
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }
        Ok(1)
    }

    /// Bulk-inserts `rows` into `table`, splitting pages at `options.page_size_bytes`.
    pub fn insert_batch(
        &self,
        table: &str,
        rows: Vec<Vec<Option<String>>>,
    ) -> Result<Vec<i64>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let tbl_arc = self.get_table_arc(table)?;
        self.insert_batch_inner(&tbl_arc, rows, false)
    }

    fn insert_batch_inner(
        &self,
        tbl_arc: &Arc<RwLock<PagedTable>>,
        mut rows: Vec<Vec<Option<String>>>,
        validate_constraints: bool,
    ) -> Result<Vec<i64>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut tbl = tbl_arc.write().unwrap();
        let page_limit = self.options.page_size_bytes.max(4096);
        let encoding = self.options.encoding;
        let pk_idx = tbl.pk_col_idx;
        let pk_autonum = pk_idx.map(|i| tbl.spec.columns[i].autonumber).unwrap_or(false);
        let pk_is_int = tbl.pk_is_int;

        if validate_constraints {
            let mut sim_autonum = tbl.autonumber;
            let mut seen_int: HashMap<usize, HashSet<i64>> = HashMap::new();
            let mut seen_str: HashMap<usize, HashSet<String>> = HashMap::new();

            for values in &mut rows {
                if let Some(pi) = pk_idx {
                    if pk_autonum && pk_is_int {
                        let existing = values
                            .get(pi)
                            .and_then(|v| v.as_deref())
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(0);
                        if existing <= 0 {
                            sim_autonum += 1;
                            values[pi] = Some(sim_autonum.to_string());
                        } else if existing > sim_autonum {
                            sim_autonum = existing;
                        }
                    }
                }
                validate_required(&tbl.spec, values)?;
                check_unique_constraints(&tbl, values, None)?;

                for (ipos, idx) in tbl.indexes.iter().enumerate() {
                    let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) else {
                        continue;
                    };
                    match &idx.bucket {
                        IndexBucket::IntUnique(_) => {
                            let v: i64 = val.parse().map_err(|_| XodError::Index {
                                file: idx.col_name.clone(),
                                message: format!("invalid int key '{val}'"),
                            })?;
                            if !seen_int.entry(ipos).or_default().insert(v) {
                                return Err(XodError::InvalidDatabase(format!(
                                    "duplicate unique key '{val}' on column '{}'",
                                    idx.col_name
                                )));
                            }
                        }
                        IndexBucket::StrUnique(_) => {
                            let Some(k) = bucket_str_key(&idx.col_type, val)? else {
                                continue;
                            };
                            if !seen_str.entry(ipos).or_default().insert(k) {
                                return Err(XodError::InvalidDatabase(format!(
                                    "duplicate unique key '{val}' on column '{}'",
                                    idx.col_name
                                )));
                            }
                        }
                        IndexBucket::IntMulti(_) | IndexBucket::StrMulti(_) => {}
                    }
                }
            }
        }

        // Pre-reserve index capacities to avoid rehash stalls during large bulk loads.
        let add_n = rows.len();
        for idx in &mut tbl.indexes {
            match &mut idx.bucket {
                IndexBucket::IntUnique(m) => m.reserve(add_n),
                IndexBucket::StrUnique(m) => m.reserve(add_n),
                _ => {}
            }
        }

        let mut assigned_ids = Vec::with_capacity(add_n);
        let mut cur_page_idx: Option<usize> = if tbl.pages.is_empty() {
            None
        } else {
            let last_idx = tbl.pages.len() - 1;
            let last_slot = tbl.pages[last_idx].read().unwrap();
            if last_slot.approx_bytes > 0 && last_slot.approx_bytes < page_limit {
                Some(last_idx)
            } else {
                None
            }
        };

        // Ensure current page is loaded if appending into an existing one.
        if let Some(pidx) = cur_page_idx {
            let slot_arc = tbl.pages[pidx].clone();
            self.ensure_page_loaded(&slot_arc, &tbl.spec, encoding)?;
        }

        struct PendingPage {
            pidx: usize,
            rows: Vec<PagedRow>,
            by_num: HashMap<u32, usize>,
            bytes: usize,
        }
        let mut pending_pages: Vec<PendingPage> = Vec::new();
        let mut cur_rows: Vec<PagedRow> = Vec::with_capacity(256);
        let mut cur_by_num: HashMap<u32, usize> = HashMap::with_capacity(256);
        let mut cur_bytes = 0usize;
        let mut cur_next_row = 1u32;

        if let Some(pidx) = cur_page_idx {
            let mut slot = tbl.pages[pidx].write().unwrap();
            if let Some(lp) = slot.loaded.take() {
                cur_rows = lp.rows;
                cur_by_num = lp.by_num;
            }
            cur_bytes = slot.approx_bytes;
            cur_next_row = slot.next_row_num;
        }

        for mut values in rows {
            let mut row_id = 0i64;
            if let Some(pi) = pk_idx {
                if pk_autonum && pk_is_int {
                    let existing = values
                        .get(pi)
                        .and_then(|v| v.as_deref())
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    if existing <= 0 {
                        tbl.autonumber += 1;
                        row_id = tbl.autonumber;
                        values[pi] = Some(row_id.to_string());
                    } else {
                        row_id = existing;
                        if existing > tbl.autonumber {
                            tbl.autonumber = existing;
                        }
                    }
                } else if pk_is_int {
                    row_id = values
                        .get(pi)
                        .and_then(|v| v.as_deref())
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    if row_id > tbl.autonumber {
                        tbl.autonumber = row_id;
                    }
                }
            }
            assigned_ids.push(row_id);

            let row_est = estimate_row_bytes(&tbl.spec, &values);

            if cur_page_idx.is_none() || (!cur_rows.is_empty() && cur_bytes + row_est > page_limit)
            {
                if let Some(pidx) = cur_page_idx {
                    pending_pages.push(PendingPage {
                        pidx,
                        rows: std::mem::take(&mut cur_rows),
                        by_num: std::mem::take(&mut cur_by_num),
                        bytes: cur_bytes,
                    });
                }
                let pnum = tbl.next_page_num;
                tbl.next_page_num += 1;
                let page_code = format!("p{:04x}{:04x}", tbl.table_id, pnum);
                let file = format!("{page_code}.xpag");
                let pidx = tbl.pages.len();
                tbl.page_code_to_idx.insert(page_code.clone(), pidx as u32);
                tbl.pages.push(Arc::new(RwLock::new(PageSlot {
                    page_code,
                    file,
                    row_count: 0,
                    approx_bytes: 0,
                    next_row_num: 1,
                    loaded: None,
                    dirty: true,
                })));
                cur_page_idx = Some(pidx);
                cur_rows = Vec::with_capacity(256);
                cur_by_num = HashMap::with_capacity(256);
                cur_bytes = 0;
                cur_next_row = 1;
            }

            let pidx = cur_page_idx.unwrap();
            let row_num = cur_next_row;
            cur_next_row += 1;
            let loc = RowLoc {
                page_idx: pidx as u32,
                row_num,
            };

            // Index insertion
            for idx in &mut tbl.indexes {
                if let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) {
                    insert_into_bucket(&mut idx.bucket, &idx.col_type, val, loc, &idx.col_name)?;
                }
            }

            let pos = cur_rows.len();
            cur_by_num.insert(row_num, pos);
            cur_rows.push(PagedRow { row_num, values });
            cur_bytes += row_est;
        }

        if let Some(pidx) = cur_page_idx {
            pending_pages.push(PendingPage {
                pidx,
                rows: cur_rows,
                by_num: cur_by_num,
                bytes: cur_bytes,
            });
        }

        for p in pending_pages {
            let mut slot = tbl.pages[p.pidx].write().unwrap();
            slot.row_count = p.rows.len();
            slot.approx_bytes = p.bytes;
            slot.next_row_num = p.rows.last().map(|r| r.row_num + 1).unwrap_or(1);
            slot.loaded = Some(LoadedPage {
                rows: p.rows,
                by_num: p.by_num,
            });
            slot.dirty = true;
        }

        tbl.tab_dirty = true;
        if !tbl.indexes.is_empty() {
            tbl.needs_full_xidx_rewrite = true;
            tbl.pending_deltas.clear();
        }
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }

        Ok(assigned_ids)
    }

    /// Inserts a single row, touching only the last page (or allocating a new page if full).
    pub fn insert_one(&self, table: &str, values: Vec<Option<String>>) -> Result<i64> {
        let tbl_arc = self.get_table_arc(table)?;
        let (row_id, _) = self.insert_one_inner(&tbl_arc, values, false)?;
        Ok(row_id)
    }

    fn insert_one_inner(
        &self,
        tbl_arc: &Arc<RwLock<PagedTable>>,
        mut values: Vec<Option<String>>,
        validate_constraints: bool,
    ) -> Result<(i64, String)> {
        let mut tbl = tbl_arc.write().unwrap();
        let page_limit = self.options.page_size_bytes.max(4096);
        let encoding = self.options.encoding;
        let pk_idx = tbl.pk_col_idx;
        let pk_autonum = pk_idx.map(|i| tbl.spec.columns[i].autonumber).unwrap_or(false);
        let pk_is_int = tbl.pk_is_int;

        let mut row_id = 0i64;
        let mut next_autonumber = tbl.autonumber;
        if let Some(pi) = pk_idx {
            if pk_autonum && pk_is_int {
                let existing = values
                    .get(pi)
                    .and_then(|v| v.as_deref())
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                if existing <= 0 {
                    next_autonumber += 1;
                    row_id = next_autonumber;
                    values[pi] = Some(row_id.to_string());
                } else {
                    row_id = existing;
                    if existing > next_autonumber {
                        next_autonumber = existing;
                    }
                }
            } else if pk_is_int {
                row_id = values
                    .get(pi)
                    .and_then(|v| v.as_deref())
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                if row_id > next_autonumber {
                    next_autonumber = row_id;
                }
            }
        }

        if validate_constraints {
            validate_required(&tbl.spec, &values)?;
            check_unique_constraints(&tbl, &values, None)?;
        }
        tbl.autonumber = next_autonumber;

        let row_est = estimate_row_bytes(&tbl.spec, &values);

        // Decide whether to append into the last page or create a new page.
        let mut target_pidx: Option<usize> = None;
        if !tbl.pages.is_empty() {
            let last_idx = tbl.pages.len() - 1;
            let last_arc = tbl.pages[last_idx].clone();
            // Load only the last page to check its actual byte size.
            self.ensure_page_loaded(&last_arc, &tbl.spec, encoding)?;
            let last_slot = last_arc.read().unwrap();
            if last_slot.approx_bytes + row_est <= page_limit {
                target_pidx = Some(last_idx);
            }
        }

        let pidx = match target_pidx {
            Some(i) => i,
            None => {
                let pnum = tbl.next_page_num;
                tbl.next_page_num += 1;
                let page_code = format!("p{:04x}{:04x}", tbl.table_id, pnum);
                let file = format!("{page_code}.xpag");
                let idx = tbl.pages.len();
                tbl.page_code_to_idx.insert(page_code.clone(), idx as u32);
                tbl.pages.push(Arc::new(RwLock::new(PageSlot {
                    page_code,
                    file,
                    row_count: 0,
                    approx_bytes: 0,
                    next_row_num: 1,
                    loaded: Some(LoadedPage {
                        rows: Vec::with_capacity(64),
                        by_num: HashMap::with_capacity(64),
                    }),
                    dirty: true,
                })));
                idx
            }
        };

        let (page_code, row_num) = {
            let mut slot = tbl.pages[pidx].write().unwrap();
            let rnum = slot.next_row_num;
            slot.next_row_num += 1;
            let lp = slot.loaded.as_mut().unwrap();
            let pos = lp.rows.len();
            lp.by_num.insert(rnum, pos);
            lp.rows.push(PagedRow {
                row_num: rnum,
                values: values.clone(),
            });
            slot.row_count = lp.rows.len();
            slot.approx_bytes += row_est;
            slot.dirty = true;
            (slot.page_code.clone(), rnum)
        };

        let loc = RowLoc {
            page_idx: pidx as u32,
            row_num,
        };
        let full_code = format!("{page_code}.r{row_num}");
        let record_delta = tbl.has_xidx_on_disk && !tbl.needs_full_xidx_rewrite;
        let mut new_deltas = Vec::new();
        for idx in &mut tbl.indexes {
            if let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) {
                insert_into_bucket(&mut idx.bucket, &idx.col_type, val, loc, &idx.col_name)?;
                if record_delta {
                    if let Some(nk) = norm_key(&idx.col_type, Some(val), 2)? {
                        new_deltas.push(IndexDeltaOp::Add {
                            prop: idx.col_name.clone(),
                            key: nk,
                            code: full_code.clone(),
                        });
                    }
                }
            }
        }
        tbl.pending_deltas.extend(new_deltas);
        tbl.tab_dirty = true;
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }

        Ok((row_id, full_code))
    }

    /// Flushes all dirty root, page, table manifest, and index changes to storage.
    pub fn flush(&self) -> Result<()> {
        let encoding = self.options.encoding;

        {
            let mut root_dirty = self.root_dirty.write().unwrap();
            if *root_dirty {
                let mut db_root = Element::new("Database");
                db_root.set_attr("Format", encoding.format_attr());
                db_root.set_attr("Version", "2.2");
                let bytes = write_doc(&db_root, encoding)?;
                self.storage.write().unwrap().write_file(&self.root_file, &bytes)?;
                *root_dirty = false;
            }
        }

        let table_arcs: Vec<Arc<RwLock<PagedTable>>> =
            self.tables.read().unwrap().values().cloned().collect();

        let mut page_buf = Vec::with_capacity(self.options.page_size_bytes + 8192);
        let mut bin_raw = Vec::with_capacity(self.options.page_size_bytes + 8192);

        for tbl_arc in table_arcs {
            let mut tbl = tbl_arc.write().unwrap();
            let mut any_page_written = false;

            for page_arc in &tbl.pages {
                let mut slot = page_arc.write().unwrap();
                if !slot.dirty {
                    continue;
                }
                if let Some(lp) = &slot.loaded {
                    encode_page_streaming(
                        &tbl.spec,
                        &lp.rows,
                        encoding,
                        &mut page_buf,
                        &mut bin_raw,
                    )?;
                    self.storage
                        .write()
                        .unwrap()
                        .write_file(&slot.file, &page_buf)?;
                    slot.dirty = false;
                    any_page_written = true;
                }
            }

            if tbl.tab_dirty || any_page_written {
                let mut table_root = Element::new("Table");
                let mut auto_el = Element::new("Autonumber");
                auto_el.set_attr("value", tbl.autonumber.to_string());
                table_root.children.push(auto_el);

                let mut schema_el = Element::new("Schema");
                for col in &tbl.spec.columns {
                    let mut c = Element::new("Column");
                    c.set_attr("name", col.name.clone());
                    c.set_attr("type", col_type_manifest_name(&col.col_type));
                    schema_el.children.push(c);
                }
                table_root.children.push(schema_el);

                let mut pages_el = Element::new("Pages");
                for page_arc in &tbl.pages {
                    let slot = page_arc.read().unwrap();
                    let mut pref = Element::new("Page");
                    pref.set_attr("file", slot.file.clone());
                    pref.set_attr("count", slot.row_count.to_string());
                    pages_el.children.push(pref);
                }
                table_root.children.push(pages_el);

                let tab_bytes = write_doc(&table_root, encoding)?;
                self.storage
                    .write()
                    .unwrap()
                    .write_file(&format!("{}.xtab", tbl.spec.table_name), &tab_bytes)?;
                tbl.tab_dirty = false;
            }

            if tbl.needs_full_xidx_rewrite && !tbl.indexes.is_empty() {
                let page_codes: Vec<String> = tbl
                    .pages
                    .iter()
                    .map(|p| p.read().unwrap().page_code.clone())
                    .collect();
                let idx_bytes = write_xidx_compact(1, "", &tbl.indexes, &page_codes);
                self.storage
                    .write()
                    .unwrap()
                    .write_file(&format!("{}.xidx", tbl.spec.table_name), &idx_bytes)?;
                tbl.has_xidx_on_disk = true;
                tbl.needs_full_xidx_rewrite = false;
                tbl.pending_deltas.clear();
            } else if !tbl.pending_deltas.is_empty() {
                if tbl.has_xidx_on_disk {
                    let delta_bytes = encode_index_delta(&tbl.pending_deltas);
                    self.storage
                        .write()
                        .unwrap()
                        .append_file(&format!("{}.xidx", tbl.spec.table_name), &delta_bytes)?;
                    tbl.pending_deltas.clear();
                } else if !tbl.indexes.is_empty() {
                    let page_codes: Vec<String> = tbl
                        .pages
                        .iter()
                        .map(|p| p.read().unwrap().page_code.clone())
                        .collect();
                    let idx_bytes = write_xidx_compact(1, "", &tbl.indexes, &page_codes);
                    self.storage
                        .write()
                        .unwrap()
                        .write_file(&format!("{}.xidx", tbl.spec.table_name), &idx_bytes)?;
                    tbl.has_xidx_on_disk = true;
                    tbl.pending_deltas.clear();
                }
            }
        }

        Ok(())
    }

    /// O(1) total row count read from page metadata without loading `.xpag` files.
    pub fn count(&self, table: &str) -> Result<usize> {
        let tbl_arc = self.get_table_arc(table)?;
        let tbl = tbl_arc.read().unwrap();
        let mut total = 0usize;
        for p in &tbl.pages {
            total += p.read().unwrap().row_count;
        }
        Ok(total)
    }

    /// Returns the last row in `table`, lazy-loading only the last non-empty page.
    pub fn last(&self, table: &str) -> Result<Option<PagedRow>> {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;
        let (target_arc, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let mut found = None;
            for p in tbl.pages.iter().rev() {
                if p.read().unwrap().row_count > 0 {
                    found = Some(p.clone());
                    break;
                }
            }
            (found, tbl.spec.clone())
        };
        let Some(page_arc) = target_arc else {
            return Ok(None);
        };
        self.ensure_page_loaded(&page_arc, &spec, encoding)?;
        let slot = page_arc.read().unwrap();
        Ok(slot.loaded.as_ref().and_then(|lp| lp.rows.last().cloned()))
    }

    /// O(1) deep offset pagination: jumps directly to the page covering `skip` without decoding earlier pages.
    pub fn page_slice(&self, table: &str, skip: usize, take: usize) -> Result<Vec<PagedRow>> {
        if take == 0 {
            return Ok(Vec::new());
        }
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;

        let (targets, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let mut offset = 0usize;
            let mut picked: Vec<(Arc<RwLock<PageSlot>>, usize, usize)> = Vec::new();
            let mut remaining = take;

            for p in &tbl.pages {
                let cnt = p.read().unwrap().row_count;
                if offset + cnt <= skip {
                    offset += cnt;
                    continue;
                }
                let start_in_page = skip.saturating_sub(offset);
                let avail = cnt.saturating_sub(start_in_page);
                let n = avail.min(remaining);
                if n > 0 {
                    picked.push((p.clone(), start_in_page, n));
                    remaining -= n;
                }
                offset += cnt;
                if remaining == 0 {
                    break;
                }
            }
            (picked, tbl.spec.clone())
        };

        let mut out = Vec::with_capacity(take);
        for (page_arc, start, n) in targets {
            self.ensure_page_loaded(&page_arc, &spec, encoding)?;
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                let end = (start + n).min(lp.rows.len());
                if start < end {
                    out.extend_from_slice(&lp.rows[start..end]);
                }
            }
        }
        Ok(out)
    }

    /// O(1) point lookup by integer primary key. Fully concurrent across reader threads.
    pub fn get_by_int_pk(&self, table: &str, pk: i64) -> Result<Option<PagedRow>> {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;

        let (loc, page_arc) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(pk_idx) = tbl.pk_col_idx else {
                return Ok(None);
            };
            let Some(&ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
                return Ok(None);
            };
            let loc = match &tbl.indexes[ipos].bucket {
                IndexBucket::IntUnique(map) => map.get(&pk).copied(),
                _ => None,
            };
            let Some(loc) = loc else {
                return Ok(None);
            };
            let page_arc = tbl.pages[loc.page_idx as usize].clone();
            (loc, page_arc)
        };

        // Fast path: page already cached -> shared read lock only!
        {
            let slot = page_arc.read().unwrap();
            if let Some(lp) = &slot.loaded {
                return Ok(lp.by_num.get(&loc.row_num).map(|&i| lp.rows[i].clone()));
            }
        }

        // Cold page miss: load page once under write lock.
        let spec = tbl_arc.read().unwrap().spec.clone();
        self.ensure_page_loaded(&page_arc, &spec, encoding)?;
        let slot = page_arc.read().unwrap();
        Ok(slot
            .loaded
            .as_ref()
            .and_then(|lp| lp.by_num.get(&loc.row_num).map(|&i| lp.rows[i].clone())))
    }

    /// Secondary index query by integer column value.
    pub fn query_by_int_index(
        &self,
        table: &str,
        col_idx: usize,
        key: i64,
    ) -> Result<Vec<PagedRow>> {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;

        let (locs, pages_ref, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(&ipos) = tbl.col_to_index_pos.get(&col_idx) else {
                return Ok(Vec::new());
            };
            let locs: Vec<RowLoc> = match &tbl.indexes[ipos].bucket {
                IndexBucket::IntMulti(m) => m.get(&key).cloned().unwrap_or_default(),
                IndexBucket::IntUnique(m) => m.get(&key).copied().into_iter().collect(),
                _ => Vec::new(),
            };
            if locs.is_empty() {
                return Ok(Vec::new());
            }
            let pages_ref = tbl.pages.clone();
            (locs, pages_ref, tbl.spec.clone())
        };

        self.fetch_locs(&locs, &pages_ref, &spec, encoding)
    }

    /// Secondary index query by string column value.
    pub fn query_by_str_index(
        &self,
        table: &str,
        col_idx: usize,
        key: &str,
    ) -> Result<Vec<PagedRow>> {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;

        let (locs, pages_ref, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(&ipos) = tbl.col_to_index_pos.get(&col_idx) else {
                return Ok(Vec::new());
            };
            let locs: Vec<RowLoc> = match &tbl.indexes[ipos].bucket {
                IndexBucket::StrMulti(m) => m.get(key).cloned().unwrap_or_default(),
                IndexBucket::StrUnique(m) => m.get(key).copied().into_iter().collect(),
                _ => Vec::new(),
            };
            if locs.is_empty() {
                return Ok(Vec::new());
            }
            let pages_ref = tbl.pages.clone();
            (locs, pages_ref, tbl.spec.clone())
        };

        self.fetch_locs(&locs, &pages_ref, &spec, encoding)
    }

    fn fetch_locs(
        &self,
        locs: &[RowLoc],
        pages: &[Arc<RwLock<PageSlot>>],
        spec: &TableSpec,
        encoding: Encoding,
    ) -> Result<Vec<PagedRow>> {
        let mut out = Vec::with_capacity(locs.len());
        let mut i = 0usize;
        while i < locs.len() {
            let pidx = locs[i].page_idx as usize;
            let page_arc = &pages[pidx];
            // Batch consecutive rows from the same page under a single page lock.
            let mut j = i + 1;
            while j < locs.len() && locs[j].page_idx as usize == pidx {
                j += 1;
            }
            let mut cached = false;
            {
                let slot = page_arc.read().unwrap();
                if let Some(lp) = &slot.loaded {
                    for loc in &locs[i..j] {
                        if let Some(&rpos) = lp.by_num.get(&loc.row_num) {
                            out.push(lp.rows[rpos].clone());
                        }
                    }
                    cached = true;
                }
            }
            if !cached {
                self.ensure_page_loaded(page_arc, spec, encoding)?;
                let slot = page_arc.read().unwrap();
                if let Some(lp) = &slot.loaded {
                    for loc in &locs[i..j] {
                        if let Some(&rpos) = lp.by_num.get(&loc.row_num) {
                            out.push(lp.rows[rpos].clone());
                        }
                    }
                }
            }
            i = j;
        }
        Ok(out)
    }

    /// Updates a single **non-indexed** column in place by integer PK.
    ///
    /// Acquires only a shared table read lock and a write lock on the single target page —
    /// readers on all other pages proceed concurrently without blocking!
    pub fn update_non_indexed_int_pk<F>(
        &self,
        table: &str,
        pk: i64,
        col_idx: usize,
        mutator: F,
    ) -> Result<bool>
    where
        F: FnOnce(&mut Option<String>),
    {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;

        let (loc, page_arc, spec) = {
            let tbl = tbl_arc.read().unwrap();
            let Some(pk_idx) = tbl.pk_col_idx else {
                return Ok(false);
            };
            let Some(&ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
                return Ok(false);
            };
            let loc = match &tbl.indexes[ipos].bucket {
                IndexBucket::IntUnique(map) => map.get(&pk).copied(),
                _ => None,
            };
            let Some(loc) = loc else {
                return Ok(false);
            };
            (loc, tbl.pages[loc.page_idx as usize].clone(), tbl.spec.clone())
        };

        self.ensure_page_loaded(&page_arc, &spec, encoding)?;

        let flush_now = self.options.durability == DurabilityMode::Immediate;
        let mut page_buf = if flush_now {
            Vec::with_capacity(self.options.page_size_bytes + 4096)
        } else {
            Vec::new()
        };
        let mut bin_raw = Vec::new();

        let file_to_write = {
            let mut slot = page_arc.write().unwrap();
            let Some(lp) = slot.loaded.as_mut() else {
                return Ok(false);
            };
            let Some(&rpos) = lp.by_num.get(&loc.row_num) else {
                return Ok(false);
            };
            mutator(&mut lp.rows[rpos].values[col_idx]);
            if flush_now {
                encode_page_streaming(&spec, &lp.rows, encoding, &mut page_buf, &mut bin_raw)?;
                slot.dirty = false;
                Some(slot.file.clone())
            } else {
                slot.dirty = true;
                None
            }
        };

        if let Some(file) = file_to_write {
            self.storage.write().unwrap().write_file(&file, &page_buf)?;
        }

        Ok(true)
    }

    /// Updates an indexed column in place by integer PK (updates both the page and the secondary index).
    pub fn update_indexed_col_int_pk(
        &self,
        table: &str,
        pk: i64,
        col_idx: usize,
        new_value: Option<String>,
    ) -> Result<bool> {
        let tbl_arc = self.get_table_arc(table)?;
        let encoding = self.options.encoding;
        let mut tbl = tbl_arc.write().unwrap();

        let Some(pk_idx) = tbl.pk_col_idx else {
            return Ok(false);
        };
        let Some(&pk_ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
            return Ok(false);
        };
        let loc = match &tbl.indexes[pk_ipos].bucket {
            IndexBucket::IntUnique(map) => map.get(&pk).copied(),
            _ => None,
        };
        let Some(loc) = loc else {
            return Ok(false);
        };

        let page_arc = tbl.pages[loc.page_idx as usize].clone();
        self.ensure_page_loaded(&page_arc, &tbl.spec, encoding)?;

        let (old_val, page_code) = {
            let mut slot = page_arc.write().unwrap();
            let Some(lp) = slot.loaded.as_mut() else {
                return Ok(false);
            };
            let Some(&rpos) = lp.by_num.get(&loc.row_num) else {
                return Ok(false);
            };
            let old = std::mem::replace(&mut lp.rows[rpos].values[col_idx], new_value.clone());
            slot.dirty = true;
            (old, slot.page_code.clone())
        };

        if old_val != new_value {
            if let Some(&ipos) = tbl.col_to_index_pos.get(&col_idx) {
                let full_code = format!("{page_code}.r{}", loc.row_num);
                let record_delta = tbl.has_xidx_on_disk && !tbl.needs_full_xidx_rewrite;
                let mut deltas = Vec::new();
                {
                    let idx = &mut tbl.indexes[ipos];
                    if let Some(old_s) = old_val.as_deref() {
                        remove_from_bucket(&mut idx.bucket, &idx.col_type, old_s, loc);
                        if record_delta {
                            if let Some(nk) = norm_key(&idx.col_type, Some(old_s), 2)? {
                                deltas.push(IndexDeltaOp::Remove {
                                    prop: idx.col_name.clone(),
                                    key: nk,
                                    code: full_code.clone(),
                                });
                            }
                        }
                    }
                    if let Some(new_s) = new_value.as_deref() {
                        insert_into_bucket(
                            &mut idx.bucket,
                            &idx.col_type,
                            new_s,
                            loc,
                            &idx.col_name,
                        )?;
                        if record_delta {
                            if let Some(nk) = norm_key(&idx.col_type, Some(new_s), 2)? {
                                deltas.push(IndexDeltaOp::Add {
                                    prop: idx.col_name.clone(),
                                    key: nk,
                                    code: full_code,
                                });
                            }
                        }
                    }
                }
                tbl.pending_deltas.extend(deltas);
            }
        }
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }
        Ok(true)
    }

    /// Deletes rows by integer primary keys, cascading recursively through registered [`CascadeRule`]s.
    pub fn delete_by_int_pks(&self, table: &str, pks: &[i64]) -> Result<usize> {
        if pks.is_empty() {
            return Ok(0);
        }
        let encoding = self.options.encoding;
        let tbl_arc = self.get_table_arc(table)?;

        // Collect cascades to run first (children before or alongside parent deletion).
        let cascades = tbl_arc.read().unwrap().spec.cascades.clone();
        for rule in &cascades {
            let child_arc = self.get_table_arc(&rule.child_table)?;
            let (fk_col_idx, child_pk_idx) = {
                let ctbl = child_arc.read().unwrap();
                let fk = ctbl
                    .spec
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&rule.child_fk_column));
                (fk, ctbl.pk_col_idx)
            };
            if let (Some(fk_i), Some(cpk_i)) = (fk_col_idx, child_pk_idx) {
                let mut child_pks = Vec::new();
                for &pk in pks {
                    let children = self.query_by_int_index(&rule.child_table, fk_i, pk)?;
                    for ch in children {
                        if let Some(id_s) = ch.get(cpk_i) {
                            if let Ok(cid) = id_s.parse::<i64>() {
                                child_pks.push(cid);
                            }
                        }
                    }
                }
                if !child_pks.is_empty() {
                    self.delete_by_int_pks(&rule.child_table, &child_pks)?;
                }
            }
        }

        let mut tbl = tbl_arc.write().unwrap();
        let Some(pk_idx) = tbl.pk_col_idx else {
            return Ok(0);
        };
        let Some(&pk_ipos) = tbl.col_to_index_pos.get(&pk_idx) else {
            return Ok(0);
        };

        let mut targets: Vec<RowLoc> = Vec::with_capacity(pks.len());
        let mut seen: HashSet<RowLoc> = HashSet::with_capacity(pks.len());
        for &pk in pks {
            let loc = match &tbl.indexes[pk_ipos].bucket {
                IndexBucket::IntUnique(m) => m.get(&pk).copied(),
                _ => None,
            };
            if let Some(l) = loc {
                if seen.insert(l) {
                    targets.push(l);
                }
            }
        }
        if targets.is_empty() {
            return Ok(0);
        }

        // Group deletions by page_idx so each affected page is locked once.
        targets.sort_unstable_by_key(|l| (l.page_idx, l.row_num));

        let mut deleted = 0usize;
        let record_delta = tbl.has_xidx_on_disk && !tbl.needs_full_xidx_rewrite;
        let mut removed_rows: Vec<(String, RowLoc, Vec<Option<String>>)> =
            Vec::with_capacity(targets.len());

        let mut i = 0usize;
        while i < targets.len() {
            let pidx = targets[i].page_idx as usize;
            let mut j = i + 1;
            while j < targets.len() && targets[j].page_idx as usize == pidx {
                j += 1;
            }
            let page_arc = tbl.pages[pidx].clone();
            self.ensure_page_loaded(&page_arc, &tbl.spec, encoding)?;

            let mut slot = page_arc.write().unwrap();
            let page_code = slot.page_code.clone();
            if let Some(lp) = slot.loaded.as_mut() {
                let mut remove_set: HashSet<u32> = HashSet::with_capacity(j - i);
                for loc in &targets[i..j] {
                    remove_set.insert(loc.row_num);
                }
                let mut new_rows = Vec::with_capacity(lp.rows.len().saturating_sub(remove_set.len()));
                let mut new_by_num = HashMap::with_capacity(new_rows.capacity());
                for row in lp.rows.drain(..) {
                    if remove_set.contains(&row.row_num) {
                        removed_rows.push((
                            page_code.clone(),
                            RowLoc {
                                page_idx: pidx as u32,
                                row_num: row.row_num,
                            },
                            row.values,
                        ));
                        deleted += 1;
                    } else {
                        let pos = new_rows.len();
                        new_by_num.insert(row.row_num, pos);
                        new_rows.push(row);
                    }
                }
                lp.rows = new_rows;
                lp.by_num = new_by_num;
                slot.row_count = lp.rows.len();
                slot.dirty = true;
            }
            i = j;
        }

        let mut deltas = Vec::new();
        for (page_code, loc, values) in removed_rows {
            let full_code = format!("{page_code}.r{}", loc.row_num);
            for idx in &mut tbl.indexes {
                if let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) {
                    remove_from_bucket(&mut idx.bucket, &idx.col_type, val, loc);
                    if record_delta {
                        if let Some(nk) = norm_key(&idx.col_type, Some(val), 2)? {
                            deltas.push(IndexDeltaOp::Remove {
                                prop: idx.col_name.clone(),
                                key: nk,
                                code: full_code.clone(),
                            });
                        }
                    }
                }
            }
        }
        tbl.pending_deltas.extend(deltas);
        tbl.tab_dirty = true;
        drop(tbl);

        if self.options.durability == DurabilityMode::Immediate {
            self.flush()?;
        }

        Ok(deleted)
    }

    fn ensure_page_loaded(
        &self,
        page_arc: &Arc<RwLock<PageSlot>>,
        spec: &TableSpec,
        encoding: Encoding,
    ) -> Result<()> {
        {
            let slot = page_arc.read().unwrap();
            if slot.loaded.is_some() {
                return Ok(());
            }
        }
        let mut slot = page_arc.write().unwrap();
        if slot.loaded.is_some() {
            return Ok(());
        }
        let raw = self.storage.read().unwrap().read_file(&slot.file)?;
        let rows = decode_page_fast(&raw, encoding, spec)?;
        let mut by_num = HashMap::with_capacity(rows.len());
        let mut max_rnum = 0u32;
        let mut approx_bytes = 0usize;
        for (i, r) in rows.iter().enumerate() {
            by_num.insert(r.row_num, i);
            max_rnum = max_rnum.max(r.row_num);
            approx_bytes += estimate_row_bytes(spec, &r.values);
        }
        slot.row_count = rows.len();
        slot.next_row_num = max_rnum + 1;
        slot.approx_bytes = approx_bytes;
        slot.loaded = Some(LoadedPage { rows, by_num });
        Ok(())
    }
}

fn build_table_indexes(
    spec: &TableSpec,
) -> (
    Option<usize>,
    bool,
    Vec<ColumnIndex>,
    HashMap<usize, usize>,
) {
    let pk_col_idx = spec.columns.iter().position(|c| c.key);
    let pk_is_int = pk_col_idx
        .map(|i| matches!(spec.columns[i].col_type, ColumnType::Int))
        .unwrap_or(false);

    let mut indexes = Vec::new();
    let mut col_to_index_pos = HashMap::new();
    for (i, col) in spec.columns.iter().enumerate() {
        if col.key || col.unique || col.indexed {
            let unique = col.key || col.unique;
            let bucket = match (&col.col_type, unique) {
                (ColumnType::Int, true) => IndexBucket::IntUnique(HashMap::new()),
                (ColumnType::Int, false) => IndexBucket::IntMulti(HashMap::new()),
                (_, true) => IndexBucket::StrUnique(HashMap::new()),
                (_, false) => IndexBucket::StrMulti(HashMap::new()),
            };
            col_to_index_pos.insert(i, indexes.len());
            indexes.push(ColumnIndex {
                col_idx: i,
                col_name: col.name.clone(),
                col_type: col.col_type.clone(),
                bucket,
            });
        }
    }
    (pk_col_idx, pk_is_int, indexes, col_to_index_pos)
}

fn entity_to_values<T: XodEntity>(spec: &TableSpec, entity: &T) -> Vec<Option<String>> {
    let map = entity.to_fields();
    spec.columns
        .iter()
        .map(|col| map.get(&col.name).cloned().flatten())
        .collect()
}

fn paged_row_to_entity<T: XodEntity>(
    spec: &TableSpec,
    page_code: &str,
    row: &PagedRow,
) -> Result<T> {
    let mut fields = Vec::with_capacity(spec.columns.len());
    for (col, val) in spec.columns.iter().zip(row.values.iter()) {
        let fv = match val {
            Some(s) => FieldValue::Scalar(s.clone()),
            None => FieldValue::Null,
        };
        fields.push((col.name.clone(), fv));
    }
    let decoded = Row {
        code: format!("{page_code}.r{}", row.row_num),
        element: spec.entity_name.clone(),
        attrs: Vec::new(),
        fields,
    };
    T::from_row(&decoded)
}

fn validate_required(spec: &TableSpec, values: &[Option<String>]) -> Result<()> {
    for (col, val) in spec.columns.iter().zip(values.iter()) {
        if col.required && val.as_deref().map_or(true, str::is_empty) {
            return Err(XodError::InvalidDatabase(format!(
                "[Required] violation: {}.{} cannot be null or empty",
                spec.table_name, col.name
            )));
        }
    }
    Ok(())
}

fn bucket_str_key(col_type: &ColumnType, val: &str) -> Result<Option<String>> {
    if matches!(col_type, ColumnType::Text | ColumnType::Uuid) {
        Ok(Some(val.to_string()))
    } else {
        norm_key(col_type, Some(val), 2)
    }
}

fn lookup_pk_loc(idx: &ColumnIndex, pk: &str) -> Result<Option<RowLoc>> {
    match &idx.bucket {
        IndexBucket::IntUnique(map) => {
            let Ok(v) = pk.parse::<i64>() else {
                return Ok(None);
            };
            Ok(map.get(&v).copied())
        }
        IndexBucket::StrUnique(map) => {
            let Some(k) = bucket_str_key(&idx.col_type, pk)? else {
                return Ok(None);
            };
            Ok(map.get(&k).copied())
        }
        IndexBucket::IntMulti(_) | IndexBucket::StrMulti(_) => Ok(None),
    }
}

fn check_unique_constraints(
    tbl: &PagedTable,
    values: &[Option<String>],
    ignore_loc: Option<RowLoc>,
) -> Result<()> {
    for idx in &tbl.indexes {
        let Some(val) = values.get(idx.col_idx).and_then(|v| v.as_deref()) else {
            continue;
        };
        match &idx.bucket {
            IndexBucket::IntUnique(map) => {
                let v: i64 = val.parse().map_err(|_| XodError::Index {
                    file: idx.col_name.clone(),
                    message: format!("invalid int key '{val}'"),
                })?;
                if let Some(&existing) = map.get(&v) {
                    if Some(existing) != ignore_loc {
                        return Err(XodError::InvalidDatabase(format!(
                            "duplicate unique key '{val}' on column '{}'",
                            idx.col_name
                        )));
                    }
                }
            }
            IndexBucket::StrUnique(map) => {
                let Some(k) = bucket_str_key(&idx.col_type, val)? else {
                    continue;
                };
                if let Some(&existing) = map.get(&k) {
                    if Some(existing) != ignore_loc {
                        return Err(XodError::InvalidDatabase(format!(
                            "duplicate unique key '{val}' on column '{}'",
                            idx.col_name
                        )));
                    }
                }
            }
            IndexBucket::IntMulti(_) | IndexBucket::StrMulti(_) => {}
        }
    }
    Ok(())
}

fn col_type_manifest_name(ct: &ColumnType) -> String {
    match ct {
        ColumnType::Int => "int64".to_string(),
        ColumnType::Double => "float64".to_string(),
        ColumnType::Float => "float32".to_string(),
        ColumnType::Decimal => "decimal".to_string(),
        ColumnType::Bool => "bool".to_string(),
        ColumnType::Uuid => "uuid".to_string(),
        ColumnType::Char => "char".to_string(),
        ColumnType::Text => "text".to_string(),
        ColumnType::Enum(_) => "enum".to_string(),
        ColumnType::Other(s) => s.clone(),
    }
}

fn estimate_row_bytes(spec: &TableSpec, values: &[Option<String>]) -> usize {
    let mut n = 48usize + spec.entity_name.len() * 2;
    for (col, val) in spec.columns.iter().zip(values.iter()) {
        n += col.name.len() * 2 + 6;
        if let Some(s) = val {
            n += s.len();
        }
    }
    n
}

fn insert_into_bucket(
    bucket: &mut IndexBucket,
    col_type: &ColumnType,
    val: &str,
    loc: RowLoc,
    col_name: &str,
) -> Result<()> {
    match bucket {
        IndexBucket::IntUnique(map) => {
            let v: i64 = val.parse().map_err(|_| XodError::Index {
                file: col_name.to_string(),
                message: format!("invalid int key '{val}'"),
            })?;
            if map.insert(v, loc).is_some() {
                return Err(XodError::InvalidDatabase(format!(
                    "duplicate unique key '{val}' on column '{col_name}'"
                )));
            }
        }
        IndexBucket::IntMulti(map) => {
            let v: i64 = val.parse().map_err(|_| XodError::Index {
                file: col_name.to_string(),
                message: format!("invalid int key '{val}'"),
            })?;
            map.entry(v).or_default().push(loc);
        }
        IndexBucket::StrUnique(map) => {
            let Some(k) = bucket_str_key(col_type, val)? else {
                return Ok(());
            };
            if map.insert(k, loc).is_some() {
                return Err(XodError::InvalidDatabase(format!(
                    "duplicate unique key '{val}' on column '{col_name}'"
                )));
            }
        }
        IndexBucket::StrMulti(map) => {
            let Some(k) = bucket_str_key(col_type, val)? else {
                return Ok(());
            };
            map.entry(k).or_default().push(loc);
        }
    }
    Ok(())
}

fn remove_from_bucket(bucket: &mut IndexBucket, col_type: &ColumnType, val: &str, loc: RowLoc) {
    match bucket {
        IndexBucket::IntUnique(map) => {
            if let Ok(v) = val.parse::<i64>() {
                if map.get(&v) == Some(&loc) {
                    map.remove(&v);
                }
            }
        }
        IndexBucket::IntMulti(map) => {
            if let Ok(v) = val.parse::<i64>() {
                if let Some(vec) = map.get_mut(&v) {
                    if let Some(pos) = vec.iter().position(|&x| x == loc) {
                        vec.swap_remove(pos);
                    }
                    if vec.is_empty() {
                        map.remove(&v);
                    }
                }
            }
        }
        IndexBucket::StrUnique(map) => {
            let key_owned;
            let k: &str = if matches!(col_type, ColumnType::Text | ColumnType::Uuid) {
                val
            } else {
                key_owned = norm_key(col_type, Some(val), 2)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                &key_owned
            };
            if map.get(k) == Some(&loc) {
                map.remove(k);
            }
        }
        IndexBucket::StrMulti(map) => {
            let key_owned;
            let k: &str = if matches!(col_type, ColumnType::Text | ColumnType::Uuid) {
                val
            } else {
                key_owned = norm_key(col_type, Some(val), 2)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                &key_owned
            };
            if let Some(vec) = map.get_mut(k) {
                if let Some(pos) = vec.iter().position(|&x| x == loc) {
                    vec.swap_remove(pos);
                }
                if vec.is_empty() {
                    map.remove(k);
                }
            }
        }
    }
}

// =========================================================================
// Fast compact XIDX2 v2 reader & writer
// =========================================================================

fn parse_row_code(code: &str, page_code_to_idx: &HashMap<String, u32>) -> Option<RowLoc> {
    let (pcode, rpart) = code.split_once(".r")?;
    let page_idx = *page_code_to_idx.get(pcode)?;
    let row_num: u32 = rpart.parse().ok()?;
    Some(RowLoc { page_idx, row_num })
}

fn decode_v2_int_key(k: &str) -> Option<i64> {
    let shifted: i128 = k.parse().ok()?;
    Some((shifted - TWO_63) as i64)
}

fn parse_xidx_into_table(
    raw: &[u8],
    page_code_to_idx: &HashMap<String, u32>,
    indexes: &mut [ColumnIndex],
) -> Result<()> {
    if !raw.starts_with(XIDX2_HEADER) {
        return Err(XodError::Index {
            file: "xidx".to_string(),
            message: "expected binary XIDX2 index".to_string(),
        });
    }
    let mut name_to_pos: HashMap<String, usize> = HashMap::with_capacity(indexes.len());
    for (i, idx) in indexes.iter().enumerate() {
        name_to_pos.insert(idx.col_name.clone(), i);
    }

    let mut pos = XIDX2_HEADER.len();
    let marker = read_i32_le(raw, &mut pos, "xidx2")?;
    if marker == -5 {
        let _gen = read_i64_le(raw, &mut pos, "xidx2")?;
    }
    if marker <= -4 {
        let _zone = read_leb128_str(raw, &mut pos, "xidx2")?;
    }
    let prop_count = read_i32_le(raw, &mut pos, "xidx2")?;

    for _ in 0..prop_count {
        let prop = read_leb128_str(raw, &mut pos, "xidx2")?;
        let entries = read_i32_le(raw, &mut pos, "xidx2")?;
        let _min = read_leb128_str(raw, &mut pos, "xidx2")?;
        let _max = read_leb128_str(raw, &mut pos, "xidx2")?;
        let len = read_i32_le(raw, &mut pos, "xidx2")? as usize;
        let end = pos + len;

        let Some(&ipos) = name_to_pos.get(prop.as_str()) else {
            pos = end;
            continue;
        };
        let bucket = &mut indexes[ipos].bucket;
        match bucket {
            IndexBucket::IntUnique(m) => m.reserve(entries as usize),
            IndexBucket::IntMulti(m) => m.reserve(entries as usize),
            IndexBucket::StrUnique(m) => m.reserve(entries as usize),
            IndexBucket::StrMulti(m) => m.reserve(entries as usize),
        }

        while pos < end {
            let k = read_leb128_str(raw, &mut pos, "xidx2")?;
            let code_count = read_i32_le(raw, &mut pos, "xidx2")? as usize;
            match bucket {
                IndexBucket::IntUnique(m) => {
                    let iv = decode_v2_int_key(&k);
                    for _ in 0..code_count {
                        let code = read_leb128_str(raw, &mut pos, "xidx2")?;
                        if let (Some(v), Some(loc)) = (iv, parse_row_code(&code, page_code_to_idx))
                        {
                            m.insert(v, loc);
                        }
                    }
                }
                IndexBucket::IntMulti(m) => {
                    if let Some(v) = decode_v2_int_key(&k) {
                        let vec = m.entry(v).or_insert_with(|| Vec::with_capacity(code_count));
                        for _ in 0..code_count {
                            let code = read_leb128_str(raw, &mut pos, "xidx2")?;
                            if let Some(loc) = parse_row_code(&code, page_code_to_idx) {
                                vec.push(loc);
                            }
                        }
                    } else {
                        for _ in 0..code_count {
                            let _ = read_leb128_str(raw, &mut pos, "xidx2")?;
                        }
                    }
                }
                IndexBucket::StrUnique(m) => {
                    for _ in 0..code_count {
                        let code = read_leb128_str(raw, &mut pos, "xidx2")?;
                        if let Some(loc) = parse_row_code(&code, page_code_to_idx) {
                            m.insert(k.clone(), loc);
                        }
                    }
                }
                IndexBucket::StrMulti(m) => {
                    let vec = m.entry(k).or_insert_with(|| Vec::with_capacity(code_count));
                    for _ in 0..code_count {
                        let code = read_leb128_str(raw, &mut pos, "xidx2")?;
                        if let Some(loc) = parse_row_code(&code, page_code_to_idx) {
                            vec.push(loc);
                        }
                    }
                }
            }
        }
    }

    // Replay delta log records if present
    while pos < raw.len() {
        let op = raw[pos];
        pos += 1;
        let prop = read_leb128_str(raw, &mut pos, "xidx2")?;
        let key = read_leb128_str(raw, &mut pos, "xidx2")?;
        let code = read_leb128_str(raw, &mut pos, "xidx2")?;
        if op == 3 {
            continue;
        }
        let Some(&ipos) = name_to_pos.get(prop.as_str()) else {
            continue;
        };
        let Some(loc) = parse_row_code(&code, page_code_to_idx) else {
            continue;
        };
        match (&mut indexes[ipos].bucket, op) {
            (IndexBucket::IntUnique(m), 1) => {
                if let Some(v) = decode_v2_int_key(&key) {
                    m.insert(v, loc);
                }
            }
            (IndexBucket::IntUnique(m), 2) => {
                if let Some(v) = decode_v2_int_key(&key) {
                    if m.get(&v) == Some(&loc) {
                        m.remove(&v);
                    }
                }
            }
            (IndexBucket::IntMulti(m), 1) => {
                if let Some(v) = decode_v2_int_key(&key) {
                    m.entry(v).or_default().push(loc);
                }
            }
            (IndexBucket::IntMulti(m), 2) => {
                if let Some(v) = decode_v2_int_key(&key) {
                    if let Some(vec) = m.get_mut(&v) {
                        if let Some(p) = vec.iter().position(|&x| x == loc) {
                            vec.swap_remove(p);
                        }
                    }
                }
            }
            (IndexBucket::StrUnique(m), 1) => {
                m.insert(key, loc);
            }
            (IndexBucket::StrUnique(m), 2) => {
                if m.get(&key) == Some(&loc) {
                    m.remove(&key);
                }
            }
            (IndexBucket::StrMulti(m), 1) => {
                m.entry(key).or_default().push(loc);
            }
            (IndexBucket::StrMulti(m), 2) => {
                if let Some(vec) = m.get_mut(&key) {
                    if let Some(p) = vec.iter().position(|&x| x == loc) {
                        vec.swap_remove(p);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn write_xidx_compact(
    generation: i64,
    zone: &str,
    indexes: &[ColumnIndex],
    page_codes: &[String],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(XIDX2_HEADER);
    write_i32_le(&mut out, -5);
    write_i64_le(&mut out, generation.max(1));
    write_leb128_str(&mut out, zone);
    write_i32_le(&mut out, indexes.len() as i32);

    let mut block = Vec::with_capacity(64 * 1024);
    let mut key_buf = String::with_capacity(32);
    let mut code_buf = String::with_capacity(32);

    for idx in indexes {
        block.clear();
        let (entries_count, min_key, max_key) = match &idx.bucket {
            IndexBucket::IntUnique(map) => {
                let mut items: Vec<(i64, RowLoc)> = map.iter().map(|(&k, &v)| (k, v)).collect();
                items.sort_unstable_by_key(|&(k, _)| k);
                let min_k = items
                    .first()
                    .map(|&(k, _)| format!("{:020}", (k as i128) + TWO_63))
                    .unwrap_or_default();
                let max_k = items
                    .last()
                    .map(|&(k, _)| format!("{:020}", (k as i128) + TWO_63))
                    .unwrap_or_default();
                for &(k, loc) in &items {
                    key_buf.clear();
                    let _ = write!(&mut key_buf, "{:020}", (k as i128) + TWO_63);
                    write_leb128_str(&mut block, &key_buf);
                    write_i32_le(&mut block, 1);
                    code_buf.clear();
                    let _ = write!(
                        &mut code_buf,
                        "{}.r{}",
                        page_codes[loc.page_idx as usize], loc.row_num
                    );
                    write_leb128_str(&mut block, &code_buf);
                }
                (items.len() as i32, min_k, max_k)
            }
            IndexBucket::IntMulti(map) => {
                let mut items: Vec<(i64, &[RowLoc])> = map
                    .iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(&k, v)| (k, v.as_slice()))
                    .collect();
                items.sort_unstable_by_key(|&(k, _)| k);
                let min_k = items
                    .first()
                    .map(|&(k, _)| format!("{:020}", (k as i128) + TWO_63))
                    .unwrap_or_default();
                let max_k = items
                    .last()
                    .map(|&(k, _)| format!("{:020}", (k as i128) + TWO_63))
                    .unwrap_or_default();
                for &(k, locs) in &items {
                    key_buf.clear();
                    let _ = write!(&mut key_buf, "{:020}", (k as i128) + TWO_63);
                    write_leb128_str(&mut block, &key_buf);
                    write_i32_le(&mut block, locs.len() as i32);
                    for &loc in locs {
                        code_buf.clear();
                        let _ = write!(
                            &mut code_buf,
                            "{}.r{}",
                            page_codes[loc.page_idx as usize], loc.row_num
                        );
                        write_leb128_str(&mut block, &code_buf);
                    }
                }
                (items.len() as i32, min_k, max_k)
            }
            IndexBucket::StrUnique(map) => {
                let mut items: Vec<(&str, RowLoc)> =
                    map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
                items.sort_unstable_by(|a, b| ordinal_cmp(a.0, b.0));
                let min_k = items.first().map(|&(k, _)| k.to_string()).unwrap_or_default();
                let max_k = items.last().map(|&(k, _)| k.to_string()).unwrap_or_default();
                for &(k, loc) in &items {
                    write_leb128_str(&mut block, k);
                    write_i32_le(&mut block, 1);
                    code_buf.clear();
                    let _ = write!(
                        &mut code_buf,
                        "{}.r{}",
                        page_codes[loc.page_idx as usize], loc.row_num
                    );
                    write_leb128_str(&mut block, &code_buf);
                }
                (items.len() as i32, min_k, max_k)
            }
            IndexBucket::StrMulti(map) => {
                let mut items: Vec<(&str, &[RowLoc])> = map
                    .iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(k, v)| (k.as_str(), v.as_slice()))
                    .collect();
                items.sort_unstable_by(|a, b| ordinal_cmp(a.0, b.0));
                let min_k = items.first().map(|&(k, _)| k.to_string()).unwrap_or_default();
                let max_k = items.last().map(|&(k, _)| k.to_string()).unwrap_or_default();
                for &(k, locs) in &items {
                    write_leb128_str(&mut block, k);
                    write_i32_le(&mut block, locs.len() as i32);
                    for &loc in locs {
                        code_buf.clear();
                        let _ = write!(
                            &mut code_buf,
                            "{}.r{}",
                            page_codes[loc.page_idx as usize], loc.row_num
                        );
                        write_leb128_str(&mut block, &code_buf);
                    }
                }
                (items.len() as i32, min_k, max_k)
            }
        };

        write_leb128_str(&mut out, &idx.col_name);
        write_i32_le(&mut out, entries_count);
        write_leb128_str(&mut out, &min_key);
        write_leb128_str(&mut out, &max_key);
        write_i32_le(&mut out, block.len() as i32);
        out.extend_from_slice(&block);
    }

    // End-of-flush marker (op 3)
    out.push(3u8);
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    write_leb128_str(&mut out, "");
    out
}

// =========================================================================
// Zero-DOM streaming page encoders & fast direct page decoders
// =========================================================================

fn encode_page_streaming(
    spec: &TableSpec,
    rows: &[PagedRow],
    encoding: Encoding,
    out: &mut Vec<u8>,
    bin_raw: &mut Vec<u8>,
) -> Result<()> {
    out.clear();
    match encoding {
        Encoding::Xml => encode_page_xml(spec, rows, out),
        Encoding::Json => encode_page_json(spec, rows, out),
        Encoding::Binary => {
            bin_raw.clear();
            encode_page_binary_raw(spec, rows, bin_raw);
            out.extend_from_slice(b"XODB");
            out.push(2u8);
            let mut comp = brotli::CompressorWriter::new(out, 4096, 4, 22);
            comp.write_all(bin_raw).map_err(|e| XodError::Codec {
                encoding: "binary",
                message: format!("brotli compression failed: {e}"),
            })?;
            comp.flush().map_err(|e| XodError::Codec {
                encoding: "binary",
                message: format!("brotli flush failed: {e}"),
            })?;
        }
    }
    Ok(())
}

fn encode_page_xml(spec: &TableSpec, rows: &[PagedRow], out: &mut Vec<u8>) {
    out.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<TablePage><Rows>");
    let entity = spec.entity_name.as_bytes();
    for row in rows {
        let _ = write!(out, "<Row code=\"r{}\"><", row.row_num);
        out.extend_from_slice(entity);
        out.push(b'>');
        for (col, val) in spec.columns.iter().zip(row.values.iter()) {
            let cname = col.name.as_bytes();
            match val {
                None => {
                    out.push(b'<');
                    out.extend_from_slice(cname);
                    out.extend_from_slice(b" nil=\"true\" />");
                }
                Some(s) if s.is_empty() => {
                    out.push(b'<');
                    out.extend_from_slice(cname);
                    out.extend_from_slice(b" />");
                }
                Some(s) => {
                    out.push(b'<');
                    out.extend_from_slice(cname);
                    out.push(b'>');
                    write_xml_escaped(s, out);
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(cname);
                    out.push(b'>');
                }
            }
        }
        out.extend_from_slice(b"</");
        out.extend_from_slice(entity);
        out.extend_from_slice(b"></Row>");
    }
    out.extend_from_slice(b"</Rows></TablePage>");
}

fn write_xml_escaped(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    if memchr::memchr3(b'&', b'<', b'>', bytes).is_none()
        && !bytes
            .iter()
            .any(|&b| b == b'\r' || (b < 0x20 && b != b'\n' && b != b'\t'))
    {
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

fn encode_page_json(spec: &TableSpec, rows: &[PagedRow], out: &mut Vec<u8>) {
    out.extend_from_slice(
        b"{\"$root\":{\"$name\":\"TablePage\",\"$children\":[{\"$name\":\"Rows\",\"$children\":[",
    );
    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(b',');
        }
        let _ = write!(
            out,
            "{{\"$name\":\"Row\",\"$attrs\":{{\"code\":\"r{}\"}},\"$children\":[{{\"$name\":",
            row.row_num
        );
        write_json_str(&spec.entity_name, out);
        out.extend_from_slice(b",\"$children\":[");
        for (fi, (col, val)) in spec.columns.iter().zip(row.values.iter()).enumerate() {
            if fi > 0 {
                out.push(b',');
            }
            out.extend_from_slice(b"{\"$name\":");
            write_json_str(&col.name, out);
            match val {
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
    if memchr::memchr2(b'"', b'\\', bytes).is_none() && !bytes.iter().any(|&b| b < 0x20) {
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

fn encode_page_binary_raw(spec: &TableSpec, rows: &[PagedRow], out: &mut Vec<u8>) {
    out.push(1u8);
    write_leb128_str(out, "TablePage");
    write_i32_le(out, 0);
    write_i32_le(out, 1);
    write_leb128_str(out, "Rows");
    write_i32_le(out, 0);
    write_i32_le(out, rows.len() as i32);

    let mut code_buf = String::with_capacity(16);
    for row in rows {
        write_leb128_str(out, "Row");
        write_i32_le(out, 1);
        write_leb128_str(out, "code");
        code_buf.clear();
        let _ = write!(&mut code_buf, "r{}", row.row_num);
        write_leb128_str(out, &code_buf);
        write_i32_le(out, 1);

        write_leb128_str(out, &spec.entity_name);
        write_i32_le(out, 0);
        write_i32_le(out, spec.columns.len() as i32);
        for (col, val) in spec.columns.iter().zip(row.values.iter()) {
            write_leb128_str(out, &col.name);
            match val {
                None => {
                    write_i32_le(out, 1);
                    write_leb128_str(out, "nil");
                    write_leb128_str(out, "true");
                    write_i32_le(out, 0);
                    out.push(0u8);
                }
                Some(s) if s.is_empty() => {
                    write_i32_le(out, 0);
                    write_i32_le(out, 0);
                    out.push(0u8);
                }
                Some(s) => {
                    write_i32_le(out, 0);
                    write_i32_le(out, 0);
                    out.push(1u8);
                    write_leb128_str(out, s);
                }
            }
        }
    }
}

fn decode_page_fast(raw: &[u8], encoding: Encoding, spec: &TableSpec) -> Result<Vec<PagedRow>> {
    match encoding {
        Encoding::Binary => decode_page_binary_direct(raw, spec),
        Encoding::Xml => decode_page_xml_direct(raw, spec),
        Encoding::Json => decode_page_via_dom(raw, spec),
    }
}

fn decode_page_via_dom(raw: &[u8], spec: &TableSpec) -> Result<Vec<PagedRow>> {
    let (_, root_opt) = parse_doc(raw)?;
    let root = root_opt
        .ok_or_else(|| XodError::InvalidDatabase("empty page document".to_string()))?;
    let rows_el = root
        .children
        .into_iter()
        .find(|c| c.name == "Rows")
        .ok_or_else(|| XodError::InvalidDatabase("page missing <Rows>".to_string()))?;

    let mut col_map: HashMap<&str, usize> = HashMap::with_capacity(spec.columns.len());
    for (i, c) in spec.columns.iter().enumerate() {
        col_map.insert(c.name.as_str(), i);
    }

    let mut out = Vec::with_capacity(rows_el.children.len());
    for row_el in rows_el.children {
        let row_num = row_el
            .attr("code")
            .and_then(|s| s.strip_prefix('r'))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or((out.len() + 1) as u32);
        let mut values = vec![None; spec.columns.len()];
        if let Some(ent) = row_el.children.into_iter().next() {
            for field in ent.children {
                if let Some(&ci) = col_map.get(field.name.as_str()) {
                    if field.attr("nil") == Some("true") {
                        values[ci] = None;
                    } else {
                        values[ci] = Some(field.text.unwrap_or_default());
                    }
                }
            }
        }
        out.push(PagedRow { row_num, values });
    }
    Ok(out)
}

fn decode_page_binary_direct(raw: &[u8], spec: &TableSpec) -> Result<Vec<PagedRow>> {
    if raw.len() < 5 || &raw[0..4] != b"XODB" || raw[4] != 2 {
        return decode_page_via_dom(raw, spec);
    }
    let mut payload = Vec::with_capacity(raw.len() * 4);
    let mut decomp = brotli::Decompressor::new(&raw[5..], 4096);
    decomp.read_to_end(&mut payload).map_err(|e| XodError::Codec {
        encoding: "binary",
        message: format!("brotli decompress failed: {e}"),
    })?;

    let mut col_map: HashMap<&str, usize> = HashMap::with_capacity(spec.columns.len());
    for (i, c) in spec.columns.iter().enumerate() {
        col_map.insert(c.name.as_str(), i);
    }

    let mut pos = 0usize;
    let has_root = payload[pos];
    pos += 1;
    if has_root == 0 {
        return Ok(Vec::new());
    }
    let _tp_name = read_leb128_str(&payload, &mut pos, "binary")?;
    let tp_attrs = read_i32_le(&payload, &mut pos, "binary")?;
    for _ in 0..tp_attrs {
        let _ = read_leb128_str(&payload, &mut pos, "binary")?;
        let _ = read_leb128_str(&payload, &mut pos, "binary")?;
    }
    let tp_children = read_i32_le(&payload, &mut pos, "binary")?;
    if tp_children == 0 {
        return Ok(Vec::new());
    }
    let _rows_name = read_leb128_str(&payload, &mut pos, "binary")?;
    let rows_attrs = read_i32_le(&payload, &mut pos, "binary")?;
    for _ in 0..rows_attrs {
        let _ = read_leb128_str(&payload, &mut pos, "binary")?;
        let _ = read_leb128_str(&payload, &mut pos, "binary")?;
    }
    let row_count = read_i32_le(&payload, &mut pos, "binary")? as usize;
    let mut out = Vec::with_capacity(row_count);

    for r_i in 0..row_count {
        let _row_tag = read_leb128_str(&payload, &mut pos, "binary")?;
        let rattrs = read_i32_le(&payload, &mut pos, "binary")?;
        let mut row_num = (r_i + 1) as u32;
        for _ in 0..rattrs {
            let k = read_leb128_str(&payload, &mut pos, "binary")?;
            let v = read_leb128_str(&payload, &mut pos, "binary")?;
            if k == "code" {
                if let Some(n) = v.strip_prefix('r').and_then(|s| s.parse::<u32>().ok()) {
                    row_num = n;
                }
            }
        }
        let rchildren = read_i32_le(&payload, &mut pos, "binary")?;
        let mut values = vec![None; spec.columns.len()];
        if rchildren > 0 {
            let _ent_name = read_leb128_str(&payload, &mut pos, "binary")?;
            let eattrs = read_i32_le(&payload, &mut pos, "binary")?;
            for _ in 0..eattrs {
                let _ = read_leb128_str(&payload, &mut pos, "binary")?;
                let _ = read_leb128_str(&payload, &mut pos, "binary")?;
            }
            let fcount = read_i32_le(&payload, &mut pos, "binary")?;
            for _ in 0..fcount {
                let fname = read_leb128_str(&payload, &mut pos, "binary")?;
                let fattrs = read_i32_le(&payload, &mut pos, "binary")?;
                let mut is_nil = false;
                for _ in 0..fattrs {
                    let ak = read_leb128_str(&payload, &mut pos, "binary")?;
                    let av = read_leb128_str(&payload, &mut pos, "binary")?;
                    if ak == "nil" && av == "true" {
                        is_nil = true;
                    }
                }
                let fchildren = read_i32_le(&payload, &mut pos, "binary")?;
                if fchildren > 0 {
                    // Fallback to DOM parser for nested complex fields
                    return decode_page_via_dom(raw, spec);
                }
                let has_text = payload[pos];
                pos += 1;
                let text = if has_text != 0 {
                    Some(read_leb128_str(&payload, &mut pos, "binary")?)
                } else {
                    None
                };
                if let Some(&ci) = col_map.get(fname.as_str()) {
                    if !is_nil {
                        values[ci] = Some(text.unwrap_or_default());
                    }
                }
            }
        }
        out.push(PagedRow { row_num, values });
    }
    Ok(out)
}

/// Fast zero-DOM XML page decoder directly into `Vec<PagedRow>`.
/// Falls back to `decode_page_via_dom` if anything unexpected (like CDATA or nested elements) is encountered.
fn decode_page_xml_direct(raw: &[u8], spec: &TableSpec) -> Result<Vec<PagedRow>> {
    let text = std::str::from_utf8(raw).map_err(|e| XodError::Codec {
        encoding: "xml",
        message: format!("invalid utf-8: {e}"),
    })?;
    let bytes = text.as_bytes();
    let mut col_map: HashMap<&str, usize> = HashMap::with_capacity(spec.columns.len());
    for (i, c) in spec.columns.iter().enumerate() {
        col_map.insert(c.name.as_str(), i);
    }

    let Some(rows_start) = find_subslice(bytes, b"<Rows>") else {
        if find_subslice(bytes, b"<Rows />").is_some() || find_subslice(bytes, b"<Rows/>").is_some()
        {
            return Ok(Vec::new());
        }
        return decode_page_via_dom(raw, spec);
    };

    let mut pos = rows_start + b"<Rows>".len();
    let mut out = Vec::with_capacity(256);
    let col_count = spec.columns.len();

    while pos < bytes.len() {
        // Find next '<'
        let Some(rel_lt) = memchr::memchr(b'<', &bytes[pos..]) else {
            break;
        };
        pos += rel_lt;
        if bytes[pos..].starts_with(b"</Rows>") {
            break;
        }
        if !bytes[pos..].starts_with(b"<Row ") {
            return decode_page_via_dom(raw, spec);
        }
        let Some(rel_gt) = memchr::memchr(b'>', &bytes[pos..]) else {
            return decode_page_via_dom(raw, spec);
        };
        let row_tag = &text[pos..pos + rel_gt];
        let row_num = extract_code_attr(row_tag).unwrap_or((out.len() + 1) as u32);
        pos += rel_gt + 1;

        // Entity opening tag <EntityName>
        let Some(rel_elt) = memchr::memchr(b'<', &bytes[pos..]) else {
            return decode_page_via_dom(raw, spec);
        };
        pos += rel_elt;
        let Some(rel_egt) = memchr::memchr(b'>', &bytes[pos..]) else {
            return decode_page_via_dom(raw, spec);
        };
        let entity_self_closing = bytes[pos + rel_egt - 1] == b'/';
        pos += rel_egt + 1;

        let mut values = vec![None; col_count];
        if !entity_self_closing {
            loop {
                let Some(rel_flt) = memchr::memchr(b'<', &bytes[pos..]) else {
                    return decode_page_via_dom(raw, spec);
                };
                pos += rel_flt;
                if bytes.get(pos + 1) == Some(&b'/') {
                    // Closing </Entity>
                    let Some(rel_close_gt) = memchr::memchr(b'>', &bytes[pos..]) else {
                        return decode_page_via_dom(raw, spec);
                    };
                    pos += rel_close_gt + 1;
                    break;
                }
                let Some(rel_fgt) = memchr::memchr(b'>', &bytes[pos..]) else {
                    return decode_page_via_dom(raw, spec);
                };
                let tag_body = &text[pos + 1..pos + rel_fgt];
                let self_close = tag_body.ends_with('/');
                let trimmed = if self_close {
                    tag_body[..tag_body.len() - 1].trim_end()
                } else {
                    tag_body
                };
                let (fname, attrs) = match trimmed.split_once(|c: char| c.is_ascii_whitespace()) {
                    Some((n, a)) => (n, a),
                    None => (trimmed, ""),
                };
                pos += rel_fgt + 1;

                if self_close {
                    if let Some(&ci) = col_map.get(fname) {
                        if !attrs.contains("nil=\"true\"") {
                            values[ci] = Some(String::new());
                        }
                    }
                    continue;
                }

                // Read text until closing </fname>
                let val_start = pos;
                let Some(rel_next_lt) = memchr::memchr(b'<', &bytes[pos..]) else {
                    return decode_page_via_dom(raw, spec);
                };
                let val_end = pos + rel_next_lt;
                pos = val_end;
                if bytes.get(pos + 1) != Some(&b'/') {
                    // Nested element or CDATA -> fall back to full DOM parser
                    return decode_page_via_dom(raw, spec);
                }
                let Some(rel_cgt) = memchr::memchr(b'>', &bytes[pos..]) else {
                    return decode_page_via_dom(raw, spec);
                };
                pos += rel_cgt + 1;

                if let Some(&ci) = col_map.get(fname) {
                    let raw_val = &text[val_start..val_end];
                    if memchr::memchr(b'&', raw_val.as_bytes()).is_none() {
                        values[ci] = Some(raw_val.to_string());
                    } else {
                        values[ci] = Some(unescape_xml_fast(raw_val));
                    }
                }
            }
        }

        // Skip </Row>
        let Some(rel_rclose) = memchr::memchr(b'<', &bytes[pos..]) else {
            return decode_page_via_dom(raw, spec);
        };
        pos += rel_rclose;
        if !bytes[pos..].starts_with(b"</Row>") {
            return decode_page_via_dom(raw, spec);
        }
        pos += b"</Row>".len();

        out.push(PagedRow { row_num, values });
    }

    Ok(out)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let mut start = 0usize;
    while let Some(rel) = memchr::memchr(first, &haystack[start..]) {
        let idx = start + rel;
        if haystack[idx..].starts_with(needle) {
            return Some(idx);
        }
        start = idx + 1;
    }
    None
}

fn extract_code_attr(tag: &str) -> Option<u32> {
    let idx = tag.find("code=\"r")?;
    let rest = &tag[idx + 7..];
    let end = rest.find('"')?;
    rest[..end].parse::<u32>().ok()
}

fn unescape_xml_fast(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&ent[2..], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(cp) = ent[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, OpenOptions};
    use crate::engine::{CascadeRule, ColumnSpec};
    use crate::storage::MemoryStorage;

    fn item_spec() -> TableSpec {
        TableSpec {
            table_name: "Bench.Item".to_string(),
            entity_name: "Item".to_string(),
            columns: vec![
                ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
                ColumnSpec::new("Sku", ColumnType::Text).unique(),
                ColumnSpec::new("CategoryId", ColumnType::Int).indexed(),
                ColumnSpec::new("Price", ColumnType::Double),
                ColumnSpec::new("Payload", ColumnType::Text),
            ],
            cascades: Vec::new(),
        }
    }

    #[test]
    fn paged_engine_roundtrip_all_formats_and_database_interop() {
        for enc in [Encoding::Xml, Encoding::Json, Encoding::Binary] {
            let storage = MemoryStorage::new();
            let eng = PagedEngine::open_or_create(
                storage,
                PagedOptions {
                    db_name: "bench".to_string(),
                    encoding: enc,
                    page_size_bytes: 4096,
                    durability: DurabilityMode::Buffered,
                },
            )
            .unwrap();
            eng.register_table(item_spec()).unwrap();

            let rows: Vec<Vec<Option<String>>> = (0..120)
                .map(|i| {
                    vec![
                        None,
                        Some(format!("SKU-{i:05}")),
                        Some(((i % 10) + 1).to_string()),
                        Some(format!("{:.2}", (i as f64) * 1.5)),
                        Some(format!("payload text {i} & <tag>")),
                    ]
                })
                .collect();
            let ids = eng.insert_batch("Bench.Item", rows).unwrap();
            assert_eq!(ids.len(), 120);
            assert_eq!(ids[0], 1);
            assert_eq!(ids[119], 120);
            eng.flush().unwrap();

            // Clone underlying MemoryStorage and reopen lazily!
            let snap = eng.storage.read().unwrap().clone();
            let eng2 = PagedEngine::open_or_create(
                snap.clone(),
                PagedOptions {
                    db_name: "bench".to_string(),
                    encoding: enc,
                    page_size_bytes: 4096,
                    durability: DurabilityMode::Buffered,
                },
            )
            .unwrap();
            eng2.register_table(item_spec()).unwrap();

            assert_eq!(eng2.count("Bench.Item").unwrap(), 120);
            assert_eq!(
                eng2.last("Bench.Item").unwrap().unwrap().get(0),
                Some("120")
            );
            let r50 = eng2.get_by_int_pk("Bench.Item", 50).unwrap().unwrap();
            assert_eq!(r50.get(1), Some("SKU-00049"));
            assert_eq!(r50.get(4), Some("payload text 49 & <tag>"));

            let cat3 = eng2.query_by_int_index("Bench.Item", 2, 3).unwrap();
            assert_eq!(cat3.len(), 12);

            let deep = eng2.page_slice("Bench.Item", 100, 10).unwrap();
            assert_eq!(deep.len(), 10);
            assert_eq!(deep[0].get(0), Some("101"));
            assert_eq!(deep[9].get(0), Some("110"));

            // Insert 1 more, update 1, delete 2, flush, then open in standard Database::open!
            let extra_id = eng2
                .insert_one(
                    "Bench.Item",
                    vec![
                        None,
                        Some("SKU-EXTRA".to_string()),
                        Some("3".to_string()),
                        Some("99.99".to_string()),
                        Some("extra".to_string()),
                    ],
                )
                .unwrap();
            assert_eq!(extra_id, 121);

            eng2.update_non_indexed_int_pk("Bench.Item", 50, 3, |v| {
                *v = Some("999.5".to_string());
            })
            .unwrap();
            eng2.delete_by_int_pks("Bench.Item", &[10, 20]).unwrap();
            eng2.flush().unwrap();

            assert_eq!(eng2.count("Bench.Item").unwrap(), 119);
            assert!(eng2.get_by_int_pk("Bench.Item", 10).unwrap().is_none());
            assert_eq!(
                eng2.get_by_int_pk("Bench.Item", 50).unwrap().unwrap().get(3),
                Some("999.5")
            );

            // Verify standard Database::open + index verification + SQL query!
            let final_snap = eng2.storage.read().unwrap().clone();
            let db = Database::open(&final_snap, OpenOptions::default()).unwrap();
            let res = db
                .query("SELECT COUNT(*) FROM \"Bench.Item\"", None)
                .unwrap();
            assert!(matches!(
                res.rows[0][0],
                crate::sql::types::SqlValue::Integer(119)
            ));
            let r50_sql = db
                .query("SELECT Price FROM \"Bench.Item\" WHERE Id = 50", None)
                .unwrap();
            assert!(matches!(
                r50_sql.rows[0][0],
                crate::sql::types::SqlValue::Double(d) if (d - 999.5).abs() < 1e-9
            ));
        }
    }

    #[test]
    fn paged_engine_cascade_and_concurrency() {
        let storage = MemoryStorage::new();
        let eng = Arc::new(
            PagedEngine::open_or_create(
                storage,
                PagedOptions {
                    db_name: "rel".to_string(),
                    encoding: Encoding::Xml,
                    page_size_bytes: 4096,
                    durability: DurabilityMode::Immediate,
                },
            )
            .unwrap(),
        );
        eng.register_table(TableSpec {
            table_name: "Parent".to_string(),
            entity_name: "Parent".to_string(),
            columns: vec![
                ColumnSpec::new("Id", ColumnType::Int).key(),
                ColumnSpec::new("Val", ColumnType::Int),
            ],
            cascades: vec![CascadeRule {
                child_table: "Child".to_string(),
                child_fk_column: "ParentId".to_string(),
            }],
        })
        .unwrap();
        eng.register_table(TableSpec {
            table_name: "Child".to_string(),
            entity_name: "Child".to_string(),
            columns: vec![
                ColumnSpec::new("Id", ColumnType::Int).key(),
                ColumnSpec::new("ParentId", ColumnType::Int).indexed(),
            ],
            cascades: Vec::new(),
        })
        .unwrap();

        let parents: Vec<_> = (1..=50)
            .map(|i| vec![Some(i.to_string()), Some("0".to_string())])
            .collect();
        eng.insert_batch("Parent", parents).unwrap();
        let children: Vec<_> = (1..=100)
            .map(|i| vec![Some(i.to_string()), Some((((i - 1) / 2) + 1).to_string())])
            .collect();
        eng.insert_batch("Child", children).unwrap();

        // Concurrent readers + 1 writer
        let mut handles = Vec::new();
        for _ in 0..4 {
            let e = Arc::clone(&eng);
            handles.push(std::thread::spawn(move || {
                for id in 1..=50 {
                    let r = e.get_by_int_pk("Parent", id).unwrap().unwrap();
                    assert_eq!(r.get(0), Some(id.to_string().as_str()));
                }
            }));
        }
        {
            let e = Arc::clone(&eng);
            handles.push(std::thread::spawn(move || {
                for id in 1..=50 {
                    e.update_non_indexed_int_pk("Parent", id, 1, |v| {
                        *v = Some((id * 10).to_string());
                    })
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // Cascade delete 5 parents -> deletes 10 children
        eng.delete_by_int_pks("Parent", &[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(eng.count("Parent").unwrap(), 45);
        assert_eq!(eng.count("Child").unwrap(), 90);
    }
}
