use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::InvalidInput;

/// Microseconds since the Unix epoch, in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(i64);

impl Timestamp {
    #[must_use]
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    #[must_use]
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    #[must_use]
    pub fn plus(self, wait: Duration) -> Self {
        Self(self.0.saturating_add(i64::try_from(wait.as_micros()).unwrap_or(i64::MAX)))
    }

    /// # Errors
    /// Returns an error when the text is not a valid RFC 3339 time.
    pub fn parse_rfc3339(raw: &str) -> Result<Self, InvalidInput> {
        let invalid = InvalidInput::new("observed_at", "must be an RFC 3339 time");
        let parsed = OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| invalid.clone())?;
        // The parser accepts any byte between the date and the time.
        if !matches!(raw.as_bytes().get(10), Some(b'T' | b't')) {
            return Err(invalid);
        }
        // A leap second would be stored as the instant before it.
        if raw.as_bytes().get(17..19) == Some(b"60") {
            return Err(InvalidInput::new("observed_at", "leap seconds are not supported"));
        }
        // Checked on the text, because parsing drops digits after the ninth.
        let fraction = raw.split_once('.').map_or("", |(_, rest)| rest);
        let digits = fraction.bytes().take_while(u8::is_ascii_digit);
        if digits.skip(6).any(|digit| digit != b'0') {
            let reason = "must not be more precise than a microsecond";
            return Err(InvalidInput::new("observed_at", reason));
        }
        let micros = i64::try_from(parsed.unix_timestamp_nanos().div_euclid(1_000))
            .map_err(|_| invalid.clone())?;
        // Converting to UTC can leave the years RFC 3339 can express.
        Self(micros).to_rfc3339().map_err(|_| invalid)?;
        Ok(Self(micros))
    }

    /// # Errors
    /// Returns an error when the value is outside the RFC 3339 year range.
    pub fn to_rfc3339(self) -> Result<String, InvalidInput> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.0) * 1_000)
            .ok()
            .and_then(|value| value.format(&Rfc3339).ok())
            .ok_or_else(|| InvalidInput::new("timestamp", "outside the supported range"))
    }
}
