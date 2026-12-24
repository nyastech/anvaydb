#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anvay_core::{
    Action, CaptureRequest, Content, Fingerprint, Grant, JobError, JobPolicy, Modality, Principal,
    ScopePath,
};
use anvay_storage::{Event, Identity, Job, JobState, QueueStats, Store};
use anvay_worker::{Options, Processor, Worker, now};
use tempfile::{TempDir, tempdir};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const SCOPE: &str = "org:demo/ws:a";

/// Short times, so that expired leases and retries take a moment, not minutes.
const FAST: Options = Options {
    policy: JobPolicy {
        lease: Duration::from_millis(800),
        max_attempts: 8,
        first_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(100),
    },
    concurrency: 8,
    poll: Duration::from_millis(5),
    grace: Duration::from_secs(5),
};

fn request(text: &str) -> CaptureRequest {
    CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: Content::Text { text: text.into() },
        observed_at: now(),
        labels: vec![],
        idempotency_key: Some(text.into()),
    }
}

fn store() -> (TempDir, Arc<Store>, Identity) {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path(), anvay_storage::Options::default()).unwrap();
    let actor = Principal::parse("agent:one").unwrap();
    let grants = [Action::Capture, Action::Lookup].map(|action| Grant {
        principal: actor.clone(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    });
    store.provision(Uuid::from_u128(1), &actor, "token", &grants).unwrap();
    let caller = store.authenticate("token", now()).unwrap();
    (dir, Arc::new(store), caller)
}

fn capture(store: &Store, caller: &Identity, text: &str) -> Uuid {
    store.capture(caller, &request(text), now).unwrap().event_id
}

fn job(store: &Store, caller: &Identity, event_id: Uuid) -> Job {
    store.job_status(caller, event_id, now).unwrap().unwrap()
}

async fn until(limit: Duration, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "{what} took too long");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Fails, panics or hangs depending on the event's text.
struct Moody;

impl Processor for Moody {
    const VERSION: u32 = 1;

    async fn process(&self, event: Event) -> Result<Fingerprint, JobError> {
        match &event.request.content {
            Content::Text { text } if text.starts_with("panic") => panic!("injected"),
            Content::Text { text } if text.starts_with("hang") => pending().await,
            _ => Ok(event.request.fingerprint().unwrap()),
        }
    }
}

#[tokio::test]
async fn v04_15_a_panic_or_a_hang_costs_one_attempt_and_stops_nothing_else() {
    let (_dir, store, caller) = store();
    let policy = JobPolicy {
        max_attempts: 2,
        first_delay: Duration::from_secs(60),
        max_delay: Duration::from_secs(60),
        ..FAST.policy
    };
    let bad = ["panic", "hang"].map(|text| capture(&store, &caller, text));
    // Two places, both taken by the bad jobs at first.
    let options = Options { policy, concurrency: 2, ..FAST };
    let worker = Worker::start(Arc::clone(&store), Moody, options).await.unwrap();
    let good: Vec<Uuid> = (0..20).map(|n| capture(&store, &caller, &format!("good {n}"))).collect();
    let is_done = |id: &Uuid| matches!(job(&store, &caller, *id).state, JobState::Done { .. });
    until(Duration::from_secs(20), "processing", || {
        store.queue_stats(now()).unwrap().delayed == 2 && good.iter().all(is_done)
    })
    .await;
    // The next attempt is far off, so exactly one was used.
    let [crashed, hung] = bad.map(|id| job(&store, &caller, id));
    assert_eq!((crashed.attempts, crashed.error), (1, Some(JobError::Crashed)));
    assert_eq!((hung.attempts, hung.error), (1, Some(JobError::Timeout)));
    assert_eq!(worker.counters().totals().rejected, 0, "the hang ended before its lease did");
    worker.stop().await;
}

/// Fails some attempts, chosen by the event, and counts them all.
#[derive(Default)]
struct Flaky(Mutex<HashMap<Uuid, u32>>);

impl Flaky {
    fn next_attempt(&self, event_id: Uuid) -> u32 {
        *self.0.lock().unwrap().entry(event_id).and_modify(|count| *count += 1).or_insert(1)
    }
}

