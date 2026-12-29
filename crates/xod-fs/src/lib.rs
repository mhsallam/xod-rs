use std::fs::{self, OpenOptions as FsOpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use xod_core::{
    pack_xodx, unpack_xodx, Database, Encoding, EngineOptions, OpenOptions, PagedEngine,
    PagedOptions, Result, StorageBackend, WritableStorage, XodEngine, XodEntity, XodError,
    ZipStorage,
};

/// Local filesystem [`StorageBackend`] & [`WritableStorage`] rooted at a XOD database directory.
///
/// Writes use atomic `.tmp` + `sync_all()` + rename so partial writes never corrupt existing files.
#[derive(Debug, Clone)]
pub struct FsStorage {
    root: PathBuf,
    sync_on_write: bool,
}

impl FsStorage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            sync_on_write: false,
        }
    }

    /// Enables `File::sync_all()` on every write and append for crash durability.
    pub fn with_sync(mut self, sync: bool) -> Self {
        self.sync_on_write = sync;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl StorageBackend for FsStorage {
    fn list_files(&self) -> Result<Vec<String>> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&self.root).map_err(|e| XodError::Storage {
            file: self.root.display().to_string(),
            message: e.to_string(),
        })?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| XodError::Storage {
                file: self.root.display().to_string(),
                message: e.to_string(),
            })?;
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }

    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        let path = self.root.join(name);
        fs::read(&path).map_err(|e| XodError::Storage {
            file: name.to_string(),
            message: e.to_string(),
        })
    }

    fn exists(&self, name: &str) -> bool {
        self.root.join(name).is_file()
    }
}

impl WritableStorage for FsStorage {
    fn write_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.root).map_err(|e| XodError::Storage {
            file: self.root.display().to_string(),
            message: e.to_string(),
        })?;
        let final_path = self.root.join(name);
        let tmp_path = self.root.join(format!("{name}.tmp"));
        {
            let mut f = fs::File::create(&tmp_path).map_err(|e| XodError::Storage {
                file: name.to_string(),
                message: format!("failed creating temp file: {e}"),
            })?;
            f.write_all(bytes).map_err(|e| XodError::Storage {
                file: name.to_string(),
                message: format!("failed writing temp file: {e}"),
            })?;
            if self.sync_on_write {
                f.sync_all().map_err(|e| XodError::Storage {
                    file: name.to_string(),
                    message: format!("failed syncing temp file: {e}"),
                })?;
            }
        }
        fs::rename(&tmp_path, &final_path).map_err(|e| XodError::Storage {
            file: name.to_string(),
            message: format!("failed renaming temp file: {e}"),
        })?;
        Ok(())
    }

    fn append_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.root).map_err(|e| XodError::Storage {
            file: self.root.display().to_string(),
            message: e.to_string(),
        })?;
        let path = self.root.join(name);
        let mut f = FsOpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| XodError::Storage {
                file: name.to_string(),
                message: format!("failed opening file for append: {e}"),
            })?;
        f.write_all(bytes).map_err(|e| XodError::Storage {
            file: name.to_string(),
            message: format!("failed appending to file: {e}"),
        })?;
        if self.sync_on_write {
            f.sync_all().map_err(|e| XodError::Storage {
                file: name.to_string(),
                message: format!("failed syncing appended file: {e}"),
            })?;
        }
        Ok(())
    }

    fn remove_file(&mut self, name: &str) -> Result<()> {
        let path = self.root.join(name);
        if path.exists() {
            fs::remove_file(&path).map_err(|e| XodError::Storage {
                file: name.to_string(),
                message: format!("failed removing file: {e}"),
            })?;
        }
        Ok(())
    }
}

/// Exclusive cross-process OS file lock over a XOD database directory (`xod.lock`).
///
/// Uses non-blocking OS locks (`flock` on Unix, `LockFileEx` on Windows) so a crashed process
/// releases the lock automatically at the kernel level without leaving a stale lock file behind.
#[derive(Debug)]
pub struct FsLock {
    file: fs::File,
}

impl FsLock {
    /// Attempts to acquire an exclusive lock on `dir`. Fails immediately if already locked.
    pub fn acquire(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir).map_err(|e| XodError::Storage {
            file: dir.display().to_string(),
            message: e.to_string(),
        })?;
        let lock_path = dir.join("xod.lock");
        let mut file = FsOpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| XodError::Storage {
                file: lock_path.display().to_string(),
                message: format!("failed opening lock file ({e})"),
            })?;
        fs4::FileExt::try_lock(&file).map_err(|e| XodError::Storage {
            file: lock_path.display().to_string(),
            message: format!("database is locked by another writer ({e})"),
        })?;
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "pid={}", std::process::id());
        Ok(Self { file })
    }
}

