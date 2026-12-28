//! The embedding options of `anvaydb serve`.

use std::error::Error;
use std::time::Duration;

use anvay_embedding::{Provider, Settings};
use anvay_storage::{Copies, VectorSpace};
use clap::Args;

/// Read only from here, since other users of the machine can read a command line.
const KEY: &str = "ANVAY_EMBEDDING_KEY";
const TIMEOUT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);

/// A key from the environment, where an empty one means none.
pub fn key(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(key) if !key.is_empty() => Ok(Some(key)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(format!("{name} is not valid text")),
    }
}

#[derive(Args)]
pub struct EmbeddingOptions {
    /// Also search by meaning, with vectors from this address. It must accept
    /// the common `POST /embeddings` body. The text of all events and queries
    /// is sent there. The key comes only from `ANVAY_EMBEDDING_KEY`.
    // An address can contain a key, so the help text must not show it.
    #[arg(
        id = "embedding-url",
        long = "embedding-url",
        env = "ANVAY_EMBEDDING_URL",
        hide_env_values = true
    )]
    url: Option<String>,
    #[arg(id = "embedding-model", long = "embedding-model", env = "ANVAY_EMBEDDING_MODEL")]
    model: Option<String>,
    /// Change this if the model changes under the same name. All events are then
    /// embedded again.
    #[arg(
        id = "embedding-version",
        long = "embedding-version",
        env = "ANVAY_EMBEDDING_VERSION",
        default_value = "1"
    )]
    version: String,
    /// How many numbers a vector of the model has.
    #[arg(
        id = "embedding-dimension",
        long = "embedding-dimension",
        env = "ANVAY_EMBEDDING_DIMENSION"
    )]
    dimension: Option<usize>,
    /// Ignore events that are less similar to the query than this, from -1 to 1.
    #[arg(
        id = "embedding-minimum-similarity",
        long = "embedding-minimum-similarity",
        env = "ANVAY_EMBEDDING_MINIMUM_SIMILARITY",
        default_value_t = 0.0
    )]
    minimum_similarity: f32,
    /// The most memory for searching scopes with many vectors faster, in MiB. The results
    /// are the same without it. 0 turns it off.
    #[arg(
        id = "vector-memory-mib",
        long = "vector-memory-mib",
        env = "ANVAY_VECTOR_MEMORY_MIB",
        default_value_t = 256,
        value_parser = clap::value_parser!(u32).range(0..=1_048_576)
    )]
    memory_mib: u32,
}

/// Comparing with this many vectors takes one or two milliseconds without a copy.
const SMALLEST_COPY: usize = 1_000;
const KEEP_COPY: Duration = Duration::from_secs(60);

impl EmbeddingOptions {
    /// How the store should copy vectors into memory, if at all.
    pub fn copies(&self) -> Option<Copies> {
        let bytes = usize::try_from(self.memory_mib).ok()?.checked_mul(1024 * 1024)?;
        (bytes > 0).then_some(Copies { bytes, smallest: SMALLEST_COPY, keep: KEEP_COPY })
    }

    /// The provider, if one is configured. It is not contacted yet.
    pub fn provider(self) -> Result<Option<Provider>, Box<dyn Error>> {
        let (url, model, dimension) = match (self.url, self.model, self.dimension) {
            (None, None, None) => return Ok(None),
            (Some(url), Some(model), Some(dimension)) => (url, model, dimension),
            _ => return Err("embeddings need an address, a model and a dimension".into()),
        };
        let space = VectorSpace { model, version: self.version, dimension };
        let key = key(KEY)?;
        let minimum_similarity = self.minimum_similarity;
        let settings =
            Settings { url, key, space, minimum_similarity, timeout: TIMEOUT, retry: RETRY };
        let provider = Provider::new(settings).map_err(|error| format!("embeddings: {error}"))?;
        Ok(Some(provider))
    }
}
