//! Stores the ledger outside the store, and then the mark for it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvay_storage::{Store, StoreError};

use crate::checkpoints::Cover;
use crate::ledger::{Mark, Part};
use crate::place::Place;
use crate::{BackupError, Places, blocking};

/// Entries for one object, in bytes. One entry can be larger.
const MOST_BYTES: usize = 1024 * 1024;
/// How often the whole ledger is compared, by the names of its parts.
const COMPARE: Duration = Duration::from_hours(24);

/// The one that stores the ledger of a server.
pub struct Publisher {
    store: Arc<Store>,
    places: Arc<Places>,
    /// The newest mark, once it is known to be of this store.
    mark: Option<Mark>,
    /// The part that led to the last mark. If it is gone, the ledger is not the one that it was.
    part: Option<Part>,
    /// When the ledger was last found to have all up to the mark.
    compared: Option<Instant>,
}

impl Publisher {
    #[must_use]
    pub fn new(store: Arc<Store>, places: Arc<Places>) -> Self {
        store.expect_stored();
        Self { store, places, mark: None, part: None, compared: None }
    }

    /// Checks that no other copy of the store has gone on with the ledger.
    ///
    /// # Errors
    /// Fails with [`BackupError::Replaced`] if one has, and otherwise if that is not known.
    pub async fn check(&mut self) -> Result<(), BackupError> {
        match &self.mark {
            // Not only the next one, which could have been lost.
            Some(mark) => {
                let newest = newest_since(&self.store, &self.places.mark, mark).await?;
                if newest == *mark { Ok(()) } else { self.adopt(newest).await }
            }
            None => self.begin().await,
        }
    }

    async fn begin(&mut self) -> Result<(), BackupError> {
        let store_id = self.store.store_id();
        match Mark::newest(&self.places.mark, store_id).await? {
            Some(mark) => self.adopt(mark).await,
            None => self.make_first().await,
        }
    }

    /// Goes on from a mark that is there, if this copy of the store has made it. It may not
    /// know that, if the answer was lost or it was stopped before it could note it.
    async fn adopt(&mut self, mark: Mark) -> Result<(), BackupError> {
        expect_own(&self.store, &mark).await?;
        let (store, sequence) = (Arc::clone(&self.store), mark.head.sequence);
        if blocking(move || store.stored_control()).await? != Some(sequence) {
            mark.settle(&self.places.mark).await?;
            self.note(sequence).await?;
        }
        self.mark = Some(mark);
        Ok(())
    }

    async fn make_first(&mut self) -> Result<(), BackupError> {
        let store = Arc::clone(&self.store);
        let (stored, base, writer) = blocking(move || {
            Ok((store.stored_control()?, store.control_base()?, store.control_writer()?))
        })
        .await?;
        if stored.is_some() {
            // Not a new place, but a wrong or an empty one. A new mark there would hide that.
            return Err(self.places.mark.unexpected("the marks of this store are missing"));
        }
        let mark = Mark::first(self.store.store_id(), writer, base);
        let there = mark.create(&self.places.mark).await?;
        self.adopt(there.unwrap_or(mark)).await
    }

    async fn note(&self, sequence: u64) -> Result<(), BackupError> {
        let store = Arc::clone(&self.store);
        blocking(move || store.note_stored(sequence)).await
    }

    /// Stores all changes that are not stored yet. After a failure or a crash, calling it
    /// again goes on from there.
    ///
    /// # Errors
    /// Fails with [`BackupError::Replaced`] if another copy of the store has gone on with the ledger,
    /// and otherwise if a place cannot be used.
    pub async fn publish(&mut self) -> Result<(), BackupError> {
        if self.mark.is_none() {
            self.begin().await?;
        }
        if let Some(mark) = self.mark.clone()
            && self.compared.is_none_or(|compared| compared.elapsed() > COMPARE)
        {
            self.repair(&mark).await?;
        }
        while let Some(mark) = self.mark.clone() {
            let (store, from) = (Arc::clone(&self.store), mark.head.sequence);
            let entries = blocking(move || {
                // This is asked often, and there is hardly ever something new.
                if store.control_head()?.sequence == from {
                    return Ok(Vec::new());
                }
                store.control_after(from, MOST_BYTES)
            })
            .await?;
            if entries.is_empty() {
                return Ok(());
            }
            // Not only for the next number, which could be free although there are later ones.
            self.check().await?;
            if self.mark.as_ref() != Some(&mark) {
                continue;
            }
            self.expect_part(&mark).await?;
            let ledger = &self.places.ledger;
            let (part, head) = Part::create(ledger, mark.store_id, mark.writer, &entries).await?;
            let next = mark.next(mark.writer, head);
            let there = next.create(&self.places.mark).await?;
            self.adopt(there.unwrap_or(next)).await?;
            self.part = Some(part);
        }
        Ok(())
    }

    /// Looks whether the part that leads to the mark is still there, and at the whole ledger if
    /// not, or if it is not known. The mark can be one whose answer was lost, or that could not
    /// be made for a newer part.
    async fn expect_part(&mut self, mark: &Mark) -> Result<(), BackupError> {
        let is_there = match self.part.as_ref().filter(|part| part.ends_at(mark.head)) {
            Some(part) => part.is_in(&self.places.ledger).await?,
            None => false,
        };
        if !is_there {
            // First, so that a failure is not taken for a ledger that has all.
            self.compared = None;
            self.repair(mark).await?;
        }
        Ok(())
    }

