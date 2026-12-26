use std::fmt;

use serde::{Deserialize, Serialize};

use crate::InvalidInput;

const MAX_PATH_BYTES: usize = 512;
const MAX_SEGMENTS: usize = 16;

/// `kind` is lowercase ASCII; `id` is kept exactly as sent, so two distinct
/// names never collapse into one.
fn check_segment(segment: &str, field: &'static str) -> Result<(), InvalidInput> {
    let Some((kind, id)) = segment.split_once(':') else {
        return Err(InvalidInput::new(field, "each segment must be kind:id"));
    };
    if kind.is_empty() || !kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return Err(InvalidInput::new(field, "kind must be lowercase ASCII"));
    }
    if id.is_empty() || id.trim() != id || id.contains('/') || id.chars().any(char::is_control) {
        return Err(InvalidInput::new(field, "id is empty or has forbidden characters"));
    }
    Ok(())
}

/// A canonical scope such as `org:demo/dept:sales/agent:prospector`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ScopePath(String);

impl ScopePath {
    /// # Errors
    /// Returns an error when the path is empty, too long or malformed.
    pub fn parse(raw: &str) -> Result<Self, InvalidInput> {
        if raw.is_empty() || raw.len() > MAX_PATH_BYTES {
            return Err(InvalidInput::new("scope", "must be 1 to 512 bytes"));
        }
        if raw.split('/').count() > MAX_SEGMENTS {
            return Err(InvalidInput::new("scope", "must have at most 16 segments"));
        }
        raw.split('/').try_for_each(|segment| check_segment(segment, "scope"))?;
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An authenticated actor such as `agent:prospector`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Principal(String);

impl Principal {
    /// # Errors
    /// Returns an error unless the actor is `user`, `agent`, `service` or
    /// `system`, followed by a valid id.
    pub fn parse(raw: &str) -> Result<Self, InvalidInput> {
        if raw.len() > MAX_PATH_BYTES {
            return Err(InvalidInput::new("actor", "must be at most 512 bytes"));
        }
        check_segment(raw, "actor")?;
        let known = ["user:", "agent:", "service:", "system:"];
        if !known.iter().any(|kind| raw.starts_with(kind)) {
            return Err(InvalidInput::new("actor", "unknown actor kind"));
        }
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is a person, and not a program.
    #[must_use]
    pub fn is_person(&self) -> bool {
        self.0.starts_with("user:")
    }
}

macro_rules! string_conversions {
    ($type:ty) => {
        impl TryFrom<String> for $type {
            type Error = InvalidInput;

            fn try_from(raw: String) -> Result<Self, Self::Error> {
                Self::parse(&raw)
            }
        }

        impl From<$type> for String {
            fn from(value: $type) -> Self {
                value.0
            }
        }

        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_conversions!(ScopePath);
string_conversions!(Principal);
