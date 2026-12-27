//! Runs all tests of places that are not only about folders once more, with an S3 stand-in.
//! See V10b-20 in `verification/V10b/cases.md`, and `support::BUCKETS`.
#![allow(clippy::duplicate_mod)]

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
