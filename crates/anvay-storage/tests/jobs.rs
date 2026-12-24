#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use anvay_core::{Action, CaptureRequest, Fingerprint, JobError, JobPolicy, ScopePath, Timestamp};
use anvay_storage::{
    Exchange, ExchangeRequest, FaultPoint, Finished, Identity, Job, JobState, Lease, Options,
    Outcome, QueueStats, Store, StoreError,
};
use support::{NOW, SCOPE, grant, login, open, request, tenant_with_access};
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const ONE: Uuid = Uuid::from_u128(1);
const TWO: Uuid = Uuid::from_u128(2);
const EXPIRY: Timestamp = Timestamp::from_micros(30_001_000);
const BEFORE_EXPIRY: Timestamp = Timestamp::from_micros(30_000_999);

fn numbered(key: usize) -> CaptureRequest {
    CaptureRequest { idempotency_key: Some(format!("key-{key}")), ..request("Rejected.") }
}

fn result() -> Fingerprint {
    numbered(0).fingerprint().unwrap()
}

/// A store with one captured event, whose caller may do everything.
fn one_event() -> (TempDir, Store, Identity, Uuid) {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    store.put_grant(tenant, &grant("agent:one", SCOPE, Action::Operate)).unwrap();
    let caller = login(&store, "token");
    let event_id = store.capture(&caller, &numbered(0), || NOW).unwrap().event_id;
    (dir, store, caller, event_id)
}

fn claim(store: &Store, worker: Uuid, count: usize, now: Timestamp) -> Vec<Lease> {
    store.exchange(worker, &[], count, &JobPolicy::default(), || now).unwrap().claimed
}

fn report(store: &Store, lease: Lease, outcome: Outcome, now: Timestamp) -> Option<JobState> {
    let finished = [Finished { lease, outcome }];
    store.exchange(lease.worker, &finished, 0, &JobPolicy::default(), || now).unwrap().finished[0]
}

/// Everything a change to one job could affect.
fn state(store: &Store, caller: &Identity, event_id: Uuid) -> (Option<Job>, QueueStats, usize) {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let job = store.job_status(caller, event_id, || NOW).unwrap();
    let failed = store.failed_jobs(caller, &scope, None, 100, || NOW).unwrap().jobs.len();
    (job, store.queue_stats(NOW).unwrap(), failed)
}

/// Requires every outcome for this lease to be refused, with no trace even
/// after the store is reopened.
fn assert_ignored(
    dir: &Path, store: Store, caller: &Identity, lease: Lease, now: Timestamp,
) -> Store {
    let before = state(&store, caller, lease.event_id);
    for outcome in
        [Outcome::Done(result()), Outcome::Failed(JobError::Unavailable), Outcome::Release]
    {
        assert_eq!(report(&store, lease, outcome, now), None, "{outcome:?}");
    }
    assert_eq!(state(&store, caller, lease.event_id), before);
    drop(store);
    let store = open(dir);
    assert_eq!(state(&store, caller, lease.event_id), before);
    store
}

fn job(store: &Store, caller: &Identity, event_id: Uuid) -> Job {
    store.job_status(caller, event_id, || NOW).unwrap().unwrap()
}

#[test]
fn v04_02_a_lost_workers_job_waits_for_its_lease_and_then_completes_once() {
    let (dir, store, caller, event_id) = one_event();
    assert_eq!(claim(&store, ONE, 8, NOW).len(), 1);
    drop(store); // The worker is gone, and nothing released its job.
    let store = open(dir.path());
    assert!(!store.may_have_due_job(BEFORE_EXPIRY));
    assert_eq!(claim(&store, TWO, 8, BEFORE_EXPIRY), []);
    assert!(store.may_have_due_job(EXPIRY));
    let lease = claim(&store, TWO, 8, EXPIRY)[0];
    assert_eq!(job(&store, &caller, event_id).error, Some(JobError::WorkerLost));
    let done = JobState::Done { at: EXPIRY, result: result() };
    assert_eq!(report(&store, lease, Outcome::Done(result()), EXPIRY), Some(done));
    let last = job(&store, &caller, event_id);
    assert_eq!((last.state, last.attempts, last.generation), (done, 2, 2));
    assert_eq!(store.queue_stats(EXPIRY).unwrap(), QueueStats::default());
}