struct Shared(Arc<Flaky>);

impl Processor for Shared {
    const VERSION: u32 = 1;

    #[allow(clippy::unused_async_trait_impl)] // Nothing here needs to wait.
    async fn process(&self, event: Event) -> Result<Fingerprint, JobError> {
        let attempt = self.0.next_attempt(event.event_id);
        match (event.sequence % 100, attempt) {
            (0..20, 1) | (0..5, 2) => Err(JobError::Unavailable),
            (20..22, 1) => panic!("injected"),
            _ => Ok(event.request.fingerprint().unwrap()),
        }
    }
}

fn fill(store: &Store, caller: &Identity, count: usize) -> Vec<(Uuid, Fingerprint)> {
    let one = |n| {
        let request = request(&format!("event {n}"));
        let captured = store.capture(caller, &request, now).unwrap();
        (captured.event_id, request.fingerprint().unwrap())
    };
    (0..count).map(one).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn v04_14_ten_thousand_jobs_drain_despite_failures_and_lost_workers() {
    let (_dir, store, caller) = store();
    let events = fill(&store, &caller, 10_000);
    let flaky = Arc::new(Flaky::default());
    let start = || Worker::start(Arc::clone(&store), Shared(Arc::clone(&flaky)), FAST);
    for _ in 0..3 {
        let worker = start().await.unwrap();
        let counters = worker.counters();
        until(Duration::from_secs(20), "a start", || counters.totals().completed >= 100).await;
        drop(worker); // Like a crash, with jobs in hand.
    }
    let worker = start().await.unwrap();
    until(Duration::from_secs(120), "the backlog", || {
        store.queue_stats(now()).unwrap() == QueueStats::default()
    })
    .await;
    worker.stop().await;
    let calls = flaky.0.lock().unwrap();
    for (event_id, expected) in events {
        let job = job(&store, &caller, event_id);
        assert!(matches!(job.state, JobState::Done { result, .. } if result == expected));
        assert!((1..=FAST.policy.max_attempts).contains(&job.attempts));
        assert!(calls[&event_id] <= job.attempts, "the processor ran without a claim");
    }
    drop(calls);
    assert_eq!(store.record_counts(caller.tenant()).unwrap().jobs, 10_000);
}

#[tokio::test]
async fn stopping_releases_jobs_that_do_not_finish_in_time() {
    let (_dir, store, caller) = store();
    let hung = capture(&store, &caller, "hang");
    let grace = Duration::from_millis(200);
    let options = Options { policy: JobPolicy::default(), grace, ..FAST };
    let worker = Worker::start(Arc::clone(&store), Moody, options).await.unwrap();
    until(Duration::from_secs(10), "a claim", || job(&store, &caller, hung).attempts == 1).await;
    let counters = worker.counters();
    worker.stop().await;
    let released = job(&store, &caller, hung);
    assert!(matches!(released.state, JobState::Pending { .. }));
    assert_eq!((released.attempts, released.error), (0, None));
    assert_eq!(counters.totals().released, 1);
    assert!(store.has_due_job(now(), &JobPolicy::default()));
}

/// Takes longer than the time between two polls.
struct Slow;

impl Processor for Slow {
    const VERSION: u32 = 1;

    async fn process(&self, event: Event) -> Result<Fingerprint, JobError> {
        sleep(Duration::from_millis(300)).await;
        Ok(event.request.fingerprint().unwrap())
    }
}

#[tokio::test]
async fn a_backlog_of_slow_jobs_keeps_every_place_busy() {
    let (_dir, store, caller) = store();
    for n in 0..10 {
        capture(&store, &caller, &format!("slow {n}"));
    }
    let options = Options { concurrency: 2, ..Options::default() };
    let started = Instant::now();
    let worker = Worker::start(Arc::clone(&store), Slow, options).await.unwrap();
    let empty = || store.queue_stats(now()).unwrap() == QueueStats::default();
    until(Duration::from_secs(20), "the backlog", empty).await;
    // Five rounds of 300 ms. Waiting for a poll in each made it 3 s.
    let took = started.elapsed();
    assert!(took < Duration::from_millis(2_400), "{took:?}");
    worker.stop().await;
}
