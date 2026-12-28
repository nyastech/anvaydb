//! Small copies of the vectors of large scopes, in memory only. They tell which vectors can
//! be among the nearest, so that a search has to read only those.

mod change;
mod limits;
mod state;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use uuid::Uuid;

pub use self::change::Change;
pub use self::limits::{Copied, Copies};
use self::state::{ScopeKey, Slot, State};
use super::UnitVector;
use super::rounded::{Fit, Rounded};

/// Vectors that are kept together. A change copies them if a search is using them.
pub const TOGETHER: usize = 128;
/// Groups grow by so many vectors. Otherwise they could take twice the memory they need.
const GROWTH: usize = 16;
/// What an entry takes beside its numbers: its ID, twice, and what is known about it, with the
/// free places of a table.
const BESIDE: usize = 96;
/// What an event without a vector takes.
const SKIPPED: usize = 40;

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
        if self.numbers.capacity() < self.numbers.len() + vector.len() {
            let more = GROWTH.min(TOGETHER - self.entries.len());
            self.entries.reserve_exact(more);
            self.numbers.reserve_exact(more * vector.len());
        }
        let fit = Fit::copy(vector, center, &mut self.numbers);
        self.entries.push(Entry { event_id, sequence, fit });
    }
}

const fn size(vectors: usize, skipped: usize, dimension: usize) -> usize {
    vectors * (dimension + BESIDE) + skipped * SKIPPED
}

/// The copy of one scope.
#[derive(Default)]
pub struct Copy {
    dimension: usize,
    center: Arc<Vec<f32>>,
    groups: Vec<Arc<Group>>,
    places: HashMap<Uuid, usize>,
    skipped: HashSet<Uuid>,
    /// Searches that use its groups share this. It is the most that one of them can hold.
    in_use: Arc<AtomicUsize>,
}

impl Copy {
    /// Any center gives right results, and one near the vectors gives them faster.
    pub fn new(center: Vec<f32>) -> Self {
        Self { dimension: center.len(), center: Arc::new(center), ..Self::default() }
    }

    fn bytes(&self) -> usize {
        size(self.places.len(), self.skipped.len(), self.dimension)
    }

    pub fn len(&self) -> usize {
        self.places.len()
    }

    /// Notes that a search holds all that is in the copy now.
    fn lend(&self) -> Arc<AtomicUsize> {
        self.in_use.store(self.held().max(self.bytes()), Ordering::Relaxed);
        Arc::clone(&self.in_use)
    }

    /// What searches may hold. That can be more than is left of the copy.
    fn held(&self) -> usize {
        let is_lent = Arc::strong_count(&self.in_use) > 1;
        if is_lent { self.in_use.load(Ordering::Relaxed) } else { 0 }
    }

    /// Also those without a vector.
    pub fn events(&self) -> usize {
        self.places.len() + self.skipped.len()
    }

    /// Gives back what many removals have left free. A table that has just grown is up to twice
    /// as large as it has to be, which is counted.
    fn tidy(&mut self) {
        if self.places.capacity() > 2 * self.places.len() + TOGETHER {
            self.places.shrink_to_fit();
        }
        if self.skipped.capacity() > 2 * self.skipped.len() + TOGETHER {
            self.skipped.shrink_to_fit();
        }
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
        } else if last.numbers.capacity() > last.numbers.len() + 2 * GROWTH * self.dimension {
            last.entries.shrink_to_fit();
            last.numbers.shrink_to_fit();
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
        self.tidy();
    }
}

/// A copy as it was at one moment. Later changes do not touch it.
pub struct View {
    dimension: usize,
    pub center: Arc<Vec<f32>>,
    groups: Vec<Arc<Group>>,
    /// Without those that a write is changing now.
    pub skipped: bool,
    /// Events that a write is changing now. The copy has that already, but the store may not,
    /// so only the store can tell what they are like.
    pub changing: Vec<Uuid>,
    _in_use: Arc<AtomicUsize>,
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

/// The right to copy a scope. Without [`Self::finish`], there will be no copy.
pub struct Load<'a> {
    cache: &'a Cache,
    scope: ScopeKey,
    number: u64,
    /// Its memory is taken until this is gone, also if the slot is not there any more.
    _in_use: Arc<AtomicUsize>,
}

