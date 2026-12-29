//! `RocksDB` storage for `AnvayDB`. One [`Store`] owns the data directory, and
//! every write goes through its coordinator lock.

mod access;
mod beliefs;
mod capture;
mod changes;
mod checkpoint;
mod control;
mod episodes;
mod erasure;
mod error;
mod facts;
mod format;
mod isolation;
mod jobs;
mod keys;
mod operate;
mod portable;
mod queue;
mod recall;
mod records;
mod rows;
mod share;
mod store;
mod vectors;
mod wal;

pub use access::{Access, CredentialInfo, Identity, Removed};
pub use beliefs::{Belief, BeliefText, Promoted, Promotion, RecalledBeliefs, Vote};
pub use capture::Captured;
pub use changes::LoggedChange;
pub use checkpoint::Checkpoint;
pub use control::{ControlEntry, ControlHash, ControlHead, Pending};
pub use episodes::{Episode, is_episode};
pub use erasure::{Erased, Erasure, ErasureState, MAX_ERASED, Replaced, Unfinished};
pub use error::StoreError;
pub use facts::{
    Answer, Change as FactChange, ClaimState, ClaimText, FactRequest, Question, Recalled, Recorded,
};
pub use format::{create_private, sync_ancestors};
pub use isolation::Isolation;
pub use jobs::{Exchange, Finished, Lease, Outcome};
pub use operate::FailedPage;
pub use portable::{
    BeliefRecord, ChangeRecord, ClaimRecord, ErasedRecord, ErasureRecord, EventKeyRecord,
    EventRecord, FactKeyRecord, ForgottenRecord, Importer, PolicyRecord, Record, Section,
    VersionPlace, VersionRecord, VoteRecord,
};
pub use queue::QueueStats;
pub use records::{Change, Event, EventText, Job, JobState};
pub use share::ExchangeRequest;
pub use store::{FaultPoint, Options, RecordCounts, Store};
pub use vectors::copies::{Copied, Copies};
pub use vectors::{Embedded, Near, Nearest, UnitVector, VectorSet, VectorSpace, VectorUpdate};
