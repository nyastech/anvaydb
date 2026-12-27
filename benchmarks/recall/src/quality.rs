//! Compares hybrid recall with the frozen results of text search.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anvay_core::{ScopePath, Timestamp};
use anvay_index::{Progress, TextIndex};
use anvay_recall::{Meaning, Question, Recall};
use anvay_storage::{
    Embedded, Identity, Options, Store, UnitVector, VectorSet, VectorSpace, VectorUpdate,
};
use serde::Serialize;
use uuid::Uuid;

use crate::frozen::{self, Kind, Query, TOP, recall};
use crate::provider::{add, direction};
use crate::{Result, data};

const DIMENSION: usize = 256;
/// Common words say less about a text than the name of its topic.
const COMMON: f32 = 0.3;
/// How far apart the words for one topic are, against what they share.
const OWN: f32 = 0.5;
const NOW: Timestamp = Timestamp::from_micros(0);

/// Recall@10 for one query.
#[derive(Serialize)]
pub struct Compared {
    kind: Kind,
    text: f64,
    hybrid: f64,
    /// With vectors that have nothing to do with the texts.
    meaningless: f64,
}

#[derive(Serialize)]
pub struct Quality {
    pub queries: Vec<Compared>,
    /// Queries for which text search no longer gives the frozen results.
    pub lexical_changes: usize,
}

impl Quality {
    /// The lower end of the 95% confidence interval of the mean difference.
    #[allow(clippy::cast_precision_loss)]
    pub fn lower_bound(&self) -> f64 {
        let differences: Vec<f64> = self.queries.iter().map(|q| q.hybrid - q.text).collect();
        let count = differences.len() as f64;
        let mean = differences.iter().sum::<f64>() / count;
        let square = differences.iter().map(|d| (d - mean).powi(2)).sum::<f64>();
        1.96f64.mul_add(-(square / (count - 1.0) / count).sqrt(), mean)
    }
}

/// Words for the same topic are close, as with a real model, but not equal.
fn embed(text: &str) -> Vec<f32> {
    let mut sum = vec![0.0; DIMENSION];
    for word in text.split_whitespace() {
        let own = direction(word, DIMENSION);
        if let Some(topic) = frozen::topic(word) {
            add(&mut sum, &direction(&format!("topic {topic}"), DIMENSION), 1.0);
            add(&mut sum, &own, OWN);
        } else {
            // A reference number is as telling as a topic.
            let common = !word.starts_with("ref");
            add(&mut sum, &own, if common { COMMON } else { 1.0 });
        }
    }
    sum
}

fn meaningless(text: &str) -> Vec<f32> {
    direction(&format!("noise {text}"), DIMENSION)
}

struct Fixture {
    store: Arc<Store>,
    recall: Recall,
    callers: Vec<Identity>,
    numbers: HashMap<Uuid, usize>,
}

impl Fixture {
    fn add_vectors(
        &self, name: &str, ids: &[(usize, Uuid, String)], embed: fn(&str) -> Vec<f32>,
    ) -> Result<VectorSet> {
        let space = VectorSpace { model: name.into(), version: "1".into(), dimension: DIMENSION };
        let set = self.store.vector_set(&space)?;
        for workspace in 0..data::TENANTS {
            let tenant = data::caller(&self.callers, workspace)?.tenant();
            let mut updates = Vec::new();
            for (_, id, text) in ids.iter().filter(|(other, ..)| data::tenant(*other) == workspace)
            {
                let vector = UnitVector::new(embed(text)).ok_or("no direction")?;
                let sequence = self.store.event_revision(tenant, *id)?.ok_or("no event")?;
                let embedded = Some((sequence, Embedded::Vector(vector)));
                updates.push(VectorUpdate { event_id: *id, embedded });
            }
            let position = self.store.newest_change(tenant)?;
            self.store.store_vectors(&set, tenant, position, &updates)?;
        }
        Ok(set)
    }

    fn ask(&self, query: &Query, meaning: Meaning<'_>) -> Result<Vec<usize>> {
        let caller = data::caller(&self.callers, query.workspace)?;
        let scope = ScopePath::parse(&data::scope(query.workspace))?;
        let question = Question { meaning, limit: TOP, ..Question::new(&query.text) };
        let candidates = self.recall.search(caller, &scope, &question, || NOW)?;
        let pack = self.recall.deliver(caller, candidates, 0, || NOW)?;
        let number = |id| Ok(*self.numbers.get(id).ok_or("an unknown event was found")?);
        pack.events.iter().map(|found| number(&found.event_id)).collect()
    }
}

pub fn compare(dir: &Path) -> Result<Quality> {
    let dir = tempfile::tempdir_in(dir)?;
    let options = Options { vectors: true, ..Options::default() };
    // Creates the store for vectors. The next opening keeps that.
    drop(Store::open(dir.path(), options)?);
    let (events, frozen) = frozen::events_and_queries()?;
    let (store, callers) = data::store(dir.path())?;
    let store = Arc::new(store);
    let ids = frozen::capture_all(&store, &callers, &events)?;
    let index = Arc::new(TextIndex::open(Arc::clone(&store), dir.path()));
    while index.step()? != Progress::Idle {}
    let numbers = ids.iter().enumerate().map(|(number, (_, id, _))| (*id, number)).collect();
    let recall_ = Recall::new(Arc::clone(&store), index);
    let fixture = Fixture { store, recall: recall_, callers, numbers };
    let good = fixture.add_vectors("synthetic", &ids, embed)?;
    let noise = fixture.add_vectors("noise", &ids, meaningless)?;
    let mut quality = Quality { queries: Vec::new(), lexical_changes: 0 };
    for query in &frozen {
        let text = fixture.ask(query, Meaning::Off)?;
        quality.lexical_changes += usize::from(text != query.found);
        let with = |set: &VectorSet, numbers| -> Result<f64> {
            let vector = UnitVector::new(numbers).ok_or("no direction")?;
            let meaning = Meaning::Vector { set, query: &vector, minimum: 0.0 };
            Ok(recall(&query.relevant, &fixture.ask(query, meaning)?))
        };
        quality.queries.push(Compared {
            kind: query.kind,
            text: recall(&query.relevant, &query.found),
            hybrid: with(&good, embed(&query.text))?,
            meaningless: with(&noise, meaningless(&query.text))?,
        });
    }
    Ok(quality)
}
