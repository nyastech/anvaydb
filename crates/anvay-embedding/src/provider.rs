use std::net::IpAddr;
use std::time::Duration;

use anvay_storage::{UnitVector, VectorSpace};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_DIMENSION: usize = 8_192;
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

/// None of these messages contains the key or the address, which may hold one.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingsError {
    #[error("the address of the embedding provider is not a valid URL without a user name")]
    Address,
    #[error("the embedding provider must use https unless it is on this machine")]
    NotEncrypted,
    #[error("the embedding model needs a name")]
    Model,
    #[error("the embedding dimension must be 1 to {MAX_DIMENSION}")]
    Dimension,
    #[error("the minimum similarity must be at least -1 and less than 1")]
    Minimum,
    #[error("the embedding key contains characters that cannot be sent")]
    Key,
    #[error(
        "the client for the embedding provider could not be set up; does this machine have CA certificates?"
    )]
    Client,
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum ProviderError {
    /// It will not accept these texts, now or later.
    #[error("the embedding provider refused the texts")]
    Refused,
    #[error("the embedding provider answered with status {0}")]
    Status(u16),
    #[error("the embedding provider could not be reached in time")]
    Unreachable,
    #[error("the embedding provider sent an unusable answer: {0}")]
    Unusable(&'static str),
}

/// An HTTP endpoint that turns texts into vectors.
pub struct Provider {
    client: Client,
    url: Url,
    authorization: Option<HeaderValue>,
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

fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>();
    host == "localhost" || address.is_ok_and(|address| address.is_loopback())
}

impl Provider {
    /// Checks the settings without contacting the provider.
    ///
    /// # Errors
    /// Fails if they cannot work, or would send texts over an open network.
    pub fn new(settings: Settings) -> Result<Self, SettingsError> {
        let Settings { url, key, space, minimum_similarity, timeout, retry } = settings;
        let url = Url::parse(&url).map_err(|_| SettingsError::Address)?;
        if !url.has_host() || !url.username().is_empty() || url.password().is_some() {
            return Err(SettingsError::Address);
        }
        match url.scheme() {
            "https" => {}
            "http" if is_local(&url) => {}
            "http" => return Err(SettingsError::NotEncrypted),
            _ => return Err(SettingsError::Address),
        }
        if space.model.trim().is_empty() {
            return Err(SettingsError::Model);
        }
        if !(1..=MAX_DIMENSION).contains(&space.dimension) {
            return Err(SettingsError::Dimension);
        }
        if !(-1.0..1.0).contains(&minimum_similarity) {
            return Err(SettingsError::Minimum);
        }
        let authorization = key.map(|key| {
            let mut value =
                HeaderValue::try_from(format!("Bearer {key}")).map_err(|_| SettingsError::Key)?;
            value.set_sensitive(true);
            Ok(value)
        });
        // Another address could receive the texts and the key by a redirect.
        let mut client = Client::builder().redirect(Policy::none()).no_proxy();
        if url.scheme() == "http" {
            // Machines without any certificates can still use a local provider.
            client = client.tls_certs_only([]);
        }
        let client = client.build().map_err(|_| SettingsError::Client)?;
        Ok(Self {
            client,
            url,
            authorization: authorization.transpose()?,
            space,
            minimum_similarity,
            timeout,
            retry,
        })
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
        let mut request = self.client.post(self.url.clone()).json(&body);
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization);
        }
        let mut response = request.send().await.map_err(|_| ProviderError::Unreachable)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNPROCESSABLE_ENTITY => return Err(ProviderError::Refused),
            status => return Err(ProviderError::Status(status.as_u16())),
        }
        let most = texts.len() * self.space.dimension * NUMBER_BYTES + SPARE_BYTES;
        let mut answer = Vec::new();
        while let Some(part) = response.chunk().await.map_err(|_| ProviderError::Unreachable)? {
            if answer.len() + part.len() > most {
                return Err(ProviderError::Unusable("it is too long"));
            }
            answer.extend_from_slice(&part);
        }
        Ok(answer)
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
