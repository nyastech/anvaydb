use anvay_core::{
    CaptureRequest, Fingerprint, JobError, Modality, Principal, ScopePath, Timestamp,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::StoreError;
use crate::control::ControlHash;

const VALUE_VERSION: u8 = 1;

pub fn encode<T: Serialize>(record: &T) -> Result<Vec<u8>, StoreError> {
    let mut bytes = vec![VALUE_VERSION];
    serde_json::to_writer(&mut bytes, record).map_err(|_| StoreError::Corrupt)?;
    Ok(bytes)
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    match bytes.split_first() {
        Some((&VALUE_VERSION, body)) => {
            serde_json::from_slice(body).map_err(|_| StoreError::Corrupt)
        }
        _ => Err(StoreError::Corrupt),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub event_id: Uuid,
    pub sequence: u64,
    pub recorded_at: Timestamp,
    pub actor: Principal,
    pub request: CaptureRequest,
}

impl Event {
    /// Looks at the limits that every event has to keep.
    ///
    /// # Errors
    /// Fails if it breaks one.
    pub fn check(&self) -> Result<(), StoreError> {
        self.request.validate()?;
        self.recorded_at.to_rfc3339()?;
        Ok(())
    }
}

/// An event whose content is still JSON text. Decoded, a large event can take
/// over 30 times its stored size, which is wasted on a reader who gets text.
#[derive(Debug, Deserialize)]
pub struct EventText {
    pub event_id: Uuid,
    pub recorded_at: Timestamp,
    pub actor: Principal,
    pub request: RequestText,
}

#[derive(Debug, Deserialize)]
pub struct RequestText {
    pub scope: ScopePath,
    pub modality: Modality,
    /// Has the same form as [`anvay_core::Content`].
    pub content: Box<RawValue>,
    pub observed_at: Timestamp,
    pub labels: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct EventLocation {
    pub scope: ScopePath,
    pub sequence: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub event_id: Uuid,
    pub actor: Principal,
    /// Nothing once the event is erased.
    pub fingerprint: Option<Fingerprint>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    pub tenant: Uuid,
    pub principal: Principal,
    pub expires_at: Option<Timestamp>,
    pub revoked: bool,
    /// The call that made it, if that can be repeated. Earlier releases ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// What tells whether a call is the same as the one that made a credential.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The hash of all that a first setup allowed.
    Setup(ControlHash),
    /// The name of the credential that it was made in place of.
    Replaces(String),
}

impl Credential {
    pub const fn new(tenant: Uuid, principal: Principal, expires_at: Option<Timestamp>) -> Self {
        Self { tenant, principal, expires_at, revoked: false, origin: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting to be claimed, from `due` onward.
    Pending { due: Timestamp },
    /// Held by one worker until `expires_at`.
    Leased { worker: Uuid, expires_at: Timestamp },
    /// The event's one result, kept here so that there cannot be two.
    Done { at: Timestamp, result: Fingerprint },
    /// Not tried again unless an operator replays it.
    Failed { at: Timestamp },
    /// The event was removed before its job finished.
    Cancelled,
}

/// One event's background work. It is kept after the work ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub state: JobState,
    /// Rises with every claim, so an earlier claim can be told apart.
    pub generation: u64,
    /// Claims since the job was created or replayed.
    pub attempts: u32,
    /// The event sequence and pipeline version of the latest claim.
    pub revision: u64,
    pub pipeline: u32,
    pub queued_at: Timestamp,
    pub error: Option<JobError>,
}

/// Holds what the queue's statistics need, so they read no other records.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct QueueEntry {
    pub queued_at: Timestamp,
    pub leased: bool,
}

/// What happened to an event. Its present state is read from the event itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Insert {
        event_id: Uuid,
    },
    Replace {
        event_id: Uuid,
    },
    Remove {
        event_id: Uuid,
    },
    /// A claim was added or has other versions now.
    Claim {
        claim_id: Uuid,
    },
    /// A belief was added or is gone.
    Belief {
        belief_id: Uuid,
    },
}
