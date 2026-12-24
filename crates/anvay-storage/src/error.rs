use anvay_core::InvalidInput;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Invalid(#[from] InvalidInput),
    #[error("access denied")]
    Denied,
    #[error("idempotency key was already used with a different payload")]
    PayloadMismatch { existing_event_id: Uuid },
    #[error("another actor already used this idempotency key in this scope")]
    KeyTaken,
    #[error("this job has not failed")]
    JobNotFailed,
    #[error("store format {found} is not supported; this build supports {supported}")]
    UnsupportedFormat { found: u32, supported: u32 },
    #[error("another process owns the data directory")]
    Locked,
    #[error("data directory is inconsistent: {0}")]
    Inconsistent(&'static str),
    #[error("writes are disabled after a storage failure; restart to recover")]
    WritesDisabled,
    #[error("stored record cannot be decoded")]
    Corrupt,
    #[error("storage failure")]
    Rocks(#[from] rocksdb::Error),
    #[error("filesystem failure")]
    Io(#[from] std::io::Error),
}
