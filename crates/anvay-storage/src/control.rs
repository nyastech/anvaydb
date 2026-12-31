//! The ledger: every change of access and every erasure, in order. Each entry has the hash
//! of the one before. See `docs/decisions/0013-backups-and-restore.md`.

use std::fmt;
use std::sync::atomic::Ordering;

use anvay_core::{Principal, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::erasure::Told;
use crate::keys::{
    ACCESS, CONTROL, CONTROL_BASE, CONTROL_HEAD, CONTROL_SEQUENCE, CONTROL_STORED, CONTROL_WRITER,
    Key, Kind, META,
};
use crate::records::{decode, encode};
use crate::{Store, StoreError};

const BROKEN: StoreError = StoreError::Inconsistent("the ledger does not continue");

/// Identifies an entry and all before it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ControlHash([u8; 32]);

impl ControlHash {
    pub(crate) fn of(text: &str) -> Self {
        Self(Sha256::digest(text.as_bytes()).into())
    }
}

impl fmt::Display for ControlHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl fmt::Debug for ControlHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl Serialize for ControlHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ControlHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = from_hex(&text).and_then(|bytes| bytes.try_into().ok());
        bytes.map(Self).ok_or_else(|| serde::de::Error::custom("not a hash"))
    }
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let pairs = (0..text.len()).step_by(2).map(|at| text.get(at..at + 2));
    pairs.map(|pair| u8::from_str_radix(pair?, 16).ok()).collect()
}

/// A place in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHead {
    pub sequence: u64,
    pub hash: ControlHash,
}

/// How far the ledger is stored elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// Changes that are not stored there yet.
    pub changes: u64,
    /// When the oldest of them was made.
    pub since: Option<Timestamp>,
}

/// An event as an erasure names it, with its number.
pub type ErasedAt = (Uuid, u64);

/// What changed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlChange {
    /// A tenant, credential or grant as it is stored since. The key is in hexadecimal.
    Access { key: String, record: Box<RawValue> },
    Erasure {
        tenant: Uuid,
        id: Uuid,
        scope: ScopePath,
        actor: Principal,
        requested_at: Timestamp,
        events: Vec<ErasedAt>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    /// The hash of the entry before.
    previous: ControlHash,
    made_at: Timestamp,
    /// Whether the next entry is of the same write, so that it must not be stored without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    more: bool,
    change: ControlChange,
}

/// An entry as it is stored, here and elsewhere. Its hash covers each byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlEntry {
    pub sequence: u64,
    /// One line of JSON.
    pub json: String,
}

impl ControlEntry {
    /// The place in the ledger after this entry.
    #[must_use]
    pub fn head(&self) -> ControlHead {
        ControlHead { sequence: self.sequence, hash: ControlHash::of(&self.json) }
    }

    /// Reads one line. It says nothing about whether the entry is genuine.
    ///
    /// # Errors
    /// Fails if it is no entry.
    pub fn parse(json: &str) -> Result<Self, StoreError> {
        let entry: Entry = serde_json::from_str(json).map_err(|_| StoreError::Corrupt)?;
        Ok(Self { sequence: entry.sequence, json: json.to_owned() })
    }

    fn read(&self) -> Result<Entry, StoreError> {
        serde_json::from_str(&self.json).map_err(|_| StoreError::Corrupt)
    }

    /// The place in the ledger before this entry.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn before(&self) -> Result<ControlHead, StoreError> {
        let entry = self.read()?;
        let sequence = entry.sequence.checked_sub(1).ok_or(StoreError::Corrupt)?;
        Ok(ControlHead { sequence, hash: entry.previous })
    }

    /// Whether the next entry is of the same write, so that the ledger cannot end here.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn has_more(&self) -> Result<bool, StoreError> {
        Ok(self.read()?.more)
    }

    /// Whether this is the entry that comes after `head`.
    #[must_use]
    pub fn follows(&self, head: ControlHead) -> bool {
        self.before().is_ok_and(|before| before == head)
    }
}

