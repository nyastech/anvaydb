//! Small copies of the vectors of large scopes, in memory only. They tell which vectors can
//! be among the nearest, so that a search has to read only those.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::UnitVector;
use super::rounded::{Fit, Rounded};

/// Vectors that are kept together. A change copies them if a search is using them.
const TOGETHER: usize = 128;
/// What an entry takes beside its numbers: its ID, twice, and what is known about it.
const BESIDE: usize = 80;
/// What an event without a vector takes.
const SKIPPED: usize = 32;

/// How much memory to use for searching large scopes faster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copies {
    /// For all scopes together.
    pub bytes: usize,
    /// Scopes with fewer vectors get no copy. Comparing with all of them is fast enough.
    pub smallest: usize,
    /// A copy that was used this recently does not make room for a new one. Otherwise two
    /// scopes that do not fit together would be copied again and again.
    pub keep: Duration,
}

/// What the copies hold now, and how often they were used since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Copied {
    pub scopes: usize,
    pub bytes: usize,
    /// Searches that read only some of the vectors.
    pub searches: u64,
    /// Searches that had a copy but still compared with all vectors.
    pub declined: u64,
}

/// What a copy knows about one vector.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub event_id: Uuid,
    pub sequence: u64,
    fit: Fit,
}

#[derive(Clone, Default)]
struct Group {
    entries: Vec<Entry>,
    numbers: Vec<i8>,
}

impl Group {
    fn push(&mut self, event_id: Uuid, sequence: u64, vector: &[f32], center: &[f32]) {
        let fit = Fit::copy(vector, center, &mut self.numbers);
        self.entries.push(Entry { event_id, sequence, fit });
    }
}

/// The copy of one scope.
#[derive(Default)]
pub struct Copy {
    dimension: usize,
    center: Arc<Vec<f32>>,
    groups: Vec<Arc<Group>>,
    places: HashMap<Uuid, usize>,
    skipped: HashSet<Uuid>,
}

impl Copy {
    /// Any center gives right results, and one near the vectors gives them faster.
    pub fn new(center: Vec<f32>) -> Self {
        Self { dimension: center.len(), center: Arc::new(center), ..Self::default() }
    }

    fn bytes(&self) -> usize {
        self.places.len() * (self.dimension + BESIDE) + self.skipped.len() * SKIPPED
    }

    fn remove(&mut self, event_id: Uuid) {
        self.skipped.remove(&event_id);
        let Some(place) = self.places.remove(&event_id) else { return };
        // The last one takes its place.
        let Some(last) = self.groups.last_mut().map(Arc::make_mut) else { return };
        let Some(entry) = last.entries.pop() else { return };
        let numbers = last.numbers.split_off(last.entries.len() * self.dimension);
        if last.entries.is_empty() {
            self.groups.pop();
        }
        if entry.event_id == event_id {
            return;
        }
        let Some(group) = self.groups.get_mut(place / TOGETHER).map(Arc::make_mut) else { return };
        let slot = place % TOGETHER;
        if let Some(old) = group.entries.get_mut(slot) {
            *old = entry;
        }
        let start = slot * self.dimension;
        if let Some(old) = group.numbers.get_mut(start..start + self.dimension) {
            old.copy_from_slice(&numbers);
        }
        self.places.insert(entry.event_id, place);
    }

    /// Adds a vector, or replaces the one that the event had.
    pub fn put(&mut self, event_id: Uuid, sequence: u64, vector: &[f32]) {
        self.remove(event_id);
        if self.groups.last().is_none_or(|group| group.entries.len() == TOGETHER) {
            self.groups.push(Arc::default());
        }
        if let Some(group) = self.groups.last_mut() {
            Arc::make_mut(group).push(event_id, sequence, vector, &self.center);
            self.places.insert(event_id, self.places.len());
        }
    }

    pub fn skip(&mut self, event_id: Uuid) {
        self.remove(event_id);
        self.skipped.insert(event_id);
    }

    fn change(&mut self, change: Change) {
        match change {
            Change::Put(event_id, sequence, UnitVector(vector)) => {
                self.put(event_id, sequence, &vector);
            }
            Change::Skip(event_id) => self.skip(event_id),
            Change::Remove(event_id) => self.remove(event_id),
        }
    }
}

/// A copy as it was at one moment. Later changes do not touch it.
pub struct View {
    dimension: usize,
    pub center: Arc<Vec<f32>>,
    groups: Vec<Arc<Group>>,
    pub skipped: bool,
}

