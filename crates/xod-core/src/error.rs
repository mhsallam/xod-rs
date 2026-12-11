use thiserror::Error;

/// Errors returned while opening, decoding, decrypting, or verifying a XOD database.
#[derive(Debug, Error)]
pub enum XodError {
    #[error("storage error for {file}: {message}")]
    Storage { file: String, message: String },

    #[error("recovery required: {0}")]
    RecoveryRequired(String),

    #[error("invalid database: {0}")]
    InvalidDatabase(String),

    #[error("encryption error: {0}")]
    Crypto(String),

    #[error("codec error ({encoding}): {message}")]
    Codec {
        encoding: &'static str,
        message: String,
    },

    #[error("index error ({file}): {message}")]
    Index { file: String, message: String },

    #[error("dangling reference: {0}")]
    DanglingReference(String),

    #[error("utf-8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),
}

pub type Result<T> = std::result::Result<T, XodError>;
