//! Small copies of the vectors of large scopes, in memory only. They tell which vectors can
//! be among the nearest, so that a search has to read only those.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::UnitVector;

/// Vectors that are kept together. A change copies them if a search is using them.
const TOGETHER: usize = 128;
/// Products that fit an `i32` when added up, and that the compiler can compute at once.
const LANES: usize = 128;
/// The largest number of a copy.
const LARGEST: f32 = 127.0;
/// The same for a query, which is only made once and can be more exact.
const LARGEST_OF_QUERY: f32 = 16_383.0;
/// What an entry takes beside its numbers: its ID, twice, and what is known about it.
const BESIDE: usize = 80;
/// A copy that was used this recently does not make room for another. Otherwise two scopes
/// that do not fit together would be copied again and again.
const IN_USE: Duration = Duration::from_secs(60);

/// How much memory to use for searching large scopes faster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copies {
    /// For all scopes together.
    pub bytes: usize,
    /// Scopes with fewer vectors get no copy. Comparing with all of them is fast enough.
    pub smallest: usize,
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

#[allow(clippy::cast_possible_truncation)]
fn length(numbers: impl Iterator<Item = f32>) -> f32 {
    let square: f64 = numbers.map(|number| f64::from(number).powi(2)).sum();
    // Rounded up, since it is used for a bound.
    (square.sqrt() * (1.0 + 1e-6)) as f32
}

/// A query in whole numbers.
pub struct Rounded {
    numbers: Vec<i16>,
    scale: f32,
    /// How far this is from the query.
    error: f32,
    /// How far floating-point sums can be off.
    margin: f32,
}

impl Rounded {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    pub fn new(UnitVector(query): &UnitVector) -> Self {
        let largest = query.iter().fold(0.0_f32, |most, number| most.max(number.abs()));
        let scale = largest / LARGEST_OF_QUERY;
        let numbers: Vec<_> = query.iter().map(|number| (number / scale).round() as i16).collect();
        let off = query.iter().zip(&numbers).map(|(exact, near)| exact - f32::from(*near) * scale);
        let error = length(off);
        // Each of the 16 sums of an exact comparison has one term of 16, and is then added.
        let margin = (query.len() / 16 + 32) as f32 * f32::EPSILON;
        Self { numbers, scale, error, margin }
    }

    fn product(&self, copy: &[i8]) -> i64 {
        let parts = self.numbers.chunks(LANES).zip(copy.chunks(LANES));
        let sum = |(left, right): (&[i16], &[i8])| -> i64 {
            let products = left.iter().zip(right).map(|(a, b)| i32::from(*a) * i32::from(*b));
            i64::from(products.sum::<i32>())
        };
        parts.map(sum).sum()
    }
}

/// What a copy knows about one vector.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub event_id: Uuid,
    pub sequence: u64,
    scale: f32,
    /// The length of the copy, and how far it is from the vector.
    length: f32,
    error: f32,
}

#[derive(Clone, Default)]
struct Group {
    entries: Vec<Entry>,
    numbers: Vec<i8>,
}

impl Group {
    #[allow(clippy::cast_possible_truncation)]
    fn push(&mut self, event_id: Uuid, sequence: u64, vector: &[f32]) {
        let largest = vector.iter().fold(0.0_f32, |most, number| most.max(number.abs()));
        let scale = (largest / LARGEST).max(f32::MIN_POSITIVE);
        let start = self.numbers.len();
        self.numbers.extend(vector.iter().map(|number| (number / scale).round() as i8));
        let copy = self.numbers.get(start..).unwrap_or_default();
        let near = || copy.iter().map(|number| f32::from(*number) * scale);
        let error = length(vector.iter().zip(near()).map(|(exact, near)| exact - near));
        let length = length(near());
        self.entries.push(Entry { event_id, sequence, scale, length, error });
    }
}

/// The copy of one scope.
#[derive(Default)]
pub struct Copy {
    dimension: usize,
    groups: Vec<Arc<Group>>,
    places: HashMap<Uuid, usize>,
    skipped: HashSet<Uuid>,
}

impl Copy {
    pub fn new(dimension: usize) -> Self {
        Self { dimension, ..Self::default() }
    }

