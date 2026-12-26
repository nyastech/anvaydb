use std::time::Duration;

use anvay_storage::{UnitVector, VectorSpace};
use serde::{Deserialize, Serialize};

use crate::endpoint::{Endpoint, ProviderError, SettingsError};

pub const MAX_DIMENSION: usize = 8_192;
/// More than one number of a vector takes as JSON.
const NUMBER_BYTES: usize = 32;
const SPARE_BYTES: usize = 64 * 1024;

/// What the operator configures. It has no `Debug`, so the key cannot be logged
/// by accident.
pub struct Settings {
    /// The full address, such as `https://example.com/v1/embeddings`.
    pub url: String,
    pub key: Option<String>,
    pub space: VectorSpace,
    /// Only events more similar than this to a query are found by it.
    pub minimum_similarity: f32,
    /// For one batch of events. Queries have their own limit.
    pub timeout: Duration,
    /// How long a text that fails alone waits for its second try.
    pub retry: Duration,
}

/// An HTTP endpoint that turns texts into vectors.
pub struct Provider {
    endpoint: Endpoint,
    space: VectorSpace,
    minimum_similarity: f32,
    timeout: Duration,
    retry: Duration,
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    input: &'a [&'a str],
    encoding_format: &'static str,
}

#[derive(Deserialize)]
struct Answer {
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    index: usize,
    embedding: Vec<f32>,
}

impl Provider {
    /// Checks the settings without contacting the provider.
    ///
    /// # Errors
    /// Fails if they cannot work, or would send texts over an open network.
    pub fn new(settings: Settings) -> Result<Self, SettingsError> {
        let Settings { url, key, space, minimum_similarity, timeout, retry } = settings;
        if space.model.trim().is_empty() {
            return Err(SettingsError::Model);
        }
        if !(1..=MAX_DIMENSION).contains(&space.dimension) {
            return Err(SettingsError::Dimension);
        }
        if !(-1.0..1.0).contains(&minimum_similarity) {
            return Err(SettingsError::Minimum);
        }
        let endpoint = Endpoint::new(&url, key)?;
        Ok(Self { endpoint, space, minimum_similarity, timeout, retry })
    }

    #[must_use]
    pub const fn space(&self) -> &VectorSpace {
        &self.space
    }

    #[must_use]
    pub const fn minimum_similarity(&self) -> f32 {
        self.minimum_similarity
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    #[must_use]
    pub const fn retry(&self) -> Duration {
        self.retry
    }

    /// One vector per text, in order. All of it takes at most `limit`.
    ///
    /// # Errors
    /// Fails unless every text got a usable vector.
    pub async fn embed(
        &self, texts: &[&str], limit: Duration,
    ) -> Result<Vec<UnitVector>, ProviderError> {
        let answer = tokio::time::timeout(limit, self.ask(texts));
        let answer = answer.await.map_err(|_| ProviderError::Unreachable)??;
        self.vectors(&answer, texts.len())
    }

    async fn ask(&self, texts: &[&str]) -> Result<Vec<u8>, ProviderError> {
        let body = Body { model: &self.space.model, input: texts, encoding_format: "float" };
        let most = texts.len() * self.space.dimension * NUMBER_BYTES + SPARE_BYTES;
        self.endpoint.ask(&body, most).await
    }

    fn vectors(&self, answer: &[u8], count: usize) -> Result<Vec<UnitVector>, ProviderError> {
        let mut answer: Answer = serde_json::from_slice(answer)
            .map_err(|_| ProviderError::Unusable("it does not have the expected form"))?;
        answer.data.sort_unstable_by_key(|item| item.index);
        if !answer.data.iter().map(|item| item.index).eq(0..count) {
            return Err(ProviderError::Unusable("it does not have one vector for each text"));
        }
        let vector = |item: Item| {
            if item.embedding.len() != self.space.dimension {
                return Err(ProviderError::Unusable("a vector has another dimension"));
            }
            UnitVector::new(item.embedding).ok_or(ProviderError::Unusable("a vector is not usable"))
        };
        answer.data.into_iter().map(vector).collect()
    }
}
