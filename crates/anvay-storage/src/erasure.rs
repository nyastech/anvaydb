//! Erasing events, and the ledger of what was erased. See
//! `docs/decisions/0010-erasing-events.md`.

mod files;
mod purge;

use std::collections::BTreeSet;

use anvay_core::{Action, InvalidInput, Principal, ScopePath, Timestamp};
pub use files::Replaced;
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capture::location_key;
use crate::changes::sequence_key;
use crate::keys::{CONTROL_SEQUENCE, ERASURES, EVENTS, Key, Kind};
use crate::records::{Change, decode};
use crate::{Identity, Store, StoreError};

/// Events that one request may erase. All are hidden in one write.
pub const MAX_ERASED: usize = 10_000;

/// How far an erasure is. In every state its events are hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErasureState {
    /// What rests on the changes up to `purged_to` is purged.
    Hidden { purged_to: u64 },
    /// Only the files still have to be rewritten. A search index without these
    /// contents covers `last_change`.
    Purged { last_change: u64 },
    /// No file has the contents.
    Complete { at: Timestamp },
}

/// One request to erase events. It holds none of their contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Erasure {
    pub scope: ScopePath,
    pub actor: Principal,
    /// Its number among all changes of access and erasures.
    pub control_sequence: u64,
    pub requested_at: Timestamp,
    pub state: ErasureState,
    /// The changes that removed its events, one for each.
    first_change: u64,
    last_change: u64,
    /// The lowest and highest sequence of its events.
    events_from: u64,
    events_to: u64,
    /// Whether a claim rested on them.
    had_facts: bool,
    /// Whether one of them had a vote, belonged to an episode or was behind a policy. Older
    /// versions did not store it.
    #[serde(default)]
    had_votes: bool,
    /// Whether one of them had a vote.
    #[serde(default)]
    had_reviews: bool,
}

impl Erasure {
    /// Its first change, if it has purged votes. These may have replaced earlier ones.
    pub(crate) fn purged_votes(&self) -> Option<u64> {
        self.had_reviews.then_some(self.first_change)
    }

    /// The number of events.
    #[must_use]
    pub const fn events(&self) -> u64 {
        self.last_change + 1 - self.first_change
    }
}

/// The ledger's entry for an event.
#[derive(Clone, Serialize, Deserialize)]
struct ErasedEvent {
    erasure: Uuid,
    scope: ScopePath,
    sequence: u64,
}

/// What a request to erase events did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erased {
    /// Every erasure that covers one of the events, also from earlier requests.
    pub erasures: BTreeSet<Uuid>,
    /// Events that this request erased.
    pub erased: usize,
    /// Those that do not exist or are not of this scope.
    pub not_found: Vec<Uuid>,
}

/// An erasure that is not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    pub tenant: Uuid,
    pub id: Uuid,
    pub erasure: Erasure,
}

fn erasure_key(tenant: Uuid, id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Erasure, tenant).fixed(id.as_bytes()).into_bytes()
}

fn erased_key(tenant: Uuid, event_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::ErasedEvent, tenant).fixed(event_id.as_bytes()).into_bytes()
}

fn unfinished_key(tenant: Uuid, id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Unfinished, tenant).fixed(id.as_bytes()).into_bytes()
}

fn erasing_key(tenant: Uuid, scope: &ScopePath) -> Vec<u8> {
    Key::tenant(Kind::Erasing, tenant).text(scope.as_str()).into_bytes()
}

