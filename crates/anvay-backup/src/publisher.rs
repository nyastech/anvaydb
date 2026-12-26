//! Stores the ledger outside the store, and then the mark for it.

use std::sync::Arc;

use anvay_storage::Store;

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
            Some(mark) => {
                let next = Mark::read(&self.places.mark, store_id, mark.number + 1).await?;
                if next.is_none() { Ok(()) } else { Err(BackupError::Replaced) }
            }
            None => self.begin().await,
        }
    }

    async fn begin(&mut self) -> Result<(), BackupError> {
        let store_id = self.store.store_id();
        let Some(mark) = Mark::newest(&self.places.mark, store_id).await? else {
            return self.make_first().await;
        };
        let store = Arc::clone(&self.store);
        let head = mark.head;
        let (writer, own, stored) = blocking(move || {
            let own = store.control_head_at(head.sequence)?;
            Ok((store.control_writer()?, own, store.stored_control()?))
        })
        .await?;
        if mark.writer != writer || own != Some(head) {
            return Err(BackupError::Replaced);
        }
        if stored != Some(head.sequence) {
            self.note(head.sequence).await?;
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
        mark.create(&self.places.mark).await?;
        self.note(base.sequence).await?;
        self.mark = Some(mark);
        Ok(())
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
            let Places { ledger, mark: marks, .. } = &*self.places;
            let head = Part::create(ledger, mark.store_id, mark.writer, &entries).await?;
            let next = mark.next(mark.writer, head);
            next.create(marks).await?;
            self.note(head.sequence).await?;
            self.mark = Some(next);
        }
        Ok(())
    }
}
