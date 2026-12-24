use std::time::{SystemTime, UNIX_EPOCH};

use anvay_core::{Principal, Timestamp};
use anvay_storage::Identity;
use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;

use crate::AppState;
use crate::error::ApiError;

const ACTOR_HEADER: &str = "x-cortex-actor";

pub fn now() -> Timestamp {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp::from_micros(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
}

/// A header's only value, as UTF-8 because actor ids may use any script.
/// Repeated values could disagree, so they are refused.
fn single<'a>(parts: &'a Parts, name: &str) -> Result<Option<&'a str>, ApiError> {
    let mut values = parts.headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(ApiError::unauthenticated());
    }
    first
        .map(|value| std::str::from_utf8(value.as_bytes()))
        .transpose()
        .map_err(|_| ApiError::unauthenticated())
}

/// The verified caller. The actor header may repeat the credential's actor but
/// can never change it.
pub struct Caller(pub Identity);

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts, state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = single(parts, AUTHORIZATION.as_str())?
            .and_then(|value| value.split_once(' '))
            .map(|(scheme, token)| (scheme, token.trim_start_matches(' ')))
            // Scheme names ignore case; the token is compared exactly.
            .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.is_empty())
            .map(|(_, token)| token.to_owned())
            .ok_or_else(ApiError::unauthenticated)?;
        let claimed = single(parts, ACTOR_HEADER)?
            .map(|actor| Principal::parse(actor).map_err(|_| ApiError::unauthenticated()))
            .transpose()?;
        let identity = state
            .storage(move |store| match store.authenticate(&token, now()) {
                Err(anvay_storage::StoreError::Denied) => Ok(None),
                other => other.map(Some),
            })
            .await?
            .ok_or_else(ApiError::unauthenticated)?;
        if claimed.is_some_and(|actor| actor != *identity.principal()) {
            return Err(ApiError::forbidden());
        }
        Ok(Self(identity))
    }
}
