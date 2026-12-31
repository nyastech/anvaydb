use std::fmt;

use anvay_storage::Store;
use serde::{Deserialize, Serialize};

const PREFIX: &str = "anvay_";
const DIGITS: usize = 64;

/// A token that someone else made, with the form of those that the server makes. Printing it for
/// debugging shows only its name.
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Token(String);

impl Token {
    /// How long each is.
    pub const BYTES: u64 = (PREFIX.len() + DIGITS) as u64;

    pub(super) fn reveal(&self) -> &str {
        &self.0
    }

    pub(super) fn id(&self) -> String {
        Store::credential_id(&self.0)
    }
}

impl TryFrom<String> for Token {
    type Error = &'static str;

    /// The message never has the token.
    fn try_from(token: String) -> Result<Self, Self::Error> {
        let is_digit = |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        let digits = token.strip_prefix(PREFIX).unwrap_or_default();
        if digits.len() == DIGITS && digits.bytes().all(is_digit) {
            Ok(Self(token))
        } else {
            Err("a token is `anvay_` and 64 digits from 0 to 9 and a to f, on one line")
        }
    }
}

impl From<Token> for String {
    fn from(token: Token) -> Self {
        token.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Token").field(&self.id()).finish()
    }
}
