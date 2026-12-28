//! Vectors made from events, one range of keys per model, tenant and scope. See
//! `docs/decisions/0008-vectors-and-hybrid-recall.md`.

pub mod copies;
mod nearest;
mod rounded;

use anvay_core::ScopePath;
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use self::copies::Change;
use crate::keys::{Key, Kind, META, NEWEST_VECTOR_SET, VECTORS};
use crate::records::{decode, encode};
use crate::{Store, StoreError};

const SEQUENCE_BYTES: usize = 8;
const NUMBER_BYTES: usize = 4;
/// Numbers compared at once, which lets the compiler use vector instructions.
const LANES: usize = 16;

/// What makes vectors comparable. Two that differ in any of this never meet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorSpace {
    pub model: String,
    /// The operator raises this if a model changes under the same name.
    pub version: String,
    pub dimension: usize,
}

/// All vectors of one space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorSet {
    id: u32,
    space: VectorSpace,
}

impl VectorSet {
    #[must_use]
    pub const fn space(&self) -> &VectorSpace {
        &self.space
    }

    fn key(&self, kind: Kind, tenant: Uuid) -> Key {
        Key::global(kind).fixed(&self.id.to_be_bytes()).fixed(tenant.as_bytes())
    }

    pub(crate) fn scope_key(&self, tenant: Uuid, scope: &ScopePath) -> Key {
        self.key(Kind::Vector, tenant).text(scope.as_str())
    }
}

/// A vector of length 1, so that a product of two is their cosine similarity.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitVector(Vec<f32>);

impl UnitVector {
    /// Returns `None` if the vector has no direction: it is empty or all zero, or
    /// a number is not finite.
    #[must_use]
    pub fn new(mut numbers: Vec<f32>) -> Option<Self> {
        // As f64, the squares of f32 numbers cannot overflow.
        let square: f64 = numbers.iter().map(|number| f64::from(*number).powi(2)).sum();
        let length = square.sqrt();
        if !length.is_finite() || length == 0.0 {
            return None;
        }
        for number in &mut numbers {
            #[allow(clippy::cast_possible_truncation)]
            let scaled = (f64::from(*number) / length) as f32;
            *number = scaled;
        }
        Some(Self(numbers))
    }

    #[must_use]
    pub const fn dimension(&self) -> usize {
        self.0.len()
    }

    /// The cosine similarity to a stored vector of the same dimension.
    fn similarity(&self, stored: &[u8]) -> f32 {
        let mut sums = [0.0_f32; LANES];
        let numbers = self.0.chunks(LANES).zip(stored.chunks(LANES * NUMBER_BYTES));
        for (left, right) in numbers {
            let (right, _) = right.as_chunks::<NUMBER_BYTES>();
            for ((sum, left), right) in sums.iter_mut().zip(left).zip(right) {
                *sum += left * f32::from_le_bytes(*right);
            }
        }
        sums.iter().sum()
    }
}

/// What became of one event's text.
#[derive(Debug, Clone, PartialEq)]
pub enum Embedded {
    Vector(UnitVector),
    /// The provider refuses this text, so trying again would not help.
    Skipped,
}

/// The state of an event's vector after a change.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorUpdate {
    pub event_id: Uuid,
    /// The number of the change that the text was read after, and the outcome.
    /// Nothing if the event was gone.
    pub embedded: Option<(u64, Embedded)>,
}

/// An event near a query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Near {
    pub event_id: Uuid,
    pub sequence: u64,
    pub similarity: f32,
}

impl Eq for Near {}

impl Ord for Near {
    /// The better result is the greater one. Equal ones go by the highest ID.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let similarity = self.similarity.total_cmp(&other.similarity);
        similarity.then(self.event_id.cmp(&other.event_id))
    }
}

impl PartialOrd for Near {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The nearest events of a scope, best first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nearest {
    pub found: Vec<Near>,
    /// Some event of the scope was skipped, so it can never be found this way.
    pub skipped: bool,
}

/// Where the vector of an event is, so that it can be replaced and removed.
#[derive(Serialize, Deserialize)]
struct Place {
    scope: ScopePath,
}

fn set_key(id: u32) -> Vec<u8> {
    Key::global(Kind::VectorSet).fixed(&id.to_be_bytes()).into_bytes()
}

/// The first key after all that start with `prefix`.
pub fn end_of(mut prefix: Vec<u8>) -> Vec<u8> {
    while let Some(last) = prefix.pop() {
        if let Some(next) = last.checked_add(1) {
            prefix.push(next);
            break;
        }
    }
    prefix
}

/// The change number, then the numbers of the vector. Without any, the event was
/// skipped.
fn to_bytes(sequence: u64, embedded: &Embedded) -> Vec<u8> {
    let mut bytes = sequence.to_le_bytes().to_vec();
    if let Embedded::Vector(UnitVector(numbers)) = embedded {
        bytes.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
    }
    bytes
}

impl Store {
    /// Every set of vectors, oldest first.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn vector_sets(&self) -> Result<Vec<VectorSet>, StoreError> {
        let prefix = Key::global(Kind::VectorSet).into_bytes();
        let sets = self.scan::<VectorSpace>(VECTORS, &prefix)?;
        let set = |(key, space): (Box<[u8]>, _)| {
            let id = key.strip_prefix(prefix.as_slice()).and_then(|id| id.try_into().ok());
            Ok(VectorSet { id: u32::from_be_bytes(id.ok_or(StoreError::Corrupt)?), space })
        };
        sets.into_iter().map(set).collect()
    }

