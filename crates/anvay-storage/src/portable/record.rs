//! The records of an export. Their JSON is public: `docs/decisions/0015-export-and-import.md`
//! describes it, and any change of it needs a new version of the format.

use std::collections::BTreeMap;

use anvay_core::{
    CaptureRequest, Cardinality, Claim, Fingerprint, Grant, Principal, ScopePath, Timestamp,
    Version,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::control::{from_hex, to_hex};
use crate::records::Change;
use crate::{Promoted, StoreError};

/// Writes a hash as text.
mod hash {
    use serde::{Deserializer, Serializer};

    use super::{Deserialize, Fingerprint, from_hex, to_hex};

    #[allow(clippy::ref_option)] // `serde` passes it so.
    pub fn serialize<S: Serializer>(
        hash: &Option<Fingerprint>, serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match hash {
            Some(hash) => serializer.serialize_some(&to_hex(hash.as_bytes())),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Fingerprint>, D::Error> {
        let Some(text) = Option::<String>::deserialize(deserializer)? else { return Ok(None) };
        let bytes = from_hex(&text).and_then(|bytes| bytes.try_into().ok());
        let bytes = bytes.ok_or_else(|| serde::de::Error::custom("not a hash"))?;
        Ok(Some(Fingerprint::from_bytes(bytes)))
    }
}

/// An entry of the tenant's change log. Their numbers have no gap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRecord {
    pub sequence: u64,
    pub change: Change,
}

/// An erasure that has ended here, with none of the contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErasureRecord {
    pub id: Uuid,
    pub scope: ScopePath,
    pub actor: Principal,
    pub requested_at: Timestamp,
    pub completed_at: Timestamp,
    /// The changes that removed its events, one for each. Without any, the last is one less
    /// than the first.
    pub first_change: u64,
    pub last_change: u64,
}

/// An event that is erased, so that nothing stores it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErasedRecord {
    pub event_id: Uuid,
    pub erasure: Uuid,
    pub scope: ScopePath,
    pub sequence: u64,
}

/// How the review in an event counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoteRecord {
    /// Whom it counts for. The content can have an earlier name of them.
    pub reviewer: Principal,
    /// Whether a later decision that is erased now had replaced it.
    pub replaced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRecord {
    pub event_id: Uuid,
    pub sequence: u64,
    pub recorded_at: Timestamp,
    pub actor: Principal,
    /// What was sent, unchanged.
    pub request: CaptureRequest,
    /// Nothing unless it has a review that counts.
    pub vote: Option<VoteRecord>,
}

/// An idempotency key that was used to store an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventKeyRecord {
    pub scope: ScopePath,
    pub key: String,
    pub event_id: Uuid,
    pub actor: Principal,
    /// SHA-256 of the request. Nothing once the event is erased.
    #[serde(with = "hash")]
    pub request: Option<Fingerprint>,
}

/// The present state of a claim, besides its versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRecord {
    pub claim_id: Uuid,
    pub scope: ScopePath,
    pub claim: Claim,
    pub cardinality: Option<Cardinality>,
    pub revision: u64,
    pub sequence: u64,
    pub verified_sequence: u64,
    pub created_at: Timestamp,
    pub recorded_at: Timestamp,
}

/// Where a version is among those of its claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum VersionPlace {
    /// It is known now.
    Known(u64),
    /// The change that ended it, and its place among those that this ended.
    Closed { change: u64, ordinal: u64 },
}

/// One value of a claim, with when it held and when that was known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionRecord {
    pub claim_id: Uuid,
    pub place: VersionPlace,
    pub version: Version,
}

/// An idempotency key that was used to change a fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactKeyRecord {
    pub scope: ScopePath,
    pub key: String,
    pub actor: Principal,
    /// SHA-256 of the request. Nothing once all that it rested on is erased.
    #[serde(with = "hash")]
    pub request: Option<Fingerprint>,
    pub claim_id: Uuid,
    pub revision: Option<u64>,
    pub recorded_at: Timestamp,
    pub sources: Vec<Uuid>,
}

/// The last revision of a claim of which nothing is left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgottenRecord {
    pub claim_id: Uuid,
    pub revision: u64,
}

/// The names of a belief. The reviews in the events say all else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeliefRecord {
    pub belief_id: Uuid,
    pub scope: ScopePath,
    pub subject: String,
    pub campaign: BTreeMap<String, String>,
    pub sequence: u64,
}

/// What a policy rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    /// The approval.
    pub event_id: Uuid,
    pub belief_id: Uuid,
    pub reviews: Vec<Uuid>,
    pub promoted: Promoted,
}

/// One line of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Grant(Grant),
    Change(ChangeRecord),
    Erasure(ErasureRecord),
    Erased(ErasedRecord),
    Event(Box<EventRecord>),
    EventKey(EventKeyRecord),
    Claim(ClaimRecord),
    Version(Box<VersionRecord>),
    FactKey(FactKeyRecord),
    Forgotten(ForgottenRecord),
    Belief(BeliefRecord),
    Policy(PolicyRecord),
}

