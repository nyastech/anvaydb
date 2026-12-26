//! V08a: whether beliefs help to decide, on the frozen split.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anvay_core::{Modality, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

use crate::server::{Server, paced};
use crate::split::{self, Lesson, Question, Says};
use crate::{Args, Result, data};

/// Both kinds of recall get as many bytes and may return as many items.
const CONTEXT_BYTES: usize = 4_096;
/// Of 4, 6, 10, 16 and 25, this limit gives recalls of events the fewest repeated
/// rejections. With more, each text is cut before it says what was decided. It was chosen
/// on these questions, which can only favour events.
const MOST: usize = 10;
/// Not a load test: only the answers count.
const PER_SECOND: u32 = 200;
const SHORT_QUESTIONS: usize = 200;

/// Whether the rule proposed the subject, with each kind of recall.
#[derive(Serialize)]
pub struct Decided {
    #[serde(skip)]
    question: Question,
    by_events: bool,
    by_beliefs: bool,
}

fn fill(dir: &Path, lessons: &[Lesson]) -> Result<()> {
    let (store, callers) = data::store(dir)?;
    for (number, lesson) in lessons.iter().enumerate() {
        let content = anvay_core::Content::Json { data: lesson.content.clone() };
        let mut request = data::request(content, lesson.workspace, i64::try_from(number)?)?;
        if !lesson.is_review {
            request.modality = Modality::Observation;
        }
        let caller = data::caller(&callers, lesson.workspace)?;
        store.capture(caller, &request, || Timestamp::from_micros(0))?;
    }
    Ok(())
}

async fn told(
    server: &Server, question: &Question, layer: &str, read: fn(&Value) -> Option<Says>,
) -> Result<Vec<Says>> {
    let campaign: Vec<&str> = question.campaign.values().map(String::as_str).collect();
    let body = json!({
        "scope": data::scope(question.workspace),
        "query": format!("{} {}", question.subject, campaign.join(" ")),
        "campaign": question.campaign,
        "include": [layer],
        "budgets": { "per_layer_limits": { layer: MOST }, "max_text_bytes": CONTEXT_BYTES },
    });
    let response = server.post(question.workspace, "/v1/recall", &body).await?;
    if response.status() != 200 {
        return Err(format!("a recall returned {}", response.status()).into());
    }
    let answer: Value = response.json().await?;
    let items = answer.pointer(&format!("/layers/{layer}")).and_then(Value::as_array);
    Ok(items.ok_or("the layer is missing")?.iter().filter_map(read).collect())
}

pub async fn run(args: &Args) -> Result<Vec<Decided>> {
    let (lessons, mut questions) = split::frozen()?;
    if !args.full {
        questions.truncate(SHORT_QUESTIONS);
    }
    let dir = tempfile::tempdir_in(&args.fill_dir)?;
    fill(dir.path(), &lessons)?;
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let questions = Arc::new(questions);
    let count = questions.len();
    let mut decided = paced(count, PER_SECOND, move |index, _| {
        let (server, questions) = (Arc::clone(&server), Arc::clone(&questions));
        async move {
            let question = questions.get(index).ok_or("no such question")?.clone();
            let events = told(&server, &question, "events", split::read_event).await?;
            let beliefs = told(&server, &question, "beliefs", split::read_belief).await?;
            let by_events = split::proposes(&question, &events);
            let by_beliefs = split::proposes(&question, &beliefs);
            Ok((index, Decided { question, by_events, by_beliefs }))
        }
    })
    .await?;
    decided.sort_by_key(|(index, _)| *index);
    Ok(decided.into_iter().map(|(_, decided)| decided).collect())
}

/// A question counts for a rate if `of` holds, and adds to it if `hit` holds as well.
struct Rate {
    of: fn(&Question, bool) -> bool,
    hit: fn(&Question, bool) -> bool,
}

/// Of the proposed subjects, those that reviewers reject in such a campaign.
const REPEATED: Rate = Rate { of: |_, proposed| proposed, hit: |question, _| question.rejected };
/// Of the subjects that are fine in this campaign, those that were not proposed.
const AVOIDED: Rate = Rate { of: |question, _| !question.rejected, hit: |_, proposed| !proposed };

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Change {
    pub by_events: f64,
    pub by_beliefs: f64,
    /// The upper end of the 95% confidence interval of the change.
    pub upper: f64,
}

/// The change of a ratio of sums, linearized. The questions of one workspace share
/// reviewers and events, so they count as one observation.
fn change(decided: &[Decided], rate: &Rate) -> Change {
    let share = |by: fn(&Decided) -> bool| {
        let counted = decided.iter().filter(|d| (rate.of)(&d.question, by(d)));
        let (mut all, mut hits) = (0.0, 0.0);
        for each in counted {
            all += 1.0;
            hits += f64::from(u8::from((rate.hit)(&each.question, by(each))));
        }
        (hits / all, all)
    };
    let (by_events, events) = share(|d| d.by_events);
    let (by_beliefs, beliefs) = share(|d| d.by_beliefs);
    let mut groups: BTreeMap<usize, f64> = BTreeMap::new();
    for each in decided {
        let part = |proposed: bool, share: f64, all: f64| {
            let hit = f64::from(u8::from((rate.hit)(&each.question, proposed)));
            if (rate.of)(&each.question, proposed) { (hit - share) / all } else { 0.0 }
        };
        *groups.entry(each.question.workspace).or_default() +=
            part(each.by_beliefs, by_beliefs, beliefs) - part(each.by_events, by_events, events);
    }
    #[allow(clippy::cast_precision_loss)]
    let count = groups.len() as f64;
    let square: f64 = groups.values().map(|value| value * value).sum();
    let error = (square * count / (count - 1.0)).sqrt();
    Change { by_events, by_beliefs, upper: 1.96f64.mul_add(error, by_beliefs - by_events) }
}

/// The repeated rejections and the wrongly avoided subjects.
pub fn changes(decided: &[Decided]) -> [Change; 2] {
    [REPEATED, AVOIDED].map(|rate| change(decided, &rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_that_of_the_shares_and_wider_than_nothing() {
        let decided = |workspace, rejected, by_events, by_beliefs| {
            let (subject, campaign) = (String::new(), BTreeMap::new());
            let question = Question { workspace, subject, campaign, rejected };
            Decided { question, by_events, by_beliefs }
        };
        let all = [
            decided(0, true, true, false),
            decided(0, false, true, true),
            decided(1, true, true, true),
            decided(1, false, false, true),
        ];
        let close = |left: f64, right: f64| assert!((left - right).abs() < 1e-9, "{left} {right}");
        let [repeated, avoided] = changes(&all);
        close(repeated.by_events, 2.0 / 3.0);
        close(repeated.by_beliefs, 1.0 / 3.0);
        // Workspace 0 adds -1/9 for beliefs and -1/9 for events, and workspace 1 the rest.
        close(repeated.upper, -1.0 / 3.0);
        close(avoided.by_events, 0.5);
        close(avoided.by_beliefs, 0.0);
        close(avoided.upper, 1.96f64.mul_add(0.5, -0.5));
    }
}
