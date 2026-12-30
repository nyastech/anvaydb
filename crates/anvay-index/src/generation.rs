use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::StoreError;
use serde::{Deserialize, Serialize};
use tantivy::columnar::Column;
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory, MmapDirectory};
use tantivy::index::SegmentId;
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STRING, Schema, TextFieldIndexing, TextOptions,
};
use tantivy::tokenizer::{PreTokenizedString, Token};
use tantivy::{
    Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, TantivyDocument, TantivyError,
    Term,
};
use thiserror::Error;
use uuid::Uuid;

use crate::sealed::Sealed;
use crate::{Words, split};

/// One thread is enough for the write rate, and keeps memory within this.
const WRITER_MEMORY: usize = 64 * 1024 * 1024;

/// How long to wait for replaced files to be deleted. Otherwise it is tried again later.
const UNTIL_DELETED: Duration = Duration::from_secs(1);
const PAUSE: Duration = Duration::from_millis(20);

/// Tantivy's record of the files it made.
const FILE_LIST: &str = ".managed.json";

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("the text index failed: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("the text index is damaged: {0}")]
    Damaged(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the server is stopping")]
    Stopped,
    #[error("the index folder cannot be used: {0}")]
    Folder(#[from] std::io::Error),
}

/// The newest change of each tenant that the index covers.
pub type Positions = BTreeMap<Uuid, u64>;

/// What a commit covers. It is stored in the commit itself, so that the text and
/// the position can never disagree.
#[derive(Serialize, Deserialize)]
struct Payload {
    positions: Positions,
}

/// One indexed event, for comparing two indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub event_id: Uuid,
    pub revision: u64,
    pub digest: u64,
}

/// Each is ranked apart from the others, so that none affects another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Events,
    Facts,
    Beliefs,
}

/// The searchable state of one event or claim.
#[derive(Debug, Clone)]
pub struct Document<'a> {
    pub layer: Layer,
    pub scope: &'a ScopePath,
    pub revision: u64,
    pub observed_at: Timestamp,
    pub text: &'a str,
}

/// The state of an event after a change: its document, or nothing if removed.
#[derive(Debug, Clone)]
pub struct Update<'a> {
    pub tenant: Uuid,
    pub event_id: Uuid,
    pub document: Option<Document<'a>>,
}

#[derive(Clone, Copy)]
pub struct Fields {
    /// Tenant and event, to replace a document.
    pub event: Field,
    pub scope: Field,
    pub exact: Field,
    pub roots: Field,
    pub revision: Field,
    pub observed_at: Field,
    pub id_high: Field,
    pub id_low: Field,
    /// Of the scope and words, to compare two indexes.
    pub digest: Field,
}

fn schema() -> (Schema, Fields) {
    let mut schema = Schema::builder();
    // Always given as words, so the tokenizer named here is never used.
    let indexing = TextFieldIndexing::default().set_index_option(IndexRecordOption::WithFreqs);
    let words = TextOptions::default().set_indexing_options(indexing);
    let fields = Fields {
        event: schema.add_text_field("event", STRING),
        scope: schema.add_text_field("scope", STRING),
        exact: schema.add_text_field("exact", words.clone()),
        roots: schema.add_text_field("roots", words),
        revision: schema.add_u64_field("revision", FAST | INDEXED),
        observed_at: schema.add_i64_field("observed_at", FAST),
        id_high: schema.add_u64_field("id_high", FAST),
        id_low: schema.add_u64_field("id_low", FAST),
        digest: schema.add_u64_field("digest", FAST),
    };
    (schema.build(), fields)
}

/// The tenant is part of the term, so equal scope names never meet.
pub fn scope_term(field: Field, tenant: Uuid, layer: Layer, scope: &ScopePath) -> Term {
    // No scope starts with a slash, so the layers never meet either.
    let start = match layer {
        Layer::Events => "",
        Layer::Facts => "/",
        Layer::Beliefs => "//",
    };
    Term::from_field_text(field, &format!("{}/{start}{}", tenant.simple(), scope.as_str()))
}

fn event_term(field: Field, tenant: Uuid, event_id: Uuid) -> Term {
    Term::from_field_text(field, &format!("{}/{}", tenant.simple(), event_id.simple()))
}

fn tokens(words: Vec<String>) -> PreTokenizedString {
    let token = |(position, text)| Token { position, text, ..Token::default() };
    PreTokenizedString {
        text: String::new(),
        tokens: words.into_iter().enumerate().map(token).collect(),
    }
}

fn digest(tenant: Uuid, document: &Document<'_>, words: &Words) -> u64 {
    let scope = document.scope;
    let start = crc32c::crc32c_append(crc32c::crc32c(tenant.as_bytes()), scope.as_str().as_bytes());
    let start = match document.layer {
        Layer::Events => start,
        Layer::Facts => crc32c::crc32c_append(start, b"/"),
        Layer::Beliefs => crc32c::crc32c_append(start, b"//"),
    };
    let sum = |words: &[String]| {
        words.iter().fold(start, |sum, word| {
            crc32c::crc32c_append(crc32c::crc32c_append(sum, word.as_bytes()), b" ")
        })
    };
    u64::from(sum(&words.exact)) << 32 | u64::from(sum(&words.roots))
}