#[test]
fn v04_03_a_completion_after_the_lease_expired_changes_nothing() {
    let (dir, store, caller, _) = one_event();
    let lease = claim(&store, ONE, 1, NOW)[0];
    // Nobody has reclaimed the job, so only the clock tells it is too late.
    let store = assert_ignored(dir.path(), store, &caller, lease, EXPIRY);
    assert!(report(&store, lease, Outcome::Done(result()), BEFORE_EXPIRY).is_some());
}

#[test]
fn v04_04_a_completion_for_an_earlier_claim_changes_nothing() {
    let (dir, store, caller, _) = one_event();
    let old = claim(&store, ONE, 1, NOW)[0];
    // The same worker reclaims it, so only the generation tells them apart.
    let new = claim(&store, ONE, 1, EXPIRY)[0];
    let store = assert_ignored(dir.path(), store, &caller, old, EXPIRY);
    assert!(report(&store, new, Outcome::Done(result()), EXPIRY).is_some());
}

#[test]
fn v04_05_only_the_owners_first_completion_counts() {
    let (dir, store, caller, event_id) = one_event();
    let lease = claim(&store, ONE, 1, NOW)[0];
    let store = assert_ignored(dir.path(), store, &caller, Lease { worker: TWO, ..lease }, NOW);
    // A repeat in one call is refused like a later one.
    let twice = [Outcome::Done(result()), Outcome::Failed(JobError::Timeout)]
        .map(|outcome| Finished { lease, outcome });
    let done = store.exchange(ONE, &twice, 0, &JobPolicy::default(), || NOW).unwrap();
    let state = JobState::Done { at: NOW, result: result() };
    assert_eq!(done.finished, [Some(state), None]);
    assert_eq!(job(&store, &caller, event_id).state, state);
    let store = assert_ignored(dir.path(), store, &caller, lease, NOW);

    let other = store.capture(&caller, &numbered(1), || NOW).unwrap().event_id;
    let lease = claim(&store, ONE, 1, NOW)[0];
    let failed = report(&store, lease, Outcome::Failed(JobError::Unreadable), NOW);
    assert_eq!(failed, Some(JobState::Failed { at: NOW }));
    let store = assert_ignored(dir.path(), store, &caller, lease, NOW);
    assert_eq!(job(&store, &caller, other).state, JobState::Failed { at: NOW });
}

/// Changes an event's location record as a later phase's correction or deletion
/// would. No public call can do that yet (decision 0002).
fn edit_location(dir: &Path, tenant: Uuid, event_id: Uuid, sequence: Option<u64>) {
    let families = ["default", "meta", "access", "events", "jobs", "changes"];
    let db = rocksdb::DB::open_cf(&rocksdb::Options::default(), dir.join("db"), families).unwrap();
    let events = db.cf_handle("events").unwrap();
    let key = [&[6], tenant.as_bytes().as_slice(), event_id.as_bytes()].concat();
    let value = db.get_cf(events, &key).unwrap().expect("the event exists");
    let mut options = rocksdb::WriteOptions::default();
    options.set_sync(true);
    match sequence {
        None => db.delete_cf_opt(events, &key, &options).unwrap(),
        Some(sequence) => {
            let text = String::from_utf8(value).unwrap();
            let changed = text.replace("\"sequence\":1", &format!("\"sequence\":{sequence}"));
            assert_ne!(text, changed);
            db.put_cf_opt(events, &key, changed, &options).unwrap();
        }
    }
    drop(db);
}

