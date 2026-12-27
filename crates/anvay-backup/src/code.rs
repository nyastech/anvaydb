//! Names what a restore was refused for, so that only that can be accepted.

use std::fmt;
use std::str::FromStr;

use anvay_storage::ControlHead;
use sha2::{Digest, Sha256};

use crate::ledger::Mark;

/// Stands for the changes that one refusal named. If the ledger or the mark has changed since,
/// the next refusal has another code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code([u8; 8]);

impl Code {
    pub(crate) fn new(mark: &Mark, end: ControlHead, beside: &[String]) -> Self {
        let mut hash = Sha256::new();
        let ends = format!("{} {} {} {}", mark.number, mark.head.hash, end.sequence, end.hash);
        for line in std::iter::once(&ends).chain(beside) {
            hash.update(line);
            hash.update("\n");
        }
        let mut code = [0; 8];
        code.iter_mut().zip(hash.finalize()).for_each(|(byte, of_hash)| *byte = of_hash);
        Self(code)
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", u64::from_be_bytes(self.0))
    }
}

impl FromStr for Code {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let code = u64::from_str_radix(text, 16).ok().filter(|_| text.len() == 16);
        code.map(|code| Self(code.to_be_bytes())).ok_or("it must be the 16 digits of the message")
    }
}