fn directory(folder: &Path) -> Result<Sealed, IndexError> {
    Ok(Sealed(MmapDirectory::open(folder).map_err(TantivyError::from)?))
}

fn new_writer(index: &Index) -> Result<IndexWriter, IndexError> {
    let writer = index.writer_with_num_threads(1, WRITER_MEMORY)?;
    delete_leftovers(&writer)?;
    Ok(writer)
}

/// Deletes what an earlier writer began but never committed. A new one can choose the same
/// name for a list of deletions, and never replaces a file.
fn delete_leftovers(writer: &IndexWriter) -> Result<(), IndexError> {
    writer.garbage_collect_files().wait()?;
    Ok(())
}

/// One complete text index in its own folder.
pub struct Generation {
    index: Index,
    reader: IndexReader,
    /// Empty after a failure, which can leave a writer unusable. Searches go on.
    writer: Mutex<Option<IndexWriter>>,
    fields: Fields,
}

impl Generation {
    /// Creates an empty index in an existing, empty folder.
    ///
    /// # Errors
    /// Fails if the files cannot be written.
    pub fn create(folder: &Path) -> Result<Self, IndexError> {
        let (schema, _) = schema();
        Self::with(Index::create(directory(folder)?, schema, IndexSettings::default())?)
    }

    /// Opens an index and checks every file it uses.
    ///
    /// # Errors
    /// Fails if a file is missing or damaged, or has another layout. The index
    /// must then be rebuilt.
    pub fn open(folder: &Path) -> Result<Self, IndexError> {
        let directory = directory(folder)?;
        // The checksums below are only checked for files on this list.
        if !directory.exists(Path::new(FILE_LIST)).map_err(TantivyError::from)? {
            return Err(IndexError::Damaged("its list of files is missing"));
        }
        let index = Index::open(directory)?;
        if index.schema() != schema().0 {
            return Err(IndexError::Damaged("it has another layout"));
        }
        if !index.validate_checksum()?.is_empty() {
            return Err(IndexError::Damaged("a file does not match its checksum"));
        }
        let index = Self::with(index)?;
        index.positions()?;
        Ok(index)
    }

    /// Whether every file of the last commit is there and undamaged. This reads
    /// them all, so ask only after a failure. If they cannot be read at the
    /// moment, it assumes that they are fine.
    pub(crate) fn is_intact(&self) -> bool {
        let directory = self.index.directory();
        let exists = |file: &Path| directory.exists(file).unwrap_or(true);
        let metas = match self.index.load_metas() {
            Err(TantivyError::OpenReadError(OpenReadError::IoError { io_error, .. })) => {
                return io_error.kind() != ErrorKind::InvalidData;
            }
            Err(_) => return false,
            Ok(metas) => metas,
        };
        // The list also names files that this index never needed.
        let written = directory.list_managed_files();
        exists(Path::new(FILE_LIST))
            && metas.list_segment_files().intersection(&written).all(|file| exists(file))
            && self.index.validate_checksum().map_or(true, |damaged| damaged.is_empty())
    }

    fn with(index: Index) -> Result<Self, IndexError> {
        let writer = index.writer_with_num_threads(1, WRITER_MEMORY)?;
        // It can fail on a full disk. Searches work nevertheless, and the next change tries again.
        let writer = match delete_leftovers(&writer) {
            Ok(()) => Some(writer),
            Err(error) => {
                tracing::warn!(%error, "unfinished files of the text index were not deleted");
                None
            }
        };
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        Ok(Self { index, reader, writer: Mutex::new(writer), fields: schema().1 })
    }

    /// Every live document, sorted.
    pub(crate) fn entries(&self) -> Result<Vec<Entry>, IndexError> {
        let missing = IndexError::Damaged("a column is missing");
        let mut entries = Vec::new();
        for segment in self.reader.searcher().segment_readers() {
            let columns = ["id_high", "id_low", "revision", "digest"]
                .map(|name| segment.fast_fields().u64(name));
            let [Ok(high), Ok(low), Ok(revision), Ok(digest)] = columns else {
                return Err(missing);
            };
            for doc in segment.doc_ids_alive() {
                let value = |column: &Column<u64>| column.first(doc).unwrap_or_default();
                let event_id = Uuid::from_u64_pair(value(&high), value(&low));
                entries.push(Entry {
                    event_id,
                    revision: value(&revision),
                    digest: value(&digest),
                });
            }
        }
        entries.sort_unstable();
        Ok(entries)
    }

    pub(crate) const fn fields(&self) -> Fields {
        self.fields
    }

    pub(crate) const fn reader(&self) -> &IndexReader {
        &self.reader
    }

    /// What the last commit covers.
    ///
    /// # Errors
    /// Fails if the commit cannot be read.
    pub fn positions(&self) -> Result<Positions, IndexError> {
        let Some(payload) = self.index.load_metas()?.payload else {
            return Ok(Positions::new());
        };
        let payload: Payload = serde_json::from_str(&payload)
            .map_err(|_| IndexError::Damaged("its position cannot be read"))?;
        Ok(payload.positions)
    }

