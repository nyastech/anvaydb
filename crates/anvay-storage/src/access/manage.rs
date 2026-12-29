//! What an operator needs to see and change access. Each change is made as a whole or not at all.

use std::collections::BTreeMap;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use uuid::Uuid;

use super::{credential_key, grant_key, hash};
use crate::keys::{ACCESS, Key, Kind};
use crate::records::Credential;
use crate::store::Row;
use crate::{Store, StoreError};

/// The first bytes of a token's hash name its credential. A token is random, so they tell nothing
/// about it, and two do not get the same name by chance.
const NAME_BYTES: usize = 8;

/// A credential without anything that could be used to sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialInfo {
    pub id: String,
    pub principal: Principal,
    pub expires_at: Option<Timestamp>,
    pub revoked: bool,
}

/// How much an actor had that still worked. What had ended is withdrawn too, but not counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub credentials: usize,
    pub grants: usize,
}

/// Whether something works now, by its end and whether it was withdrawn.
fn is_live(expires_at: Option<Timestamp>, revoked: bool, now: Timestamp) -> bool {
    !revoked && expires_at.is_none_or(|expiry| now < expiry)
}

/// The name of the credential with this key.
fn name(key: &[u8]) -> String {
    let hash = key.strip_prefix(Key::global(Kind::Credential).into_bytes().as_slice());
    let mut first = [0; NAME_BYTES];
    first.iter_mut().zip(hash.unwrap_or_default()).for_each(|(to, from)| *to = *from);
    format!("{:016x}", u64::from_be_bytes(first))
}

impl Store {
    /// The name that a credential with this token has in [`CredentialInfo`].
    #[must_use]
    pub fn credential_id(token: &str) -> String {
        name(&credential_key(&hash(token)))
    }

    fn credential_rows(&self, tenant: Uuid) -> Result<Vec<Row<Credential>>, StoreError> {
        let mut rows = self.scan(ACCESS, &Key::global(Kind::Credential).into_bytes())?;
        rows.retain(|(_, record): &Row<Credential>| record.tenant == tenant);
        Ok(rows)
    }

    /// Every credential of a tenant, also those that were withdrawn.
    ///
    /// # Errors
    /// Fails if they cannot be read.
    pub fn credentials(&self, tenant: Uuid) -> Result<Vec<CredentialInfo>, StoreError> {
        let info = |(key, record): Row<Credential>| CredentialInfo {
            id: name(&key),
            principal: record.principal,
            expires_at: record.expires_at,
            revoked: record.revoked,
        };
        Ok(self.credential_rows(tenant)?.into_iter().map(info).collect())
    }

    /// Every grant of a tenant, also those that were withdrawn.
    ///
    /// # Errors
    /// Fails if they cannot be read.
    pub fn grants(&self, tenant: Uuid) -> Result<Vec<Grant>, StoreError> {
        let rows: Vec<Row<Grant>> =
            self.scan(ACCESS, &Key::tenant(Kind::Grant, tenant).into_bytes())?;
        Ok(rows.into_iter().map(|(_, grant)| grant).collect())
    }

    fn grants_of(
        &self, tenant: Uuid, principal: &Principal,
    ) -> Result<Vec<Row<Grant>>, StoreError> {
        let prefix = Key::tenant(Kind::Grant, tenant).text(principal.as_str()).into_bytes();
        self.scan(ACCESS, &prefix)
    }

    /// Like [`Self::add_credential`], but only for an actor with a grant that works at `now`. Both
    /// happen at one moment, so that no removal of the actor can come between them.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if there is no such grant.
    pub fn issue_credential(
        &self, tenant: Uuid, principal: &Principal, token: &str, expires_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        self.change_access_if_any(|changes| {
            let grants = self.grants_of(tenant, principal)?;
            if !grants.iter().any(|(_, grant)| is_live(grant.expires_at, grant.revoked, now)) {
                return Err(StoreError::Denied);
            }
            self.put_credential(changes, tenant, principal, token, expires_at)
        })
    }

    /// Creates or replaces all of these grants.
    ///
    /// # Errors
    /// Fails for an unknown tenant or if the change is not durable.
    pub fn put_grants(&self, tenant: Uuid, grants: &[Grant]) -> Result<(), StoreError> {
        // The last of several grants for one key wins, as with `put_grant`.
        let grants: BTreeMap<_, _> = grants
            .iter()
            .map(|grant| (grant_key(tenant, &grant.principal, &grant.scope, grant.action), grant))
            .collect();
        self.change_access_if_any(|changes| {
            self.require_tenant(tenant)?;
            for (key, grant) in grants {
                if self.get::<Grant>(ACCESS, &key)?.as_ref() != Some(grant) {
                    changes.put(&key, grant)?;
                }
            }
            Ok(())
        })
    }

    /// Withdraws the grants of an actor for these actions in each of these scopes. Those that are
    /// withdrawn already stay so, so that this can be repeated.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if one of them was never made, and then changes none.
    pub fn withdraw_grants(
        &self, tenant: Uuid, principal: &Principal, scopes: &[ScopePath], actions: &[Action],
    ) -> Result<(), StoreError> {
        let mut keys: Vec<_> = scopes
            .iter()
            .flat_map(|scope| actions.iter().map(move |action| (scope, *action)))
            .map(|(scope, action)| grant_key(tenant, principal, scope, action))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        self.change_access_if_any(|changes| {
            for key in keys {
                let mut grant: Grant = self.get(ACCESS, &key)?.ok_or(StoreError::Denied)?;
                if !grant.revoked {
                    grant.revoked = true;
                    changes.put(&key, &grant)?;
                }
            }
            Ok(())
        })
    }

    /// Withdraws the credential with this name. One that is withdrawn already stays so.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the tenant has none with this name, or several.
    pub fn withdraw_credential(&self, tenant: Uuid, id: &str) -> Result<(), StoreError> {
        self.change_access_if_any(|changes| {
            let mut rows = self.credential_rows(tenant)?;
            rows.retain(|(key, _)| name(key) == id);
            let [(key, record)] = rows.as_mut_slice() else { return Err(StoreError::Denied) };
            if !record.revoked {
                record.revoked = true;
                changes.put(key, record)?;
            }
            Ok(())
        })
    }

    /// Withdraws every credential and grant of an actor.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the actor never had one.
    pub fn remove_principal(
        &self, tenant: Uuid, principal: &Principal, now: Timestamp,
    ) -> Result<Removed, StoreError> {
        let mut removed = Removed { credentials: 0, grants: 0 };
        self.change_access_if_any(|changes| {
            let mut credentials = self.credential_rows(tenant)?;
            credentials.retain(|(_, record)| record.principal == *principal);
            let grants = self.grants_of(tenant, principal)?;
            if credentials.is_empty() && grants.is_empty() {
                return Err(StoreError::Denied);
            }
            for (key, mut record) in credentials.into_iter().filter(|(_, record)| !record.revoked) {
                removed.credentials += usize::from(is_live(record.expires_at, false, now));
                record.revoked = true;
                changes.put(&key, &record)?;
            }
            for (key, mut grant) in grants.into_iter().filter(|(_, grant)| !grant.revoked) {
                removed.grants += usize::from(is_live(grant.expires_at, false, now));
                grant.revoked = true;
                changes.put(&key, &grant)?;
            }
            Ok(())
        })?;
        Ok(removed)
    }
}
