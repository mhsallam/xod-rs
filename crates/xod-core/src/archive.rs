use std::io::{Cursor, Read, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::error::{Result, XodError};
use crate::storage::{MemoryStorage, StorageBackend};

/// Read-only [`StorageBackend`] loaded from a `.xodx` ZIP archive (PLAN-044).
///
/// Works identically on native targets and `wasm32-unknown-unknown`.
#[derive(Debug, Clone)]
pub struct ZipStorage {
    inner: MemoryStorage,
}

impl ZipStorage {
    /// Decodes a `.xodx` archive from raw bytes into a `ZipStorage`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let inner = unpack_xodx(bytes)?;
        Ok(Self { inner })
    }

    /// Consumes this `ZipStorage` and returns the underlying [`MemoryStorage`].
    pub fn into_memory(self) -> MemoryStorage {
        self.inner
    }
}

impl StorageBackend for ZipStorage {
    fn list_files(&self) -> Result<Vec<String>> {
        self.inner.list_files()
    }

    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        self.inner.read_file(name)
    }

    fn exists(&self, name: &str) -> bool {
        self.inner.exists(name)
    }
}

/// Packs all XOD database files from `storage` into a deterministic `.xodx` ZIP archive.
///
/// Refuses to pack a database that has an unrecovered journal (`transaction.xwal`) or
/// password-change log (`*.xpwlog`).
pub fn pack_xodx<S: StorageBackend>(storage: &S) -> Result<Vec<u8>> {
    if storage.exists("transaction.xwal") {
        return Err(XodError::RecoveryRequired(
            "cannot pack .xodx while transaction.xwal is present".to_string(),
        ));
    }
    let mut files = storage.list_files()?;
    if files.iter().any(|f| f.ends_with(".xpwlog")) {
        return Err(XodError::RecoveryRequired(
            "cannot pack .xodx while a .xpwlog is present".to_string(),
        ));
    }
    files.sort();

    let mut out = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut out);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(DateTime::default());

        for name in &files {
            if !is_xod_database_file(name) {
                continue;
            }
            let data = storage.read_file(name)?;
            writer
                .start_file(name, opts)
                .map_err(|e| XodError::Storage {
                    file: name.clone(),
                    message: format!("zip write header failed: {e}"),
                })?;
            writer.write_all(&data).map_err(|e| XodError::Storage {
                file: name.clone(),
                message: format!("zip write body failed: {e}"),
            })?;
        }
        writer.finish().map_err(|e| XodError::Storage {
            file: ".xodx".to_string(),
            message: format!("zip finish failed: {e}"),
        })?;
    }
    Ok(out.into_inner())
}

/// Unpacks a `.xodx` ZIP archive into an in-memory [`MemoryStorage`].
pub fn unpack_xodx(bytes: &[u8]) -> Result<MemoryStorage> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| XodError::InvalidDatabase(format!(
        "invalid .xodx archive: {e}"
    )))?;

    let mut mem = MemoryStorage::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| XodError::InvalidDatabase(format!(
            "corrupt .xodx entry #{i}: {e}"
        )))?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().to_string();
        if raw_name.contains("..") || raw_name.starts_with('/') || raw_name.starts_with('\\') {
            return Err(XodError::InvalidDatabase(format!(
                "unsafe path in .xodx archive: {raw_name}"
            )));
        }
        // Normalize flat filename (strip any single leading folder prefix if present)
        let name = raw_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&raw_name)
            .to_string();
        if name.is_empty() {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf).map_err(|e| XodError::Storage {
            file: name.clone(),
            message: format!("failed to read .xodx entry: {e}"),
        })?;
        mem.insert(name, buf);
    }
    Ok(mem)
}

fn is_xod_database_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xod")
        || lower.ends_with(".xodj")
        || lower.ends_with(".xodb")
        || lower.ends_with(".xtab")
        || lower.ends_with(".xpag")
        || lower.ends_with(".xidx")
}
