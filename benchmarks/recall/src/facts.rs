//! V07: corrections and questions arriving together on a store full of facts.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_core::{
    Action, Cardinality, Claim, Correction, Grant, Principal, ScopePath, Span, Timestamp,
};
use anvay_storage::{FactChange, FactRequest, Identity, Store};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::data::{self, Random, TENANTS, WORKSPACES};
use crate::server::{CLIENTS, Server, paced};
use crate::{Args, Result, SEED, Times, copy_to_disk, median};

/// Of these, one in five is a correction.
const REQUESTS_PER_SECOND: u32 = 25;
const DAY: i64 = 86_400_000_000;
/// 2020-01-01. Revision n holds from day n on, and is recorded on day n.
const START: i64 = 1_577_836_800_000_000;

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    claims: usize,
    scopes: usize,
    clients: usize,
    most_versions: usize,
    questions: usize,
    question: Times,
    corrections: usize,
    correction: Times,
    /// Corrected claims that were asked about afterwards. Not timed.
    read_back: usize,
    /// Refused requests, and answers with another value than expected.
    errors: usize,
    /// Values from another workspace or tenant.
    unauthorized: usize,
    peak_rss_kib: u64,
}

enum Done {
    Correction { time: Duration, number: usize, correct: bool },
    Question { time: Duration, correct: bool, foreign: bool },
}

/// How often a claim was changed. Most only once.
const fn revisions(number: usize) -> usize {
    if number.is_multiple_of(1_000) {
        100
    } else if number.is_multiple_of(100) {
        10
    } else {
        1
    }
}

const fn workspace(number: usize) -> usize {
    // Spreads the claims with many versions too.
    (number + number / 1_000) % WORKSPACES
}

fn day(number: usize) -> Result<Timestamp> {
    Ok(Timestamp::from_micros(START + i64::try_from(number)? * DAY))
}

fn value(number: usize, revision: usize) -> String {
    format!("r{revision} {}", data::marker(workspace(number)))
}

fn change(number: usize, revision: usize) -> Result<FactRequest> {
    let value = json!(value(number, revision));
    let valid = Span { from: day(revision)?, to: None };
    let change = if revision == 1 {
        FactChange::Record { value, valid, verified: true, cardinality: Cardinality::One }
    } else {
        let correction = Correction { value: Some(value), valid, replaces: None };
        FactChange::Correct { correction, based_on: revision as u64 - 1 }
    };
    Ok(FactRequest {
        scope: ScopePath::parse(&data::scope(workspace(number)))?,
        claim: Claim {
            subject: format!("claim {number}"),
            predicate: "state".into(),
            qualifiers: [].into(),
        },
        change,
        sources: Vec::new(),
        reason: None,
        idempotency_key: None,
    })
}

fn grant_all(store: &Store, callers: &[Identity]) -> Result<()> {
    for workspace in 0..WORKSPACES {
        let grant = Grant {
            principal: Principal::parse("agent:bench")?,
            scope: ScopePath::parse(&data::scope(workspace))?,
            action: Action::Decide,
            expires_at: None,
            revoked: false,
        };
        store.put_grant(data::caller(callers, workspace)?.tenant(), &grant)?;
    }
    Ok(())
}

async fn fill(program: &Path, dir: &Path, claims: usize) -> Result<()> {
    let (store, callers) = data::store(dir)?;
    grant_all(&store, &callers)?;
    for number in 0..claims {
        for revision in 1..=revisions(number) {
            let recorded = day(revision)?;
            let caller = data::caller(&callers, workspace(number))?;
            store.change_fact(caller, &change(number, revision)?, || recorded)?;
        }
    }
    drop(store);
    Server::start(program, dir)?.wait_searchable().await
}

/// Changes every claim at most once, so that its revision is known.
async fn correct(server: &Server, number: usize, due: Instant) -> Result<Done> {
    let last = revisions(number);
    let body = json!({
        "scope": data::scope(workspace(number)),
        "subject": format!("claim {number}"),
        "predicate": "state",
        "value": value(number, last + 1),
        "valid": { "from": day(last + 1)?.to_rfc3339()? },
        "based_on": last,
    });
    let status = server.post(workspace(number), "/v1/facts/correct", &body).await?.status();
    Ok(Done::Correction { time: due.elapsed(), number, correct: status == 201 })
}

async fn asked(server: &Server, random: &mut Random, claims: usize, due: Instant) -> Result<Done> {
    // Half of the questions are about claims with a history.
    let any = random.below(claims);
    let number = if random.below(2) == 0 { any } else { any / 100 * 100 };
    let last = revisions(number);
    let (valid, known) = (1 + random.below(last), 1 + random.below(last));
    let times = json!({
        "valid_at": day(valid)?.to_rfc3339()?,
        "known_at": day(known)?.to_rfc3339()?,
    });
    let (correct, foreign) = ask(server, number, times, valid.min(known)).await?;
    Ok(Done::Question { time: due.elapsed(), correct, foreign })
}

