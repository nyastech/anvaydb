//! Damaged records and wrong clocks must not stop or hide other work.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::time::Duration;

use anvay_core::{Action, CaptureRequest, JobError, JobPolicy, ScopePath, Timestamp};
use anvay_storage::{Exchange, Finished, Identity, JobState, Outcome, Store, StoreError};
use support::{NOW, SCOPE, database, grant, login, open, request, tenant_with_access};
use tempfile::tempdir;
use uuid::Uuid;

const WORKER: Uuid = Uuid::from_u128(1);
const HOUR: Duration = Duration::from_secs(3600);

const JOB: (&str, u8) = ("jobs", 8);
const LOCATION: (&str, u8) = ("events", 6);

fn numbered(key: usize) -> CaptureRequest {
    CaptureRequest { idempotency_key: Some(format!("key-{key}")), ..request("Rejected.") }
}

/// Overwrites or removes one of an event's records.
fn damage(dir: &Path, (family, kind): (&str, u8), tenant: Uuid, id: Uuid, value: Option<&str>) {
    let db = database(dir);
    let family = db.cf_handle(family).unwrap();
    let key = [&[kind], tenant.as_bytes().as_slice(), id.as_bytes()].concat();
    assert!(db.get_cf(family, &key).unwrap().is_some());
    let mut options = rocksdb::WriteOptions::default();
    options.set_sync(true);
    match value {
        Some(value) => db.put_cf_opt(family, &key, value, &options).unwrap(),
        None => db.delete_cf_opt(family, &key, &options).unwrap(),
    }
}

fn exchange(store: &Store, finished: &[Finished], claim: usize, now: Timestamp) -> Exchange {
    store.exchange(WORKER, finished, claim, &JobPolicy::default(), || now).unwrap()
}

fn caller(store: &Store) -> Identity {
    let tenant = tenant_with_access(store, "token");
    store.put_grant(tenant, &grant("agent:one", SCOPE, Action::Operate)).unwrap();
    login(store, "token")
}

fn failed(store: &Store, caller: &Identity) -> Vec<Uuid> {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let page = store.failed_jobs(caller, &scope, None, 9, || NOW).unwrap();
    page.jobs.into_iter().map(|(id, _)| id).collect()
}

#[test]
fn a_damaged_record_fails_its_own_job_and_no_other() {
    for (record, value) in [(JOB, Some("{")), (JOB, None), (LOCATION, Some("{"))] {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let caller = caller(&store);
        let ids = [0, 1, 2].map(|n| store.capture(&caller, &numbered(n), || NOW).unwrap().event_id);
        let held = exchange(&store, &[], 1, NOW).claimed[0];
        assert_eq!(held.event_id, ids[0]);
        drop(store);
        damage(dir.path(), record, caller.tenant(), ids[1], value);

        // One call stores a result, gives up on the bad job and claims the good.
        let store = open(dir.path());
        let result = numbered(0).fingerprint().unwrap();
        let done = [Finished { lease: held, outcome: Outcome::Done(result) }];
        let Exchange { finished, claimed, abandoned } = exchange(&store, &done, 8, NOW);
        assert_eq!(finished, [Some(JobState::Done { at: NOW, result })]);
        assert_eq!((claimed.len(), claimed[0].event_id, abandoned), (1, ids[2], 1));
        assert_eq!(exchange(&store, &[], 8, NOW).claimed, []);

        // An operator can see and replay it if the event can still be found.
        if record == JOB {
            assert_eq!(failed(&store, &caller), [ids[1]]);
            store.replay_job(&caller, ids[1], || NOW).unwrap();
            assert_eq!(exchange(&store, &[], 8, NOW).claimed[0].event_id, ids[1]);
        }
    }
}

#[test]
fn a_record_damaged_during_a_lease_does_not_hold_up_other_outcomes() {
    for record in [JOB, LOCATION] {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let caller = caller(&store);
        for n in 0..2 {
            store.capture(&caller, &numbered(n), || NOW).unwrap();
        }
        let leases = exchange(&store, &[], 2, NOW).claimed;
        drop(store);
        damage(dir.path(), record, caller.tenant(), leases[0].event_id, Some("{"));
        let store = open(dir.path());
        let result = numbered(0).fingerprint().unwrap();
        let done: Vec<_> = leases
            .iter()
            .map(|lease| Finished { lease: *lease, outcome: Outcome::Done(result) })
            .collect();
        let finished = exchange(&store, &done, 0, NOW).finished;
        assert_eq!(finished, [None, Some(JobState::Done { at: NOW, result })]);
    }
}

#[test]
fn a_location_without_its_event_is_damage_and_not_a_removal() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = caller(&store);
    store.capture(&caller, &numbered(0), || NOW).unwrap();
    let lease = exchange(&store, &[], 1, NOW).claimed[0];
    drop(store);
    let db = database(dir.path());
    let events = db.cf_handle("events").unwrap();
    let prefix = [&[5], caller.tenant().as_bytes().as_slice()].concat();
    let (key, _) = db.prefix_iterator_cf(events, &prefix).next().unwrap().unwrap();
    assert!(key.starts_with(&prefix));
    db.delete_cf(events, &key).unwrap();
    drop(db);
    assert!(matches!(open(dir.path()).leased_event(&lease), Err(StoreError::Corrupt)));
}

#[test]
fn work_dated_by_a_clock_that_ran_fast_is_not_stuck() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = caller(&store);
    let (policy, fast) = (JobPolicy::default(), NOW.plus(HOUR));
    let ids = [0, 1].map(|n| store.capture(&caller, &numbered(n), || fast).unwrap().event_id);
    let lost = exchange(&store, &[], 1, fast).claimed[0];
    // The clock is corrected. One job was never claimed and one has a lease that
    // would last another hour.
    assert!(store.has_due_job(NOW, &policy));
    let claimed = exchange(&store, &[], 8, NOW).claimed;
    let mut found: Vec<Uuid> = claimed.iter().map(|lease| lease.event_id).collect();
    found.sort_unstable();
    assert_eq!(found, ids);
    assert!(!store.has_due_job(NOW, &policy), "the new leases are dated correctly");
    let late = [Finished { lease: lost, outcome: Outcome::Release }];
    assert_eq!(exchange(&store, &late, 0, NOW).finished, [None]);

    // The longest ordinary delay is still waited for.
    let failure = [Finished { lease: claimed[0], outcome: Outcome::Failed(JobError::Timeout) }];
    assert_eq!(exchange(&store, &failure, 8, NOW).claimed, []);
}

#[test]
fn a_result_reported_after_the_clock_was_set_back_is_kept() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = caller(&store);
    let fast = NOW.plus(HOUR);
    let id = store.capture(&caller, &numbered(0), || fast).unwrap().event_id;
    let lease = exchange(&store, &[], 1, fast).claimed[0];
    // Its lease both counts and looks misdated, so it must not be claimed again.
    let result = numbered(0).fingerprint().unwrap();
    let done = exchange(&store, &[Finished { lease, outcome: Outcome::Done(result) }], 8, NOW);
    let state = JobState::Done { at: NOW, result };
    assert_eq!((done.finished, done.claimed), (vec![Some(state)], vec![]));
    assert_eq!(store.job_status(&caller, id, || NOW).unwrap().unwrap().state, state);
}
