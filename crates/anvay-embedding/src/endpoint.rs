//! An HTTP service that the operator chooses, reached without trusting it.

use std::net::IpAddr;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use thiserror::Error;

/// None of these messages contains the key or the address, which may hold one.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingsError {
    #[error("the address of the model provider is not a valid URL without a user name")]
    Address,
    #[error("the model provider must use https unless it is on this machine")]
    NotEncrypted,
    #[error("the model needs a name")]
    Model,
    #[error("the embedding dimension must be 1 to {}", crate::provider::MAX_DIMENSION)]
    Dimension,
    #[error("the minimum similarity must be at least -1 and less than 1")]
    Minimum,
    #[error("the key of the model provider contains characters that cannot be sent")]
    Key,
    #[error(
        "the client for the model provider could not be set up; does this machine have CA certificates?"
    )]
    Client,
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum ProviderError {
    /// It will not accept these texts, now or later.
    #[error("the model provider refused the texts")]
    Refused,
    #[error("the model provider answered with status {0}")]
    Status(u16),
    #[error("the model provider could not be reached in time")]
    Unreachable,
    #[error("the model provider sent an unusable answer: {0}")]
    Unusable(&'static str),
}

/// It has no `Debug`, so the key cannot be logged by accident.
pub struct Endpoint {
    client: Client,
    url: Url,
    authorization: Option<HeaderValue>,
}

fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>();
    host == "localhost" || address.is_ok_and(|address| address.is_loopback())
}

impl Endpoint {
    /// Checks the settings without contacting the service.
    ///
    /// # Errors
    /// Fails if they cannot work, or would send texts over an open network.
    pub fn new(url: &str, key: Option<String>) -> Result<Self, SettingsError> {
        let url = Url::parse(url).map_err(|_| SettingsError::Address)?;
        if !url.has_host() || !url.username().is_empty() || url.password().is_some() {
            return Err(SettingsError::Address);
        }
        match url.scheme() {
            "https" => {}
            "http" if is_local(&url) => {}
            "http" => return Err(SettingsError::NotEncrypted),
            _ => return Err(SettingsError::Address),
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
        Ok(Self { client, url, authorization: authorization.transpose()? })
    }

    /// The answer to a JSON body, if it has at most `most` bytes. The caller limits the time.
    ///
    /// # Errors
    /// Fails if there is no such answer.
    pub async fn ask<B: Serialize + Sync>(
        &self, body: &B, most: usize,
    ) -> Result<Vec<u8>, ProviderError> {
        let mut request = self.client.post(self.url.clone()).json(body);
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
        let mut answer = Vec::new();
        while let Some(part) = response.chunk().await.map_err(|_| ProviderError::Unreachable)? {
            if answer.len() + part.len() > most {
                return Err(ProviderError::Unusable("it is too long"));
            }
            answer.extend_from_slice(&part);
        }
        Ok(answer)
    }
}
