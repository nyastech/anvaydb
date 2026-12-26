use anvay_storage::StoreError;
use thiserror::Error;

/// Why a change, a checkpoint or a restore did not go through.
#[derive(Debug, Error)]
pub enum BackupError {
    /// The reason has no keys in it.
    #[error("the {place} cannot be used: {why}")]
    Place { place: &'static str, why: String },
    #[error("the {place} has something else than expected: {what}")]
    Unexpected { place: &'static str, what: String },
    /// Another server, or a newer copy of this one, has taken over.
    #[error("the ledger was continued by another copy of this store, so this one must not go on")]
    Replaced,
    #[error("the store stays isolated: {0}")]
    Isolated(String),
    #[error("{0}")]
    NoCheckpoint(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("a file cannot be copied: {0}")]
    File(#[from] std::io::Error),
}
