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
    #[error("idempotency key was already used for a different change of a fact")]
    FactKeyReused,
    #[error("the claim already has a verified value for this time; correct it instead")]
    FactConflict { revision: u64 },
    #[error("the claim is not at the revision that the correction is based on")]
    FactChanged { revision: u64 },
    #[error("what this idempotency key was used for has been erased")]
    Erased,
    #[error("the reviews have no majority for this decision, or not all of them can be counted")]
    NoMajority,
    #[error("this job has not failed")]
    JobNotFailed,
    #[error("store format {found} is not supported; this build supports {supported}")]
    UnsupportedFormat { found: u32, supported: u32 },
    #[error("another process owns the data directory")]
    Locked,
    #[error("the data directory is not completely restored or imported; run that command again")]
    Isolated,
    #[error("another checkpoint of this store is still in use")]
    Staged,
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

impl StoreError {
    /// Whether a stored record itself is damaged. Reading it again cannot help,
    /// unlike after an error of the disk that may pass.
    #[must_use]
    pub fn is_damage(&self) -> bool {
        match self {
            Self::Corrupt | Self::Inconsistent(_) => true,
            Self::Rocks(error) => error.kind() == rocksdb::ErrorKind::Corruption,
            _ => false,
        }
    }
}