impl Drop for FsLock {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.file);
    }
}

/// Copies all XOD database files from `src_dir` into `dst_dir` (refusing if a journal is present).
pub fn backup_dir(src_dir: impl AsRef<Path>, dst_dir: impl AsRef<Path>) -> Result<usize> {
    let src = FsStorage::new(src_dir.as_ref());
    if src.exists("transaction.xwal") || src.list_files()?.iter().any(|f| f.ends_with(".xpwlog")) {
        return Err(XodError::RecoveryRequired(
            "cannot back up database while a journal or password log is present".to_string(),
        ));
    }
    let mut dst = FsStorage::new(dst_dir.as_ref()).with_sync(true);
    let mut count = 0usize;
    for name in src.list_files()? {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".xod")
            || lower.ends_with(".xodj")
            || lower.ends_with(".xodb")
            || lower.ends_with(".xtab")
            || lower.ends_with(".xpag")
            || lower.ends_with(".xidx")
        {
            let data = src.read_file(&name)?;
            dst.write_file(&name, &data)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Restores a backup directory into `dst_dir`.
pub fn restore_dir(backup: impl AsRef<Path>, dst_dir: impl AsRef<Path>) -> Result<usize> {
    backup_dir(backup, dst_dir)
}

/// Opens a XOD database from a local directory.
pub fn open_dir(root: impl AsRef<Path>, options: OpenOptions<'_>) -> Result<Database> {
    let storage = FsStorage::new(root.as_ref());
    Database::open(&storage, options)
}

/// Opens a XOD database from a `.xodx` archive file on disk.
pub fn open_xodx(path: impl AsRef<Path>, options: OpenOptions<'_>) -> Result<Database> {
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|e| XodError::Storage {
        file: path.display().to_string(),
        message: e.to_string(),
    })?;
    let storage = ZipStorage::from_bytes(&bytes)?;
    Database::open(&storage, options)
}

/// Opens a XOD database from either a directory or a `.xodx` file.
pub fn open_path(path: impl AsRef<Path>, options: OpenOptions<'_>) -> Result<Database> {
    let path = path.as_ref();
    if path.is_file() {
        open_xodx(path, options)
    } else {
        open_dir(path, options)
    }
}

/// Packs a database directory into a `.xodx` file on disk.
pub fn pack_dir_to_xodx(dir: impl AsRef<Path>, out_file: impl AsRef<Path>) -> Result<usize> {
    let storage = FsStorage::new(dir.as_ref());
    let bytes = pack_xodx(&storage)?;
    let out_file = out_file.as_ref();
    if let Some(parent) = out_file.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| XodError::Storage {
                file: parent.display().to_string(),
                message: e.to_string(),
            })?;
        }
    }
    fs::write(out_file, &bytes).map_err(|e| XodError::Storage {
        file: out_file.display().to_string(),
        message: e.to_string(),
    })?;
    Ok(bytes.len())
}

/// Unpacks a `.xodx` file into a target directory on disk.
pub fn unpack_xodx_to_dir(
    xodx_file: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
) -> Result<usize> {
    let xodx_file = xodx_file.as_ref();
    let out_dir = out_dir.as_ref();
    let bytes = fs::read(xodx_file).map_err(|e| XodError::Storage {
        file: xodx_file.display().to_string(),
        message: e.to_string(),
    })?;
    let mem = unpack_xodx(&bytes)?;
    fs::create_dir_all(out_dir).map_err(|e| XodError::Storage {
        file: out_dir.display().to_string(),
        message: e.to_string(),
    })?;
    let files = mem.list_files()?;
    for name in &files {
        let data = mem.read_file(name)?;
        fs::write(out_dir.join(name), data).map_err(|e| XodError::Storage {
            file: name.clone(),
            message: e.to_string(),
        })?;
    }
    Ok(files.len())
}

fn resolve_context_path(path: &Path) -> (PathBuf, Option<String>, Option<Encoding>) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("xod") | Some("xodj") | Some("xodb") if !path.is_dir() => {
            let enc = match ext.as_deref() {
                Some("xodj") => Encoding::Json,
                Some("xodb") => Encoding::Binary,
                _ => Encoding::Xml,
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("app")
                .to_string();
            let dir = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => path.to_path_buf(),
            };
            (dir, Some(stem), Some(enc))
        }
        _ => (path.to_path_buf(), None, None),
    }
}

