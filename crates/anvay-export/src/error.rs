use std::io;

use anvay_storage::StoreError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("a file cannot be used: {0}")]
    Io(#[from] io::Error),
    /// The files are not those that an export made.
    #[error("the export is not whole: {0}")]
    Damaged(String),
    #[error("the export has version {found}; this build reads version {supported}")]
    Version { found: u32, supported: u32 },
    /// What was asked for cannot be done with this export or store.
    #[error("{0}")]
    Refused(String),
    #[error("line {line} of {file} cannot be imported: {error}")]
    Record { file: String, line: u64, error: StoreError },
}

pub fn damaged(why: impl Into<String>) -> ExportError {
    ExportError::Damaged(why.into())
}

pub fn refused(why: impl Into<String>) -> ExportError {
    ExportError::Refused(why.into())
}
