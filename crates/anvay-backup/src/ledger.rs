//! How the ledger and its marks are stored outside the store.

use anvay_storage::{ControlEntry, ControlHead};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::place::Place;
use crate::{BackupError, Places};

const VERSION: u32 = 1;

/// How far the ledger goes. The one with the highest number counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    version: u32,
    pub store_id: Uuid,
    pub number: u64,
    /// The copy of the store that made it.
    pub writer: Uuid,
    pub head: ControlHead,
}

fn mark_key(store_id: Uuid, number: u64) -> String {
    format!("{store_id}/{number:020}.json")
}

impl Mark {
    pub const fn first(store_id: Uuid, writer: Uuid, head: ControlHead) -> Self {
        Self { version: VERSION, store_id, number: 1, writer, head }
    }

    pub fn next(&self, writer: Uuid, head: ControlHead) -> Self {
        Self { number: self.number + 1, writer, head, ..self.clone() }
    }

    /// The newest mark, if there is any.
    pub async fn newest(place: &Place, store_id: Uuid) -> Result<Option<Self>, BackupError> {
        // There can be a very long list of them, so the first tries only find where to begin.
        // They have no gaps, but if there is one, the list still has all after it.
        let there = async |number| place.has(&mark_key(store_id, number)).await;
        let (mut known, mut step) = (0, 1);
        while there(known + step).await? {
            known += step;
            step *= 2;
        }
        while step > 1 {
            step /= 2;
            if there(known + step).await? {
                known += step;
            }
        }
        match Self::after(place, store_id, known).await? {
            None if known > 0 => Self::read(place, store_id, known).await,
            newest => Ok(newest),
        }
    }

    /// The newest mark, if there is any after this number.
    pub async fn after(
        place: &Place, store_id: Uuid, known: u64,
    ) -> Result<Option<Self>, BackupError> {
        let keys = place.list_after(&store_id.to_string(), &mark_key(store_id, known)).await?;
        let number = |key: &String| {
            let name = key.rsplit('/').next()?.strip_suffix(".json")?;
            name.parse::<u64>().ok().filter(|number| *key == mark_key(store_id, *number))
        };
        let Some(newest) = keys.iter().filter_map(number).max() else { return Ok(None) };
        let read = Self::read(place, store_id, newest).await?;
        read.map(Some).ok_or_else(|| place.unexpected("the newest mark is gone again"))
    }

    pub async fn read(
        place: &Place, store_id: Uuid, number: u64,
    ) -> Result<Option<Self>, BackupError> {
        let key = mark_key(store_id, number);
        let Some(bytes) = place.read(&key).await? else { return Ok(None) };
        Self::parse(&bytes)
            .filter(|mark| mark.store_id == store_id && mark.number == number)
            .map(Some)
            .ok_or_else(|| place.unexpected(format!("{key} is no mark of this store")))
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok().filter(|mark: &Self| mark.version == VERSION)
    }

    /// Makes this the newest mark, unless there is another one with this number, which it
    /// returns then.
    pub async fn create(&self, place: &Place) -> Result<Option<Self>, BackupError> {
        let key = mark_key(self.store_id, self.number);
        let bytes =
            serde_json::to_vec(self).map_err(|error| place.unexpected(error.to_string()))?;
        if place.create(&key, bytes.into()).await?.is_none() {
            return Ok(None);
        }
        let there = Self::read(place, self.store_id, self.number).await?;
        // An earlier try can have worked although its answer was lost.
        Ok(there.filter(|there| there != self))
    }
}

/// Some entries in a row, as an object of the ledger has them. The name tells what is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    store_id: Uuid,
    pub first: u64,
    pub last: u64,
    hash: String,
    pub writer: Uuid,
}

impl Part {
    fn key(&self) -> String {
        let Self { store_id, first, last, hash, writer } = self;
        format!("{store_id}/{first:020}-{last:020}-{hash}-{}.jsonl", writer.simple())
    }

