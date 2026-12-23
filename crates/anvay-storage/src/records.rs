use anvay_core::{CaptureRequest, Fingerprint, Principal, ScopePath, Timestamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;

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

#[derive(Serialize, Deserialize)]
pub struct EventLocation {
    pub scope: ScopePath,
    pub sequence: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub event_id: Uuid,
    pub actor: Principal,
    pub fingerprint: Fingerprint,
}

#[derive(Serialize, Deserialize)]
pub struct Credential {
    pub tenant: Uuid,
    pub principal: Principal,
    pub expires_at: Option<Timestamp>,
    pub revoked: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Pending,
}

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub event_id: Uuid,
    pub state: JobState,
    pub generation: u64,
    pub attempts: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Insert { event_id: Uuid },
}
