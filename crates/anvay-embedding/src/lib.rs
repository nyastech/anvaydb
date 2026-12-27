//! What optional models add, from providers that the operator chooses: vectors for events
//! and queries, and suggested reviews. See `docs/decisions/0008-vectors-and-hybrid-recall.md`
//! and `docs/decisions/0012-suggested-reviews.md`.

mod endpoint;
mod follow;
mod provider;
mod suggest;

pub use endpoint::{ProviderError, SettingsError};
pub use follow::{EmbeddingError, Embeddings, Progress, Totals};
pub use provider::{Provider, Settings};
pub use suggest::{
    Calls, Proposals, Suggester, Suggestion, SuggestionSettings, Suggestions, read_answer,
};