/// The kinds of records, each of which has a file of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    Grants,
    Changes,
    Erasures,
    Erased,
    Events,
    EventKeys,
    Claims,
    Versions,
    FactKeys,
    Forgotten,
    Beliefs,
    Policies,
}

impl Section {
    /// In the order of an export. What a record names comes before it.
    pub const ALL: [Self; 12] = [
        Self::Grants,
        Self::Changes,
        Self::Erasures,
        Self::Erased,
        Self::Events,
        Self::EventKeys,
        Self::Claims,
        Self::Versions,
        Self::FactKeys,
        Self::Forgotten,
        Self::Beliefs,
        Self::Policies,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Grants => "grants",
            Self::Changes => "changes",
            Self::Erasures => "erasures",
            Self::Erased => "erased",
            Self::Events => "events",
            Self::EventKeys => "event_keys",
            Self::Claims => "claims",
            Self::Versions => "versions",
            Self::FactKeys => "fact_keys",
            Self::Forgotten => "forgotten",
            Self::Beliefs => "beliefs",
            Self::Policies => "policies",
        }
    }

    /// Reads one line of its file.
    ///
    /// # Errors
    /// Fails if it is no such record.
    pub fn parse(self, line: &[u8]) -> Result<Record, StoreError> {
        fn read<T: DeserializeOwned>(line: &[u8]) -> Result<T, StoreError> {
            serde_json::from_slice(line).map_err(|_| StoreError::Corrupt)
        }
        Ok(match self {
            Self::Grants => Record::Grant(read(line)?),
            Self::Changes => Record::Change(read(line)?),
            Self::Erasures => Record::Erasure(read(line)?),
            Self::Erased => Record::Erased(read(line)?),
            Self::Events => Record::Event(read(line)?),
            Self::EventKeys => Record::EventKey(read(line)?),
            Self::Claims => Record::Claim(read(line)?),
            Self::Versions => Record::Version(read(line)?),
            Self::FactKeys => Record::FactKey(read(line)?),
            Self::Forgotten => Record::Forgotten(read(line)?),
            Self::Beliefs => Record::Belief(read(line)?),
            Self::Policies => Record::Policy(read(line)?),
        })
    }
}

impl Record {
    #[must_use]
    pub const fn section(&self) -> Section {
        match self {
            Self::Grant(_) => Section::Grants,
            Self::Change(_) => Section::Changes,
            Self::Erasure(_) => Section::Erasures,
            Self::Erased(_) => Section::Erased,
            Self::Event(_) => Section::Events,
            Self::EventKey(_) => Section::EventKeys,
            Self::Claim(_) => Section::Claims,
            Self::Version(_) => Section::Versions,
            Self::FactKey(_) => Section::FactKeys,
            Self::Forgotten(_) => Section::Forgotten,
            Self::Belief(_) => Section::Beliefs,
            Self::Policy(_) => Section::Policies,
        }
    }

    /// One line of JSON, without its end.
    ///
    /// # Errors
    /// Fails if it cannot be written as JSON.
    pub fn to_line(&self) -> Result<Vec<u8>, StoreError> {
        let line = match self {
            Self::Grant(record) => serde_json::to_vec(record),
            Self::Change(record) => serde_json::to_vec(record),
            Self::Erasure(record) => serde_json::to_vec(record),
            Self::Erased(record) => serde_json::to_vec(record),
            Self::Event(record) => serde_json::to_vec(record),
            Self::EventKey(record) => serde_json::to_vec(record),
            Self::Claim(record) => serde_json::to_vec(record),
            Self::Version(record) => serde_json::to_vec(record),
            Self::FactKey(record) => serde_json::to_vec(record),
            Self::Forgotten(record) => serde_json::to_vec(record),
            Self::Belief(record) => serde_json::to_vec(record),
            Self::Policy(record) => serde_json::to_vec(record),
        };
        line.map_err(|_| StoreError::Corrupt)
    }

    /// Everyone that it names outside of contents, which stay as they are.
    pub fn identities(&mut self) -> Vec<&mut Principal> {
        match self {
            Self::Grant(record) => vec![&mut record.principal],
            Self::Erasure(record) => vec![&mut record.actor],
            Self::Event(record) => {
                let reviewer = record.vote.as_mut().map(|vote| &mut vote.reviewer);
                std::iter::once(&mut record.actor).chain(reviewer).collect()
            }
            Self::EventKey(record) => vec![&mut record.actor],
            Self::Version(record) => {
                let Version { basis, closed_by, .. } = &mut record.version;
                let closed_by = closed_by.as_mut().map(|basis| &mut basis.actor);
                std::iter::once(&mut basis.actor).chain(closed_by).collect()
            }
            Self::FactKey(record) => vec![&mut record.actor],
            Self::Change(_)
            | Self::Erased(_)
            | Self::Claim(_)
            | Self::Forgotten(_)
            | Self::Belief(_)
            | Self::Policy(_) => Vec::new(),
        }
    }
}
