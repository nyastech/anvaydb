use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::json::UniqueJson;
use crate::{InvalidInput, ScopePath, Timestamp};

/// Well under the decoder's limit of 128, which also counts the record around it.
const MAX_JSON_DEPTH: usize = 64;
const MAX_KEY_BYTES: usize = 256;
const MAX_LABELS: usize = 16;
const MAX_LABEL_BYTES: usize = 480;

/// For an optional field that may be left out but not sent as `null`.
///
/// # Errors
/// Fails when the value is not a `T`, including `null`.
pub fn not_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

// Derived enum decoding also accepts maps and variant numbers, so `Modality`
// and `Content` decode from plain strings instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum Modality {
    Observation,
    Feedback,
}

impl TryFrom<String> for Modality {
    type Error = InvalidInput;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        match raw.as_str() {
            "observation" => Ok(Self::Observation),
            "feedback" => Ok(Self::Feedback),
            _ => Err(InvalidInput::new("modality", "must be observation or feedback")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawContent {
    kind: String,
    #[serde(default, deserialize_with = "not_null")]
    text: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    data: Option<UniqueJson>,
}

impl TryFrom<RawContent> for Content {
    type Error = InvalidInput;

    fn try_from(raw: RawContent) -> Result<Self, Self::Error> {
        match (raw.kind.as_str(), raw.text, raw.data) {
            ("text", Some(text), None) => Ok(Self::Text { text }),
            ("json", None, Some(UniqueJson(data))) => Ok(Self::Json { data }),
            _ => Err(InvalidInput::new("content", "must be text with text, or json with data")),
        }
    }
}

/// Exactly one format per event. The tag makes "both" unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", try_from = "RawContent")]
pub enum Content {
    Text { text: String },
    Json { data: Value },
}

/// SHA-256 over a canonical encoding of everything the caller sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Equal for equal requests, whatever order JSON object keys arrived in.
    ///
    /// # Errors
    /// Returns an error if the request cannot be encoded.
    pub fn of(request: &impl Serialize) -> Result<Self, InvalidInput> {
        let invalid = |_| InvalidInput::new("content", "cannot be encoded");
        let mut value = serde_json::to_value(request).map_err(invalid)?;
        value.sort_all_objects();
        let bytes = serde_json::to_vec(&value).map_err(invalid)?;
        Ok(Self(Sha256::digest(bytes).into()))
    }
}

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
        // An event is returned with its times as text, so they must convert.
        self.observed_at.to_rfc3339()?;
        Ok(())
    }

    /// Equal for equal payloads, whatever order JSON object keys arrived in.
    ///
    /// # Errors
    /// Returns an error if the content cannot be encoded.
    pub fn fingerprint(&self) -> Result<Fingerprint, InvalidInput> {
        Fingerprint::of(self)
    }
}
