mod manage;
mod setup;

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp, authorize};
use rocksdb::Snapshot;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use self::manage::{Access, CredentialInfo, Removed};
use crate::control::AccessChanges;
use crate::keys::{ACCESS, Key, Kind};
use crate::records::Credential;
use crate::rows::Row;
use crate::{Store, StoreError};

type TokenHash = [u8; 32];

/// A caller whose credential was verified. Only [`Store::authenticate`] makes one.
#[derive(Debug, Clone)]
pub struct Identity {
    tenant: Uuid,
    principal: Principal,
    credential: TokenHash,
}

impl Identity {
    #[must_use]
    pub const fn tenant(&self) -> Uuid {
        self.tenant
    }

    #[must_use]
    pub const fn principal(&self) -> &Principal {
        &self.principal
    }
}

fn hash(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

fn credential_key(token: &TokenHash) -> Vec<u8> {
    Key::global(Kind::Credential).fixed(token).into_bytes()
}

pub fn grant_key(
    tenant: Uuid, principal: &Principal, scope: &ScopePath, action: Action,
) -> Vec<u8> {
    let action = match action {
        Action::Capture => 1,
        Action::Lookup => 2,
        Action::Recall => 3,
        Action::Operate => 4,
        Action::Assert => 5,
        Action::Decide => 6,
        Action::Erase => 7,
        Action::Promote => 8,
    };
    Key::tenant(Kind::Grant, tenant)
        .text(principal.as_str())
        .text(scope.as_str())
        .fixed(&[action])
        .into_bytes()
}

impl Store {
    /// # Errors
    /// Fails if the change cannot be made durable.
    pub fn create_tenant(&self) -> Result<Uuid, StoreError> {
        let tenant = Uuid::now_v7();
        self.change_access(|changes| {
            let key = Key::tenant(Kind::Tenant, tenant).into_bytes();
            changes.put(&key, &true)
        })?;
        Ok(tenant)
    }

    /// Stores a hash of `token`, which must be random and high-entropy.
    ///
    /// # Errors
    /// Fails for an unknown tenant or a token that is already registered.
    pub fn add_credential(
        &self, tenant: Uuid, principal: &Principal, token: &str, expires_at: Option<Timestamp>,
    ) -> Result<(), StoreError> {
        self.change_access(|changes| {
            self.put_credential(changes, tenant, principal, token, expires_at)
        })
    }

    /// The caller must hold the coordinator lock.
    fn put_credential(
        &self, changes: &mut AccessChanges, tenant: Uuid, principal: &Principal, token: &str,
        expires_at: Option<Timestamp>,
    ) -> Result<(), StoreError> {
        let key = credential_key(&hash(token));
        self.require_tenant(tenant)?;
        if self.get::<Credential>(ACCESS, &key)?.is_some() {
            return Err(StoreError::Inconsistent("credential already exists"));
        }
        let principal = principal.clone();
        changes.put(&key, &Credential { tenant, principal, expires_at, revoked: false })
    }

    /// # Errors
    /// Fails if the credential is unknown or the change is not durable.
    pub fn revoke_credential(&self, token: &str) -> Result<(), StoreError> {
        let key = credential_key(&hash(token));
        self.change_access(|changes| {
            let mut record: Credential = self.get(ACCESS, &key)?.ok_or(StoreError::Denied)?;
            record.revoked = true;
            changes.put(&key, &record)
        })
    }

    /// Creates or replaces a grant. Set `revoked` to withdraw it.
    ///
    /// # Errors
    /// Fails for an unknown tenant or if the change is not durable.
    pub fn put_grant(&self, tenant: Uuid, grant: &Grant) -> Result<(), StoreError> {
        let key = grant_key(tenant, &grant.principal, &grant.scope, grant.action);
        self.change_access(|changes| {
            self.require_tenant(tenant)?;
            changes.put(&key, grant)
        })
    }

    /// Makes `token` the only live credential of a single-user tenant and
    /// applies its grants. Writes nothing if that is already the case.
    ///
    /// # Errors
    /// Fails if `token` belongs to someone else or the change is not durable.
    pub fn provision(
        &self, tenant: Uuid, principal: &Principal, token: &str, grants: &[Grant],
    ) -> Result<(), StoreError> {
        let key = credential_key(&hash(token));
        // Held from the first read, so concurrent calls cannot both succeed.
        let _guard = self.begin()?;
        let existing: Option<Credential> = self.get(ACCESS, &key)?;
        if existing.as_ref().is_some_and(|c| {
            c.tenant != tenant || c.principal != *principal || c.expires_at.is_some()
        }) {
            return Err(StoreError::Denied);
        }
        let mut changes = AccessChanges::default();
        self.revoke_others(&mut changes, tenant, Some(&key))?;
        // The last of several grants for one key wins, as with `put_grant`.
        let grants: BTreeMap<_, _> = grants
            .iter()
            .map(|grant| (grant_key(tenant, &grant.principal, &grant.scope, grant.action), grant))
            .collect();
        for (key, grant) in grants {
            if self.get::<Grant>(ACCESS, &key)?.as_ref() != Some(grant) {
                changes.put(&key, grant)?;
            }
        }
        if existing.is_none_or(|credential| credential.revoked) {
            let principal = principal.clone();
            let record = Credential { tenant, principal, expires_at: None, revoked: false };
            changes.put(&key, &record)?;
            let tenant = Key::tenant(Kind::Tenant, tenant).into_bytes();
            if self.get::<bool>(ACCESS, &tenant)?.is_none() {
                changes.put(&tenant, &true)?;
            }
        }
        if changes.is_empty() { self.confirm_durable() } else { self.commit_access(changes, now()) }
    }

    /// Revokes every credential of a tenant. Writes nothing if none are live.
    ///
    /// # Errors
    /// Fails if the change is not durable.
    pub fn revoke_credentials(&self, tenant: Uuid) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut changes = AccessChanges::default();
        self.revoke_others(&mut changes, tenant, None)?;
        if changes.is_empty() { self.confirm_durable() } else { self.commit_access(changes, now()) }
    }

    /// The caller must hold the coordinator lock.
    fn revoke_others(
        &self, changes: &mut AccessChanges, tenant: Uuid, keep: Option<&[u8]>,
    ) -> Result<(), StoreError> {
        let credentials: Vec<Row<Credential>> =
            self.scan(ACCESS, &Key::global(Kind::Credential).into_bytes())?;
        for (key, mut record) in credentials {
            if keep != Some(&*key) && record.tenant == tenant && !record.revoked {
                record.revoked = true;
                changes.put(&key, &record)?;
            }
        }
        Ok(())
    }

    /// # Errors
    /// Returns [`StoreError::Denied`] for an unknown, expired or revoked token.
    pub fn authenticate(&self, token: &str, now: Timestamp) -> Result<Identity, StoreError> {
        self.live_credential(&self.snapshot(), hash(token), now)
    }

    fn live_credential(
        &self, view: &Snapshot<'_>, token: TokenHash, now: Timestamp,
    ) -> Result<Identity, StoreError> {
        let record: Credential =
            self.get_at(view, ACCESS, &credential_key(&token))?.ok_or(StoreError::Denied)?;
        if record.revoked || record.expires_at.is_some_and(|expiry| now >= expiry) {
            return Err(StoreError::Denied);
        }
        Ok(Identity { tenant: record.tenant, principal: record.principal, credential: token })
    }

    /// Rechecks the credential and the grant against current records.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless both are live.
    pub fn check_access(
        &self, identity: &Identity, scope: &ScopePath, action: Action,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<(), StoreError> {
        self.check_access_at(&self.snapshot(), identity, scope, action, clock)
    }

    /// Like [`Self::check_access`], in a view that the caller also reads from.
    pub(crate) fn check_access_at(
        &self, view: &Snapshot<'_>, identity: &Identity, scope: &ScopePath, action: Action,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<(), StoreError> {
        // One view, so the credential and grant were live at the same moment.
        // The time is read after it: an earlier time could match a grant added
        // since with a credential that expired before that grant existed.
        let now = clock();
        let live = self.live_credential(view, identity.credential, now)?;
        // Callers read records using `identity`, so it must be what is checked.
        if live.tenant != identity.tenant || live.principal != identity.principal {
            return Err(StoreError::Denied);
        }
        let key = grant_key(live.tenant, &live.principal, scope, action);
        let grant: Option<Grant> = self.get_at(view, ACCESS, &key)?;
        authorize(&grant, &live.principal, scope, action, now).map_err(|_| StoreError::Denied)
    }

    fn require_tenant(&self, tenant: Uuid) -> Result<(), StoreError> {
        let key = Key::tenant(Kind::Tenant, tenant).into_bytes();
        self.get::<bool>(ACCESS, &key)?.map(|_| ()).ok_or(StoreError::Denied)
    }

    /// Commits changes of access together with their entries in the ledger.
    fn change_access(
        &self, change: impl FnOnce(&mut AccessChanges) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut changes = AccessChanges::default();
        change(&mut changes)?;
        self.commit_access(changes, now())
    }

    /// Like [`Self::change_access`], but writes nothing if there is nothing to change.
    fn change_access_if_any(
        &self, change: impl FnOnce(&mut AccessChanges) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut changes = AccessChanges::default();
        change(&mut changes)?;
        if changes.is_empty() { self.confirm_durable() } else { self.commit_access(changes, now()) }
    }
}

/// For the ledger, where it only tells for how long a change has been pending.
fn now() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp::from_micros(i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
}
