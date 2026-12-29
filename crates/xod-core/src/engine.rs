use std::collections::{BTreeMap, BTreeSet, HashSet};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::codec::{parse_doc, write_doc, Encoding};
use crate::crypto::{
    encrypt_file_xodenc2, encrypt_property_aes256k, hash_property, password_passphrase,
    wrap_property_key, CryptoHash, FileUnwrapper,
};
use crate::database::{Database, OpenOptions};
use crate::dom::Element;
use crate::error::{Result, XodError};
use crate::index::{
    encode_index_delta, norm_key, ordinal_cmp, read_index, write_index_v2, IndexDeltaOp,
};
use crate::schema::{parse_schema_manifest, ColumnType, TableColumnTypes};
use crate::sql::{QueryOptions, SqlError, SqlResult};
use crate::storage::{MemoryStorage, StorageBackend, WritableStorage};

const WAL_FILE: &str = "transaction.xwal";
const PWLOG_FILE: &str = "password.xpwlog";

/// Commit durability mode for [`XodEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurabilityMode {
    /// Every mutation commits immediately through `.xwal`.
    Immediate,
    /// Mutations are staged in memory until [`XodEngine::flush`] (or `commit`).
    Buffered,
}

/// Property-level `[Crypto]` specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoSpec {
    Hash(CryptoHash),
    Aes256,
}

/// Schema and constraint specification for one table column.
#[derive(Debug, Clone)]
pub struct ColumnSpec {
    pub name: String,
    pub col_type: ColumnType,
    pub key: bool,
    pub autonumber: bool,
    pub required: bool,
    pub unique: bool,
    pub indexed: bool,
    pub crypto: Option<CryptoSpec>,
}

impl ColumnSpec {
    pub fn new(name: impl Into<String>, col_type: ColumnType) -> Self {
        Self {
            name: name.into(),
            col_type,
            key: false,
            autonumber: false,
            required: false,
            unique: false,
            indexed: false,
            crypto: None,
        }
    }

    pub fn key(mut self) -> Self {
        self.key = true;
        self.indexed = true;
        self.unique = true;
        self
    }

    pub fn autonumber(mut self) -> Self {
        self.autonumber = true;
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn unique(mut self) -> Self {
        self.unique = true;
        self.indexed = true;
        self
    }

    pub fn indexed(mut self) -> Self {
        self.indexed = true;
        self
    }

    pub fn crypto(mut self, spec: CryptoSpec) -> Self {
        self.crypto = Some(spec);
        self
    }
}

/// Cascade delete rule: when a row in this table is deleted, also delete all rows in
/// `child_table` whose `child_fk_column` equals this row's primary key (supports self-referencing FKs).
#[derive(Debug, Clone)]
pub struct CascadeRule {
    pub child_table: String,
    pub child_fk_column: String,
}

/// Full specification of a mutable table.
#[derive(Debug, Clone)]
pub struct TableSpec {
    pub table_name: String,
    pub entity_name: String,
    pub columns: Vec<ColumnSpec>,
    pub cascades: Vec<CascadeRule>,
}

impl TableSpec {
    pub fn key_column(&self) -> Option<&ColumnSpec> {
        self.columns.iter().find(|c| c.key)
    }

    pub fn column(&self, name: &str) -> Option<&ColumnSpec> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn column_types(&self) -> TableColumnTypes {
        self.columns
            .iter()
            .map(|c| (c.name.clone(), c.col_type.clone()))
            .collect()
    }
}

/// Options for opening or creating a [`XodEngine`].
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub db_name: String,
    pub encoding: Encoding,
    pub page_size: usize,
    pub durability: DurabilityMode,
    pub password: Option<String>,
    pub application_key: Option<String>,
    pub auto_recover: bool,
    /// Optional deterministic entropy seed for reproducible tests.
    /// When `None` (default), keys, salts, nonces, and UUIDs come from the OS / WebCrypto CSPRNG.
    pub entropy_seed: Option<u64>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            db_name: "app".to_string(),
            encoding: Encoding::Xml,
            page_size: 500,
            durability: DurabilityMode::Immediate,
            password: None,
            application_key: None,
            auto_recover: true,
            entropy_seed: None,
        }
    }
}

/// Serialized WAL / password-change recovery journal stored in `transaction.xwal` / `password.xpwlog`.
#[derive(Debug, Serialize, Deserialize)]
struct WalJournal {
    version: u32,
    kind: String,
    /// Original file contents before mutation (base64) for every modified or deleted file.
    pre_images: BTreeMap<String, String>,
    /// Files newly created by this commit (to be deleted on rollback/recovery).
    created: Vec<String>,
}

/// Report from running crash recovery on storage.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RecoveryReport {
    pub recovered_wal: bool,
    pub recovered_pwlog: bool,
    pub restored_files: usize,
    pub removed_orphans: usize,
}

/// Returns `true` if `file_name` is an atomic-write `.tmp` file whose target (before `.tmp`)
/// is a XOD database or journal file. Unrelated user files (such as `notes.txt.tmp`) return `false`.
fn is_database_tmp_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    let Some(target) = lower.strip_suffix(".tmp") else {
        return false;
    };
    let has_named_ext = |ext: &str| target.len() > ext.len() && target.ends_with(ext);
    target == WAL_FILE
        || target == PWLOG_FILE
        || has_named_ext(".xod")
        || has_named_ext(".xodj")
        || has_named_ext(".xodb")
        || has_named_ext(".xtab")
        || has_named_ext(".xpag")
        || has_named_ext(".xidx")
}

/// Recovers an interrupted `transaction.xwal` or `password.xpwlog` on `storage`, restoring
/// the database cleanly to its last committed state and removing leftover database `.tmp` files.
pub fn recover_storage<S: StorageBackend + WritableStorage>(storage: &mut S) -> Result<RecoveryReport> {
    let mut report = RecoveryReport::default();

    for (file, flag) in [(WAL_FILE, true), (PWLOG_FILE, false)] {
        if !storage.exists(file) {
            continue;
        }
        let raw = storage.read_file(file)?;
        let journal: WalJournal = serde_json::from_slice(&raw).map_err(|e| {
            XodError::InvalidDatabase(format!("corrupt recovery journal {file}: {e}"))
        })?;
        for (fname, b64) in &journal.pre_images {
            let orig = BASE64.decode(b64).map_err(|e| {
                XodError::InvalidDatabase(format!("corrupt pre-image for {fname}: {e}"))
            })?;
            storage.write_file(fname, &orig)?;
            report.restored_files += 1;
        }
        for orphan in &journal.created {
            if !journal.pre_images.contains_key(orphan) {
                storage.remove_file(orphan)?;
                report.removed_orphans += 1;
            }
        }
        storage.remove_file(file)?;
        if flag {
            report.recovered_wal = true;
        } else {
            report.recovered_pwlog = true;
        }
    }

    for file in storage.list_files()? {
        if is_database_tmp_file(&file) {
            storage.remove_file(&file)?;
            report.removed_orphans += 1;
        }
    }

    Ok(report)
}

#[derive(Debug, Clone)]
struct StoredRow {
    row_code: String, // e.g. "r1"
    entity: Element,
}

#[derive(Debug, Clone)]
struct StoredPage {
    page_code: String, // e.g. "p00010001"
    file: String,      // e.g. "p00010001.xpag"
    rows: Vec<StoredRow>,
    next_row_num: u64,
    dirty: bool,
    is_new: bool,
}

#[derive(Debug, Clone)]
struct StoredTable {
    spec: TableSpec,
    pages: Vec<StoredPage>,
    next_page_num: u64,
    autonumber: i64,
    /// `prop -> normalized_key -> set of full_codes ("page.row")`.
    index: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    /// Whether the `.xidx` file already exists as a `marker = -5` binary file on storage.
    has_binary_index_on_disk: bool,
    index_generation: i64,
    pending_index_deltas: Vec<IndexDeltaOp>,
    needs_full_index_rewrite: bool,
    tab_dirty: bool,
}

#[derive(Debug, Clone)]
struct EngineState {
    root_file: String,
    db_root: Element,
    tables: BTreeMap<String, StoredTable>,
    dropped_files: Vec<String>,
    root_dirty: bool,
}

/// Full transactional read/write XOD engine supporting incremental CRUD, schema constraints,
/// cascade deletes, incremental `XIDX2` delta-log appends, `.xwal` crash recovery, `Compact`,
/// `ChangePassword`, and `PLAN-045` SQL queries.
pub struct XodEngine<S: StorageBackend + WritableStorage> {
    storage: S,
    options: EngineOptions,
    state: EngineState,
    data_key: Option<[u8; 32]>,
    tx_snapshot: Option<EngineState>,
    entropy_counter: u64,
}

