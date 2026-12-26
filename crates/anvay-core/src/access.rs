use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{Principal, ScopePath, Timestamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Capture,
    Lookup,
    Recall,
    /// See and replay failed background work.
    Operate,
    /// Record unverified facts.
    Assert,
    /// Record verified facts and correct them.
    Decide,
    /// Erase events and what rests on them.
    Erase,
    /// Approve a lesson of another scope as a policy of this one.
    Promote,
}

/// Permission for one principal to do one thing in exactly one scope.
/// Tenancy is enforced by storage, which only loads grants for one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub principal: Principal,
    pub scope: ScopePath,
    pub action: Action,
    /// The grant is invalid from this instant onward.
    pub expires_at: Option<Timestamp>,
    pub revoked: bool,
}

/// Deliberately carries no reason, so callers cannot leak one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("access denied")]
pub struct Denied;

/// Allows the request only when a live grant names this exact scope.
///
/// # Errors
/// Returns [`Denied`] when no grant matches.
pub fn authorize<'a>(
    grants: impl IntoIterator<Item = &'a Grant>, principal: &Principal, scope: &ScopePath,
    action: Action, now: Timestamp,
) -> Result<(), Denied> {
    let allowed = grants.into_iter().any(|grant| {
        !grant.revoked
            && grant.expires_at.is_none_or(|expiry| now < expiry)
            && grant.action == action
            && grant.principal == *principal
            && grant.scope == *scope
    });
    if allowed { Ok(()) } else { Err(Denied) }
}