#[test]
fn v04_06_work_on_outdated_input_changes_nothing() {
    // A newer pipeline version.
    let (dir, store, caller, _) = one_event();
    let lease = claim(&store, ONE, 1, NOW)[0];
    store.set_pipeline(2).unwrap();
    let store = assert_ignored(dir.path(), store, &caller, lease, NOW);
    let lease = claim(&store, ONE, 1, EXPIRY)[0];
    assert!(report(&store, lease, Outcome::Done(result()), EXPIRY).is_some());

    // A newer revision of the event.
    let (dir, store, caller, event_id) = one_event();
    let lease = claim(&store, ONE, 1, NOW)[0];
    drop(store);
    edit_location(dir.path(), caller.tenant(), event_id, Some(9));
    let store = assert_ignored(dir.path(), open(dir.path()), &caller, lease, NOW);
    let lease = claim(&store, ONE, 1, EXPIRY)[0];
    assert_eq!(job(&store, &caller, event_id).revision, 9);
    assert!(report(&store, lease, Outcome::Done(result()), EXPIRY).is_some());

    // A removed event. Its job is dropped when it would next be claimed.
    let (dir, store, caller, event_id) = one_event();
    let lease = claim(&store, ONE, 1, NOW)[0];
    drop(store);
    edit_location(dir.path(), caller.tenant(), event_id, None);
    let store = assert_ignored(dir.path(), open(dir.path()), &caller, lease, NOW);
    assert_eq!(store.leased_event(&lease).unwrap(), None);
    assert_eq!(store.queue_stats(NOW).unwrap().leased, 1);
    assert_eq!(claim(&store, TWO, 1, EXPIRY), []);
    assert_eq!(store.queue_stats(EXPIRY).unwrap(), QueueStats::default());
}

/// Runs `change` on a store that dies at `point` of its next commit, and returns
/// the store as the next start finds it.
fn killed(
    dir: &Path, store: Store, point: FaultPoint, change: impl FnOnce(&Store) -> bool,
) -> Store {
    drop(store);
    let fault = move |reached| {
        if reached == point { Err(StoreError::Inconsistent("killed")) } else { Ok(()) }
    };
    let store = Store::open(dir, Options { fault: Some(Box::new(fault)) }).unwrap();
    assert!(!change(&store), "the change was acknowledged");
    assert!(!store.is_writable());
    drop(store);
    open(dir)
}

fn send(store: &Store, finished: &[Finished], now: Timestamp) -> bool {
    store.exchange(ONE, finished, 1, &JobPolicy::default(), || now).is_ok()
}

/// Kills a claim and then a retry, and returns the time the job is due again.
fn kill_claim_and_retry(dir: &Path, store: Store, point: FaultPoint) -> (Store, Timestamp) {
    let committed = usize::from(point == FaultPoint::AfterCommit);
    let store = killed(dir, store, point, |store| send(store, &[], NOW));
    let queue = store.queue_stats(NOW).unwrap();
    assert_eq!((queue.leased, queue.ready), (committed, 1 - committed));

    let lease = claim(&store, ONE, 1, EXPIRY)[0];
    let failure = [Finished { lease, outcome: Outcome::Failed(JobError::Timeout) }];
    let store = killed(dir, store, point, |store| send(store, &failure, EXPIRY));
    let queue = store.queue_stats(EXPIRY).unwrap();
    assert_eq!((queue.delayed, queue.leased), (committed, 1 - committed));
    (store, EXPIRY.plus(JobPolicy::default().lease))
}

