//! Runs all tests of places that are not only about folders once more, with an S3 stand-in.
//! See V10b-20 in `verification/V10b/cases.md`, and `support::BUCKETS`.
#![allow(clippy::duplicate_mod)]

// `support::BUCKETS` goes by this name. With another, all would run on folders again.
const _: () = assert!(matches!(env!("CARGO_CRATE_NAME").as_bytes(), b"buckets"));

#[path = "accept.rs"]
mod accept;
#[path = "forks.rs"]
mod forks;
#[path = "histories.rs"]
mod histories;
#[path = "publish.rs"]
mod publish;
#[path = "restore.rs"]
mod restore;
#[path = "retention.rs"]
mod retention;
