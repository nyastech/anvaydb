//! Finds and orders the documents of one scope.

use std::collections::HashSet;

use anvay_core::ScopePath;
use tantivy::collector::{Count, TopDocs};
use tantivy::columnar::Column;
use tantivy::query::{
    Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery, Occur, Query, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, Score, Searcher, SegmentReader, Term};
use uuid::Uuid;

use crate::generation::scope_term;
use crate::{Generation, IndexError, Layer, split};

/// A form of a word counts for less than the word as written, which matches in
/// both fields.
const ROOT_WEIGHT: Score = 0.5;
/// The usual length of an event. A measured average would add work, and an
/// average over the whole index would depend on other tenants.
const USUAL_WORDS: u64 = 32;
/// Words beyond this many add time but hardly change the order.
const MAX_QUERY_WORDS: usize = 64;

/// An event or claim that may match. The store decides whether it still exists and may
/// be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub event_id: Uuid,
    pub revision: u64,
}

/// Statistics of one scope, so that nothing outside it affects the order.
struct ScopeStatistics<'a> {
    searcher: &'a Searcher,
    scope: Term,
    documents: u64,
}

fn having(term: Term, option: IndexRecordOption) -> Box<dyn Query> {
    Box::new(TermQuery::new(term, option))
}

impl Bm25StatisticsProvider for ScopeStatistics<'_> {
    fn total_num_tokens(&self, _field: Field) -> tantivy::Result<u64> {
        Ok(self.documents * USUAL_WORDS)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self.documents)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if *term == self.scope {
            return Ok(self.documents);
        }
        let both = [self.scope.clone(), term.clone()]
            .map(|term| (Occur::Must, having(term, IndexRecordOption::Basic)));
        let count = self.searcher.search(&BooleanQuery::new(both.into()), &Count)?;
        Ok(count as u64)
    }
}

/// Best first, then newest, then highest ID.
type Rank = (i64, i64, u64, u64);

struct Columns {
    observed_at: Column<i64>,
    id_high: Column<u64>,
    id_low: Column<u64>,
}

impl Columns {
    fn rank(&self, doc: DocId, score: Score) -> Rank {
        // Rounded, because the order in which a score is summed depends on how
        // the index happens to be divided into files.
        #[allow(clippy::cast_possible_truncation)]
        let score = (f64::from(score) * 1_000.0).round() as i64;
        let number = |column: &Column<u64>| column.first(doc).unwrap_or_default();
        let observed_at = self.observed_at.first(doc).unwrap_or(i64::MIN);
        (score, observed_at, number(&self.id_high), number(&self.id_low))
    }
}

/// In the order written, so that the end of a long query is what is left out.
fn first_different(words: Vec<String>) -> impl Iterator<Item = String> {
    let mut seen = HashSet::new();
    words.into_iter().filter(move |word| seen.insert(word.clone())).take(MAX_QUERY_WORDS)
}

impl Generation {
    /// Up to `limit` events of exactly this scope that share a word with `text`.
    ///
    /// # Errors
    /// Fails if the index cannot be read.
    pub fn search(
        &self, tenant: Uuid, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, IndexError> {
        self.search_layer(tenant, Layer::Events, scope, text, limit)
    }

    pub(crate) fn search_layer(
        &self, tenant: Uuid, layer: Layer, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, IndexError> {
        let fields = self.fields();
        let searcher = self.reader().searcher();
        let scope = scope_term(fields.scope, tenant, layer, scope);
        let in_scope = TermQuery::new(scope.clone(), IndexRecordOption::Basic);
        let documents = searcher.search(&in_scope, &Count)? as u64;
        let words = split(text);
        let terms = |field, words, weight| {
            first_different(words).map(move |word| {
                let term =
                    having(Term::from_field_text(field, &word), IndexRecordOption::WithFreqs);
                (Occur::Should, Box::new(BoostQuery::new(term, weight)) as Box<dyn Query>)
            })
        };
        let mut any: Vec<_> = terms(fields.exact, words.exact, 1.0).collect();
        any.extend(terms(fields.roots, words.roots, ROOT_WEIGHT));
        if any.is_empty() || documents == 0 || limit == 0 {
            return Ok(Vec::new());
        }
        let query = BooleanQuery::new(vec![
            (Occur::Must, Box::new(ConstScoreQuery::new(Box::new(in_scope), 0.0))),
            (Occur::Must, Box::new(BooleanQuery::new(any))),
        ]);
        let statistics = ScopeStatistics { searcher: &searcher, scope, documents };
        let best = TopDocs::with_limit(limit).tweak_score(columns);
        let found = searcher.search_with_statistics_provider(&query, &best, &statistics)?;
        found
            .into_iter()
            .map(|((_, _, high, low), address)| {
                let event_id = Uuid::from_u64_pair(high, low);
                if event_id.is_nil() {
                    return Err(IndexError::Damaged("an event ID is missing"));
                }
                let revisions = searcher.segment_reader(address.segment_ord).fast_fields();
                let revision = revisions.u64("revision")?.first(address.doc_id);
                let revision = revision.ok_or(IndexError::Damaged("a revision is missing"))?;
                Ok(Hit { event_id, revision })
            })
            .collect()
    }
}

/// A segment whose columns cannot be read gives every document a nil ID, since
/// this cannot return an error. The search then reports the damage.
fn columns(segment: &SegmentReader) -> impl Fn(DocId, Score) -> Rank + use<> {
    let fields = segment.fast_fields();
    let columns = (fields.i64("observed_at"), fields.u64("id_high"), fields.u64("id_low"));
    let columns = match columns {
        (Ok(observed_at), Ok(id_high), Ok(id_low)) => {
            Some(Columns { observed_at, id_high, id_low })
        }
        _ => None,
    };
    move |doc, score| columns.as_ref().map_or((i64::MAX, 0, 0, 0), |all| all.rank(doc, score))
}