#[test]
fn v04_10_a_kill_around_a_commit_leaves_a_whole_change_or_none() {
    for point in [FaultPoint::BeforeCommit, FaultPoint::AfterCommit] {
        let committed = usize::from(point == FaultPoint::AfterCommit);
        let (dir, store, caller, event_id) = one_event();
        let (store, now) = kill_claim_and_retry(dir.path(), store, point);

        let lease = claim(&store, ONE, 1, now)[0];
        assert!(report(&store, lease, Outcome::Failed(JobError::Unreadable), now).is_some());
        let replay = |store: &Store| store.replay_job(&caller, event_id, || now).is_ok();
        let store = killed(dir.path(), store, point, replay);
        let queue = store.queue_stats(now).unwrap();
        assert_eq!((queue.ready, queue.failed), (committed, 1 - committed));
        assert_eq!(replay(&store), committed == 0, "only an unfinished replay can be repeated");

        let lease = claim(&store, ONE, 1, now)[0];
        let done = [Finished { lease, outcome: Outcome::Done(result()) }];
        let store = killed(dir.path(), store, point, |store| send(store, &done, now));
        assert_eq!(store.queue_stats(now).unwrap().leased, 1 - committed);
        let later = now.plus(JobPolicy::default().lease);
        let again = claim(&store, TWO, 1, later);
        assert_eq!(again.len(), 1 - committed);
        for lease in again {
            assert!(report(&store, lease, Outcome::Done(result()), later).is_some());
        }
        let state = job(&store, &caller, event_id).state;
        assert!(matches!(state, JobState::Done { result: stored, .. } if stored == result()));
        assert_eq!(store.queue_stats(later).unwrap(), QueueStats::default());
        assert_eq!(store.record_counts(caller.tenant()).unwrap().jobs, 1);
    }
}

#[test]
fn v04_11_concurrent_workers_never_share_a_job() {
    let (_dir, store, caller, _) = one_event();
    for key in 1..200 {
        store.capture(&caller, &numbered(key), || NOW).unwrap();
    }
    let (store, barrier) = (Arc::new(store), Arc::new(Barrier::new(32)));
    #[allow(clippy::needless_collect)] // All must start before any is joined.
    let workers: Vec<_> = (1..=32)
        .map(|worker| {
            let (store, barrier) = (Arc::clone(&store), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                let mut leases = Vec::new();
                loop {
                    let claimed = claim(&store, Uuid::from_u128(worker), 3, NOW);
                    if claimed.is_empty() {
                        return leases;
                    }
                    leases.extend(claimed);
                }
            })
        })
        .collect();
    let leases: Vec<Lease> =
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect();
    let events: BTreeSet<Uuid> = leases.iter().map(|lease| lease.event_id).collect();
    assert_eq!((leases.len(), events.len()), (200, 200));
    assert_eq!(store.queue_stats(NOW).unwrap().leased, 200);
}

#[test]
fn v04_12_a_large_backlog_does_not_hold_up_another_tenant() {
    let (_dir, store, caller, _) = one_event();
    for key in 1..100 {
        store.capture(&caller, &numbered(key), || NOW).unwrap();
    }
    let small = tenant_with_access(&store, "small");
    store.capture(&login(&store, "small"), &numbered(0), || EXPIRY).unwrap();
    // Newer than the whole backlog, it is still in the next claim of any size.
    let first = claim(&store, ONE, 1, EXPIRY);
    let second = claim(&store, ONE, 1, EXPIRY);
    let tenants: BTreeSet<Uuid> = [&first[0], &second[0]].map(|lease| lease.tenant).into();
    assert_eq!(tenants, [caller.tenant(), small].into());
    store.capture(&login(&store, "small"), &numbered(1), || EXPIRY).unwrap();
    let claimed = claim(&store, ONE, 2, EXPIRY);
    assert!(claimed.iter().any(|lease| lease.tenant == small), "{claimed:?}");
    // With no one else waiting, one tenant gets every place.
    assert_eq!(claim(&store, ONE, 8, EXPIRY).len(), 8);
}

