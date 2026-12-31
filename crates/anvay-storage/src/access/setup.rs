//! Access that a service sets up which runs this store for others. It makes the token itself, and
//! repeats a call if the answer was lost. So the same call again must change nothing, and never
//! give back what was withdrawn meanwhile.

use std::collections::BTreeSet;

use anvay_core::{Grant, Principal, Timestamp};
use uuid::Uuid;

use super::manage::is_live;
use super::{credential_key, grant_key, hash};
use crate::keys::{ACCESS, Key, Kind};
use crate::records::Credential;
use crate::{Store, StoreError};

impl Store {
    /// Makes the first tenant, with these grants for one actor and this token, all at once.
    /// `token` must be random and high-entropy.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the store has a tenant already, unless it is the only
    /// one, the token still works, and the actor was given exactly these grants, also if some were
    /// withdrawn since. Fails too if the change is not durable.
    pub fn bootstrap(
        &self, principal: &Principal, token: &str, grants: &[Grant],
    ) -> Result<Uuid, StoreError> {
        let mut made = Uuid::now_v7();
        self.change_access_if_any(|changes| {
            let tenants = self.tenants()?;
            if tenants.is_empty() {
                changes.put(&Key::tenant(Kind::Tenant, made).into_bytes(), &true)?;
                for grant in grants {
                    let key = grant_key(made, &grant.principal, &grant.scope, grant.action);
                    changes.put(&key, grant)?;
                }
                let principal = principal.clone();
                let first =
                    Credential { tenant: made, principal, expires_at: None, revoked: false };
                return changes.put(&credential_key(&hash(token)), &first);
            }
            let [only] = tenants.as_slice() else { return Err(StoreError::Denied) };
            made = *only;
            let there: Option<Credential> = self.get(ACCESS, &credential_key(&hash(token)))?;
            let is_same = there.is_some_and(|there| {
                there.tenant == made && there.principal == *principal && !there.revoked
            });
            // Whatever became of a grant since, it is left as it is. One more or less than named
            // here is another call: to say that it was done would hide that the actor may do more.
            let named = grants
                .iter()
                .map(|grant| grant_key(made, &grant.principal, &grant.scope, grant.action));
            let there = self.grants_of(made, principal)?;
            let has_same = named.collect::<BTreeSet<_>>()
                == there.into_iter().map(|(key, _)| key.into_vec()).collect();
            if is_same && has_same { Ok(()) } else { Err(StoreError::Denied) }
        })?;
        Ok(made)
    }

    /// Lets `token` do what the credential named `old` can, which goes on working. The actor needs
    /// no grant, and gets none. Without `until`, the new one ends when the old one does.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the old credential is unknown or no longer works, or if
    /// the new token is known already, unless this very call registered it and it still works.
    pub fn replace_credential(
        &self, tenant: Uuid, old: &str, token: &str, until: Option<Timestamp>, now: Timestamp,
    ) -> Result<Principal, StoreError> {
        let mut actor = None;
        self.change_access_if_any(|changes| {
            let (old_key, old) = self.named(tenant, old)?;
            let key = credential_key(&hash(token));
            let principal = actor.insert(old.principal).clone();
            let new = Credential {
                tenant,
                principal,
                expires_at: until.or(old.expires_at),
                revoked: false,
            };
            match self.get::<Credential>(ACCESS, &key)? {
                // Also once the old one was withdrawn, since that is what follows.
                Some(there)
                    if there == new
                        && *key != *old_key
                        && is_live(there.expires_at, there.revoked, now) =>
                {
                    Ok(())
                }
                None if is_live(old.expires_at, old.revoked, now) => changes.put(&key, &new),
                _ => Err(StoreError::Denied),
            }
        })?;
        actor.ok_or(StoreError::Denied)
    }
}
