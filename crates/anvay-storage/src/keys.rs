//! Typed keys. Every variable-length part carries its length, so one tenant's
//! or scope's keys can never be a prefix of another's.

use uuid::Uuid;

pub const META: &str = "meta";
pub const ACCESS: &str = "access";
pub const EVENTS: &str = "events";
pub const JOBS: &str = "jobs";
pub const CHANGES: &str = "changes";
/// Only in stores that have used vectors, since older servers cannot open it.
pub const VECTORS: &str = "vectors";
/// Facts. Stores made before it get it when they are opened.
pub const KNOWLEDGE: &str = "knowledge";
/// What was erased. Stores made before it get it when they are opened.
pub const ERASURES: &str = "erasures";
/// Votes and promotions. Stores made before it get it when they are opened.
pub const BELIEFS: &str = "beliefs";
/// The ledger. Stores made before it get it when they are opened.
pub const CONTROL: &str = "control";
pub const FAMILIES: [&str; 5] = [META, ACCESS, EVENTS, JOBS, CHANGES];

pub const STORE_ID: &[u8] = b"store_id";
pub const CONTROL_SEQUENCE: &[u8] = b"control_sequence";
/// The first and last place of the ledger, and how far it is stored elsewhere.
pub const CONTROL_BASE: &[u8] = b"control_base";
pub const CONTROL_HEAD: &[u8] = b"control_head";
pub const CONTROL_STORED: &[u8] = b"control_stored";
pub const CONTROL_WRITER: &[u8] = b"control_writer";
pub const NEWEST_VECTOR_SET: &[u8] = b"newest_vector_set";
pub const PIPELINE: &[u8] = b"pipeline";
/// Set once the facts that rest on each event are listed.
pub const DEPENDENTS_LISTED: &[u8] = b"dependents_listed";
/// Set once the reviews that an earlier version stored have votes.
pub const VOTES_LISTED: &[u8] = b"votes_listed";

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Kind {
    Sequence = 1,
    Tenant = 2,
    Credential = 3,
    Grant = 4,
    Event = 5,
    EventById = 6,
    Receipt = 7,
    Job = 8,
    Change = 9,
    /// Work that is left, ordered by when it is due.
    Queue = 10,
    FailedJob = 11,
    VectorSet = 12,
    Vector = 13,
    /// The scope that an event's vector is under.
    VectorPlace = 14,
    VectorPosition = 15,
    /// The newest change that added, replaced or erased an event of a scope.
    NewestInScope = 16,
    /// A claim, ordered by scope, subject and predicate.
    Claim = 17,
    /// The scope, subject and predicate that a claim is under.
    ClaimPlace = 18,
    /// Versions that are known now, in no particular order.
    Known = 19,
    /// Versions that are no longer known. See `facts/history.rs`.
    ClosedByEnd = 20,
    FactReceipt = 21,
    NewestFactInScope = 22,
    ClosedByStart = 23,
    /// Set once the newest changes of all scopes of a tenant are recorded.
    ScopesMarked = 24,
    Erasure = 25,
    ErasedEvent = 26,
    /// Erasures that are not complete.
    Unfinished = 27,
    /// How many erasures of a scope are not purged.
    Erasing = 28,
    /// A claim with a version that names an event as its source.
    Dependent = 29,
    /// The key of a request that named an event as its source.
    DependentKey = 30,
    /// The last revision of a claim of which nothing is left.
    LastRevision = 31,
    /// Set for a scope with a version whose sources could not be read when they were listed.
    UnknownSources = 32,
    /// What a review adds to a belief.
    Vote = 33,
    /// The scope and names of a belief.
    Belief = 34,
    /// Reviews that replace each other by their ID.
    Thread = 35,
    /// The belief that an event has a vote in.
    EventVote = 36,
    NewestBeliefInScope = 37,
    /// What the policy that an event approved rests on.
    Promotion = 38,
    /// An event that approved a policy, under each review that it rests on.
    PromotedBy = 39,
    /// An event of a run or conversation.
    Member = 40,
    /// An event of an earlier version that cannot be read, by its scope and number.
    UnlistedVotes = 41,
    /// An entry of the ledger.
    Control = 42,
}

#[derive(Clone)]
pub struct Key(Vec<u8>);

impl Key {
    /// The record kind followed by the fixed-width tenant.
    pub fn tenant(kind: Kind, tenant: Uuid) -> Self {
        let mut bytes = vec![kind as u8];
        bytes.extend_from_slice(tenant.as_bytes());
        Self(bytes)
    }

    pub fn global(kind: Kind) -> Self {
        Self(vec![kind as u8])
    }

    pub fn text(mut self, part: &str) -> Self {
        // Inputs are validated to at most a few hundred bytes.
        let length = u32::try_from(part.len()).unwrap_or(u32::MAX);
        self.0.extend_from_slice(&length.to_be_bytes());
        self.0.extend_from_slice(part.as_bytes());
        self
    }

    pub fn fixed(mut self, part: &[u8]) -> Self {
        self.0.extend_from_slice(part);
        self
    }

    pub fn number(self, value: u64) -> Self {
        self.fixed(&value.to_be_bytes())
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// The first text of what is left of a key, as [`Key::text`] writes it, and what follows.
pub fn first_text(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = key.split_first_chunk()?;
    rest.split_at_checked(usize::try_from(u32::from_be_bytes(*length)).ok()?)
}