#[test]
fn a_job_whose_workers_keep_disappearing_fails_in_the_end() {
    let (_dir, store, caller, event_id) = one_event();
    let policy = JobPolicy { max_attempts: 3, ..JobPolicy::default() };
    let mut now = NOW;
    for _ in 0..3 {
        assert_eq!(store.exchange(ONE, &[], 1, &policy, || now).unwrap().claimed.len(), 1);
        now = now.plus(policy.lease);
    }
    let Exchange { claimed, abandoned, .. } = store.exchange(ONE, &[], 1, &policy, || now).unwrap();
    assert_eq!((claimed.len(), abandoned), (0, 1));
    let job = job(&store, &caller, event_id);
    assert_eq!((job.state, job.error), (JobState::Failed { at: now }, Some(JobError::WorkerLost)));
}

#[test]
fn a_released_job_is_due_at_once_and_keeps_its_attempts() {
    let (_dir, store, caller, event_id) = one_event();
    for _ in 0..20 {
        let lease = claim(&store, ONE, 1, NOW)[0];
        assert!(report(&store, lease, Outcome::Release, NOW).is_some());
        assert!(store.may_have_due_job(NOW));
    }
    let job = job(&store, &caller, event_id);
    assert_eq!((job.attempts, job.generation, job.error), (0, 20, None));
}

#[test]
fn failed_jobs_are_listed_in_pages() {
    let (_dir, store, caller, _) = one_event();
    for key in 1..5 {
        store.capture(&caller, &numbered(key), || NOW).unwrap();
    }
    for lease in claim(&store, ONE, 5, NOW) {
        report(&store, lease, Outcome::Failed(JobError::Unreadable), NOW).unwrap();
    }
    let scope = ScopePath::parse(SCOPE).unwrap();
    let mut seen = Vec::new();
    let mut after = None;
    for (size, more) in [(2, true), (2, true), (1, false)] {
        let page = store.failed_jobs(&caller, &scope, after, 2, || NOW).unwrap();
        assert_eq!((page.jobs.len(), page.more), (size, more));
        seen.extend(page.jobs.iter().map(|(id, _)| *id));
        after = seen.last().copied();
    }
    assert!(seen.is_sorted() && seen.len() == 5);
    // A scope whose name merely starts the same is another scope.
    let near = ScopePath::parse(&format!("{SCOPE}b")).unwrap();
    store.put_grant(caller.tenant(), &grant("agent:one", near.as_str(), Action::Operate)).unwrap();
    assert_eq!(store.failed_jobs(&caller, &near, None, 9, || NOW).unwrap().jobs.len(), 0);
}

#[test]
fn queue_statistics_tell_the_states_apart() {
    let (_dir, store, caller, _) = one_event();
    for key in 1..4 {
        let now = NOW.plus(Duration::from_secs(1));
        store.capture(&caller, &numbered(key), || now).unwrap();
    }
    let later = NOW.plus(Duration::from_secs(1));
    let leases = claim(&store, ONE, 3, later);
    report(&store, leases[1], Outcome::Failed(JobError::Unavailable), later).unwrap();
    report(&store, leases[2], Outcome::Failed(JobError::Unreadable), later).unwrap();
    let expected = QueueStats { ready: 1, delayed: 1, leased: 1, failed: 1, oldest: Some(NOW) };
    assert_eq!(store.queue_stats(later).unwrap(), expected);
}

