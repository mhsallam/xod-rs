use std::fs;
use std::path::{Path, PathBuf};

use xod_core::{
    pack_xodx, unpack_xodx, Database, OpenOptions, Result, StorageBackend, WritableStorage,
    XodError, ZipStorage,
};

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

impl WritableStorage for FsStorage {
    fn write_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.root).map_err(|e| XodError::Storage {
            file: self.root.display().to_string(),
            message: e.to_string(),
        })?;
        let final_path = self.root.join(name);
        let tmp_path = self.root.join(format!("{name}.tmp"));
        fs::write(&tmp_path, bytes).map_err(|e| XodError::Storage {
            file: name.to_string(),
            message: format!("failed writing temp file: {e}"),
        })?;
        fs::rename(&tmp_path, &final_path).map_err(|e| XodError::Storage {
            file: name.to_string(),
            message: format!("failed renaming temp file: {e}"),
        })?;
        Ok(())
    }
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