    /// The set for this space. It is created empty if there is none.
    ///
    /// # Errors
    /// Fails unless the store was opened for vectors.
    pub fn vector_set(&self, space: &VectorSpace) -> Result<VectorSet, StoreError> {
        let _guard = self.begin()?;
        let sets = self.vector_sets()?;
        if let Some(set) = sets.iter().find(|set| set.space == *space) {
            return Ok(set.clone());
        }
        // Never used again, so that a set dropped meanwhile cannot be mistaken for this
        // one. Older stores have no such record.
        let newest = self.get::<u32>(META, NEWEST_VECTOR_SET)?;
        let id = sets.last().map(|set| set.id).max(newest).unwrap_or(0) + 1;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, NEWEST_VECTOR_SET, &id)?;
        self.put(&mut batch, VECTORS, &set_key(id), space)?;
        self.commit(batch)?;
        Ok(VectorSet { id, space: space.clone() })
    }

    /// Deletes a set and all of its vectors.
    ///
    /// # Errors
    /// Fails if the write is not durable. All of the set is then still there.
    pub fn drop_vector_set(&self, set: &VectorSet) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        // Older stores have no such record yet.
        let newest = self.get::<u32>(META, NEWEST_VECTOR_SET)?.unwrap_or(0).max(set.id);
        self.put(&mut batch, META, NEWEST_VECTOR_SET, &newest)?;
        self.delete(&mut batch, VECTORS, &set_key(set.id))?;
        for kind in [Kind::Vector, Kind::VectorPlace, Kind::VectorPosition] {
            let start = Key::global(kind).fixed(&set.id.to_be_bytes()).into_bytes();
            batch.delete_range_cf(self.family(VECTORS)?, start.clone(), end_of(start));
        }
        let vectors = Key::global(Kind::Vector).fixed(&set.id.to_be_bytes());
        self.copies.note_dropped(vectors.into_bytes());
        self.commit(batch)
    }

    /// The model of every set, or none if the store never used vectors.
    ///
    /// # Errors
    /// Fails if they cannot be read.
    pub fn vector_models(&self) -> Result<Vec<VectorSpace>, StoreError> {
        Ok(self.any_vector_sets()?.into_iter().map(|set| set.space).collect())
    }

    /// Every set, or none if the store never used vectors.
    pub(crate) fn any_vector_sets(&self) -> Result<Vec<VectorSet>, StoreError> {
        if self.db.cf_handle(VECTORS).is_some() { self.vector_sets() } else { Ok(Vec::new()) }
    }

    /// Where vectors of dropped sets were. Their bytes stay in files until these are
    /// rewritten.
    ///
    /// Older stores have no record of the newest set, so that any place can be one of
    /// them until [`Self::note_newest_vector_set`].
    pub(crate) fn dropped_vector_sets(&self, sets: &[VectorSet]) -> Result<Vec<Key>, StoreError> {
        if self.db.cf_handle(VECTORS).is_none() {
            return Ok(Vec::new());
        }
        let Some(newest) = self.get::<u32>(META, NEWEST_VECTOR_SET)? else {
            return Ok(vec![Key::global(Kind::Vector)]);
        };
        let dropped = (1..=newest).filter(|id| sets.iter().all(|set| set.id != *id));
        Ok(dropped.map(|id| Key::global(Kind::Vector).fixed(&id.to_be_bytes())).collect())
    }

    /// Once no file has vectors of a dropped set, sets can be told apart from then on.
    pub(crate) fn note_newest_vector_set(&self) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        if self.db.cf_handle(VECTORS).is_none()
            || self.get::<u32>(META, NEWEST_VECTOR_SET)?.is_some()
        {
            return Ok(());
        }
        let newest = self.vector_sets()?.last().map_or(0, |set| set.id);
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, NEWEST_VECTOR_SET, &newest)?;
        self.commit(batch)
    }

    /// Deletes the vectors of an event that no longer exists, of every model. Those of
    /// a model that is not in use follow no change log.
    pub(crate) fn delete_vectors(
        &self, batch: &mut WriteBatch, sets: &[VectorSet], tenant: Uuid, scope: &ScopePath,
        event_id: Uuid,
    ) -> Result<(), StoreError> {
        for set in sets {
            let id = event_id.as_bytes();
            let place = set.key(Kind::VectorPlace, tenant).fixed(id).into_bytes();
            self.delete(batch, VECTORS, &place)?;
            self.delete_vector(batch, set, tenant, scope, event_id)?;
        }
        Ok(())
    }

    fn delete_vector(
        &self, batch: &mut WriteBatch, set: &VectorSet, tenant: Uuid, scope: &ScopePath,
        event_id: Uuid,
    ) -> Result<(), StoreError> {
        let scope = set.scope_key(tenant, scope);
        self.copies.note(scope.clone().into_bytes(), || Change::Remove(event_id));
        self.delete(batch, VECTORS, &scope.fixed(event_id.as_bytes()).into_bytes())
    }

    /// The tenant's newest change that the set covers.
    ///
    /// # Errors
    /// Fails if the position cannot be read.
    pub fn vector_position(&self, set: &VectorSet, tenant: Uuid) -> Result<u64, StoreError> {
        let key = set.key(Kind::VectorPosition, tenant).into_bytes();
        Ok(self.get(VECTORS, &key)?.unwrap_or(0))
    }

    /// Stores what came of the changes up to `position`, all or nothing. A vector
    /// made from an event that has changed since is left out, since the newer
    /// change brings its own.
    ///
    /// # Errors
    /// Fails if a vector has another dimension, or the write is not durable.
    pub fn store_vectors(
        &self, set: &VectorSet, tenant: Uuid, position: u64, updates: &[VectorUpdate],
    ) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        // Dropped meanwhile. Writing would leave vectors that no set owns.
        if self.get::<VectorSpace>(VECTORS, &set_key(set.id))?.is_none() {
            return Err(StoreError::Inconsistent("the set of vectors is gone"));
        }
        for VectorUpdate { event_id, embedded } in updates {
            let place = set.key(Kind::VectorPlace, tenant).fixed(event_id.as_bytes()).into_bytes();
            if let Some(Place { scope }) = self.get(VECTORS, &place)? {
                self.delete_vector(&mut batch, set, tenant, &scope, *event_id)?;
                self.delete(&mut batch, VECTORS, &place)?;
            }
            let Some((sequence, embedded)) = embedded else { continue };
            if matches!(embedded, Embedded::Vector(v) if v.dimension() != set.space.dimension) {
                return Err(StoreError::Inconsistent("a vector has another dimension"));
            }
            let location = self.location(tenant, *event_id)?;
            let Some(now) = location.filter(|now| now.sequence == *sequence) else { continue };
            let scope = set.scope_key(tenant, &now.scope);
            self.copies.note(scope.clone().into_bytes(), || match embedded {
                Embedded::Vector(vector) => Change::Put(*event_id, *sequence, vector.clone()),
                Embedded::Skipped => Change::Skip(*event_id),
            });
            let key = scope.fixed(event_id.as_bytes()).into_bytes();
            batch.put_cf(self.family(VECTORS)?, key, to_bytes(*sequence, embedded));
            batch.put_cf(self.family(VECTORS)?, place, encode(&Place { scope: now.scope })?);
        }
        let key = set.key(Kind::VectorPosition, tenant).into_bytes();
        self.put(&mut batch, VECTORS, &key, &position)?;
        self.commit(batch)
    }

    /// The IDs and change numbers of the tenant's vectors in this set, for
    /// comparing two sets. Skipped events are left out.
    ///
    /// # Errors
    /// Fails if a record cannot be read.
    pub fn vector_entries(
        &self, set: &VectorSet, tenant: Uuid,
    ) -> Result<Vec<(Uuid, u64)>, StoreError> {
        let prefix = set.key(Kind::VectorPlace, tenant).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let mut entries = Vec::new();
        for entry in self.db.iterator_cf(self.family(VECTORS)?, mode) {
            let (key, place) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let Place { scope } = decode(&place)?;
            let vector = set.scope_key(tenant, &scope).fixed(id).into_bytes();
            let vector = self.db.get_pinned_cf(self.family(VECTORS)?, vector)?;
            let vector = vector.ok_or(StoreError::Inconsistent("a vector is missing"))?;
            let (sequence, vector) =
                vector.split_first_chunk::<SEQUENCE_BYTES>().ok_or(StoreError::Corrupt)?;
            if !vector.is_empty() {
                let id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
                entries.push((id, u64::from_le_bytes(*sequence)));
            }
        }
        Ok(entries)
    }
}