    fn parse(store_id: Uuid, key: &str) -> Option<Self> {
        let name = key.rsplit('/').next()?.strip_suffix(".jsonl")?;
        let mut parts = name.split('-');
        let part = Self {
            store_id,
            first: parts.next()?.parse().ok()?,
            last: parts.next()?.parse().ok()?,
            hash: parts.next()?.to_owned(),
            writer: parts.next()?.parse().ok()?,
        };
        (part.key() == key && part.first <= part.last).then_some(part)
    }

    /// Whether the ledger is at this place after it.
    pub fn ends_at(&self, head: ControlHead) -> bool {
        self.last == head.sequence && self.hash == head.hash.to_string()
    }

    /// Where it ends, as number and hash.
    pub fn end(&self) -> (u64, &str) {
        (self.last, &self.hash)
    }

    pub async fn is_in(&self, place: &Place) -> Result<bool, BackupError> {
        place.has(&self.key()).await
    }

    /// The part that ends where the mark is, if the ledger has it.
    pub async fn of_mark(places: &Places, mark: &Mark) -> Result<Option<Self>, BackupError> {
        let Places { ledger, mark: marks, .. } = places;
        let earlier = match mark.number {
            0 | 1 => None,
            number => Mark::read(marks, mark.store_id, number - 1).await?,
        };
        // It nearly always begins after the mark before. The whole list can be long.
        for from in [earlier.map_or(0, |earlier| earlier.head.sequence), 0] {
            let from = format!("{}/{from:020}", mark.store_id);
            let keys = ledger.list_after(&mark.store_id.to_string(), &from).await?;
            let mut parts = keys.iter().filter_map(|key| Self::parse(mark.store_id, key));
            if let Some(part) = parts.find(|part| part.ends_at(mark.head)) {
                return Ok(Some(part));
            }
        }
        Ok(None)
    }

    /// Stores entries, which must not be empty and follow each other.
    pub async fn create(
        place: &Place, store_id: Uuid, writer: Uuid, entries: &[ControlEntry],
    ) -> Result<(Self, ControlHead), BackupError> {
        let nothing = || place.unexpected("there is nothing to store");
        let first = entries.first().ok_or_else(nothing)?.sequence;
        let head = entries.last().ok_or_else(nothing)?.head();
        let hash = head.hash.to_string();
        let part = Self { store_id, first, last: head.sequence, hash, writer };
        let key = part.key();
        let bytes: Bytes = entries.iter().fold(String::new(), |all, e| all + &e.json + "\n").into();
        match place.create(&key, bytes.clone()).await? {
            Some(there) if there != bytes => {
                Err(place.unexpected(format!("{key} is not what this store has")))
            }
            _ => Ok((part, head)),
        }
    }

    pub async fn all(place: &Place, store_id: Uuid) -> Result<Vec<Self>, BackupError> {
        let keys = place.list(&store_id.to_string()).await?;
        Ok(keys.iter().filter_map(|key| Self::parse(store_id, key)).collect())
    }

    /// Reads its entries. Returns nothing if they are not what the name says.
    pub async fn read(&self, place: &Place) -> Result<Option<Vec<ControlEntry>>, BackupError> {
        let Some(bytes) = place.read(&self.key()).await? else { return Ok(None) };
        Ok(self.entries(&bytes))
    }

    fn entries(&self, bytes: &[u8]) -> Option<Vec<ControlEntry>> {
        let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
        let entries: Vec<_> =
            text.split('\n').map(ControlEntry::parse).collect::<Result<_, _>>().ok()?;
        let follow = entries.iter().zip(entries.iter().skip(1));
        let whole = entries.first()?.sequence == self.first
            && self.ends_at(entries.last()?.head())
            && follow.into_iter().all(|(entry, next)| next.follows(entry.head()));
        whole.then_some(entries)
    }
}