impl View {
    pub fn len(&self) -> usize {
        self.groups.iter().map(|group| group.entries.len()).sum()
    }

    /// Where the vectors are whose similarity can be above `minimum`, with the most it can be.
    pub fn possible(&self, query: &Rounded, minimum: f32) -> Vec<(f32, usize)> {
        let mut possible = Vec::with_capacity(self.len());
        for (place, group) in self.groups.iter().enumerate() {
            for (slot, (entry, copy)) in
                group.entries.iter().zip(group.numbers.chunks(self.dimension)).enumerate()
            {
                let most = query.most(copy, &entry.fit);
                if most > minimum {
                    possible.push((most, place * TOGETHER + slot));
                }
            }
        }
        possible
    }

    pub fn entry(&self, place: usize) -> Option<&Entry> {
        self.groups.get(place / TOGETHER)?.entries.get(place % TOGETHER)
    }
}

/// What a write does to the vector of an event.
pub enum Change {
    Put(Uuid, u64, UnitVector),
    Skip(Uuid),
    Remove(Uuid),
}

enum Slot {
    /// Being read, with the memory that it will take. Changes meanwhile are made afterwards.
    Loading {
        number: u64,
        bytes: usize,
        changes: Vec<Change>,
    },
    Ready(Copy, Instant),
}

/// The part of a key that is the same for all vectors of a scope.
type ScopeKey = Vec<u8>;

#[derive(Default)]
struct State {
    slots: HashMap<ScopeKey, Slot>,
    /// Changes of the write that is being prepared.
    pending: Vec<(ScopeKey, Change)>,
    /// Sets that it drops, as the start of their keys.
    dropped: Vec<Vec<u8>>,
    /// Scopes and sets that the present write changes, until it has ended. What is read
    /// meanwhile may lack the change, and nothing would add it later.
    writing: Vec<Vec<u8>>,
    /// The number of the last copy that was begun.
    loads: u64,
}

impl State {
    fn bytes(&self) -> usize {
        let size = |slot: &Slot| match slot {
            Slot::Ready(copy, _) => copy.bytes(),
            Slot::Loading { bytes, .. } => *bytes,
        };
        self.slots.values().map(size).sum()
    }

    /// Drops the copies that were not used for the longest time, but none used in the last
    /// `idle`, until at most `bytes` are left. If that is not possible, it drops none and
    /// returns false.
    fn shrink_to(&mut self, bytes: usize, idle: Duration) -> bool {
        let kept = self.slots.values().map(|slot| match slot {
            Slot::Ready(copy, used) if used.elapsed() < idle => copy.bytes(),
            Slot::Ready(..) => 0,
            Slot::Loading { bytes, .. } => *bytes,
        });
        if kept.sum::<usize>() > bytes {
            return false;
        }
        while self.bytes() > bytes {
            let ready = self.slots.iter().filter_map(|(key, slot)| match slot {
                Slot::Ready(_, used) if used.elapsed() >= idle => Some((*used, key)),
                _ => None,
            });
            let Some(key) = ready.min().map(|(_, key)| key.clone()) else { return false };
            self.slots.remove(&key);
        }
        true
    }
}

/// The right to copy a scope. Without [`Self::finish`], there will be no copy.
pub struct Load<'a> {
    cache: &'a Cache,
    scope: ScopeKey,
    number: u64,
}

impl Load<'_> {
    pub fn finish(self, mut copy: Copy) {
        let mut state = self.cache.state();
        // It is gone if the set was dropped or a write has failed meanwhile.
        let Some(changes) = self.take(&mut state) else { return };
        // Some of these may have been read already. Then they change nothing.
        for change in changes {
            copy.change(change);
        }
        state.slots.insert(self.scope.clone(), Slot::Ready(copy, Instant::now()));
        self.cache.limit(&mut state);
        drop(state);
    }

    /// Ends the load, and returns the changes that were made meanwhile.
    fn take(&self, state: &mut State) -> Option<Vec<Change>> {
        let slot = state.slots.get_mut(&self.scope)?;
        let Slot::Loading { number, changes, .. } = slot else { return None };
        if *number != self.number {
            return None;
        }
        let changes = std::mem::take(changes);
        state.slots.remove(&self.scope);
        Some(changes)
    }
}

impl Drop for Load<'_> {
    fn drop(&mut self) {
        self.take(&mut self.cache.state());
    }
}

/// The copies of all scopes that have one.
pub struct Cache {
    limits: Option<Copies>,
    state: Mutex<State>,
    searches: AtomicU64,
    declined: AtomicU64,
}