impl Store {
    /// Hides events of one scope for good, in one synced batch. Everything else is done
    /// by [`Self::purge_step`]. Repeating a request changes nothing.
    ///
    /// # Errors
    /// Fails without erasing anything if the caller may not erase in this scope, or
    /// there are no events or too many. After a storage failure the outcome is
    /// unknown; send the request again once the store reopens.
    pub fn erase_events(
        &self, identity: &Identity, scope: &ScopePath, event_ids: &[Uuid],
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Erased, StoreError> {
        let event_ids: BTreeSet<Uuid> = event_ids.iter().copied().collect();
        if event_ids.is_empty() || event_ids.len() > MAX_ERASED {
            return Err(InvalidInput::new("event_ids", "must be 1 to 10000 events").into());
        }
        let _guard = self.begin()?;
        let now = clock();
        now.to_rfc3339().map_err(|_| StoreError::Inconsistent("the clock is out of range"))?;
        self.check_access(identity, scope, Action::Erase, || now)?;
        let tenant = identity.tenant();
        let mut done = Erased { erasures: BTreeSet::new(), erased: 0, not_found: Vec::new() };
        let mut found = Vec::new();
        for event_id in event_ids {
            match self.location(tenant, event_id)? {
                Some(location) if location.scope == *scope => {
                    found.push((event_id, location.sequence));
                }
                Some(_) => done.not_found.push(event_id),
                None => match self.erased_event(tenant, event_id)? {
                    Some(earlier) if earlier.scope == *scope => {
                        done.erasures.insert(earlier.erasure);
                    }
                    _ => done.not_found.push(event_id),
                },
            }
        }
        if found.is_empty() {
            self.confirm_durable()?;
            return Ok(done);
        }
        done.erased = found.len();
        let ids = found.iter().map(|(event_id, _)| *event_id).collect();
        // Policies of other scopes for which no review is left then.
        let mut all = vec![(scope.clone(), found)];
        all.extend(self.unsupported(tenant, &ids)?);
        // The caller may not know the other scopes, so they are not named.
        done.erasures.extend(self.hide(tenant, identity.principal(), &all, now)?.first());
        Ok(done)
    }

    /// Hides events of several scopes in one write, with an erasure for each scope. The
    /// caller must hold the coordinator lock.
    fn hide(
        &self, tenant: Uuid, actor: &Principal, all: &[(ScopePath, Vec<(Uuid, u64)>)],
        now: Timestamp,
    ) -> Result<Vec<Uuid>, StoreError> {
        let mut batch = WriteBatch::default();
        let events: usize = all.iter().map(|(_, found)| found.len()).sum();
        let last = self.advance(&mut batch, &sequence_key(tenant), events as u64)?;
        let last_control = self.advance(&mut batch, CONTROL_SEQUENCE, all.len() as u64)?;
        let mut first_change = last + 1 - events as u64;
        let mut ids = Vec::with_capacity(all.len());
        for ((scope, found), control_sequence) in
            all.iter().zip(last_control + 1 - all.len() as u64..)
        {
            let sequences = || found.iter().map(|(_, sequence)| *sequence);
            let last_change = first_change + found.len() as u64 - 1;
            let erasure = Erasure {
                scope: scope.clone(),
                actor: actor.clone(),
                control_sequence,
                requested_at: now,
                state: ErasureState::Hidden { purged_to: first_change - 1 },
                first_change,
                last_change,
                events_from: sequences().min().unwrap_or(0),
                events_to: sequences().max().unwrap_or(0),
                had_facts: false,
                had_votes: false,
                had_reviews: false,
            };
            ids.push(self.hide_scope(&mut batch, tenant, &erasure, found)?);
            first_change = last_change + 1;
        }
        self.commit(batch)?;
        Ok(ids)
    }

    fn hide_scope(
        &self, batch: &mut WriteBatch, tenant: Uuid, erasure: &Erasure, found: &[(Uuid, u64)],
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::now_v7();
        let scope = &erasure.scope;
        for ((event_id, sequence), change) in found.iter().zip(erasure.first_change..) {
            self.delete(batch, EVENTS, &location_key(tenant, *event_id))?;
            let entry = ErasedEvent { erasure: id, scope: scope.clone(), sequence: *sequence };
            self.put(batch, ERASURES, &erased_key(tenant, *event_id), &entry)?;
            self.log_change(batch, tenant, change, Change::Remove { event_id: *event_id })?;
        }
        // Until the search has followed, erased events can take the places of others there.
        self.mark_scope(batch, tenant, scope, erasure.last_change)?;
        self.put(batch, ERASURES, &erasure_key(tenant, id), erasure)?;
        self.put(batch, ERASURES, &unfinished_key(tenant, id), &true)?;
        let erasing = self.erasing(tenant, scope)?;
        self.put(batch, ERASURES, &erasing_key(tenant, scope), &(erasing + 1))?;
        Ok(id)
    }

    /// An erasure, for callers who may erase in its scope. Returns `None` for any other.
    ///
    /// # Errors
    /// Fails only when a record cannot be read.
    pub fn erasure(
        &self, identity: &Identity, id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<Erasure>, StoreError> {
        let found: Option<Erasure> = self.get(ERASURES, &erasure_key(identity.tenant(), id))?;
        let Some(erasure) = found else { return Ok(None) };
        match self.check_access(identity, &erasure.scope, Action::Erase, clock) {
            Ok(()) => Ok(Some(erasure)),
            Err(StoreError::Denied) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Every erasure that is not complete, over all tenants, without damaged ones.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn unfinished_erasures(&self) -> Result<Vec<Unfinished>, StoreError> {
        Ok(self.scan_unfinished()?.0)
    }

    /// The erasures that cannot complete, because their own record cannot be read. What
    /// they hide stays hidden.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn damaged_erasures(&self) -> Result<Vec<Uuid>, StoreError> {
        Ok(self.scan_unfinished()?.1)
    }

    fn scan_unfinished(&self) -> Result<(Vec<Unfinished>, Vec<Uuid>), StoreError> {
        let prefix = Key::global(Kind::Unfinished).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let (mut unfinished, mut damaged) = (Vec::new(), Vec::new());
        for entry in self.db.iterator_cf(self.family(ERASURES)?, mode) {
            let (key, _) = entry?;
            let Some(ids) = key.strip_prefix(prefix.as_slice()) else { break };
            let (tenant, id) = ids.split_first_chunk().ok_or(StoreError::Corrupt)?;
            let tenant = Uuid::from_bytes(*tenant);
            let id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            match self.get(ERASURES, &erasure_key(tenant, id)) {
                Ok(Some(erasure)) => unfinished.push(Unfinished { tenant, id, erasure }),
                Err(error) if !error.is_damage() => return Err(error),
                _ => damaged.push(id),
            }
        }
        Ok((unfinished, damaged))
    }

    fn erased_event(
        &self, tenant: Uuid, event_id: Uuid,
    ) -> Result<Option<ErasedEvent>, StoreError> {
        self.get(ERASURES, &erased_key(tenant, event_id))
    }

    pub(crate) fn is_erased(&self, tenant: Uuid, event_id: Uuid) -> Result<bool, StoreError> {
        Ok(self.db.get_pinned_cf(self.family(ERASURES)?, erased_key(tenant, event_id))?.is_some())
    }

    pub(crate) fn is_erased_at(
        &self, view: &Snapshot<'_>, tenant: Uuid, event_id: Uuid,
    ) -> Result<bool, StoreError> {
        let key = erased_key(tenant, event_id);
        Ok(view.get_pinned_cf(self.family(ERASURES)?, key)?.is_some())
    }

    /// The first change of the erasure that covers an event, if there is one. If that is
    /// damaged, it is as if the erasure came last, so that no replaced decision returns.
    pub(crate) fn erased_by(
        &self, view: &Snapshot<'_>, tenant: Uuid, event_id: Uuid,
    ) -> Result<Option<u64>, StoreError> {
        let first = || -> Result<Option<u64>, StoreError> {
            let entry: Option<ErasedEvent> =
                self.get_at(view, ERASURES, &erased_key(tenant, event_id))?;
            let Some(entry) = entry else { return Ok(None) };
            let erasure: Option<Erasure> =
                self.get_at(view, ERASURES, &erasure_key(tenant, entry.erasure))?;
            Ok(Some(erasure.ok_or(StoreError::Corrupt)?.first_change))
        };
        match first() {
            Err(error) if error.is_damage() => Ok(Some(u64::MAX)),
            first => first,
        }
    }

    /// How many erasures of the scope are not purged.
    pub(crate) fn erasing(&self, tenant: Uuid, scope: &ScopePath) -> Result<u64, StoreError> {
        Ok(self.get(ERASURES, &erasing_key(tenant, scope))?.unwrap_or(0))
    }

    /// Whether facts of the scope may still name an erased event. If the record is
    /// damaged, they may.
    pub(crate) fn is_erasing_at(
        &self, view: &Snapshot<'_>, tenant: Uuid, scope: &ScopePath,
    ) -> Result<bool, StoreError> {
        let count = view.get_pinned_cf(self.family(ERASURES)?, erasing_key(tenant, scope))?;
        Ok(count.is_some_and(|count| decode::<u64>(&count).map_or(true, |count| count > 0)))
    }
}