impl<S: StorageBackend + WritableStorage> XodEngine<S> {
    /// Opens an existing database or creates a new one if none exists in `storage`.
    pub fn open_or_create(mut storage: S, options: EngineOptions) -> Result<Self> {
        let has_journal = storage.exists(WAL_FILE) || storage.exists(PWLOG_FILE);
        let has_db_tmp = storage
            .list_files()?
            .iter()
            .any(|f| is_database_tmp_file(f));
        if options.auto_recover && (has_journal || has_db_tmp) {
            recover_storage(&mut storage)?;
        } else if has_journal {
            return Err(XodError::RecoveryRequired(
                "unrecovered journal present; call recover_storage() first".to_string(),
            ));
        }

        let files = storage.list_files()?;
        let existing_root = files.iter().find(|f| {
            let l = f.to_ascii_lowercase();
            l.ends_with(".xod") || l.ends_with(".xodj") || l.ends_with(".xodb")
        });

        if let Some(root_file) = existing_root.cloned() {
            Self::load_existing(storage, options, root_file)
        } else {
            Self::init_new(storage, options)
        }
    }

    fn init_new(storage: S, options: EngineOptions) -> Result<Self> {
        let root_file = format!("{}.{}", options.db_name, options.encoding.root_extension());
        let mut db_root = Element::new("Database");
        db_root.set_attr("Format", options.encoding.format_attr());
        db_root.set_attr("Version", "2.2");

        let mut engine = Self {
            storage,
            options,
            state: EngineState {
                root_file,
                db_root,
                tables: BTreeMap::new(),
                dropped_files: Vec::new(),
                root_dirty: true,
            },
            data_key: None,
            tx_snapshot: None,
            entropy_counter: 1,
        };
        engine.flush()?;
        Ok(engine)
    }