impl Cache {
    pub fn new(limits: Option<Copies>) -> Self {
        let (searches, declined) = (AtomicU64::default(), AtomicU64::default());
        Self { limits, state: Mutex::default(), searches, declined }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether anything has to be told what is written.
    pub const fn is_on(&self) -> bool {
        self.limits.is_some()
    }

    /// The copy of the scope as it is now, if there is one.
    pub fn view(&self, scope: &[u8]) -> Option<View> {
        self.limits?;
        let mut state = self.state();
        let Slot::Ready(copy, used) = state.slots.get_mut(scope)? else { return None };
        *used = Instant::now();
        let skipped = !copy.skipped.is_empty();
        let (center, groups) = (Arc::clone(&copy.center), copy.groups.clone());
        let view = View { dimension: copy.dimension, center, groups, skipped };
        drop(state);
        Some(view)
    }

    /// Whether the caller should copy a scope with this many vectors now. If so, it has to
    /// read them after this call.
    pub fn start(&self, scope: &[u8], count: usize, dimension: usize) -> Option<Load<'_>> {
        let limits = self.limits?;
        let bytes = count * (dimension + BESIDE);
        if count < limits.smallest || bytes > limits.bytes {
            return None;
        }
        let mut state = self.state();
        // Only one at a time, since each takes a while of two processors.
        let is_loading = state.slots.values().any(|slot| matches!(slot, Slot::Loading { .. }));
        // The next search tries again.
        let is_written = state.writing.iter().any(|start| scope.starts_with(start));
        if is_loading || is_written || state.slots.contains_key(scope) {
            return None;
        }
        if !state.shrink_to(limits.bytes - bytes, limits.keep) {
            return None;
        }
        state.loads += 1;
        let number = state.loads;
        let slot = Slot::Loading { number, bytes, changes: Vec::new() };
        state.slots.insert(scope.to_vec(), slot);
        drop(state);
        Some(Load { cache: self, scope: scope.to_vec(), number })
    }

    fn limit(&self, state: &mut State) {
        if let Some(limits) = self.limits {
            state.shrink_to(limits.bytes, Duration::ZERO);
        }
    }

    /// Forgets what a write that was never committed would have changed.
    pub fn begin(&self) {
        if self.is_on() {
            let mut state = self.state();
            state.pending.clear();
            state.dropped.clear();
        }
    }

    /// Notes a change of the write that is being prepared.
    pub fn note(&self, scope: ScopeKey, change: impl FnOnce() -> Change) {
        if self.is_on() {
            self.state().pending.push((scope, change()));
        }
    }

    pub fn note_dropped(&self, set: Vec<u8>) {
        if self.is_on() {
            self.state().dropped.push(set);
        }
    }

    /// Makes the changes of a write, just before it is written. A search that sees them too
    /// early finds that the store has something else, and compares with all vectors.
    pub fn apply(&self) {
        if !self.is_on() {
            return;
        }
        let mut state = self.state();
        let (pending, dropped) =
            (std::mem::take(&mut state.pending), std::mem::take(&mut state.dropped));
        for set in dropped {
            state.slots.retain(|scope, _| !scope.starts_with(&set));
            state.writing.push(set);
        }
        if pending.is_empty() {
            return;
        }
        for (scope, change) in pending {
            match state.slots.get_mut(&scope) {
                Some(Slot::Loading { changes, .. }) => changes.push(change),
                Some(Slot::Ready(copy, _)) => copy.change(change),
                None => {}
            }
            if !state.writing.contains(&scope) {
                state.writing.push(scope);
            }
        }
        self.limit(&mut state);
        drop(state);
    }

    /// The write that [`Self::apply`] was called for has ended, and can be read.
    pub fn written(&self) {
        if self.is_on() {
            self.state().writing.clear();
        }
    }

    /// Forgets every copy, since nobody knows what a failed write has changed.
    pub fn clear(&self) {
        let mut state = self.state();
        // Counted on, or a copy that was begun before could pass as a later one.
        *state = State { loads: state.loads, ..State::default() };
    }

    pub fn count(&self, is_answered: bool) {
        let counter = if is_answered { &self.searches } else { &self.declined };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn totals(&self) -> Copied {
        let state = self.state();
        let is_ready = |slot: &&Slot| matches!(slot, Slot::Ready(..));
        Copied {
            scopes: state.slots.values().filter(is_ready).count(),
            bytes: state.bytes(),
            searches: self.searches.load(Ordering::Relaxed),
            declined: self.declined.load(Ordering::Relaxed),
        }
    }
}
