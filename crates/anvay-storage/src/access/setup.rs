//! Access that a service sets up which runs this store for others. It makes the token itself, and
//! repeats a call if the answer was lost. So the same call again must change nothing, and never
//! give back what was withdrawn meanwhile.

use std::collections::BTreeSet;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use uuid::Uuid;

use super::manage::is_live;
use super::{credential_key, grant_key, hash};
use crate::control::ControlHash;
use crate::keys::{ACCESS, Key, Kind};
use crate::records::{Credential, Origin};
use crate::{Store, StoreError};

impl Store {
    /// Makes the first tenant, lets one actor do these actions in these scopes, and gives it this
    /// token, all at once. `token` must be random and high-entropy.
    ///
    /// # Errors
    /// Fails if the change is not durable. Fails with [`StoreError::Denied`] if the store has a
    /// tenant already, unless this very call made it, it is the only one, and the token still works.
    pub fn bootstrap(
        &self, principal: &Principal, token: &str, places: &BTreeSet<(ScopePath, Action)>,
    ) -> Result<Uuid, StoreError> {
        let named = serde_json::to_string(places).map_err(|_| StoreError::Corrupt)?;
        let (key, setup) = (credential_key(&hash(token)), ControlHash::of(&named));
        let first = |tenant| Credential {
            origin: Some(Origin::Setup(setup)),
            ..Credential::new(tenant, principal.clone(), None)
        };
        let mut made = Uuid::now_v7();
        self.change_access_if_any(|changes| {
            let tenants = self.tenants()?;
            if tenants.is_empty() {
                changes.put(&Key::tenant(Kind::Tenant, made).into_bytes(), &true)?;
                for (scope, action) in places {
                    let grant = Grant {
                        principal: principal.clone(),
                        scope: scope.clone(),
                        action: *action,
                        expires_at: None,
                        revoked: false,
                    };
                    changes.put(&grant_key(made, principal, scope, *action), &grant)?;
                }
                return changes.put(&key, &first(made));
            }
            let [only] = tenants.as_slice() else { return Err(StoreError::Denied) };
            made = *only;
            // Whatever became of its grants since, they are left as they are.
            let there = self.get(ACCESS, &key)?;
            if there == Some(first(made)) { Ok(()) } else { Err(StoreError::Denied) }
        })?;
        Ok(made)
    }

    /// Lets `token` do what the credential named `old` can, which goes on working. The actor needs
    /// no grant, and gets none. Without `until`, the new one ends when the old one does.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the old credential is unknown or no longer works, if the
    /// new one would have ended already, or if its token is known already, unless this very call
    /// registered it and it still works.
    pub fn replace_credential(
        &self, tenant: Uuid, old: &str, token: &str, until: Option<Timestamp>, now: Timestamp,
    ) -> Result<Principal, StoreError> {
        let mut actor = None;
        self.change_access_if_any(|changes| {
            let origin = Some(Origin::Replaces(old.to_owned()));
            let (_, old) = self.named(tenant, old)?;
            let key = credential_key(&hash(token));
            let principal = actor.insert(old.principal).clone();
            let expires_at = until.or(old.expires_at);
            let new = Credential { origin, ..Credential::new(tenant, principal, expires_at) };
            match self.get::<Credential>(ACCESS, &key)? {
                // Also once the old one was withdrawn, since that is what follows.
                Some(there) if there == new && is_live(there.expires_at, there.revoked, now) => {
                    Ok(())
                }
                None if is_live(old.expires_at, old.revoked, now)
                    && is_live(expires_at, false, now) =>
                {
                    changes.put(&key, &new)
                }
                _ => Err(StoreError::Denied),
            }
        })?;
        actor.ok_or(StoreError::Denied)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::Options;

    #[test]
    fn a_token_that_would_have_ended_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let actor = Principal::parse("agent:a").unwrap();
        let scope = ScopePath::parse("org:demo/dept:sales/agent:a").unwrap();
        let places = BTreeSet::from([(scope, Action::Capture)]);
        let tenant = store.bootstrap(&actor, "first", &places).unwrap();
        let (old, now) = (Store::credential_id("first"), Timestamp::from_micros(1_000));
        let replace = |until| store.replace_credential(tenant, &old, "second", Some(until), now);
        assert!(matches!(replace(now), Err(StoreError::Denied)));
        // So the token can still be used.
        let later = Timestamp::from_micros(2_000);
        assert_eq!((replace(later).unwrap(), replace(later).unwrap()), (actor.clone(), actor));
    }
}