/// Whether the answer is this revision's value alone, and whether any is foreign.
async fn ask(
    server: &Server, number: usize, times: Value, revision: usize,
) -> Result<(bool, bool)> {
    let mut body = times;
    if let Some(body) = body.as_object_mut() {
        body.insert("scope".into(), data::scope(workspace(number)).into());
        body.insert("subject".into(), format!("claim {number}").into());
    }
    let response = server.post(workspace(number), "/v1/facts/ask", &body).await?;
    let answer: Value = response.json().await?;
    let mut values = Vec::new();
    for claim in answer.get("claims").and_then(Value::as_array).into_iter().flatten() {
        for version in claim.get("versions").and_then(Value::as_array).into_iter().flatten() {
            values.push(version.get("value").and_then(Value::as_str).unwrap_or_default());
        }
    }
    let marker = data::marker(workspace(number));
    let foreign = values.iter().any(|value| !value.ends_with(&marker));
    Ok((values == [value(number, revision).as_str()], foreign))
}

fn summarize(run: usize, claims: usize, done: Vec<Done>, peak_rss_kib: u64) -> Measurement {
    let (mut questions, mut corrections) = (Vec::new(), Vec::new());
    let [mut errors, mut unauthorized] = [0; 2];
    for request in done {
        match request {
            Done::Correction { time, correct, .. } => {
                corrections.push(time);
                errors += usize::from(!correct);
            }
            Done::Question { time, correct, foreign } => {
                questions.push(time);
                errors += usize::from(!correct);
                unauthorized += usize::from(foreign);
            }
        }
    }
    Measurement {
        run,
        claims,
        scopes: WORKSPACES,
        clients: CLIENTS,
        most_versions: (0..claims).map(revisions).max().unwrap_or(0),
        questions: questions.len(),
        question: Times::of(questions),
        corrections: corrections.len(),
        correction: Times::of(corrections),
        read_back: 0,
        errors,
        unauthorized,
        peak_rss_kib,
    }
}

async fn measure(
    args: &Args, filled: &Path, run: usize, claims: usize, requests: usize,
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let (shared, seed) = (Arc::clone(&server), SEED + 700 + run as u64);
    let done = paced(requests, REQUESTS_PER_SECOND, move |index, due| {
        let server = Arc::clone(&shared);
        async move {
            if index % 5 == 4 {
                // A prime step, so that no claim comes twice.
                return correct(&server, index / 5 * 197 % claims, due).await;
            }
            let mut random = Random::new(seed ^ (index as u64) << 20);
            asked(&server, &mut random, claims, due).await
        }
    })
    .await?;
    let mut corrected = Vec::new();
    for request in &done {
        if let Done::Correction { number, .. } = request {
            corrected.push(*number);
        }
    }
    let mut measured = summarize(run, claims, done, server.peak_rss_kib()?);
    for number in corrected {
        // What is known now, and what was known on the last day before.
        let last = revisions(number);
        let (now, before) = (json!({}), json!({ "known_at": day(last)?.to_rfc3339()? }));
        for (times, revision) in [(now, last + 1), (before, last)] {
            let (correct, foreign) = ask(&server, number, times, revision).await?;
            measured.errors += usize::from(!correct);
            measured.unauthorized += usize::from(foreign);
        }
        measured.read_back += 1;
    }
    Ok(measured)
}

pub async fn run(args: &Args, results: &mut Vec<Measurement>) -> Result<()> {
    // Every scope and tenant is used in both.
    let (runs, claims, requests) = if args.full { (5, 100_000, 2_500) } else { (1, 4_000, 250) };
    debug_assert!(claims > WORKSPACES * TENANTS);
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    fill(&args.server, filled.path(), claims).await?;
    for run in 0..runs {
        results.push(measure(args, filled.path(), run, claims, requests).await?);
    }
    Ok(())
}

pub fn metrics(results: &[Measurement]) -> Value {
    json!({
        "fact_runs": results.len(),
        "questions": results.iter().map(|run| run.questions).sum::<usize>(),
        "question_p95_ms": median(results.iter().map(|run| run.question.p95)),
        "correction_p95_ms": median(results.iter().map(|run| run.correction.p95)),
        "fact_errors": results.iter().map(|run| run.errors).sum::<usize>(),
        "unauthorized_results": results.iter().map(|run| run.unauthorized).sum::<usize>(),
    })
}