    fn load_existing(storage: S, mut options: EngineOptions, root_file: String) -> Result<Self> {
        let mut unwrapper = FileUnwrapper::new(options.password.as_deref());
        let db_raw = storage.read_file(&root_file)?;
        let db_plain = unwrapper.unwrap(&db_raw)?;
        let (detected_enc, db_root_opt) = parse_doc(&db_plain)?;
        options.encoding = detected_enc;
        let db_root = db_root_opt
            .ok_or_else(|| XodError::InvalidDatabase(format!("empty root: {root_file}")))?;
        if db_root.name != "Database" {
            return Err(XodError::InvalidDatabase(format!(
                "not a database file: {root_file}"
            )));
        }

        // Unwrap existing PropertyKey if present so we can encrypt/decrypt AES256 properties seamlessly.
        let mut data_key = None;
        if let Some(key_el) = db_root.child("PropertyKey") {
            let secret = if key_el.attr("protector") == Some("application") {
                options.application_key.clone()
            } else {
                options
                    .password
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .map(password_passphrase)
            };
            if let Some(sec) = secret {
                if let Some(salt_b64) = key_el.attr("salt") {
                    if let (Ok(salt), Ok(wrapped)) = (
                        BASE64.decode(salt_b64),
                        BASE64.decode(key_el.text.as_deref().unwrap_or("")),
                    ) {
                        if wrapped.len() >= 28 {
                            use aes_gcm::{
                                aead::{AeadInPlace, KeyInit},
                                Aes256Gcm, Nonce, Tag,
                            };
                            use hmac::Hmac;
                            use pbkdf2::pbkdf2;
                            let mut kek = [0u8; 32];
                            let _ = pbkdf2::<Hmac<Sha256>>(
                                sec.as_bytes(),
                                &salt,
                                100_000,
                                &mut kek,
                            );
                            if let Ok(cipher) = Aes256Gcm::new_from_slice(&kek) {
                                let mut buf = wrapped[28..].to_vec();
                                if cipher
                                    .decrypt_in_place_detached(
                                        Nonce::from_slice(&wrapped[0..12]),
                                        b"XOD property key v1",
                                        &mut buf,
                                        Tag::from_slice(&wrapped[12..28]),
                                    )
                                    .is_ok()
                                    && buf.len() == 32
                                {
                                    let mut dk = [0u8; 32];
                                    dk.copy_from_slice(&buf);
                                    data_key = Some(dk);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut files = storage.list_files()?;
        files.sort();
        let mut tables = BTreeMap::new();

        for tf in files.iter().filter(|f| f.ends_with(".xtab")) {
            let table_name = tf.strip_suffix(".xtab").unwrap().to_string();
            let t_raw = storage.read_file(tf)?;
            let t_plain = unwrapper.unwrap(&t_raw)?;
            let (_, t_root_opt) = parse_doc(&t_plain)?;
            let t_root = t_root_opt
                .ok_or_else(|| XodError::InvalidDatabase(format!("empty table: {tf}")))?;

            let autonumber = t_root
                .child("Autonumber")
                .and_then(|a| a.attr("value"))
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);

            let manifest = t_root.child("Schema").map(parse_schema_manifest);
            let pages_el = t_root
                .child("Pages")
                .ok_or_else(|| XodError::InvalidDatabase(format!("table {tf} missing <Pages>")))?;

            let mut pages = Vec::new();
            let mut entity_name = table_name
                .rsplit('.')
                .next()
                .unwrap_or(&table_name)
                .to_string();
            let mut max_page_num = 0u64;

            for page_ref in &pages_el.children {
                let page_file = page_ref.attr("file").unwrap_or("").to_string();
                let page_code = page_file
                    .strip_suffix(".xpag")
                    .unwrap_or(&page_file)
                    .to_string();
                max_page_num += 1;
                let p_raw = storage.read_file(&page_file)?;
                let p_plain = unwrapper.unwrap(&p_raw)?;
                let (_, p_root_opt) = parse_doc(&p_plain)?;
                let p_root = p_root_opt
                    .ok_or_else(|| XodError::InvalidDatabase(format!("empty page: {page_file}")))?;
                let rows_el = p_root.child("Rows").ok_or_else(|| {
                    XodError::InvalidDatabase(format!("page {page_file} missing <Rows>"))
                })?;

                let mut rows = Vec::with_capacity(rows_el.children.len());
                let mut max_row_num = 0u64;
                for row_el in &rows_el.children {
                    let rcode = row_el.attr("code").unwrap_or("r1").to_string();
                    if let Some(num) = rcode.strip_prefix('r').and_then(|s| s.parse::<u64>().ok()) {
                        max_row_num = max_row_num.max(num);
                    } else {
                        max_row_num += 1;
                    }
                    if let Some(ent) = row_el.children.first() {
                        entity_name = ent.name.clone();
                        rows.push(StoredRow {
                            row_code: rcode,
                            entity: ent.clone(),
                        });
                    }
                }
                pages.push(StoredPage {
                    page_code,
                    file: page_file,
                    rows,
                    next_row_num: max_row_num + 1,
                    dirty: false,
                    is_new: false,
                });
            }

            let mut index = BTreeMap::new();
            let mut has_binary_index = false;
            let xidx_name = format!("{table_name}.xidx");
            if storage.exists(&xidx_name) {
                let raw = storage.read_file(&xidx_name)?;
                let plain = unwrapper.unwrap(&raw)?;
                let idx = read_index(&xidx_name, &plain)?;
                has_binary_index = idx.marker == Some(-5) && options.password.is_none();
                index = idx.properties;
            }

            let columns: Vec<ColumnSpec> = manifest
                .unwrap_or_default()
                .into_iter()
                .map(|(name, ct)| {
                    let is_indexed = index.contains_key(&name);
                    let mut c = ColumnSpec::new(name, ct);
                    c.indexed = is_indexed;
                    c
                })
                .collect();

            tables.insert(
                table_name.clone(),
                StoredTable {
                    spec: TableSpec {
                        table_name,
                        entity_name,
                        columns,
                        cascades: Vec::new(),
                    },
                    pages,
                    next_page_num: max_page_num + 1,
                    autonumber,
                    index,
                    has_binary_index_on_disk: has_binary_index,
                    index_generation: 1,
                    pending_index_deltas: Vec::new(),
                    needs_full_index_rewrite: false,
                    tab_dirty: false,
                },
            );
        }

        Ok(Self {
            storage,
            options,
            state: EngineState {
                root_file,
                db_root,
                tables,
                dropped_files: Vec::new(),
                root_dirty: false,
            },
            data_key,
            tx_snapshot: None,
            entropy_counter: 1,
        })
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Registers a table schema, constraints (`key`, `autonumber`, `required`, `unique`, `indexed`, `crypto`),
    /// and cascade rules. Creates the table if it does not yet exist; upgrades constraints if it does.
    pub fn register_table(&mut self, spec: TableSpec) -> Result<()> {
        let needs_aes = spec
            .columns
            .iter()
            .any(|c| matches!(c.crypto, Some(CryptoSpec::Aes256)));
        if needs_aes {
            self.ensure_property_key()?;
        }

        let tname = spec.table_name.clone();
        if let Some(existing) = self.state.tables.get_mut(&tname) {
            // Recompute autonumber high-water mark from existing rows if an int autonumber key exists
            if let Some(key_col) = spec.key_column() {
                if key_col.autonumber && matches!(key_col.col_type, ColumnType::Int) {
                    for p in &existing.pages {
                        for r in &p.rows {
                            if let Some(v) = element_scalar(&r.entity, &key_col.name) {
                                if let Ok(n) = v.parse::<i64>() {
                                    existing.autonumber = existing.autonumber.max(n);
                                }
                            }
                        }
                    }
                }
            }
            existing.spec = spec;
            // Ensure in-memory index has buckets for all indexed/unique columns
            let mut rebuilt = false;
            for col in &existing.spec.columns {
                if (col.indexed || col.unique || col.key) && !existing.index.contains_key(&col.name)
                {
                    let mut bucket: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                    for p in &existing.pages {
                        for r in &p.rows {
                            let val = element_scalar(&r.entity, &col.name);
                            if let Some(nk) = norm_key(&col.col_type, val.as_deref(), 2)? {
                                bucket
                                    .entry(nk)
                                    .or_default()
                                    .insert(format!("{}.{}", p.page_code, r.row_code));
                            }
                        }
                    }
                    existing.index.insert(col.name.clone(), bucket);
                    rebuilt = true;
                }
            }
            if rebuilt {
                existing.needs_full_index_rewrite = true;
            }
            existing.tab_dirty = true;
        } else {
            let mut index = BTreeMap::new();
            for col in &spec.columns {
                if col.indexed || col.unique || col.key {
                    index.insert(col.name.clone(), BTreeMap::new());
                }
            }
            let has_indexes = !index.is_empty();
            self.state.tables.insert(
                tname,
                StoredTable {
                    spec,
                    pages: Vec::new(),
                    next_page_num: 1,
                    autonumber: 0,
                    index,
                    has_binary_index_on_disk: false,
                    index_generation: 1,
                    pending_index_deltas: Vec::new(),
                    needs_full_index_rewrite: has_indexes,
                    tab_dirty: true,
                },
            );
        }

        if self.should_auto_flush() {
            self.flush()?;
        }
        Ok(())
    }

    fn ensure_entity_registered<T: crate::entity::XodEntity>(&mut self) -> Result<()> {
        if !self.state.tables.contains_key(T::table_name()) {
            self.register_table(T::table_spec())?;
        }
        Ok(())
    }

    /// Inserts a strongly-typed [`XodEntity`](crate::entity::XodEntity), auto-registering its table on first use.
    pub fn insert<T: crate::entity::XodEntity>(&mut self, entity: &T) -> Result<String> {
        self.ensure_entity_registered::<T>()?;
        self.insert_raw(T::table_name(), entity.to_fields())
    }

    /// Atomically inserts a slice of strongly-typed entities, auto-registering the table on first use.
    pub fn insert_range<T: crate::entity::XodEntity>(&mut self, items: &[T]) -> Result<Vec<String>> {
        self.ensure_entity_registered::<T>()?;
        let rows = items.iter().map(T::to_fields).collect();
        self.insert_batch_raw(T::table_name(), rows)
    }

    /// Updates a strongly-typed entity matched by its primary key field.
    pub fn update<T: crate::entity::XodEntity>(&mut self, entity: &T) -> Result<bool> {
        self.ensure_entity_registered::<T>()?;
        let spec = T::table_spec();
        let key_col = spec.key_column().ok_or_else(|| {
            XodError::InvalidDatabase(format!(
                "entity '{}' has no [key] column for update",
                T::table_name()
            ))
        })?;
        let fields = entity.to_fields();
        let key_val = fields
            .get(&key_col.name)
            .and_then(|v| v.as_deref())
            .ok_or_else(|| {
                XodError::InvalidDatabase(format!(
                    "entity '{}' key column '{}' is null",
                    T::table_name(),
                    key_col.name
                ))
            })?
            .to_string();
        self.update_raw(T::table_name(), &key_val, fields)
    }

    /// Deletes a strongly-typed entity matched by its primary key field (with cascade rules).
    pub fn delete<T: crate::entity::XodEntity>(&mut self, entity: &T) -> Result<usize> {
        if !self.state.tables.contains_key(T::table_name()) {
            return Ok(0);
        }
        let spec = T::table_spec();
        let key_col = spec.key_column().ok_or_else(|| {
            XodError::InvalidDatabase(format!(
                "entity '{}' has no [key] column for delete",
                T::table_name()
            ))
        })?;
        let fields = entity.to_fields();
        let key_val = fields
            .get(&key_col.name)
            .and_then(|v| v.as_deref())
            .ok_or_else(|| {
                XodError::InvalidDatabase(format!(
                    "entity '{}' key column '{}' is null",
                    T::table_name(),
                    key_col.name
                ))
            })?
            .to_string();
        self.delete_raw(T::table_name(), &key_val)
    }

    /// Reads all rows of `T` as strongly-typed Rust structs.
    pub fn select<T: crate::entity::XodEntity>(&self) -> Result<Vec<T>> {
        let snap = self.open_snapshot()?;
        snap.select::<T>()
    }

    /// Filters rows of `T` with a Rust closure predicate (mirroring `.NET`'s `db.Query<T>(...)`).
    pub fn query<T: crate::entity::XodEntity, F: FnMut(&T) -> bool>(
        &self,
        mut predicate: F,
    ) -> Result<Vec<T>> {
        Ok(self
            .select::<T>()?
            .into_iter()
            .filter(|item| predicate(item))
            .collect())
    }

    /// Returns the first row of `T` matching `predicate`, or `None`.
    pub fn find<T: crate::entity::XodEntity, F: FnMut(&T) -> bool>(
        &self,
        mut predicate: F,
    ) -> Result<Option<T>> {
        for item in self.select::<T>()? {
            if predicate(&item) {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// Counts all rows of `T` in memory without decoding pages.
    pub fn count<T: crate::entity::XodEntity>(&self) -> usize {
        self.state
            .tables
            .get(T::table_name())
            .map(|t| t.pages.iter().map(|p| p.rows.len()).sum())
            .unwrap_or(0)
    }

    /// Starts an explicit transaction. All changes stay buffered until [`commit`](Self::commit)
    /// or are discarded cleanly by [`rollback`](Self::rollback).
    pub fn begin_transaction(&mut self) -> Result<()> {
        if self.tx_snapshot.is_some() {
            return Err(XodError::InvalidDatabase(
                "a transaction is already active".to_string(),
            ));
        }
        self.tx_snapshot = Some(self.state.clone());
        Ok(())
    }

    /// Commits the active transaction atomically via `transaction.xwal`.
    pub fn commit(&mut self) -> Result<()> {
        if self.tx_snapshot.is_none() {
            return Err(XodError::InvalidDatabase(
                "no active transaction to commit".to_string(),
            ));
        }
        match self.flush() {
            Ok(()) => {
                self.tx_snapshot = None;
                Ok(())
            }
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    /// Discards all uncommitted changes in the active transaction.
    pub fn rollback(&mut self) {
        if let Some(snap) = self.tx_snapshot.take() {
            self.state = snap;
        }
    }

    /// Low-level untyped insert into `table_name`, enforcing `[Required]`, `[UniqueKey]`,
    /// auto-numbering, and `[Crypto]` hashing/AES-256 encryption. Returns the assigned row code (`"page.row"`).
    pub fn insert_raw(
        &mut self,
        table_name: &str,
        fields: BTreeMap<String, Option<String>>,
    ) -> Result<String> {
        let saved = if self.tx_snapshot.is_none() {
            Some(self.state.clone())
        } else {
            None
        };
        match self.insert_inner(table_name, fields) {
            Ok(code) => {
                if self.should_auto_flush() {
                    if let Err(e) = self.flush() {
                        if let Some(s) = saved {
                            self.state = s;
                        }
                        return Err(e);
                    }
                }
                Ok(code)
            }
            Err(e) => {
                if let Some(s) = saved {
                    self.state = s;
                }
                Err(e)
            }
        }
    }

    /// Low-level untyped atomic batch insert. If any row fails validation, none are kept.
    pub fn insert_batch_raw(
        &mut self,
        table_name: &str,
        rows: Vec<BTreeMap<String, Option<String>>>,
    ) -> Result<Vec<String>> {
        let saved = self.state.clone();
        let mut codes = Vec::with_capacity(rows.len());
        for fields in rows {
            match self.insert_inner(table_name, fields) {
                Ok(c) => codes.push(c),
                Err(e) => {
                    self.state = saved;
                    return Err(e);
                }
            }
        }
        if self.should_auto_flush() {
            if let Err(e) = self.flush() {
                self.state = saved;
                return Err(e);
            }
        }
        Ok(codes)
    }

    fn insert_inner(
        &mut self,
        table_name: &str,
        mut fields: BTreeMap<String, Option<String>>,
    ) -> Result<String> {
        let full_name = self.resolve_table_name(table_name)?;
        let spec = self.state.tables[&full_name].spec.clone();
        let page_size = self.options.page_size.max(1);

        // 1. Auto-numbering for missing/empty autonumber columns
        for col in &spec.columns {
            if !col.autonumber {
                continue;
            }
            let missing = fields
                .get(&col.name)
                .map_or(true, |v| v.as_deref().map_or(true, |s| s.is_empty() || s == "0"));
            if missing {
                match col.col_type {
                    ColumnType::Int => {
                        let t = self.state.tables.get_mut(&full_name).unwrap();
                        t.autonumber += 1;
                        let next_id = t.autonumber;
                        fields.insert(col.name.clone(), Some(next_id.to_string()));
                    }
                    ColumnType::Uuid => {
                        let uuid = self.next_uuid_v4()?;
                        fields.insert(col.name.clone(), Some(uuid));
                    }
                    _ => {}
                }
            } else if matches!(col.col_type, ColumnType::Int) {
                if let Some(Some(s)) = fields.get(&col.name) {
                    if let Ok(n) = s.parse::<i64>() {
                        let t = self.state.tables.get_mut(&full_name).unwrap();
                        t.autonumber = t.autonumber.max(n);
                    }
                }
            }
        }

        // 2. Validate [Required] and apply [Crypto]
        for col in &spec.columns {
            let val = fields.get(&col.name).and_then(|o| o.as_deref());
            if col.required && val.map_or(true, str::is_empty) {
                return Err(XodError::InvalidDatabase(format!(
                    "[Required] violation: {full_name}.{} cannot be null or empty",
                    col.name
                )));
            }
            if let (Some(crypto), Some(plain)) = (col.crypto, val) {
                let transformed = match crypto {
                    CryptoSpec::Hash(h) => hash_property(plain, h),
                    CryptoSpec::Aes256 => {
                        let dk = self.data_key.ok_or_else(|| {
                            XodError::Crypto("no PropertyKey available for AES256 column".to_string())
                        })?;
                        let nonce = self.next_nonce12()?;
                        encrypt_property_aes256k(plain, &dk, nonce)?
                    }
                };
                fields.insert(col.name.clone(), Some(transformed));
            }
        }

        // 3. Validate [UniqueKey] / primary key uniqueness before mutating state
        {
            let t = &self.state.tables[&full_name];
            for col in &spec.columns {
                if !(col.unique || col.key) {
                    continue;
                }
                let val = fields.get(&col.name).and_then(|o| o.as_deref());
                if let Some(nk) = norm_key(&col.col_type, val, 2)? {
                    if let Some(bucket) = t.index.get(&col.name) {
                        if bucket.get(&nk).is_some_and(|s| !s.is_empty()) {
                            return Err(XodError::InvalidDatabase(format!(
                                "[UniqueKey] violation on {full_name}.{}: duplicate value '{}'",
                                col.name,
                                val.unwrap_or("")
                            )));
                        }
                    }
                }
            }
        }

        // 4. Build entity Element
        let mut entity = Element::new(spec.entity_name.clone());
        let mut written_cols = HashSet::new();
        for col in &spec.columns {
            written_cols.insert(col.name.clone());
            let mut fe = Element::new(col.name.clone());
            match fields.get(&col.name).and_then(|o| o.as_ref()) {
                Some(s) if !s.is_empty() => fe.text = Some(s.clone()),
                Some(_) => {}
                None => fe.set_attr("nil", "true"),
            }
            entity.children.push(fe);
        }
        // Preserve any extra dynamic columns not in spec
        for (k, v) in &fields {
            if written_cols.contains(k) {
                continue;
            }
            let mut fe = Element::new(k.clone());
            match v {
                Some(s) if !s.is_empty() => fe.text = Some(s.clone()),
                Some(_) => {}
                None => fe.set_attr("nil", "true"),
            }
            entity.children.push(fe);
        }

        // 5. Append to last page with room, or create a new page
        let t_idx = self
            .state
            .tables
            .keys()
            .position(|k| k == &full_name)
            .unwrap_or(0);
        let t = self.state.tables.get_mut(&full_name).unwrap();
        let need_new_page = t.pages.last().map_or(true, |p| p.rows.len() >= page_size);
        if need_new_page {
            let pnum = t.next_page_num;
            t.next_page_num += 1;
            let page_code = format!("p{:04x}{:04x}", t_idx + 1, pnum);
            let file = format!("{page_code}.xpag");
            t.pages.push(StoredPage {
                page_code,
                file,
                rows: Vec::new(),
                next_row_num: 1,
                dirty: true,
                is_new: true,
            });
        }
        let page = t.pages.last_mut().unwrap();
        let rcode = format!("r{}", page.next_row_num);
        page.next_row_num += 1;
        let full_code = format!("{}.{}", page.page_code, rcode);
        page.rows.push(StoredRow {
            row_code: rcode,
            entity,
        });
        page.dirty = true;
        t.tab_dirty = true;

        // 6. Update in-memory index & record incremental XIDX2 delta ops
        for col in &spec.columns {
            if !(col.indexed || col.unique || col.key) {
                continue;
            }
            let val = fields.get(&col.name).and_then(|o| o.as_deref());
            if let Some(nk) = norm_key(&col.col_type, val, 2)? {
                t.index
                    .entry(col.name.clone())
                    .or_default()
                    .entry(nk.clone())
                    .or_default()
                    .insert(full_code.clone());
                t.pending_index_deltas.push(IndexDeltaOp::Add {
                    prop: col.name.clone(),
                    key: nk,
                    code: full_code.clone(),
                });
            }
        }

        Ok(full_code)
    }

    /// Low-level untyped update of a row identified by its primary key value (or row code `"page.row"`),
    /// applying `[Required]`, `[UniqueKey]`, and `[Crypto]` rules and recording incremental `.xidx` deltas.
    pub fn update_raw(
        &mut self,
        table_name: &str,
        key_or_code: &str,
        patch: BTreeMap<String, Option<String>>,
    ) -> Result<bool> {
        let saved = if self.tx_snapshot.is_none() {
            Some(self.state.clone())
        } else {
            None
        };
        match self.update_inner(table_name, key_or_code, patch) {
            Ok(updated) => {
                if updated && self.should_auto_flush() {
                    if let Err(e) = self.flush() {
                        if let Some(s) = saved {
                            self.state = s;
                        }
                        return Err(e);
                    }
                }
                Ok(updated)
            }
            Err(e) => {
                if let Some(s) = saved {
                    self.state = s;
                }
                Err(e)
            }
        }
    }

    fn update_inner(
        &mut self,
        table_name: &str,
        key_or_code: &str,
        mut patch: BTreeMap<String, Option<String>>,
    ) -> Result<bool> {
        let full_name = self.resolve_table_name(table_name)?;
        let spec = self.state.tables[&full_name].spec.clone();

        let Some((p_idx, r_idx, full_code)) = self.locate_row(&full_name, key_or_code) else {
            return Ok(false);
        };

        // Transform patched values ([Required] + [Crypto])
        for col in &spec.columns {
            if let Some(new_val_opt) = patch.get(&col.name).cloned() {
                if col.required && new_val_opt.as_deref().map_or(true, str::is_empty) {
                    return Err(XodError::InvalidDatabase(format!(
                        "[Required] violation: {full_name}.{} cannot be null or empty",
                        col.name
                    )));
                }
                if let (Some(crypto), Some(plain)) = (col.crypto, new_val_opt.as_deref()) {
                    let transformed = match crypto {
                        CryptoSpec::Hash(h) => hash_property(plain, h),
                        CryptoSpec::Aes256 => {
                            let dk = self.data_key.ok_or_else(|| {
                                XodError::Crypto("no PropertyKey available".to_string())
                            })?;
                            let nonce = self.next_nonce12()?;
                            encrypt_property_aes256k(plain, &dk, nonce)?
                        }
                    };
                    patch.insert(col.name.clone(), Some(transformed));
                }
            }
        }

        // Check [UniqueKey] against OTHER rows
        {
            let t = &self.state.tables[&full_name];
            for col in &spec.columns {
                if !(col.unique || col.key) {
                    continue;
                }
                let Some(new_val_opt) = patch.get(&col.name) else {
                    continue;
                };
                if let Some(nk) = norm_key(&col.col_type, new_val_opt.as_deref(), 2)? {
                    if let Some(codes) = t.index.get(&col.name).and_then(|b| b.get(&nk)) {
                        if codes.iter().any(|c| c != &full_code) {
                            return Err(XodError::InvalidDatabase(format!(
                                "[UniqueKey] violation on {full_name}.{}",
                                col.name
                            )));
                        }
                    }
                }
            }
        }

        // Apply patch to entity and update index deltas
        let t = self.state.tables.get_mut(&full_name).unwrap();
        let row = &mut t.pages[p_idx].rows[r_idx];
        let mut old_indexed: Vec<(String, Option<String>)> = Vec::new();
        for col in &spec.columns {
            if (col.indexed || col.unique || col.key) && patch.contains_key(&col.name) {
                old_indexed.push((col.name.clone(), element_scalar(&row.entity, &col.name)));
            }
        }

        for (k, v_opt) in &patch {
            set_element_scalar(&mut row.entity, k, v_opt.as_deref());
        }
        t.pages[p_idx].dirty = true;
        t.tab_dirty = true;

        for (col_name, old_val) in old_indexed {
            let col = spec.column(&col_name).unwrap();
            if let Some(old_k) = norm_key(&col.col_type, old_val.as_deref(), 2)? {
                if let Some(bucket) = t.index.get_mut(&col_name) {
                    if let Some(set) = bucket.get_mut(&old_k) {
                        set.remove(&full_code);
                    }
                }
                t.pending_index_deltas.push(IndexDeltaOp::Remove {
                    prop: col_name.clone(),
                    key: old_k,
                    code: full_code.clone(),
                });
            }
            let new_val = patch.get(&col_name).and_then(|o| o.as_deref());
            if let Some(new_k) = norm_key(&col.col_type, new_val, 2)? {
                t.index
                    .entry(col_name.clone())
                    .or_default()
                    .entry(new_k.clone())
                    .or_default()
                    .insert(full_code.clone());
                t.pending_index_deltas.push(IndexDeltaOp::Add {
                    prop: col_name,
                    key: new_k,
                    code: full_code.clone(),
                });
            }
        }

        Ok(true)
    }

    /// Low-level untyped delete by primary key value (or row code) with recursive cascade rules.
    pub fn delete_raw(&mut self, table_name: &str, key_or_code: &str) -> Result<usize> {
        let full_name = self.resolve_table_name(table_name)?;
        let Some((_, _, full_code)) = self.locate_row(&full_name, key_or_code) else {
            return Ok(0);
        };
        self.delete_codes(&full_name, vec![full_code])
    }

    /// Low-level untyped predicate delete across `table_name`, cascading deletes recursively.
    pub fn delete_where_raw<F>(&mut self, table_name: &str, mut predicate: F) -> Result<usize>
    where
        F: FnMut(&Element) -> bool,
    {
        let full_name = self.resolve_table_name(table_name)?;
        let mut codes = Vec::new();
        let t = &self.state.tables[&full_name];
        for p in &t.pages {
            for r in &p.rows {
                if predicate(&r.entity) {
                    codes.push(format!("{}.{}", p.page_code, r.row_code));
                }
            }
        }
        if codes.is_empty() {
            return Ok(0);
        }
        self.delete_codes(&full_name, codes)
    }

    fn delete_codes(&mut self, root_table: &str, initial_codes: Vec<String>) -> Result<usize> {
        let saved = if self.tx_snapshot.is_none() {
            Some(self.state.clone())
        } else {
            None
        };

        // BFS cascade collection with cycle protection `(table, full_code)`.
        let mut queue: Vec<(String, String)> = initial_codes
            .into_iter()
            .map(|c| (root_table.to_string(), c))
            .collect();
        let mut seen: HashSet<(String, String)> = queue.iter().cloned().collect();
        let mut to_delete: BTreeMap<String, HashSet<String>> = BTreeMap::new();

        while let Some((tname, code)) = queue.pop() {
            to_delete
                .entry(tname.clone())
                .or_default()
                .insert(code.clone());
            let Some(t) = self.state.tables.get(&tname) else {
                continue;
            };
            let key_col_name = t.spec.key_column().map(|c| c.name.clone());
            let cascades = t.spec.cascades.clone();
            if cascades.is_empty() {
                continue;
            }
            let Some(pk_col) = key_col_name else {
                continue;
            };
            let pk_val = t
                .pages
                .iter()
                .find_map(|p| {
                    p.rows.iter().find_map(|r| {
                        if format!("{}.{}", p.page_code, r.row_code) == code {
                            element_scalar(&r.entity, &pk_col)
                        } else {
                            None
                        }
                    })
                });
            let Some(pk_val) = pk_val else {
                continue;
            };
            for rule in cascades {
                let child_full = self
                    .resolve_table_name(&rule.child_table)
                    .unwrap_or_else(|_| rule.child_table.clone());
                if let Some(ct) = self.state.tables.get(&child_full) {
                    for cp in &ct.pages {
                        for cr in &cp.rows {
                            if element_scalar(&cr.entity, &rule.child_fk_column).as_deref()
                                == Some(pk_val.as_str())
                            {
                                let ccode = format!("{}.{}", cp.page_code, cr.row_code);
                                if seen.insert((child_full.clone(), ccode.clone())) {
                                    queue.push((child_full.clone(), ccode));
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut total_deleted = 0usize;
        for (tname, codes) in to_delete {
            let Some(t) = self.state.tables.get_mut(&tname) else {
                continue;
            };
            for page in &mut t.pages {
                let before = page.rows.len();
                page.rows
                    .retain(|r| !codes.contains(&format!("{}.{}", page.page_code, r.row_code)));
                let removed = before - page.rows.len();
                if removed > 0 {
                    page.dirty = true;
                    t.tab_dirty = true;
                    total_deleted += removed;
                }
            }
            for code in &codes {
                for bucket in t.index.values_mut() {
                    for set in bucket.values_mut() {
                        set.remove(code);
                    }
                    bucket.retain(|_, s| !s.is_empty());
                }
                t.pending_index_deltas
                    .push(IndexDeltaOp::RemoveAllForCode { code: code.clone() });
            }
        }

        if total_deleted > 0 && self.should_auto_flush() {
            if let Err(e) = self.flush() {
                if let Some(s) = saved {
                    self.state = s;
                }
                return Err(e);
            }
        }
        Ok(total_deleted)
    }

    /// Drops a table and deletes its `.xtab`, `.xpag`, and `.xidx` files transactionally.
    pub fn drop_table(&mut self, table_name: &str) -> Result<bool> {
        let Ok(full_name) = self.resolve_table_name(table_name) else {
            return Ok(false);
        };
        let Some(removed) = self.state.tables.remove(&full_name) else {
            return Ok(false);
        };
        self.state.dropped_files.push(format!("{full_name}.xtab"));
        self.state.dropped_files.push(format!("{full_name}.xidx"));
        for p in removed.pages {
            self.state.dropped_files.push(p.file);
        }
        if self.should_auto_flush() {
            self.flush()?;
        }
        Ok(true)
    }

    /// Compacts all tables: strips empty pages, re-packs rows densely into fresh pages,
    /// rebuilds clean `XIDX2` v2 (`marker = -5`, `generation += 1`) snapshots, and removes
    /// obsolete page files atomically via `.xwal`.
    pub fn compact(&mut self) -> Result<()> {
        let page_size = self.options.page_size.max(1);
        let table_names: Vec<String> = self.state.tables.keys().cloned().collect();

        for (t_idx, tname) in table_names.iter().enumerate() {
            let t = self.state.tables.get_mut(tname).unwrap();
            let mut all_entities: Vec<Element> = Vec::new();
            for old_p in t.pages.drain(..) {
                self.state.dropped_files.push(old_p.file);
                for r in old_p.rows {
                    all_entities.push(r.entity);
                }
            }

            let mut new_pages = Vec::new();
            let mut new_index: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> =
                BTreeMap::new();
            for col in &t.spec.columns {
                if col.indexed || col.unique || col.key {
                    new_index.insert(col.name.clone(), BTreeMap::new());
                }
            }

            let num_pages = all_entities.len().div_ceil(page_size);
            for p_idx in 0..num_pages {
                let start = p_idx * page_size;
                let end = (start + page_size).min(all_entities.len());
                let pnum = t.next_page_num;
                t.next_page_num += 1;
                let page_code = format!("p{:04x}{:04x}", t_idx + 1, pnum);
                let file = format!("{page_code}.xpag");
                let mut rows = Vec::with_capacity(end - start);
                for (offset, ent) in all_entities[start..end].iter().enumerate() {
                    let rcode = format!("r{}", offset + 1);
                    let full_code = format!("{page_code}.{rcode}");
                    for col in &t.spec.columns {
                        if col.indexed || col.unique || col.key {
                            let val = element_scalar(ent, &col.name);
                            if let Some(nk) = norm_key(&col.col_type, val.as_deref(), 2)? {
                                new_index
                                    .entry(col.name.clone())
                                    .or_default()
                                    .entry(nk)
                                    .or_default()
                                    .insert(full_code.clone());
                            }
                        }
                    }
                    rows.push(StoredRow {
                        row_code: rcode,
                        entity: ent.clone(),
                    });
                }
                new_pages.push(StoredPage {
                    page_code,
                    file,
                    rows,
                    next_row_num: (end - start) as u64 + 1,
                    dirty: true,
                    is_new: true,
                });
            }

            t.pages = new_pages;
            t.index = new_index;
            t.index_generation += 1;
            t.pending_index_deltas.clear();
            t.needs_full_index_rewrite = !t.index.is_empty();
            t.tab_dirty = true;
        }

        self.flush()
    }

    /// Changes (or adds / removes) the database password crash-safely via `password.xpwlog`,
    /// re-encrypting every database file and re-wrapping `<PropertyKey>` if present.
    pub fn change_password(&mut self, new_password: Option<String>) -> Result<()> {
        if self.data_key.is_some()
            && new_password.is_none()
            && self.options.application_key.is_none()
        {
            return Err(XodError::Crypto(
                "cannot remove database password while AES256-encrypted properties exist without an application_key"
                    .to_string(),
            ));
        }

        // Flush any pending changes under the current password first.
        self.flush()?;

        let old_password = self.options.password.clone();
        let files = self.storage.list_files()?;
        let db_files: Vec<String> = files
            .into_iter()
            .filter(|f| {
                let l = f.to_ascii_lowercase();
                l.ends_with(".xod")
                    || l.ends_with(".xodj")
                    || l.ends_with(".xodb")
                    || l.ends_with(".xtab")
                    || l.ends_with(".xpag")
                    || l.ends_with(".xidx")
            })
            .collect();

        // 1. Capture pre-images into password.xpwlog
        let mut pre_images = BTreeMap::new();
        let mut unwrapper = FileUnwrapper::new(old_password.as_deref());
        let mut plain_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(db_files.len());
        for f in &db_files {
            let raw = self.storage.read_file(f)?;
            pre_images.insert(f.clone(), BASE64.encode(&raw));
            let plain = unwrapper.unwrap(&raw)?.into_owned();
            plain_files.push((f.clone(), plain));
        }

        let journal = WalJournal {
            version: 1,
            kind: "xpwlog".to_string(),
            pre_images,
            created: Vec::new(),
        };
        let j_bytes = serde_json::to_vec(&journal).map_err(|e| XodError::Storage {
            file: PWLOG_FILE.to_string(),
            message: e.to_string(),
        })?;
        self.storage.write_file(PWLOG_FILE, &j_bytes)?;

        // 2. If a PropertyKey is protected by the database password, re-wrap it under the new secret.
        if let Some(dk) = self.data_key {
            let salt = self.next_salt16()?;
            let nonce = self.next_nonce12()?;
            let (protector, secret) = if let Some(ref npw) = new_password {
                ("password", password_passphrase(npw))
            } else if let Some(ref ak) = self.options.application_key {
                ("application", ak.clone())
            } else {
                return Err(XodError::Crypto(
                    "cannot remove database password while AES256-encrypted properties exist without an application_key"
                        .to_string(),
                ));
            };
            let (salt_b64, wrapped_b64) = wrap_property_key(&dk, &secret, salt, nonce)?;
            self.state
                .db_root
                .children
                .retain(|c| c.name != "PropertyKey");
            let mut pk_el = Element::new("PropertyKey");
            pk_el.set_attr("protector", protector);
            pk_el.set_attr("salt", salt_b64);
            pk_el.text = Some(wrapped_b64);
            self.state.db_root.children.push(pk_el);
            let new_root_plain = write_doc(&self.state.db_root, self.options.encoding)?;
            for (name, data) in &mut plain_files {
                if *name == self.state.root_file {
                    *data = new_root_plain.clone();
                }
            }
        }

        // 3. Re-encrypt (or write plain) all files
        for (name, plain) in plain_files {
            let out_bytes = if let Some(ref npw) = new_password {
                let salt = self.next_salt16()?;
                let nonce = self.next_nonce12()?;
                encrypt_file_xodenc2(&plain, npw, salt, nonce)?
            } else {
                plain
            };
            self.storage.write_file(&name, &out_bytes)?;
        }

        // 4. Commit: remove password.xpwlog and update options
        self.storage.remove_file(PWLOG_FILE)?;
        self.options.password = new_password;
        for t in self.state.tables.values_mut() {
            t.has_binary_index_on_disk =
                self.options.password.is_none() && self.storage.exists(&format!("{}.xidx", t.spec.table_name));
        }
        Ok(())
    }

    /// Commits all pending buffered mutations to storage atomically through `transaction.xwal`.
    pub fn flush(&mut self) -> Result<()> {
        let mut writes: Vec<(String, Vec<u8>)> = Vec::new();
        let mut appends: Vec<(String, Vec<u8>)> = Vec::new();
        let mut deletes: Vec<String> = self.state.dropped_files.clone();

        if self.state.root_dirty {
            let root_clone = self.state.db_root.clone();
            let bytes = self.encode_doc_maybe_encrypt(&root_clone)?;
            writes.push((self.state.root_file.clone(), bytes));
        }

        let table_names: Vec<String> = self.state.tables.keys().cloned().collect();
        for tname in table_names {
            // Prepare page & table bytes
            let (dirty_pages, tab_el_opt, idx_action) = {
                let t = &self.state.tables[&tname];
                let mut dp = Vec::new();
                for p in &t.pages {
                    if p.dirty {
                        let mut page_doc = Element::new("TablePage");
                        let mut rows_el = Element::new("Rows");
                        for r in &p.rows {
                            let mut row_el = Element::new("Row");
                            row_el.set_attr("code", r.row_code.clone());
                            row_el.children.push(r.entity.clone());
                            rows_el.children.push(row_el);
                        }
                        page_doc.children.push(rows_el);
                        dp.push((p.file.clone(), page_doc));
                    }
                }
                let tab_el = if t.tab_dirty {
                    Some(build_table_element(t)?)
                } else {
                    None
                };

                let xidx_file = format!("{tname}.xidx");
                let idx_act = if t.needs_full_index_rewrite
                    || (!t.pending_index_deltas.is_empty() && !t.has_binary_index_on_disk)
                {
                    if !t.index.is_empty() {
                        Some((xidx_file, true, write_index_v2(t.index_generation, "", &t.index)))
                    } else {
                        None
                    }
                } else if !t.pending_index_deltas.is_empty() && t.has_binary_index_on_disk {
                    Some((xidx_file, false, encode_index_delta(&t.pending_index_deltas)))
                } else {
                    None
                };

                (dp, tab_el, idx_act)
            };

            for (pfile, pdoc) in dirty_pages {
                let bytes = self.encode_doc_maybe_encrypt(&pdoc)?;
                writes.push((pfile, bytes));
            }
            if let Some(tab_el) = tab_el_opt {
                let bytes = self.encode_doc_maybe_encrypt(&tab_el)?;
                writes.push((format!("{tname}.xtab"), bytes));
            }
            if let Some((xidx_file, full_rewrite, raw_idx)) = idx_action {
                if full_rewrite {
                    let out = self.maybe_encrypt_raw(&raw_idx)?;
                    writes.push((xidx_file, out));
                } else {
                    appends.push((xidx_file, raw_idx));
                }
            }
        }

        if writes.is_empty() && appends.is_empty() && deletes.is_empty() {
            return Ok(());
        }

        // 1. Write crash-safe WAL pre-images
        let mut pre_images: BTreeMap<String, String> = BTreeMap::new();
        let mut created: Vec<String> = Vec::new();
        let mut touched: BTreeSet<String> = BTreeSet::new();
        for (f, _) in &writes {
            touched.insert(f.clone());
        }
        for (f, _) in &appends {
            touched.insert(f.clone());
        }
        for f in &deletes {
            touched.insert(f.clone());
        }
        for f in touched {
            if self.storage.exists(&f) {
                let orig = self.storage.read_file(&f)?;
                pre_images.insert(f, BASE64.encode(&orig));
            } else {
                created.push(f);
            }
        }

        let wal = WalJournal {
            version: 1,
            kind: "xwal".to_string(),
            pre_images,
            created,
        };
        let wal_bytes = serde_json::to_vec(&wal).map_err(|e| XodError::Storage {
            file: WAL_FILE.to_string(),
            message: e.to_string(),
        })?;
        self.storage.write_file(WAL_FILE, &wal_bytes)?;

        // 2. Apply writes, appends, and deletes (if any fails, recover_storage restores cleanly)
        let apply_res: Result<()> = (|| {
            for (f, b) in &writes {
                self.storage.write_file(f, b)?;
            }
            for (f, b) in &appends {
                self.storage.append_file(f, b)?;
            }
            for f in &deletes {
                self.storage.remove_file(f)?;
            }
            Ok(())
        })();

        if let Err(e) = apply_res {
            let _ = recover_storage(&mut self.storage);
            return Err(e);
        }

        // 3. Remove WAL (commit complete!)
        self.storage.remove_file(WAL_FILE)?;

        // 4. Clear dirty flags
        self.state.root_dirty = false;
        self.state.dropped_files.clear();
        let unencrypted = self.options.password.is_none();
        for t in self.state.tables.values_mut() {
            t.tab_dirty = false;
            if t.needs_full_index_rewrite
                || (!t.pending_index_deltas.is_empty() && !t.has_binary_index_on_disk)
            {
                t.has_binary_index_on_disk = unencrypted && !t.index.is_empty();
            }
            t.needs_full_index_rewrite = false;
            t.pending_index_deltas.clear();
            for p in &mut t.pages {
                p.dirty = false;
                p.is_new = false;
            }
        }
        deletes.clear();
        Ok(())
    }

    /// Executes a XOD SQL `SELECT` query against the current database state (mirroring `.NET`'s `db.Sql(...)`).
    pub fn sql(&self, sql: &str) -> Result<std::result::Result<SqlResult, SqlError>> {
        self.sql_with_options(sql, QueryOptions::default())
    }

    /// Executes a XOD SQL `SELECT` query with [`QueryOptions`] (parameters, limits) against the current state.
    pub fn sql_with_options(
        &self,
        sql: &str,
        options: QueryOptions<'_>,
    ) -> Result<std::result::Result<SqlResult, SqlError>> {
        let db = self.open_snapshot()?;
        Ok(db.query_with_options(sql, options))
    }

    /// Opens a read-only [`Database`] snapshot of the current storage state (flushes pending
    /// non-transactional writes if needed, or builds an in-memory snapshot if inside a transaction).
    pub fn open_snapshot(&self) -> Result<Database> {
        let mut mem = MemoryStorage::new();
        let root_bytes = write_doc(&self.state.db_root, self.options.encoding)?;
        mem.write_file(&self.state.root_file, &root_bytes)?;
        for (tname, t) in &self.state.tables {
            let tab_el = build_table_element(t)?;
            mem.write_file(
                &format!("{tname}.xtab"),
                &write_doc(&tab_el, self.options.encoding)?,
            )?;
            for p in &t.pages {
                let mut page_doc = Element::new("TablePage");
                let mut rows_el = Element::new("Rows");
                for r in &p.rows {
                    let mut row_el = Element::new("Row");
                    row_el.set_attr("code", r.row_code.clone());
                    row_el.children.push(r.entity.clone());
                    rows_el.children.push(row_el);
                }
                page_doc.children.push(rows_el);
                mem.write_file(&p.file, &write_doc(&page_doc, self.options.encoding)?)?;
            }
            if !t.index.is_empty() {
                mem.write_file(
                    &format!("{tname}.xidx"),
                    &write_index_v2(t.index_generation, "", &t.index),
                )?;
            }
        }
        Database::open(
            &mem,
            OpenOptions {
                password: self.options.password.as_deref(),
                application_key: self.options.application_key.as_deref(),
                allow_locked_properties: true,
            },
        )
    }

    fn should_auto_flush(&self) -> bool {
        self.tx_snapshot.is_none() && self.options.durability == DurabilityMode::Immediate
    }

    fn resolve_table_name(&self, name: &str) -> Result<String> {
        if let Some(k) = self
            .state
            .tables
            .keys()
            .find(|k| k.eq_ignore_ascii_case(name))
        {
            return Ok(k.clone());
        }
        let matches: Vec<&String> = self
            .state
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
                "ambiguous table name '{name}'"
            ))),
        }
    }

    fn locate_row(&self, table_name: &str, key_or_code: &str) -> Option<(usize, usize, String)> {
        let t = self.state.tables.get(table_name)?;
        // First check if key_or_code is a direct "page.row" code
        if let Some((pc, rc)) = key_or_code.split_once('.') {
            for (pi, p) in t.pages.iter().enumerate() {
                if p.page_code == pc {
                    if let Some(ri) = p.rows.iter().position(|r| r.row_code == rc) {
                        return Some((pi, ri, key_or_code.to_string()));
                    }
                }
            }
        }
        // Otherwise look up by primary key column
        let key_col = t.spec.key_column()?;
        if let Ok(Some(nk)) = norm_key(&key_col.col_type, Some(key_or_code), 2) {
            if let Some(code) = t
                .index
                .get(&key_col.name)
                .and_then(|b| b.get(&nk))
                .and_then(|s| s.iter().next())
            {
                if let Some((pc, rc)) = code.split_once('.') {
                    for (pi, p) in t.pages.iter().enumerate() {
                        if p.page_code == pc {
                            if let Some(ri) = p.rows.iter().position(|r| r.row_code == rc) {
                                return Some((pi, ri, code.clone()));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn ensure_property_key(&mut self) -> Result<()> {
        if self.data_key.is_some() {
            return Ok(());
        }
        let dk = self.next_key32()?;
        let salt = self.next_salt16()?;
        let nonce = self.next_nonce12()?;
        let (protector, secret) = if let Some(ref pw) = self.options.password {
            ("password", password_passphrase(pw))
        } else if let Some(ref ak) = self.options.application_key {
            ("application", ak.clone())
        } else {
            return Err(XodError::Crypto(
                "an AES256 column requires a password or application_key".to_string(),
            ));
        };
        let (salt_b64, wrapped_b64) = wrap_property_key(&dk, &secret, salt, nonce)?;
        let mut pk_el = Element::new("PropertyKey");
        pk_el.set_attr("protector", protector);
        pk_el.set_attr("salt", salt_b64);
        pk_el.text = Some(wrapped_b64);
        self.state.db_root.children.push(pk_el);
        self.state.root_dirty = true;
        self.data_key = Some(dk);
        Ok(())
    }

    fn encode_doc_maybe_encrypt(&mut self, root: &Element) -> Result<Vec<u8>> {
        let plain = write_doc(root, self.options.encoding)?;
        self.maybe_encrypt_raw(&plain)
    }

    fn maybe_encrypt_raw(&mut self, plain: &[u8]) -> Result<Vec<u8>> {
        if let Some(pw) = self.options.password.clone() {
            let salt = self.next_salt16()?;
            let nonce = self.next_nonce12()?;
            encrypt_file_xodenc2(plain, &pw, salt, nonce)
        } else {
            Ok(plain.to_vec())
        }
    }

    fn next_entropy_block(&mut self) -> Result<[u8; 32]> {
        if let Some(seed) = self.options.entropy_seed {
            self.entropy_counter = self.entropy_counter.wrapping_add(1);
            let mut h = Sha256::new();
            h.update(seed.to_le_bytes());
            h.update(self.entropy_counter.to_le_bytes());
            let digest = h.finalize();
            let mut out = [0u8; 32];
            out.copy_from_slice(&digest);
            Ok(out)
        } else {
            let mut out = [0u8; 32];
            getrandom::getrandom(&mut out)
                .map_err(|e| XodError::Crypto(format!("OS CSPRNG failed: {e}")))?;
            Ok(out)
        }
    }

    fn next_key32(&mut self) -> Result<[u8; 32]> {
        self.next_entropy_block()
    }

    fn next_salt16(&mut self) -> Result<[u8; 16]> {
        let b = self.next_entropy_block()?;
        let mut s = [0u8; 16];
        s.copy_from_slice(&b[0..16]);
        Ok(s)
    }

    fn next_nonce12(&mut self) -> Result<[u8; 12]> {
        let b = self.next_entropy_block()?;
        let mut n = [0u8; 12];
        n.copy_from_slice(&b[0..12]);
        Ok(n)
    }

    fn next_uuid_v4(&mut self) -> Result<String> {
        let mut b = self.next_salt16()?;
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        Ok(format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
        ))
    }
}

fn build_table_element(t: &StoredTable) -> Result<Element> {
    let mut table_el = Element::new("Table");
    if t.autonumber > 0 {
        let mut auto_el = Element::new("Autonumber");
        auto_el.set_attr("value", t.autonumber.to_string());
        table_el.children.push(auto_el);
    }
    if !t.spec.columns.is_empty() {
        let mut schema = Element::new("Schema");
        for col in &t.spec.columns {
            let mut ce = Element::new("Column");
            ce.set_attr("name", col.name.clone());
            match &col.col_type {
                ColumnType::Int => ce.set_attr("type", "int64"),
                ColumnType::Decimal => ce.set_attr("type", "decimal"),
                ColumnType::Double => ce.set_attr("type", "float64"),
                ColumnType::Float => ce.set_attr("type", "float32"),
                ColumnType::Bool => ce.set_attr("type", "bool"),
                ColumnType::Char => ce.set_attr("type", "char"),
                ColumnType::Text => ce.set_attr("type", "text"),
                ColumnType::Uuid => ce.set_attr("type", "uuid"),
                ColumnType::Enum(members) => {
                    ce.set_attr("type", "enum");
                    for (mn, mv) in members {
                        let mut m = Element::new("Member");
                        m.set_attr("name", mn.clone());
                        m.set_attr("value", mv.to_string());
                        ce.children.push(m);
                    }
                }
                ColumnType::Other(s) => ce.set_attr("type", s.clone()),
            }
            if col.key {
                ce.set_attr("key", "true");
            }
            if col.unique {
                ce.set_attr("unique", "true");
            }
            if col.indexed {
                ce.set_attr("indexed", "true");
            }
            if col.required {
                ce.set_attr("required", "true");
            }
            schema.children.push(ce);
        }
        table_el.children.push(schema);
    }

    let mut pages_el = Element::new("Pages");
    for p in &t.pages {
        let mut pr = Element::new("Page");
        pr.set_attr("file", p.file.clone());
        pr.set_attr("count", p.rows.len().to_string());

        // Per-page min/max bounds for indexed columns
        for col in &t.spec.columns {
            if !(col.indexed || col.unique || col.key) {
                continue;
            }
            let mut lo: Option<String> = None;
            let mut hi: Option<String> = None;
            for r in &p.rows {
                let v = element_scalar(&r.entity, &col.name);
                if let Some(nk) = norm_key(&col.col_type, v.as_deref(), 2)? {
                    if lo
                        .as_deref()
                        .map_or(true, |cur| ordinal_cmp(&nk, cur) == std::cmp::Ordering::Less)
                    {
                        lo = Some(nk.clone());
                    }
                    if hi
                        .as_deref()
                        .map_or(true, |cur| ordinal_cmp(&nk, cur) == std::cmp::Ordering::Greater)
                    {
                        hi = Some(nk);
                    }
                }
            }
            if let (Some(l), Some(h)) = (lo, hi) {
                let mut re = Element::new("Range");
                re.set_attr("prop", col.name.clone());
                re.set_attr("min", l);
                re.set_attr("max", h);
                pr.children.push(re);
            }
        }
        pages_el.children.push(pr);
    }
    table_el.children.push(pages_el);
    Ok(table_el)
}

fn element_scalar(ent: &Element, col: &str) -> Option<String> {
    if let Some(f) = ent
        .children
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(col))
    {
        if f.attr("nil") == Some("true") {
            return None;
        }
        return Some(f.text.clone().unwrap_or_default());
    }
    ent.attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(col))
        .map(|(_, v)| v.clone())
}

fn set_element_scalar(ent: &mut Element, col: &str, val: Option<&str>) {
    if let Some(f) = ent
        .children
        .iter_mut()
        .find(|c| c.name.eq_ignore_ascii_case(col))
    {
        f.attrs.retain(|(k, _)| k != "nil");
        match val {
            Some(s) if !s.is_empty() => f.text = Some(s.to_string()),
            Some(_) => f.text = None,
            None => {
                f.text = None;
                f.set_attr("nil", "true");
            }
        }
        return;
    }
    let mut fe = Element::new(col.to_string());
    match val {
        Some(s) if !s.is_empty() => fe.text = Some(s.to_string()),
        Some(_) => {}
        None => fe.set_attr("nil", "true"),
    }
    ent.children.push(fe);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_database_tmp_file_matches_only_xod_targets() {
        for expected_yes in [
            "app.xod.tmp",
            "app.xodj.tmp",
            "app.xodb.tmp",
            "App.User.xtab.tmp",
            "p00010001.xpag.tmp",
            "App.User.xidx.tmp",
            "transaction.xwal.tmp",
            "password.xpwlog.tmp",
            "APP.XOD.TMP",
            "TRANSACTION.XWAL.TMP",
        ] {
            assert!(
                is_database_tmp_file(expected_yes),
                "expected '{expected_yes}' to match database tmp filter"
            );
        }

        for expected_no in [
            "notes.txt.tmp",
            "report.csv.tmp",
            "scratch.tmp",
            ".tmp",
            ".xod.tmp",
            "app.xod.tmp.tmp",
            "app.xod",
            "p00010001.xpag",
            "notes.txt",
        ] {
            assert!(
                !is_database_tmp_file(expected_no),
                "expected '{expected_no}' NOT to match database tmp filter"
            );
        }
    }

    #[test]
    fn recover_storage_removes_db_tmp_orphans_and_preserves_user_files() {
        let mut mem = MemoryStorage::new();
        mem.write_file("app.xod", br#"<Database Format="xml" Version="2.2" />"#)
            .unwrap();
        // Leftover atomic-write DB .tmp files
        let db_tmps = [
            "app.xod.tmp",
            "app.xodj.tmp",
            "app.xodb.tmp",
            "App.User.xtab.tmp",
            "p00010001.xpag.tmp",
            "App.User.xidx.tmp",
            "transaction.xwal.tmp",
            "password.xpwlog.tmp",
        ];
        for f in db_tmps {
            mem.write_file(f, b"partial").unwrap();
        }
        // Unrelated user files that must stay untouched
        let user_files = ["notes.txt.tmp", "report.csv.tmp", "readme.txt"];
        for f in user_files {
            mem.write_file(f, b"keep me").unwrap();
        }

        let report = recover_storage(&mut mem).unwrap();
        assert!(!report.recovered_wal);
        assert!(!report.recovered_pwlog);
        assert_eq!(report.restored_files, 0);
        assert_eq!(report.removed_orphans, db_tmps.len());

        for f in db_tmps {
            assert!(!mem.exists(f), "expected orphan '{f}' to be removed");
        }
        for f in user_files {
            assert!(mem.exists(f), "expected user file '{f}' to be preserved");
            assert_eq!(mem.read_file(f).unwrap(), b"keep me");
        }
        assert!(mem.exists("app.xod"));
    }

    #[test]
    fn open_or_create_with_auto_recover_cleans_db_tmp_orphans() {
        let mut mem = MemoryStorage::new();
        mem.write_file("app.xod", br#"<Database Format="xml" Version="2.2" />"#)
            .unwrap();
        mem.write_file("p00010001.xpag.tmp", b"cut short").unwrap();
        mem.write_file("notes.txt.tmp", b"user temp").unwrap();

        let eng = XodEngine::open_or_create(mem, EngineOptions::default()).unwrap();
        assert!(!eng.storage().exists("p00010001.xpag.tmp"));
        assert!(eng.storage().exists("notes.txt.tmp"));
        assert_eq!(eng.storage().read_file("notes.txt.tmp").unwrap(), b"user temp");
    }
}