fn entry_key(sequence: u64) -> Vec<u8> {
    Key::global(Kind::Control).number(sequence).into_bytes()
}

/// Records of access for one write, each of which is one change.
#[derive(Default)]
pub struct AccessChanges(Vec<(Vec<u8>, Vec<u8>)>);

impl AccessChanges {
    pub fn put<T: Serialize>(&mut self, key: &[u8], record: &T) -> Result<(), StoreError> {
        self.0.push((key.to_vec(), encode(record)?));
        Ok(())
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Store {
    /// Starts the ledger of a new store, or of one of an earlier version.
    pub(crate) fn start_ledger(&self) -> Result<(), StoreError> {
        let sequence = self.control_sequence()?;
        if let Some(head) = self.get::<ControlHead>(META, CONTROL_HEAD)? {
            let same = head.sequence == sequence;
            return if same { Ok(()) } else { Err(BROKEN) };
        }
        let start = format!("anvaydb ledger {} {sequence}", self.store_id());
        let hash = ControlHash(Sha256::digest(start.as_bytes()).into());
        let head = ControlHead { sequence, hash };
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, CONTROL_BASE, &head)?;
        self.put(&mut batch, META, CONTROL_HEAD, &head)?;
        self.commit(batch)
    }

    /// The end of the ledger.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn control_head(&self) -> Result<ControlHead, StoreError> {
        self.get(META, CONTROL_HEAD)?.ok_or(BROKEN)
    }

