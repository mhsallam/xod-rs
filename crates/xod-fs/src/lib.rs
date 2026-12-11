use std::fs;
use std::path::{Path, PathBuf};

use xod_core::{Database, OpenOptions, Result, StorageBackend, XodError};

/// Local filesystem [`StorageBackend`] rooted at a XOD database directory.
#[derive(Debug, Clone)]
pub struct FsStorage {
    root: PathBuf,
}

impl FsStorage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl StorageBackend for FsStorage {
    fn list_files(&self) -> Result<Vec<String>> {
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

/// Convenience helper: opens a XOD database directly from a filesystem folder.
pub fn open_dir(root: impl AsRef<Path>, options: OpenOptions<'_>) -> Result<Database> {
    let storage = FsStorage::new(root.as_ref());
    Database::open(&storage, options)
}
