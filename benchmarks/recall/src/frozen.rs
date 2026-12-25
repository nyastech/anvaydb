//! V09b: a fixed set of events and queries with known answers, and what text
//! search found for them before vector search existed.
//!
//! Every event is about one or two topics. A topic has three different words, so
//! text search misses events that use another word than the query.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use anvay_core::{Content, ScopePath, Timestamp};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Identity, Store};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Result;
use crate::data::{self, Random, WORKSPACES};

const SEED: u64 = 20_261_225;
const EVENTS: usize = 10_000;
const QUERIES: usize = 2_000;
const TOPICS: usize = 400;
const FORMS: usize = 3;
const FROZEN: &str = include_str!("../frozen/text-search.jsonl");
/// How many results count.
pub const TOP: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The reference number of one event.
    Reference,
    /// A topic's word that the wanted event uses, among common words.
    SameWord,
    /// Another word for its topic.
    OtherWord,
}

const KINDS: [Kind; 4] = [Kind::Reference, Kind::SameWord, Kind::SameWord, Kind::OtherWord];

/// Events are numbered in the order of their capture.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub kind: Kind,
    pub workspace: usize,
    pub text: String,
    pub relevant: Vec<usize>,
    /// The first [`TOP`] results of text search.
    pub found: Vec<usize>,
}

pub struct Event {
    workspace: usize,
    /// Each topic with the form of its word in the text.
    topics: Vec<(usize, usize)>,
    reference: String,
    text: String,
}

fn topic_word(topic: usize, form: usize) -> String {
    data::word(data::VOCABULARY + topic * FORMS + form)
}

fn events(random: &mut Random) -> Vec<Event> {
    let mut events = Vec::with_capacity(EVENTS);
    for number in 0..EVENTS {
        let workspace = random.skewed(WORKSPACES);
        let count = 1 + random.below(2);
        let topics: Vec<_> =
            (0..count).map(|_| (random.below(TOPICS), random.below(FORMS))).collect();
        let reference = format!("ref{number}q{}", random.below(10_000));
        let filler = 5 + random.below(20);
        let mut words = vec![reference.clone(), data::words(random, filler)];
        words.extend(topics.iter().map(|(topic, form)| topic_word(*topic, *form)));
        events.push(Event { workspace, topics, reference, text: words.join(" ") });
    }
    events
}

fn query(random: &mut Random, events: &[Event], kind: Kind) -> Result<Query> {
    let wanted = random.below(events.len());
    let event = events.get(wanted).ok_or("no event")?;
    let (topic, form) = *event.topics.first().ok_or("no topic")?;
    let form = match kind {
        Kind::OtherWord => (form + 1 + random.below(FORMS - 1)) % FORMS,
        _ => form,
    };
    let (text, relevant) = if kind == Kind::Reference {
        (event.reference.clone(), vec![wanted])
    } else {
        let about = |other: &Event| {
            other.workspace == event.workspace && other.topics.iter().any(|(t, _)| *t == topic)
        };
        let relevant = events.iter().enumerate().filter(|(_, other)| about(other));
        let text = format!("{} {}", data::words(random, 2), topic_word(topic, form));
        (text, relevant.map(|(number, _)| number).collect())
    };
    Ok(Query { kind, workspace: event.workspace, text, relevant, found: Vec::new() })
}

/// The topic that a word names, if any.
pub fn topic(word: &str) -> Option<usize> {
    static TOPIC_WORDS: LazyLock<HashMap<String, usize>> = LazyLock::new(|| {
        let forms = |topic| (0..FORMS).map(move |form| (topic_word(topic, form), topic));
        (0..TOPICS).flat_map(forms).collect()
    });
    TOPIC_WORDS.get(word).copied()
}

/// The events, and the frozen queries with what text search found for them.
pub fn events_and_queries() -> Result<(Vec<Event>, Vec<Query>)> {
    let queries =
        FROZEN.lines().map(serde_json::from_str).collect::<std::result::Result<_, _>>()?;
    Ok((events(&mut Random::new(SEED)), queries))
}

/// Stores the events in order, and returns the workspace, ID and text of each.
pub fn capture_all(
    store: &Store, callers: &[Identity], events: &[Event],
) -> Result<Vec<(usize, Uuid, String)>> {
    let mut stored = Vec::with_capacity(events.len());
    for (number, event) in events.iter().enumerate() {
        let content = Content::Text { text: event.text.clone() };
        // Every event has its own second, which settles ties.
        let request = data::request(content, event.workspace, i64::try_from(number)?)?;
        let caller = data::caller(callers, event.workspace)?;
        let captured = store.capture(caller, &request, || Timestamp::from_micros(0))?;
        stored.push((event.workspace, captured.event_id, event.text.clone()));
    }
    Ok(stored)
}

/// Captures the events into a new store and answers every query by text search.
pub fn build(dir: &Path) -> Result<Vec<Query>> {
    let mut random = Random::new(SEED);
    let events = events(&mut random);
    let (store, callers) = data::store(dir)?;
    let store: Arc<Store> = Arc::new(store);
    let stored = capture_all(&store, &callers, &events)?;
    let numbers: HashMap<Uuid, usize> =
        stored.iter().enumerate().map(|(number, (_, id, _))| (*id, number)).collect();
    let index = TextIndex::open(Arc::clone(&store), dir);
    while index.step()? != Progress::Idle {}
    let kinds = KINDS.iter().cycle().take(QUERIES);
    let queries = kinds.map(|kind| {
        let mut query = query(&mut random, &events, *kind)?;
        let tenant = data::caller(&callers, query.workspace)?.tenant();
        let scope = ScopePath::parse(&data::scope(query.workspace))?;
        for hit in index.search(tenant, &scope, &query.text, TOP)? {
            query.found.push(*numbers.get(&hit.event_id).ok_or("an unknown event was found")?);
        }
        Ok(query)
    });
    queries.collect()
}

/// The share of the wanted events among the first [`TOP`] results.
#[allow(clippy::cast_precision_loss)]
pub fn recall(relevant: &[usize], found: &[usize]) -> f64 {
    let hits = found.iter().take(TOP).filter(|number| relevant.contains(number)).count();
    hits as f64 / relevant.len().clamp(1, TOP) as f64
}

/// One query per line, so that a change shows which one it affects.
pub fn write(queries: &[Query], mut out: impl Write) -> Result<()> {
    for query in queries {
        writeln!(out, "{}", serde_json::to_string(query)?)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn v09b_11_text_search_still_gives_the_frozen_results() {
        let frozen: Vec<Query> =
            FROZEN.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(frozen.len(), QUERIES);
        let dir = tempfile::tempdir().unwrap();
        for (now, then) in build(dir.path()).unwrap().iter().zip(&frozen) {
            assert_eq!(now, then);
        }
    }

    #[test]
    fn recall_counts_wanted_events_among_the_first_ten() {
        let eq = |left: f64, right: f64| assert!((left - right).abs() < 1e-9, "{left} {right}");
        eq(recall(&[1], &[3, 1]), 1.0);
        eq(recall(&[1, 2], &[2]), 0.5);
        let many: Vec<usize> = (0..20).collect();
        eq(recall(&many, &many), 1.0);
        eq(recall(&[10], &many), 0.0);
    }
}