    /// Where the ledger starts.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn control_base(&self) -> Result<ControlHead, StoreError> {
        self.get(META, CONTROL_BASE)?.ok_or(BROKEN)
    }

    /// The place after the entry with this number, if the ledger has it.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn control_head_at(&self, sequence: u64) -> Result<Option<ControlHead>, StoreError> {
        let base = self.control_base()?;
        if base.sequence == sequence {
            return Ok(Some(base));
        }
        Ok(self.control_entry(sequence)?.map(|entry| entry.head()))
    }

    fn control_entry(&self, sequence: u64) -> Result<Option<ControlEntry>, StoreError> {
        let value = self.db.get_pinned_cf(self.family(CONTROL)?, entry_key(sequence))?;
        value.map(|value| to_entry(sequence, &value)).transpose()
    }

    /// The entries after this number, up to about so many bytes, and at least those of one
    /// write if there is any. All of a write are always together, since a part of it was never
    /// the state of this store: a new token without its grants, for example.
    ///
    /// # Errors
    /// Fails if one is missing or cannot be read.
    pub fn control_after(
        &self, sequence: u64, most_bytes: usize,
    ) -> Result<Vec<ControlEntry>, StoreError> {
        let first = entry_key(sequence + 1);
        let start = IteratorMode::From(&first, Direction::Forward);
        let (mut found, mut bytes) = (Vec::new(), 0);
        for entry in self.db.iterator_cf(self.family(CONTROL)?, start) {
            let (key, value) = entry?;
            let next = sequence + 1 + found.len() as u64;
            if *key != *entry_key(next) {
                return Err(BROKEN);
            }
            bytes += value.len();
            if bytes > most_bytes
                && let Some(last) = found.last()
                && !ControlEntry::has_more(last)?
            {
                break;
            }
            found.push(to_entry(next, &value)?);
        }
        Ok(found)
    }

    /// Adds changes to the ledger, and returns the number of the first. Call it once for a
    /// batch, with the coordinator lock.
    pub(crate) fn log_control(
        &self, batch: &mut WriteBatch, changes: Vec<ControlChange>, made_at: Timestamp,
    ) -> Result<u64, StoreError> {
        let mut head = self.control_head()?;
        let first = head.sequence + 1;
        let end = head.sequence + changes.len() as u64;
        for change in changes {
            let sequence = head.sequence + 1;
            let more = sequence < end;
            let entry = Entry { sequence, previous: head.hash, made_at, more, change };
            let json = serde_json::to_string(&entry).map_err(|_| StoreError::Corrupt)?;
            head = self.put_entry(batch, &ControlEntry { sequence, json })?;
        }
        self.put_control_head(batch, head)?;
        Ok(first)
    }

    fn put_entry(
        &self, batch: &mut WriteBatch, entry: &ControlEntry,
    ) -> Result<ControlHead, StoreError> {
        let raw = RawValue::from_string(entry.json.clone()).map_err(|_| StoreError::Corrupt)?;
        self.put(batch, CONTROL, &entry_key(entry.sequence), &raw)?;
        Ok(entry.head())
    }

    fn put_control_head(
        &self, batch: &mut WriteBatch, head: ControlHead,
    ) -> Result<(), StoreError> {
        self.put(batch, META, CONTROL_HEAD, &head)?;
        self.put(batch, META, CONTROL_SEQUENCE, &head.sequence)
    }

    /// Commits records of access with their entries. The caller must hold the coordinator
    /// lock.
    pub(crate) fn commit_access(
        &self, changes: AccessChanges, now: Timestamp,
    ) -> Result<(), StoreError> {
        let mut batch = WriteBatch::default();
        let mut logged = Vec::with_capacity(changes.0.len());
        for (key, value) in changes.0 {
            let record = decode(&value)?;
            logged.push(ControlChange::Access { key: to_hex(&key), record });
            batch.put_cf(self.family(ACCESS)?, key, value);
        }
        self.log_control(&mut batch, logged, now)?;
        self.commit(batch)
    }

    /// Applies entries of the same ledger that this store, restored from a checkpoint, does
    /// not have yet. It can be repeated after any failure.
    ///
    /// # Errors
    /// Fails, with all before it applied, at the first entry that does not follow or that
    /// is no change this version knows.
    pub fn apply_control(&self, entries: &[ControlEntry]) -> Result<(), StoreError> {
        let mut entries = entries;
        while let Some(entry) = entries.first() {
            let _guard = self.begin()?;
            let head = self.control_head()?;
            let mut batch = WriteBatch::default();
            let (applied, last) = match entry.read()?.change {
                // An erasure takes numbers of its tenant, so each has its own write.
                ControlChange::Erasure { tenant, id, scope, actor, requested_at, events } => {
                    if !entry.follows(head) {
                        return Err(BROKEN);
                    }
                    let control_sequence = entry.sequence;
                    let told =
                        Told { tenant, id, control_sequence, scope, actor, requested_at, events };
                    self.erase_again(&mut batch, &told)?;
                    (1, self.put_entry(&mut batch, entry)?)
                }
                ControlChange::Access { .. } => self.apply_access(&mut batch, entries, head)?,
            };
            self.put_control_head(&mut batch, last)?;
            self.commit(batch)?;
            entries = entries.get(applied..).unwrap_or_default();
        }
        Ok(())
    }

    /// Applies the changes of access that come next, some at once.
    fn apply_access(
        &self, batch: &mut WriteBatch, entries: &[ControlEntry], mut head: ControlHead,
    ) -> Result<(usize, ControlHead), StoreError> {
        const MOST: usize = 500;
        let mut applied = 0;
        for entry in entries.iter().take(MOST) {
            let ControlChange::Access { key, record } = entry.read()?.change else { break };
            if !entry.follows(head) {
                return Err(BROKEN);
            }
            let key = from_hex(&key).filter(|key| is_access(key)).ok_or(StoreError::Corrupt)?;
            self.put(batch, ACCESS, &key, &record)?;
            head = self.put_entry(batch, entry)?;
            applied += 1;
        }
        Ok((applied, head))
    }

    /// Notes that the ledger is stored elsewhere up to this number.
    ///
    /// # Errors
    /// Fails if the write is not durable.
    pub fn note_stored(&self, sequence: u64) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, CONTROL_STORED, &sequence)?;
        self.commit(batch)
    }

    /// From now on, a change is complete only once it is stored elsewhere.
    pub fn expect_stored(&self) {
        self.expects_stored.store(true, Ordering::Relaxed);
    }

    /// For a store whose copies elsewhere are all deleted: nothing waits to be stored there any
    /// more, until it is to be stored again.
    ///
    /// # Errors
    /// Fails if the write is not durable.
    pub fn forget_stored(&self) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        batch.delete_cf(self.family(META)?, CONTROL_STORED);
        self.commit(batch)?;
        self.expects_stored.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Whether the ledger is to be stored elsewhere, or ever was.
    #[must_use]
    pub fn expects_stored(&self) -> bool {
        self.expects_stored.load(Ordering::Relaxed)
    }

    /// Whether the change with this number still has to be stored elsewhere.
    ///
    /// # Errors
    /// Fails if that cannot be read.
    pub fn is_pending(&self, sequence: u64) -> Result<bool, StoreError> {
        Ok(self.expects_stored() && self.stored_or_base()? < sequence)
    }

    /// Up to where the ledger is stored elsewhere, if it ever was.
    ///
    /// # Errors
    /// Fails if it cannot be read.
    pub fn stored_control(&self) -> Result<Option<u64>, StoreError> {
        self.get(META, CONTROL_STORED)
    }

    /// What was before the ledger can be in no other place.
    fn stored_or_base(&self) -> Result<u64, StoreError> {
        self.stored_control()?.map_or_else(|| Ok(self.control_base()?.sequence), Ok)
    }

    /// The changes that are not stored elsewhere.
    ///
    /// # Errors
    /// Fails if the ledger cannot be read.
    pub fn pending_control(&self) -> Result<Pending, StoreError> {
        let stored = self.stored_or_base()?;
        let changes = self.control_head()?.sequence.saturating_sub(stored);
        let oldest = if changes > 0 { self.control_entry(stored + 1)? } else { None };
        let since = oldest.map(|entry| entry.read()).transpose()?.map(|entry| entry.made_at);
        Ok(Pending { changes, since })
    }

    /// Who may publish the ledger of this store: this copy of it, until another is restored.
    ///
    /// # Errors
    /// Fails if it cannot be read, or a new one is not durable.
    pub fn control_writer(&self) -> Result<Uuid, StoreError> {
        if let Some(writer) = self.get(META, CONTROL_WRITER)? {
            return Ok(writer);
        }
        let _guard = self.begin()?;
        // Another call can have been faster, and may have made a mark with its writer already.
        let writer = self.get(META, CONTROL_WRITER)?;
        writer.map_or_else(|| self.put_control_writer(), Ok)
    }

    /// Makes this copy a new one, so that it and the one it came from can be told apart.
    ///
    /// # Errors
    /// Fails if the write is not durable.
    pub fn replace_control_writer(&self) -> Result<Uuid, StoreError> {
        let _guard = self.begin()?;
        self.put_control_writer()
    }

    /// The caller must hold the coordinator lock.
    fn put_control_writer(&self) -> Result<Uuid, StoreError> {
        let writer = Uuid::now_v7();
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, CONTROL_WRITER, &writer)?;
        self.commit(batch)?;
        Ok(writer)
    }
}

fn to_entry(sequence: u64, value: &[u8]) -> Result<ControlEntry, StoreError> {
    let raw: Box<RawValue> = decode(value)?;
    Ok(ControlEntry { sequence, json: raw.get().to_owned() })
}

pub fn to_hex(bytes: &[u8]) -> String {
    use fmt::Write;
    bytes.iter().fold(String::with_capacity(2 * bytes.len()), |mut text, byte| {
        // Writing to a string cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Whether a record of access can have this key.
fn is_access(key: &[u8]) -> bool {
    let kinds = [Kind::Tenant, Kind::Credential, Kind::Grant];
    key.first().is_some_and(|kind| kinds.iter().any(|known| *known as u8 == *kind))
}
