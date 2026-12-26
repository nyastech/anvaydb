//! Stores the ledger outside the store, and then the mark for it.

use std::sync::Arc;

use anvay_storage::Store;

use crate::checkpoints::Cover;
use crate::ledger::{Mark, Part};
use crate::{BackupError, Places, blocking};

/// Entries for one object, in bytes. One entry can be larger.
const MOST_BYTES: usize = 1024 * 1024;

/// The one that stores the ledger of a server.
pub struct Publisher {
    store: Arc<Store>,
    places: Arc<Places>,
    /// The newest mark, once it is known to be of this store.
    mark: Option<Mark>,
}

impl Publisher {
    #[must_use]
    pub fn new(store: Arc<Store>, places: Arc<Places>) -> Self {
        store.expect_stored();
        Self { store, places, mark: None }
    }

    /// Checks that no other copy of the store has gone on with the ledger.
    ///
    /// # Errors
    /// Fails with [`BackupError::Replaced`] if one has, and otherwise if that is not known.
    pub async fn check(&mut self) -> Result<(), BackupError> {
        let store_id = self.store.store_id();
        match &self.mark {
            Some(mark) => match Mark::read(&self.places.mark, store_id, mark.number + 1).await? {
                Some(next) => self.adopt(next).await,
                None => self.confirm(mark).await,
            },
            None => self.begin().await,
        }
    }

    /// Fails if the mark is not there any more, as when a disk is not mounted now. Another
    /// mark there would hide that.
    async fn confirm(&self, mark: &Mark) -> Result<(), BackupError> {
        let place = &self.places.mark;
        match Mark::read(place, mark.store_id, mark.number).await? {
            Some(there) if there == *mark => Ok(()),
            _ => Err(place.unexpected("the newest mark of this store is missing")),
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
        while let Some(mark) = &self.mark {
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
            self.confirm(mark).await?;
            let Places { ledger, mark: marks, .. } = &*self.places;
            let head = Part::create(ledger, mark.store_id, mark.writer, &entries).await?;
            let next = mark.next(mark.writer, head);
            let there = next.create(marks).await?;
            self.adopt(there.unwrap_or(next)).await?;
        }
        Ok(())
    }
}

/// Fails if another copy of the store has made this mark.
async fn expect_own(store: &Arc<Store>, mark: &Mark) -> Result<(), BackupError> {
    let (store, head) = (Arc::clone(store), mark.head);
    let own =
        blocking(move || Ok((store.control_writer()?, store.control_head_at(head.sequence)?)));
    if own.await? == (mark.writer, Some(head)) { Ok(()) } else { Err(BackupError::Replaced) }
}

/// Whether this copy of the store has made the newest mark, as it is there now. There may
/// be none yet.
///
/// # Errors
/// Fails with [`BackupError::Replaced`] if another copy has, and otherwise if that is not known.
pub async fn is_current(store: &Arc<Store>, places: &Places) -> Result<bool, BackupError> {
    let Some(mark) = Mark::newest(&places.mark, store.store_id()).await? else {
        return Ok(false);
    };
    expect_own(store, &mark).await?;
    Ok(true)
}

impl Cover for Publisher {
    async fn cover(&mut self, _: u64) -> Result<(), BackupError> {
        self.publish().await?;
        // Also if there was nothing to store.
        self.check().await
    }
}