impl Load<'_> {
    /// Whether to go on with this copy. It can have grown since its vectors were counted, and
    /// then needs more room. Another may take the room if not, so whoever reads the vectors
    /// has to stop.
    pub fn has_room(&self, copy: &Copy) -> bool {
        let mut state = self.cache.state();
        if let Some(room) = self.room(&mut state) {
            *room = copy.bytes().max(*room);
        }
        self.cache.limit(&mut state);
        self.room(&mut state).is_some()
    }

    fn room<'a>(&self, state: &'a mut State) -> Option<&'a mut usize> {
        match state.slots.get_mut(&self.scope) {
            Some(Slot::Loading { number, copy, .. }) if *number == self.number => Some(copy),
            _ => None,
        }
    }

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

    /// The copy of the scope as it is now, if there is one, and what `snapshot` returns for the
    /// same moment. No write can begin or end between the two, though one may be under way.
    pub fn view<T>(&self, scope: &[u8], snapshot: impl FnOnce() -> T) -> Option<(View, T)> {
        self.limits?;
        let mut state = self.state();
        let mut changing = state.writing.get(scope).cloned().unwrap_or_default();
        // An event that gets another vector loses the old one first, so it is there twice.
        changing.sort_unstable();
        changing.dedup();
        let Slot::Ready(copy, used) = state.slots.get_mut(scope)? else { return None };
        *used = Instant::now();
        // The store tells about the others.
        let skipped = copy.skipped.iter().any(|event_id| !changing.contains(event_id));
        let (center, groups) = (Arc::clone(&copy.center), copy.groups.clone());
        let in_use = copy.lend();
        let view =
            View { dimension: copy.dimension, center, groups, skipped, changing, _in_use: in_use };
        let snapshot = snapshot();
        drop(state);
        Some((view, snapshot))
    }

    /// Whether the caller should copy a scope with this many vectors and skipped events now. If
    /// so, it has to read them after this call.
    pub fn start(
        &self, scope: &[u8], [count, skipped]: [usize; 2], dimension: usize,
    ) -> Option<Load<'_>> {
        let limits = self.limits?;
        let bytes = size(count, skipped, dimension);
        if count < limits.smallest || bytes > limits.bytes {
            return None;
        }
        let mut state = self.state();
        // Only one at a time, since each takes a while of two processors.
        let is_loading = state.slots.values().any(|slot| matches!(slot, Slot::Loading { .. }));
        // The next search tries again.
        let is_written = state.writing.keys().any(|start| scope.starts_with(start));
        if is_loading || is_written || state.slots.contains_key(scope) {
            return None;
        }
        // The next search tries again.
        let free = (limits.bytes - bytes).checked_sub(state.leaving())?;
        // What it drops may still be used by a search, and then does not make room yet.
        if !state.shrink_to(free, limits.keep)
            || state.bytes() + state.leaving() + bytes > limits.bytes
        {
            return None;
        }
        state.loads += 1;
        let number = state.loads;
        let in_use = Arc::default();
        let (changes, weak) = (Vec::new(), Arc::downgrade(&in_use));
        let slot = Slot::Loading { number, copy: bytes, queued: 0, changes, in_use: weak };
        state.slots.insert(scope.to_vec(), slot);
        drop(state);
        Some(Load { cache: self, scope: scope.to_vec(), number, _in_use: in_use })
    }

    /// Drops what is too small or does not fit any more.
    fn limit(&self, state: &mut State) {
        let Some(limits) = self.limits else { return };
        // What little is left of one is not worth its center and tables, which are not counted.
        let least = limits.smallest.div_ceil(2);
        state.drop_slots(|_, slot| matches!(slot, Slot::Ready(copy, _) if copy.len() < least));
        if !state.shrink_to(limits.bytes, Duration::ZERO) {
            // Too much has changed while a copy is being read. A later search tries again.
            state.drop_slots(|_, slot| matches!(slot, Slot::Loading { .. }));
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

    /// Makes the changes of a write, just before it is written. Until [`Self::written`], a
    /// search asks the store what it has of these events.
    pub fn apply(&self) {
        if !self.is_on() {
            return;
        }
        let mut state = self.state();
        let (pending, dropped) =
            (std::mem::take(&mut state.pending), std::mem::take(&mut state.dropped));
        for set in dropped {
            state.drop_slots(|scope, _| scope.starts_with(&set));
            state.writing.insert(set, Vec::new());
        }
        if pending.is_empty() {
            return;
        }
        for (scope, change) in pending {
            let event_id = change.event_id();
            match state.slots.get_mut(&scope) {
                Some(Slot::Loading { queued, changes, .. }) => {
                    *queued += change.bytes();
                    changes.push(change);
                }
                Some(Slot::Ready(copy, _)) => copy.change(change),
                None => {}
            }
            state.writing.entry(scope).or_default().push(event_id);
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
        state.drop_slots(|_, _| true);
        let leaving = std::mem::take(&mut state.leaving);
        *state = State { loads: state.loads, leaving, ..State::default() };
    }

    pub fn count(&self, is_answered: bool) {
        let counter = if is_answered { &self.searches } else { &self.declined };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn totals(&self) -> Copied {
        let mut state = self.state();
        let is_ready = |slot: &&Slot| matches!(slot, Slot::Ready(..));
        Copied {
            scopes: state.slots.values().filter(is_ready).count(),
            bytes: state.bytes() + state.leaving(),
            searches: self.searches.load(Ordering::Relaxed),
            declined: self.declined.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests;
