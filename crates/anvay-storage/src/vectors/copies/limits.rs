//! What copies may take, and what they do.

use std::time::Duration;

/// How much memory to use for searching large scopes faster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copies {
    /// For all scopes together.
    pub bytes: usize,
    /// Scopes with fewer vectors get no copy. Comparing with all of them is fast enough.
    pub smallest: usize,
    /// A copy that was used this recently does not make room for a new one. Otherwise two
    /// scopes that do not fit together would be copied again and again.
    pub keep: Duration,
}

/// What the copies hold now, and how often they were used since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Copied {
    pub scopes: usize,
    pub bytes: usize,
    /// Searches that read only some of the vectors.
    pub searches: u64,
    /// Searches that had a copy but still compared with all vectors.
    pub declined: u64,
}
