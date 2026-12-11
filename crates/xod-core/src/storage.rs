use std::collections::BTreeMap;

use crate::error::{Result, XodError};

/// Abstract file storage for a XOD database directory.
///
/// Keeping `xod-core` behind this trait allows the exact same reader, crypto,
/// codec, and index code to run over local files (`xod-fs`), in-memory bundles
/// (tests / `xod-wasm`), `.xodx` zip archives, or HTTP range readers.
pub trait StorageBackend {
    /// Lists all file names directly inside the database root (not full paths).
    fn list_files(&self) -> Result<Vec<String>>;

    /// Reads the entire contents of a file inside the database root.
    fn read_file(&self, name: &str) -> Result<Vec<u8>>;

    /// Returns true if a file with `name` exists in the database root.
    fn exists(&self, name: &str) -> bool;
}

/// Writable file storage for persisting a XOD database.
pub trait WritableStorage {
    /// Atomically writes `bytes` to `name` inside the database root.
    fn write_file(&mut self, name: &str, bytes: &[u8]) -> Result<()>;

    /// Appends `bytes` to an existing file (creating it if absent), used for incremental `XIDX2` delta logs.
    fn append_file(&mut self, name: &str, bytes: &[u8]) -> Result<()>;

    /// Removes `name` if it exists (no error if already absent).
    fn remove_file(&mut self, name: &str) -> Result<()>;
}

/// In-memory [`StorageBackend`] backed by a map of filename -> bytes.
///
/// Used by unit tests and `xod-wasm`.
#[derive(Debug, Default, Clone)]
pub struct MemoryStorage {
    files: BTreeMap<String, Vec<u8>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, bytes: Vec<u8>) {
        self.files.insert(name.into(), bytes);
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

impl StorageBackend for MemoryStorage {
    fn list_files(&self) -> Result<Vec<String>> {
        Ok(self.files.keys().cloned().collect())
    }

    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        self.files
            .get(name)
            .cloned()
            .ok_or_else(|| XodError::Storage {
                file: name.to_string(),
                message: "file not found".to_string(),
            })
    }

    fn exists(&self, name: &str) -> bool {
        self.files.contains_key(name)
    }
}

impl WritableStorage for MemoryStorage {
    fn write_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        self.files.insert(name.to_string(), bytes.to_vec());
        Ok(())
    }

    fn append_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        self.files
            .entry(name.to_string())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn remove_file(&mut self, name: &str) -> Result<()> {
        self.files.remove(name);
        Ok(())
    }
}
