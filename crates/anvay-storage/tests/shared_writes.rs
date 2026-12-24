//! Job updates that travel in a capture's write.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anvay_core::{CaptureRequest, JobError, JobPolicy, Timestamp};
use anvay_storage::{
    Exchange, ExchangeRequest, FaultPoint, Finished, Identity, JobState, Lease, Options, Outcome,
    QueueStats, Store, StoreError,
};
use support::{NOW, login, open, request, tenant_with_access};
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const WORKER: Uuid = Uuid::from_u128(1);

fn numbered(key: usize) -> CaptureRequest {
    CaptureRequest { idempotency_key: Some(format!("key-{key}")), ..request("Rejected.") }
}

/// Counts commits, and fails at the chosen point.
struct Faulty {
    store: Arc<Store>,
    commits: Arc<AtomicUsize>,
    fail_at: Arc<Mutex<Option<FaultPoint>>>,
}

fn faulty(dir: &Path) -> Faulty {
    let (commits, fail_at) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None)));
    let (count, failing) = (Arc::clone(&commits), Arc::clone(&fail_at));
    let hook = move |point| {
        if point == FaultPoint::BeforeCommit {
            count.fetch_add(1, Ordering::SeqCst);
        }
        if *failing.lock().unwrap() == Some(point) {
            return Err(StoreError::Inconsistent("injected"));
        }
        Ok(())
    };
    let store = Arc::new(
        Store::open(dir, Options { fault: Some(Box::new(hook)), ..Options::default() }).unwrap(),
    );
    Faulty { store, commits, fail_at }
}

/// A closed store with one captured event.
fn one_event() -> (TempDir, Identity, Uuid) {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let event_id = store.capture(&caller, &numbered(0), || NOW).unwrap().event_id;
    (dir, caller, event_id)
}

fn exchange(finished: Vec<Finished>, claim: usize) -> ExchangeRequest {
    ExchangeRequest { worker: WORKER, finished, claim, policy: JobPolicy::default() }
}

/// Sends an exchange that waits for a capture, and returns once it is waiting.
fn waiting(
    store: &Arc<Store>, request: ExchangeRequest,
) -> JoinHandle<Result<Exchange, StoreError>> {
    let shared = Arc::clone(store);
    let sent = std::thread::spawn(move || {
        shared.exchange_shared(&request, Duration::from_secs(20), || NOW)
    });
    std::thread::sleep(Duration::from_millis(200));
    sent
}

fn claim(store: &Store, now: Timestamp) -> Lease {
    store.exchange(WORKER, &[], 1, &JobPolicy::default(), || now).unwrap().claimed[0]
}

#[test]
fn a_waiting_claim_costs_no_write_of_its_own() {
    let (dir, caller, event_id) = one_event();
    let Faulty { store, commits, .. } = faulty(dir.path());

    // Nobody else writes, so in the end the worker does.
    let alone = store.exchange_shared(&exchange(vec![], 1), Duration::from_millis(20), || NOW);
    let lease = alone.unwrap().claimed[0];
    assert_eq!((lease.event_id, commits.load(Ordering::SeqCst)), (event_id, 1));
    let release = [Finished { lease, outcome: Outcome::Release }];
    store.exchange(WORKER, &release, 0, &JobPolicy::default(), || NOW).unwrap();

    let before = commits.load(Ordering::SeqCst);
    let sent = waiting(&store, exchange(vec![], 8));
    store.capture(&caller, &numbered(1), || NOW).unwrap();
    let claimed = sent.join().unwrap().unwrap().claimed;
    assert_eq!((claimed.len(), claimed[0].event_id), (1, event_id));
    assert_eq!(commits.load(Ordering::SeqCst), before + 1);
    let expected = QueueStats { ready: 1, leased: 1, oldest: Some(NOW), ..QueueStats::default() };
    assert_eq!(store.queue_stats(NOW).unwrap(), expected);
    drop(store);
    assert_eq!(open(dir.path()).queue_stats(NOW).unwrap(), expected);
}

/// Sends `outcome` in a capture's write that fails at `point`, and returns the
/// job as the next start finds it.
fn carried(point: FaultPoint, outcome: Option<Outcome>) -> (JobState, usize) {
    let (dir, caller, event_id) = one_event();
    let Faulty { store, fail_at, .. } = faulty(dir.path());
    let finished = outcome.map(|outcome| Finished { lease: claim(&store, NOW), outcome });
    let request = exchange(finished.into_iter().collect(), usize::from(outcome.is_none()));
    let sent = waiting(&store, request);
    *fail_at.lock().unwrap() = Some(point);
    assert!(store.capture(&caller, &numbered(1), || NOW).is_err());
    assert!(sent.join().unwrap().is_err(), "the worker must learn that the write failed");
    assert!(!store.is_writable());
    drop(store);
    let store = open(dir.path());
    let job = store.job_status(&caller, event_id, || NOW).unwrap().unwrap();
    (job.state, store.record_counts(caller.tenant()).unwrap().events)
}

#[test]
fn v04_10_a_kill_around_a_shared_commit_leaves_both_changes_or_neither() {
    let result = numbered(0).fingerprint().unwrap();
    let is_new = |state, outcome| match outcome {
        None => matches!(state, JobState::Leased { .. }),
        Some(Outcome::Done(_)) => state == JobState::Done { at: NOW, result },
        Some(_) => matches!(state, JobState::Pending { due } if due > NOW),
    };
    let retry = Outcome::Failed(JobError::Timeout);
    for outcome in [None, Some(Outcome::Done(result)), Some(retry)] {
        let (state, events) = carried(FaultPoint::BeforeCommit, outcome);
        assert!(!is_new(state, outcome) && events == 1, "{outcome:?}: {state:?}, {events}");
        let (state, events) = carried(FaultPoint::AfterCommit, outcome);
        assert!(is_new(state, outcome) && events == 2, "{outcome:?}: {state:?}, {events}");
    }
}