/// High-level embedded database context mirroring `.NET`'s `XodContext`.
///
/// Opens or creates a XOD database at `path`, holds an exclusive [`FsLock`] for the lifetime of the
/// handle, and exposes the typed `XodEntity` API (`insert`, `insert_range`, `update`, `delete`,
/// `select`, `query`, `find`, `count`, `sql`) via [`Deref`] / [`DerefMut`] to [`XodEngine`].
pub struct XodContext {
    engine: XodEngine<FsStorage>,
    _lock: FsLock,
}

impl XodContext {
    /// Opens or creates a XOD database at `path` (a folder, or a `.xod` / `.xodj` / `.xodb` file path).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, EngineOptions::default())
    }

    /// Opens or creates a XOD database at `path` with custom [`EngineOptions`].
    pub fn open_with_options(path: impl AsRef<Path>, mut options: EngineOptions) -> Result<Self> {
        let (dir, inferred_name, inferred_enc) = resolve_context_path(path.as_ref());

        if let Some(name) = inferred_name {
            if options.db_name == "app" {
                options.db_name = name;
            }
        }
        if let Some(enc) = inferred_enc {
            if options.encoding == Encoding::Xml {
                options.encoding = enc;
            }
        }

        fs::create_dir_all(&dir).map_err(|e| XodError::Storage {
            file: dir.display().to_string(),
            message: e.to_string(),
        })?;
        let lock = FsLock::acquire(&dir)?;
        let storage = FsStorage::new(&dir);
        let engine = XodEngine::open_or_create(storage, options)?;
        Ok(Self {
            engine,
            _lock: lock,
        })
    }
}

impl Deref for XodContext {
    type Target = XodEngine<FsStorage>;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

impl DerefMut for XodContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.engine
    }
}

/// High-level lazy-loading, multi-reader database context backed by [`PagedEngine`].
///
/// Opens or creates a XOD database at `path`, holds an exclusive [`FsLock`] for the lifetime of
/// the handle, exposes the typed [`XodEntity`] API via [`Deref`] to [`PagedEngine`], and allows
/// spawning concurrent reader threads via [`engine`](Self::engine).
///
/// Any buffered writes are automatically flushed when `XodPagedContext` is dropped (best-effort
/// while the [`FsLock`] is still held; call [`PagedEngine::flush`] explicitly to observe I/O
/// errors).
pub struct XodPagedContext {
    engine: Arc<PagedEngine<FsStorage>>,
    _lock: FsLock,
}

impl XodPagedContext {
    /// Opens or creates a lazy-loading XOD database at `path` (a folder, or a `.xod` / `.xodj` /
    /// `.xodb` root file path).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, PagedOptions::default())
    }

    /// Opens or creates a lazy-loading XOD database at `path` with custom [`PagedOptions`].
    pub fn open_with_options(path: impl AsRef<Path>, mut options: PagedOptions) -> Result<Self> {
        let (dir, inferred_name, inferred_enc) = resolve_context_path(path.as_ref());

        if let Some(name) = inferred_name {
            if options.db_name == "app" {
                options.db_name = name;
            }
        }
        if let Some(enc) = inferred_enc {
            if options.encoding == Encoding::Xml {
                options.encoding = enc;
            }
        }

        fs::create_dir_all(&dir).map_err(|e| XodError::Storage {
            file: dir.display().to_string(),
            message: e.to_string(),
        })?;
        let lock = FsLock::acquire(&dir)?;
        let storage = FsStorage::new(&dir);
        let engine = Arc::new(PagedEngine::open_or_create(storage, options)?);
        Ok(Self {
            engine,
            _lock: lock,
        })
    }

    /// Returns a cloned [`Arc`] handle to the underlying [`PagedEngine`] so callers can share it
    /// across concurrent reader threads.
    pub fn engine(&self) -> Arc<PagedEngine<FsStorage>> {
        Arc::clone(&self.engine)
    }

    /// O(1) typed row count for entity `T` read from page metadata without loading `.xpag` files.
    pub fn count<T: XodEntity>(&self) -> usize {
        self.engine.count_entities::<T>()
    }
}

impl Deref for XodPagedContext {
    type Target = PagedEngine<FsStorage>;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

impl Drop for XodPagedContext {
    fn drop(&mut self) {
        let _ = self.engine.flush();
    }
}
