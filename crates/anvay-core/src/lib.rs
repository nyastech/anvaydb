//! Domain types and access rules for AnvayDB. No I/O happens here.

mod access;
mod capture;
mod error;
mod fact;
mod job;
mod json;
mod readable;
mod review;
mod scope;
mod timestamp;
mod unique;

pub use access::{Action, Denied, Grant, authorize};
pub use capture::{CaptureRequest, Content, Fingerprint, Modality, not_null};
pub use error::InvalidInput;
pub use fact::{
    Basis, Cardinality, Claim, Correction, Outcome, Span, Version, breaks_or_controls, check_names,
    check_value, conflicts, correct, normalize,
};
pub use job::{JobError, JobPolicy};
pub use review::{Decision, Review, Topic, score};
pub use scope::{Principal, ScopePath};
pub use timestamp::Timestamp;
pub use unique::UniqueMap;
