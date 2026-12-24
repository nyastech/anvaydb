//! The text index. It is derived from the store and can be rebuilt at any time.
//! See `docs/decisions/0007-text-search.md`.

mod words;

pub use words::{Words, split};