    /// Compares the ledger with what this store has, up to the mark, and stores again what it
    /// lacks, as when its disk was replaced. What comes after a gap would be worth nothing.
    /// After a failure, the next try finds what this one has stored.
    async fn repair(&mut self, mark: &Mark) -> Result<(), BackupError> {
        let ledger = &self.places.ledger;
        let parts = Part::all(ledger, mark.store_id).await?;
        if let Some(part) = parts.first() {
            // An earlier try can have made one of them and then failed at this. It would count
            // here, although a power loss could take it away.
            ledger.settle(&part.key()).await?;
        }
        let (store, head) = (Arc::clone(&self.store), mark.head);
        let (gaps, last) = blocking(move || {
            let gaps = gaps(&store, &parts, head.sequence)?;
            Ok((gaps, parts.into_iter().find(|part| part.ends_at(head))))
        })
        .await?;
        self.part = last;
        for Gap { mut from, to } in gaps {
            tracing::warn!(from, to, "the ledger lacks changes, which are stored again");
            while from < to {
                let store = Arc::clone(&self.store);
                let mut entries = blocking(move || store.control_after(from, MOST_BYTES)).await?;
                entries.retain(|entry| entry.sequence <= to);
                let ledger = &self.places.ledger;
                let (part, head) =
                    Part::create(ledger, mark.store_id, mark.writer, &entries).await?;
                if head == mark.head {
                    self.part = Some(part);
                }
                from = head.sequence;
            }
        }
        self.compared = Some(Instant::now());
        Ok(())
    }
}

/// Changes after one number, up to and with another.
struct Gap {
    from: u64,
    to: u64,
}

/// What the ledger lacks, on the way that a restore takes: from the end, always to the part that
/// ends where the last one began. The hash in a name tells whether it is of this ledger.
fn gaps(store: &Store, parts: &[Part], end: u64) -> Result<Vec<Gap>, StoreError> {
    let mut begins = BTreeMap::new();
    for part in parts.iter().filter(|part| part.last <= end) {
        if store.control_head_at(part.last)?.is_some_and(|head| part.ends_at(head)) {
            begins.entry(part.last).or_insert(part.first);
        }
    }
    let base = store.control_base()?.sequence;
    let (mut gaps, mut at) = (Vec::new(), end);
    while at > base {
        if let Some(first) = begins.get(&at) {
            at = first.saturating_sub(1);
            continue;
        }
        let from = begins.range(..at).next_back().map_or(base, |(last, _)| *last).max(base);
        gaps.push(Gap { from, to: at });
        at = from;
    }
    Ok(gaps)
}

/// Looks for a copy of the store that has taken over, apart from the publisher, which can be
/// busy for long.
pub struct Watch {
    store: Arc<Store>,
    places: Arc<Places>,
    known: Option<Mark>,
}

impl Watch {
    #[must_use]
    pub const fn new(store: Arc<Store>, places: Arc<Places>) -> Self {
        Self { store, places, known: None }
    }

    /// # Errors
    /// Fails with [`BackupError::Replaced`] if there is one, and otherwise if that is not known.
    pub async fn check(&mut self) -> Result<(), BackupError> {
        let marks = &self.places.mark;
        let newest = match &self.known {
            Some(known) => Some(newest_since(&self.store, marks, known).await?),
            None => Mark::newest(marks, self.store.store_id()).await?,
        };
        // None tells nothing: the place can be a wrong or an empty one.
        let mark = newest.ok_or_else(|| marks.unexpected("it has no mark of this store"))?;
        expect_own(&self.store, &mark).await?;
        self.known = Some(mark);
        Ok(())
    }
}

/// The newest mark, which is this one if no other was made. If the marks were themselves
/// restored from a backup, another server can have made one with the same number, or with a
/// smaller one. So those are looked at too before this one is just missing, as when a disk is
/// not mounted now.
async fn newest_since(
    store: &Arc<Store>, marks: &Place, known: &Mark,
) -> Result<Mark, BackupError> {
    if let Some(later) = Mark::after(marks, known.store_id, known.number).await? {
        return Ok(later);
    }
    if let Some(there) = Mark::read(marks, known.store_id, known.number).await? {
        return Ok(there);
    }
    if let Some(earlier) = Mark::newest(marks, known.store_id).await? {
        expect_own(store, &earlier).await?;
    }
    Err(marks.unexpected("the newest mark of this store is missing"))
}

/// Fails if another copy of the store has made this mark.
async fn expect_own(store: &Arc<Store>, mark: &Mark) -> Result<(), BackupError> {
    let (store, head) = (Arc::clone(store), mark.head);
    let own =
        blocking(move || Ok((store.control_writer()?, store.control_head_at(head.sequence)?)));
    if own.await? == (mark.writer, Some(head)) { Ok(()) } else { Err(BackupError::Replaced) }
}

/// Whether the newest mark, as it is there now, is of this copy of the store and covers its
/// ledger up to this number.
///
/// There may be none yet, or an older one after an accident. A checkpoint could not be
/// restored with that. The store must also have noted that there is one: before that, it would
/// complete erasures by itself if it was started without the places, and a checkpoint would
/// bring back what they erased.
///
/// # Errors
/// Fails with [`BackupError::Replaced`] if another copy has, and otherwise if that is not known.
pub async fn covers(
    store: &Arc<Store>, places: &Places, sequence: u64,
) -> Result<bool, BackupError> {
    let Some(mark) = Mark::newest(&places.mark, store.store_id()).await? else {
        return Ok(false);
    };
    expect_own(store, &mark).await?;
    let store = Arc::clone(store);
    let noted = blocking(move || store.stored_control()).await?;
    Ok(mark.head.sequence >= sequence && noted.is_some_and(|noted| noted >= sequence))
}

impl Cover for Publisher {
    async fn cover(&mut self, _: u64) -> Result<(), BackupError> {
        self.publish().await?;
        // Also if there was nothing to store.
        self.check().await
    }
}
