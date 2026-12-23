use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{InvalidInput, ScopePath, Timestamp};

/// Well under the decoder's limit of 128, which also counts the record around it.
const MAX_JSON_DEPTH: usize = 64;
const MAX_KEY_BYTES: usize = 256;
const MAX_LABELS: usize = 16;
const MAX_LABEL_BYTES: usize = 480;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Observation,
    Feedback,
}

/// Exactly one format per event. The tag makes "both" unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Content {
    Text { text: String },
    Json { data: Value },
}

/// SHA-256 over a canonical encoding of everything the caller sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint([u8; 32]);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub scope: ScopePath,
    pub modality: Modality,
    pub content: Content,
    pub observed_at: Timestamp,
    pub labels: Vec<String>,
    /// Without a key, a repeated request is a new event.
    pub idempotency_key: Option<String>,
}

fn fits_depth(value: &Value, limit: usize) -> bool {
    match value {
        Value::Array(items) => limit > 0 && items.iter().all(|item| fits_depth(item, limit - 1)),
        Value::Object(map) => limit > 0 && map.values().all(|item| fits_depth(item, limit - 1)),
        _ => true,
    }
}

impl CaptureRequest {
    /// # Errors
    /// Returns the first field that breaks a limit.
    pub fn validate(&self) -> Result<(), InvalidInput> {
        let empty = match &self.content {
            Content::Text { text } => text.trim().is_empty(),
            Content::Json { data } => match data {
                Value::Null => true,
                Value::Object(map) => map.is_empty(),
                Value::Array(items) => items.is_empty(),
                Value::String(text) => text.trim().is_empty(),
                Value::Bool(_) | Value::Number(_) => false,
            },
        };
        if let Content::Json { data } = &self.content
            && !fits_depth(data, MAX_JSON_DEPTH)
        {
            return Err(InvalidInput::new("content.data", "must nest at most 64 levels"));
        }
        if empty {
            return Err(InvalidInput::new("content", "must not be empty"));
        }
        if self.idempotency_key.as_ref().is_some_and(|k| k.is_empty() || k.len() > MAX_KEY_BYTES) {
            return Err(InvalidInput::new("idempotency_key", "must be 1 to 256 bytes"));
        }
        if self.labels.len() > MAX_LABELS {
            return Err(InvalidInput::new("context.labels", "must have at most 16 entries"));
        }
        if self.labels.iter().any(|label| label.is_empty() || label.len() > MAX_LABEL_BYTES) {
            return Err(InvalidInput::new("context.labels", "each must be 1 to 480 bytes"));
        }
        Ok(())
    }

    /// Equal for equal payloads, whatever order JSON object keys arrived in.
    ///
    /// # Errors
    /// Returns an error if the content cannot be encoded.
    pub fn fingerprint(&self) -> Result<Fingerprint, InvalidInput> {
        let mut value = serde_json::to_value(self)
            .map_err(|_| InvalidInput::new("content", "cannot be encoded"))?;
        value.sort_all_objects();
        let bytes = serde_json::to_vec(&value)
            .map_err(|_| InvalidInput::new("content", "cannot be encoded"))?;
        Ok(Fingerprint(Sha256::digest(bytes).into()))
    }
}
