//! The text index. It is derived from the store and can be rebuilt at any time.
//! See `docs/decisions/0007-text-search.md`.

mod folder;
mod follow;
mod generation;
mod rank;
mod sealed;
mod words;

pub use follow::{Progress, TextIndex, Unavailable};
pub use generation::{Document, Entry, Generation, IndexError, Layer, Positions, Update};
pub use rank::Hit;
pub use words::{Words, split};
