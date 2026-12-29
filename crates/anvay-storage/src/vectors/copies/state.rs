//! Which copies there are, and the memory they take.

use std::collections::HashMap;
use std::sync::Weak;
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::{Change, Copy};

/// Who uses a copy, and how much of it each can hold. They share it, so the most counts.
#[derive(Default)]
pub struct Lent(pub Vec<(Weak<()>, usize)>);

impl Lent {
    pub fn bytes(&self) -> usize {
        let used = self.0.iter().filter(|(user, _)| user.strong_count() > 0);
        used.map(|(_, bytes)| *bytes).max().unwrap_or(0)
    }
}

pub enum Slot {
    /// Being read, with the memory that it will take and that the changes meanwhile do. These
    /// are made afterwards.
    Loading {
        number: u64,
        copy: usize,
        queued: usize,
        changes: Vec<Change>,
        in_use: Weak<()>,
    },
    Ready(Copy, Instant),
}

/// The part of a key that is the same for all vectors of a scope.
pub type ScopeKey = Vec<u8>;

#[derive(Default)]
pub struct State {
    pub slots: HashMap<ScopeKey, Slot>,
    /// Changes of the write that is being prepared.
    pub pending: Vec<(ScopeKey, Change)>,
    /// Sets that it drops, as the start of their keys.
    pub dropped: Vec<Vec<u8>>,
    /// Scopes that the present write changes, with the events, and sets that it drops, until it
    /// has ended. A copy that is begun meanwhile may lack the change, and nothing would add it
    /// later.
    pub writing: HashMap<Vec<u8>, Vec<Uuid>>,
    /// The memory of copies that are gone, as long as a search or a load still uses it.
    pub leaving: Vec<Lent>,
    /// The number of the last copy that was begun.
    pub loads: u64,
}

impl State {
    pub fn bytes(&self) -> usize {
        let size = |slot: &Slot| match slot {
            Slot::Ready(copy, _) => copy.bytes(),
            Slot::Loading { copy, queued, .. } => copy + queued,
        };
        self.slots.values().map(size).sum()
    }

    pub fn leaving(&mut self) -> usize {
        self.leaving.retain(|lent| lent.bytes() > 0);
        // Also what was removed from copies that are still there.
        let removed = self.slots.values().map(|slot| match slot {
            Slot::Ready(copy, _) => copy.lent.bytes().saturating_sub(copy.bytes()),
            Slot::Loading { .. } => 0,
        });
        removed.chain(self.leaving.iter().map(Lent::bytes)).sum()
    }

    /// Drops all of these.
    pub fn drop_slots(&mut self, is_dropped: impl Fn(&ScopeKey, &Slot) -> bool) {
        for (_, slot) in self.slots.extract_if(|key, slot| is_dropped(key, slot)) {
            self.leaving.push(match slot {
                Slot::Ready(copy, _) => copy.lent,
                // The changes are gone with it.
                Slot::Loading { copy, in_use, .. } => Lent(vec![(in_use, copy)]),
            });
        }
    }

    /// Whether another copy fits beside all that is held, after dropping others as
    /// [`Self::shrink_to`] does. A search may still use what that drops, which then makes no room.
    pub fn make_room(&mut self, bytes: usize, limit: usize, idle: Duration) -> bool {
        let Some(free) = limit.checked_sub(bytes + self.leaving()) else { return false };
        self.shrink_to(free, idle) && self.bytes() + self.leaving() + bytes <= limit
    }

    /// Drops the copies that were not used for the longest time, but none used in the last
    /// `idle`, until at most `bytes` are left. If that is not possible, it drops none and
    /// returns false.
    pub fn shrink_to(&mut self, bytes: usize, idle: Duration) -> bool {
        let kept = self.slots.values().map(|slot| match slot {
            Slot::Ready(copy, used) if used.elapsed() < idle => copy.bytes(),
            Slot::Ready(..) => 0,
            Slot::Loading { copy, queued, .. } => copy + queued,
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
            self.drop_slots(|other, _| *other == key);
        }
        true
    }
}