    /// Applies updates in order and commits them together with `positions`, which
    /// replaces the earlier ones. Once this returns, searches see the updates.
    /// Applying an update again changes nothing.
    ///
    /// # Errors
    /// After a failure either all or none of the updates are in the index, and
    /// [`Self::positions`] tells which.
    pub fn apply(&self, updates: &[Update<'_>], positions: &Positions) -> Result<(), IndexError> {
        let mut place = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        // Taken out, so that what a failed attempt left behind is dropped with it.
        let mut writer = match place.take() {
            Some(writer) => writer,
            None => new_writer(&self.index)?,
        };
        self.write(&mut writer, updates, positions)?;
        *place = Some(writer);
        drop(place);
        Ok(self.reader.reload()?)
    }

    fn write(
        &self, writer: &mut IndexWriter, updates: &[Update<'_>], positions: &Positions,
    ) -> Result<(), IndexError> {
        for update in updates {
            let event = event_term(self.fields.event, update.tenant, update.event_id);
            writer.delete_term(event);
            if let Some(document) = &update.document {
                writer.add_document(self.document(update, document))?;
            }
        }
        let payload = serde_json::to_string(&Payload { positions: positions.clone() })
            .map_err(|_| IndexError::Damaged("its position cannot be written"))?;
        let mut commit = writer.prepare_commit()?;
        commit.set_payload(&payload);
        commit.commit()?;
        Ok(())
    }

    fn with_writer<T>(&self, act: impl FnOnce(&mut IndexWriter) -> T) -> Result<T, IndexError> {
        let mut place = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let mut writer = match place.take() {
            Some(writer) => writer,
            None => new_writer(&self.index)?,
        };
        let done = act(&mut writer);
        *place = Some(writer);
        drop(place);
        Ok(done)
    }

    /// Merges each segment with deleted documents into one without them. Returns whether
    /// this worked for all of them, and no file from before is left.
    pub(crate) fn rewrite(&self) -> Result<bool, IndexError> {
        let mut rewritten = true;
        for segment in self.index.searchable_segment_metas()? {
            if !segment.has_deletes() {
                continue;
            }
            // It fails if another merge of the segment ends first. If that began before the
            // deletion, what it makes has the deleted text too, and must be merged again.
            let merging = self.with_writer(|writer| writer.merge(&[segment.id()]))?;
            if let Err(error) = merging.wait() {
                tracing::debug!(%error, "a part of the text index was not rewritten");
                rewritten = false;
            }
        }
        // Searches must no longer use the old files either.
        self.reader.reload()?;
        Ok(self.replaced_files_go()? && rewritten)
    }

    /// Deletes the files of segments that were replaced. Returns whether all are gone.
    fn replaced_files_go(&self) -> Result<bool, IndexError> {
        let waiting = self.unused_files()?;
        let end = Instant::now() + UNTIL_DELETED;
        loop {
            // A search that began before can keep some for a moment.
            self.with_writer(|writer| writer.garbage_collect_files())?.wait()?;
            if self.unused_files()?.is_disjoint(&waiting) {
                return Ok(true);
            }
            if Instant::now() > end {
                return Ok(false);
            }
            sleep(PAUSE);
        }
    }

    /// The files of segments that no search can use. Those that are only being written
    /// are among them until they are committed.
    fn unused_files(&self) -> Result<HashSet<PathBuf>, IndexError> {
        let mut files = self.index.directory().list_managed_files();
        let used = self.index.searchable_segment_ids()?;
        let used: HashSet<_> = used.iter().map(SegmentId::uuid_string).collect();
        files.retain(|file| {
            let name = file.to_str().and_then(|name| name.split('.').next()).unwrap_or_default();
            SegmentId::from_uuid_string(name).is_ok() && !used.contains(name)
        });
        Ok(files)
    }

    fn document(&self, update: &Update<'_>, document: &Document<'_>) -> TantivyDocument {
        let Fields { event, scope, exact, roots, .. } = self.fields;
        let Update { tenant, event_id, .. } = *update;
        let words = split(document.text);
        let (id_high, id_low) = event_id.as_u64_pair();
        let mut fields = TantivyDocument::new();
        fields.add_u64(self.fields.digest, digest(tenant, document, &words));
        let term = |term: Term| term.value().as_str().unwrap_or_default().to_owned();
        fields.add_text(event, term(event_term(event, tenant, event_id)));
        fields.add_text(scope, term(scope_term(scope, tenant, document.layer, document.scope)));
        fields.add_pre_tokenized_text(exact, tokens(words.exact));
        fields.add_pre_tokenized_text(roots, tokens(words.roots));
        fields.add_u64(self.fields.revision, document.revision);
        fields.add_i64(self.fields.observed_at, document.observed_at.as_micros());
        fields.add_u64(self.fields.id_high, id_high);
        fields.add_u64(self.fields.id_low, id_low);
        fields
    }
}

#[cfg(test)]
mod tests;