    fn bytes(&self) -> usize {
        self.places.len() * (self.dimension + BESIDE)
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
            Arc::make_mut(group).push(event_id, sequence, vector);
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
    groups: Vec<Arc<Group>>,
    pub skipped: bool,
}

impl View {
    pub fn len(&self) -> usize {
        self.groups.iter().map(|group| group.entries.len()).sum()
    }

    /// Every vector whose similarity can be above `minimum`, with the most it can be.
    pub fn possible(&self, query: &Rounded, minimum: f32) -> Vec<(f32, Entry)> {
        let mut possible = Vec::new();
        for group in &self.groups {
            for (entry, copy) in group.entries.iter().zip(group.numbers.chunks(self.dimension)) {
                #[allow(clippy::cast_precision_loss)]
                let near = query.product(copy) as f32 * query.scale * entry.scale;
                // The query has length 1. See decision 0016 for why this is a bound.
                let of_query = query.error * entry.length;
                let most = near + entry.error + of_query + query.margin;
                if most > minimum {
                    possible.push((most, *entry));
                }
            }
        }
        possible
    }
}

/// What a write does to the vector of an event.
pub enum Change {
    Put(Uuid, u64, UnitVector),
    Skip(Uuid),
    Remove(Uuid),
}

enum Slot {
    /// Being read. Changes meanwhile are made afterwards.
    Loading(u64, Vec<Change>),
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
    loads: u64,
}

impl State {
    fn bytes(&self) -> usize {
        let size = |slot: &Slot| if let Slot::Ready(copy, _) = slot { copy.bytes() } else { 0 };
        self.slots.values().map(size).sum()
    }

    /// Drops the copies that were not used for the longest time, but none used in the last
    /// `idle`, until at most `bytes` are left. Returns whether that was possible.
    fn shrink_to(&mut self, bytes: usize, idle: Duration) -> bool {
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
        let view = View { dimension: copy.dimension, groups: copy.groups.clone(), skipped };
        drop(state);
        Some(view)
    }

    /// Whether the caller should copy a scope with this many vectors now. If so, it has to
    /// read them after this call, and to call [`Self::finish`] with the number returned.
    pub fn start(&self, scope: &[u8], count: usize, dimension: usize) -> Option<u64> {
        let limits = self.limits?;
        let bytes = count * (dimension + BESIDE);
        if count < limits.smallest || bytes > limits.bytes {
            return None;
        }
        let mut state = self.state();
        // Only one at a time, since each takes memory that is not counted yet.
        let is_loading = state.slots.values().any(|slot| matches!(slot, Slot::Loading(..)));
        if is_loading || state.slots.contains_key(scope) {
            return None;
        }
        if !state.shrink_to(limits.bytes - bytes, IN_USE) {
            return None;
        }
        state.loads += 1;
        let load = state.loads;
        state.slots.insert(scope.to_vec(), Slot::Loading(load, Vec::new()));
        drop(state);
        Some(load)
    }

    /// Ends what [`Self::start`] began, without a copy if it could not be read.
    pub fn finish(&self, scope: &[u8], load: u64, copy: Option<Copy>) {
        let mut state = self.state();
        // It is gone if the set was dropped or a write has failed meanwhile.
        let is_this = |slot: &Slot| matches!(slot, Slot::Loading(of, _) if *of == load);
        if !state.slots.get(scope).is_some_and(is_this) {
            return;
        }
        let Some(Slot::Loading(_, changes)) = state.slots.remove(scope) else { return };
        let Some(mut copy) = copy else { return };
        // Some of these may have been read already. Then they change nothing.
        for change in changes {
            copy.change(change);
        }
        state.slots.insert(scope.to_vec(), Slot::Ready(copy, Instant::now()));
        self.limit(&mut state);
        drop(state);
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
        }
        if pending.is_empty() {
            return;
        }
        for (scope, change) in pending {
            match state.slots.get_mut(&scope) {
                Some(Slot::Loading(_, changes)) => changes.push(change),
                Some(Slot::Ready(copy, _)) => copy.change(change),
                None => {}
            }
        }
        self.limit(&mut state);
    }

    /// Forgets every copy, since nobody knows what a failed write has changed.
    pub fn clear(&self) {
        *self.state() = State::default();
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
