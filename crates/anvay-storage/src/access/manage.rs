//! What an operator needs to see and change access. Each change is made as a whole or not at all.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use uuid::Uuid;

use super::{credential_key, grant_key, hash};
use crate::keys::{ACCESS, Key, Kind};
use crate::records::Credential;
use crate::rows::Row;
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

/// What a tenant has given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub tenant: Uuid,
    pub credentials: Vec<CredentialInfo>,
    pub grants: Vec<Grant>,
}

/// How much an actor had that still worked. What had ended is withdrawn too, but not counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub credentials: usize,
    pub grants: usize,
}

/// Whether something works now, by its end and whether it was withdrawn.
pub(super) fn is_live(expires_at: Option<Timestamp>, revoked: bool, now: Timestamp) -> bool {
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

    /// All access that a store has given at one moment, or that one tenant has, also what was
    /// withdrawn. Empty if there is no such tenant.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn access(&self, wanted: Option<Uuid>) -> Result<Vec<Access>, StoreError> {
        let view = self.snapshot();
        let mut tenants = self.tenants_at(&view)?;
        tenants.retain(|tenant| wanted.is_none_or(|wanted| *tenant == wanted));
        // Keys of credentials do not have the tenant, so one pass is for all of them.
        let mut credentials: BTreeMap<Uuid, Vec<CredentialInfo>> = BTreeMap::new();
        let prefix = Key::global(Kind::Credential).into_bytes();
        let rows: Vec<Row<Credential>> = self.scan_at(&view, ACCESS, &prefix)?;
        for (key, record) in rows {
            credentials.entry(record.tenant).or_default().push(CredentialInfo {
                id: name(&key),
                principal: record.principal,
                expires_at: record.expires_at,
                revoked: record.revoked,
            });
        }
        let access = |tenant| {
            let prefix = Key::tenant(Kind::Grant, tenant).into_bytes();
            let grants: Vec<Row<Grant>> = self.scan_at(&view, ACCESS, &prefix)?;
            Ok(Access {
                tenant,
                credentials: credentials.remove(&tenant).unwrap_or_default(),
                grants: grants.into_iter().map(|(_, grant)| grant).collect(),
            })
        };
        tenants.into_iter().map(access).collect()
    }

    pub(super) fn grants_of(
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

    /// Withdraws the grants of an actor for each of these actions in its scope. Those that are
    /// withdrawn already stay so, so that this can be repeated.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if one of them was never made, and then changes none.
    pub fn withdraw_grants(
        &self, tenant: Uuid, principal: &Principal, places: &BTreeSet<(ScopePath, Action)>,
    ) -> Result<(), StoreError> {
        self.change_access_if_any(|changes| {
            for (scope, action) in places {
                let key = grant_key(tenant, principal, scope, *action);
                let mut grant: Grant = self.get(ACCESS, &key)?.ok_or(StoreError::Denied)?;
                if !grant.revoked {
                    grant.revoked = true;
                    changes.put(&key, &grant)?;
                }
            }
            Ok(())
        })
    }

    /// The credential with this name. Fails with [`StoreError::Denied`] if the tenant has none, or
    /// several.
    pub(super) fn named(&self, tenant: Uuid, id: &str) -> Result<Row<Credential>, StoreError> {
        // The name is how the key begins, so the others need not be read.
        let first = u64::from_str_radix(id, 16).map_err(|_| StoreError::Denied)?;
        let prefix = Key::global(Kind::Credential).fixed(&first.to_be_bytes()).into_bytes();
        let mut rows: Vec<Row<Credential>> = self.scan(ACCESS, &prefix)?;
        rows.retain(|(key, record)| record.tenant == tenant && name(key) == id);
        let only = rows.pop().ok_or(StoreError::Denied)?;
        if rows.is_empty() { Ok(only) } else { Err(StoreError::Denied) }
    }

    /// Withdraws the credential with this name. One that is withdrawn already stays so.
    ///
    /// # Errors
    /// Fails with [`StoreError::Denied`] if the tenant has none with this name, or several.
    pub fn withdraw_credential(&self, tenant: Uuid, id: &str) -> Result<(), StoreError> {
        self.change_access_if_any(|changes| {
            let (key, mut record) = self.named(tenant, id)?;
            if !record.revoked {
                record.revoked = true;
                changes.put(&key, &record)?;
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
            // Reads all of them, since no key has the actor. This is rare, unlike a rotation.
            let prefix = Key::global(Kind::Credential).into_bytes();
            let mut credentials: Vec<Row<Credential>> = self.scan(ACCESS, &prefix)?;
            credentials
                .retain(|(_, record)| record.tenant == tenant && record.principal == *principal);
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