/// The index only says where to look, so a mistake in it would hide a job for
/// good. This compares every claim with a count of the whole stored queue.
#[test]
fn a_due_job_is_always_found_whatever_happened_before() {
    let (dir, mut store, caller, _) = one_event();
    tenant_with_access(&store, "other");
    let callers = [caller, login(&store, "other")];
    let policy = JobPolicy { max_attempts: 1_000, ..JobPolicy::default() };
    let (mut now, mut held, mut random) = (NOW, Vec::new(), 20_261_223_u64);
    for step in 1..1_000 {
        random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        let (pick, size) = ((random >> 60) as usize, (random >> 40) % 20_000_000);
        match pick {
            0..5 => drop(store.capture(&callers[pick % 2], &numbered(step), || now).unwrap()),
            5..8 => now = now.plus(Duration::from_micros(size)),
            // Clocks can be set back.
            8 => now = Timestamp::from_micros((now.as_micros() - size.cast_signed()).max(0)),
            9 => {
                drop(store);
                store = open(dir.path());
            }
            _ => {
                let outcomes =
                    [Outcome::Done(result()), Outcome::Failed(JobError::Timeout), Outcome::Release];
                let finished: Vec<Finished> = std::mem::take(&mut held)
                    .into_iter()
                    .map(|lease| Finished { lease, outcome: outcomes[pick % 3] })
                    .collect();
                store.exchange(ONE, &finished, 0, &policy, || now).unwrap();
                let ready = store.queue_stats(now).unwrap().ready;
                assert!(ready == 0 || store.may_have_due_job(now), "step {step}");
                let limit = pick - 8;
                held = store.exchange(ONE, &[], limit, &policy, || now).unwrap().claimed;
                assert_eq!(held.len(), ready.min(limit), "step {step}");
            }
        }
    }
}

/// Counts commits, and fails them once told to.
fn counted(dir: &Path) -> (Store, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let (commits, fail) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (count, failing) = (Arc::clone(&commits), Arc::clone(&fail));
    let hook = move |point| {
        if point == FaultPoint::BeforeCommit {
            count.fetch_add(1, Ordering::SeqCst);
            if failing.load(Ordering::SeqCst) {
                return Err(StoreError::Inconsistent("injected"));
            }
        }
        Ok(())
    };
    (Store::open(dir, Options { fault: Some(Box::new(hook)) }).unwrap(), commits, fail)
}

/// Sends a claim that waits for a capture, and returns once it is waiting.
fn waiting_claim(store: &Arc<Store>) -> std::thread::JoinHandle<Result<Exchange, StoreError>> {
    let shared = Arc::clone(store);
    let policy = JobPolicy::default();
    let request = ExchangeRequest { worker: ONE, finished: vec![], claim: 8, policy };
    let claim = std::thread::spawn(move || {
        shared.exchange_shared(&request, Duration::from_secs(20), || NOW)
    });
    std::thread::sleep(Duration::from_millis(200));
    claim
}

#[test]
fn job_updates_travel_in_a_captures_write_and_share_its_fate() {
    let (dir, store, caller, event_id) = one_event();
    drop(store);
    let (store, commits, fail) = counted(dir.path());
    let store = Arc::new(store);

    // Nobody writes, so in the end the worker does.
    let policy = JobPolicy::default();
    let alone = ExchangeRequest { worker: ONE, finished: vec![], claim: 1, policy };
    let lease = store.exchange_shared(&alone, Duration::from_millis(20), || NOW).unwrap().claimed;
    assert_eq!((lease[0].event_id, commits.load(Ordering::SeqCst)), (event_id, 1));
    report(&store, lease[0], Outcome::Release, NOW).unwrap();

    // One write for the capture and the claim, and the same once reopened.
    let before = commits.load(Ordering::SeqCst);
    let claim = waiting_claim(&store);
    store.capture(&caller, &numbered(1), || NOW).unwrap();
    let claimed = claim.join().unwrap().unwrap().claimed;
    assert_eq!((claimed.len(), claimed[0].event_id), (1, event_id));
    assert_eq!(commits.load(Ordering::SeqCst), before + 1);
    let expected = QueueStats { ready: 1, leased: 1, oldest: Some(NOW), ..QueueStats::default() };
    assert_eq!(store.queue_stats(NOW).unwrap(), expected);

    // A write that fails takes the claim with it, and the worker is told.
    let claim = waiting_claim(&store);
    fail.store(true, Ordering::SeqCst);
    assert!(store.capture(&caller, &numbered(2), || NOW).is_err());
    assert!(claim.join().unwrap().is_err());
    drop(store);
    let store = open(dir.path());
    assert_eq!(store.queue_stats(NOW).unwrap(), expected);
    assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 2);
}
