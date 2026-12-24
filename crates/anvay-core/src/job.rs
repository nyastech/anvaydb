use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Why an attempt failed. Only these codes are stored and shown, because a
/// provider's own message could quote private content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobError {
    /// Something the processor needs is down.
    Unavailable,
    /// The attempt took too long.
    Timeout,
    /// The processor panicked.
    Crashed,
    /// The lease expired without an answer.
    WorkerLost,
    /// The event cannot be processed. Trying again would not help.
    Unreadable,
}

impl JobError {
    #[must_use]
    pub const fn is_permanent(self) -> bool {
        matches!(self, Self::Unreadable)
    }
}

/// How long a worker may hold a job and how failures are retried.
#[derive(Debug, Clone, Copy)]
pub struct JobPolicy {
    pub lease: Duration,
    pub max_attempts: u32,
    /// The delay after the first failure. It doubles after each further one.
    pub first_delay: Duration,
    pub max_delay: Duration,
}

impl Default for JobPolicy {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(30),
            max_attempts: 8,
            first_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(300),
        }
    }
}

impl JobPolicy {
    /// The wait after failed attempt number `attempt`, counted from one. Up to
    /// half is taken off, by an amount that differs between events and attempts
    /// but can be reproduced.
    #[must_use]
    pub fn delay(&self, event_id: Uuid, attempt: u32) -> Duration {
        let doubled = 2_u32.saturating_pow(attempt.saturating_sub(1));
        let full = self.first_delay.saturating_mul(doubled).min(self.max_delay);
        let digest = Sha256::new()
            .chain_update(event_id.as_bytes())
            .chain_update(attempt.to_be_bytes())
            .finalize();
        let part = digest.first().copied().map_or(0, u32::from);
        full / 512 * (512 - part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_the_limit_and_differ_between_events() {
        let policy = JobPolicy::default();
        for attempt in 1..=40 {
            let full = Duration::from_secs(1_u64.checked_shl(attempt - 1).unwrap_or(300).min(300));
            let delays: Vec<Duration> =
                (0..100).map(|id| policy.delay(Uuid::from_u128(id), attempt)).collect();
            assert!(delays.iter().all(|delay| *delay > full / 2 && *delay <= full), "{attempt}");
            assert!(delays.iter().any(|delay| *delay != delays[0]), "{attempt}");
            assert_eq!(delays[0], policy.delay(Uuid::from_u128(0), attempt));
        }
    }
}
