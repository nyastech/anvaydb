//! Optional vectors for events and queries, from a provider that the operator
//! chooses. See `docs/decisions/0008-vectors-and-hybrid-recall.md`.

mod follow;
mod provider;

pub use follow::{EmbeddingError, Embeddings, Progress, Totals};
pub use provider::{Provider, ProviderError, Settings, SettingsError};
