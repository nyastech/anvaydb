#![allow(clippy::unwrap_used)] // Helpers outside #[test] functions.

use std::path::Path;
use std::process::Command;
use std::sync::Barrier;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use std::{env, fs, thread};

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_storage::{FaultPoint, Identity, Options, RecordCounts, Store, StoreError};
use uuid::Uuid;

const NOW: Timestamp = Timestamp::from_micros(1_000);
const SCOPE: &str = "org:demo/ws:a";
const ONE_OF_EACH: RecordCounts = RecordCounts { events: 1, receipts: 1, jobs: 1, changes: 1 };
const NONE: RecordCounts = RecordCounts { events: 0, receipts: 0, jobs: 0, changes: 0 };

fn open(dir: &Path) -> Store {
    Store::open(dir, Options::default()).unwrap()
}

fn grant(actor: &str, scope: &str, action: Action) -> Grant {
    Grant {
        principal: Principal::parse(actor).unwrap(),
        scope: ScopePath::parse(scope).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    }
}

fn tenant_with_access(store: &Store, token: &str) -> Uuid {
    let tenant = store.create_tenant().unwrap();
    let actor = Principal::parse("agent:one").unwrap();
    store.add_credential(tenant, &actor, token, None).unwrap();
    for action in [Action::Capture, Action::Lookup] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    tenant
}

fn login(store: &Store, token: &str) -> Identity {
    store.authenticate(token, NOW).unwrap()
}

fn request(text: &str) -> CaptureRequest {
    CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: Content::Text { text: text.into() },
        observed_at: NOW,
        labels: vec!["review".into()],
        idempotency_key: Some("key-1".into()),
    }
}

#[test]
fn v03a_02_12_replay_and_lookup_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    let first = store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
    let before = store.event(&login(&store, "t1"), first.event_id, NOW).unwrap().unwrap();
    let id = store.store_id();
    drop(store);

    let store = open(dir.path());
    assert_eq!(store.store_id(), id);
    let again = store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
    assert_eq!((again.event_id, again.replayed), (first.event_id, true));
    let after = store.event(&login(&store, "t1"), first.event_id, NOW).unwrap().unwrap();
    assert_eq!(before, after);
    assert_eq!(after.request, request("a"));
    assert_eq!(store.record_counts(tenant).unwrap(), ONE_OF_EACH);
}

#[test]
fn v03a_03_concurrent_retries_store_one_of_each() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    let identity = login(&store, "t1");
    let barrier = Barrier::new(32);
    let results = thread::scope(|scope| {
        let clients: Vec<_> = (0..32)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    store.capture(&identity, &request("a"), || NOW).unwrap()
                })
            })
            .collect();
        clients.into_iter().map(|client| client.join().unwrap()).collect::<Vec<_>>()
    });
    assert!(results.iter().all(|result| result.event_id == results[0].event_id));
    assert_eq!(results.iter().filter(|result| !result.replayed).count(), 1);
    drop(store);
    assert_eq!(open(dir.path()).record_counts(tenant).unwrap(), ONE_OF_EACH);
}

#[test]
fn v03a_04_changed_payload_conflicts_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    let identity = login(&store, "t1");
    let first = store.capture(&identity, &request("a"), || NOW).unwrap();
    let error = store.capture(&identity, &request("b"), || NOW).unwrap_err();
    assert!(
        matches!(error, StoreError::PayloadMismatch { existing_event_id } if existing_event_id == first.event_id)
    );
    assert_eq!(store.record_counts(tenant).unwrap(), ONE_OF_EACH);
    let stored = store.event(&identity, first.event_id, NOW).unwrap().unwrap();
    assert_eq!(stored.request, request("a"));
}

/// Runs in a child process started by the crash tests, and dies mid-capture.
#[test]
fn crash_child() {
    let Ok(dir) = env::var("ANVAY_CRASH_DIR") else { return };
    let wanted = if env::var("ANVAY_CRASH_AT").unwrap() == "before" {
        FaultPoint::BeforeCommit
    } else {
        FaultPoint::AfterCommit
    };
    let setup = open(Path::new(&dir));
    tenant_with_access(&setup, "t1");
    drop(setup);
    let hook = move |point| if point == wanted { std::process::abort() } else { Ok(()) };
    let store = Store::open(Path::new(&dir), Options { fault: Some(Box::new(hook)) }).unwrap();
    let _ = store.capture(&login(&store, "t1"), &request("a"), || NOW);
    unreachable!("the capture must abort the process");
}

fn crash(dir: &Path, at: &str) {
    let status = Command::new(env::current_exe().unwrap())
        .args(["--exact", "crash_child"])
        .env("ANVAY_CRASH_DIR", dir)
        .env("ANVAY_CRASH_AT", at)
        .status()
        .unwrap();
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(6));
}

#[test]
fn v03a_05_kill_before_commit_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    crash(dir.path(), "before");
    let store = open(dir.path());
    let identity = login(&store, "t1");
    assert_eq!(store.record_counts(identity.tenant()).unwrap(), NONE);
    assert!(!store.capture(&identity, &request("a"), || NOW).unwrap().replayed);
    assert_eq!(store.record_counts(identity.tenant()).unwrap(), ONE_OF_EACH);
}

#[test]
fn v03a_06_kill_after_commit_keeps_the_event() {
    let dir = tempfile::tempdir().unwrap();
    crash(dir.path(), "after");
    let store = open(dir.path());
    let identity = login(&store, "t1");
    assert_eq!(store.record_counts(identity.tenant()).unwrap(), ONE_OF_EACH);
    assert!(store.capture(&identity, &request("a"), || NOW).unwrap().replayed);
    assert_eq!(store.record_counts(identity.tenant()).unwrap(), ONE_OF_EACH);
}

#[test]
fn v03a_11_failed_write_is_not_acknowledged_and_stops_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    drop(store);
    let hook = |point| match point {
        FaultPoint::BeforeCommit => Err(StoreError::Inconsistent("injected")),
        FaultPoint::AfterCommit => Ok(()),
    };
    let store = Store::open(dir.path(), Options { fault: Some(Box::new(hook)) }).unwrap();
    let identity = login(&store, "t1");
    assert!(store.capture(&identity, &request("a"), || NOW).is_err());
    assert!(matches!(store.check_ready(), Err(StoreError::WritesDisabled)));
    drop(store);
    let store = open(dir.path());
    assert_eq!(store.record_counts(tenant).unwrap(), NONE);
    store.check_ready().unwrap();
}

#[test]
fn v02a_01_v03a_07_tenants_with_equal_names_are_disjoint() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    tenant_with_access(&store, "t1");
    tenant_with_access(&store, "t2");
    let (one, two) = (login(&store, "t1"), login(&store, "t2"));
    let first = store.capture(&one, &request("a"), || NOW).unwrap();
    let second = store.capture(&two, &request("b"), || NOW).unwrap();
    assert_ne!(first.event_id, second.event_id);
    assert!(store.event(&two, first.event_id, NOW).unwrap().is_none());
    assert!(store.event(&one, second.event_id, NOW).unwrap().is_none());
}

#[test]
fn v02a_05_06_revocation_and_expiry_apply_to_an_existing_identity() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    let actor = Principal::parse("agent:one").unwrap();
    store.add_credential(tenant, &actor, "t2", Some(Timestamp::from_micros(2_000))).unwrap();
    let (first, second) = (login(&store, "t1"), login(&store, "t2"));
    let captured = store.capture(&first, &request("a"), || NOW).unwrap();

    let expired = store.capture(&second, &request("a"), || Timestamp::from_micros(2_000));
    assert!(matches!(expired, Err(StoreError::Denied)));
    let revoked = Grant { revoked: true, ..grant("agent:one", SCOPE, Action::Lookup) };
    store.put_grant(tenant, &revoked).unwrap();
    assert!(store.event(&first, captured.event_id, NOW).unwrap().is_none());
    store.revoke_credential("t1").unwrap();
    assert!(matches!(store.capture(&first, &request("a"), || NOW), Err(StoreError::Denied)));
    assert!(matches!(store.authenticate("t1", NOW), Err(StoreError::Denied)));
}

#[test]
fn v02a_10_each_access_change_advances_the_control_sequence_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    assert_eq!(store.control_sequence().unwrap(), 0);
    tenant_with_access(&store, "t1");
    assert_eq!(store.control_sequence().unwrap(), 4);
    store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
    assert!(store.put_grant(Uuid::nil(), &grant("agent:one", SCOPE, Action::Recall)).is_err());
    drop(store);
    assert_eq!(open(dir.path()).control_sequence().unwrap(), 4);
}

fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&entry.path()));
        } else {
            files.push((entry.path().display().to_string(), fs::read(entry.path()).unwrap()));
        }
    }
    files.sort();
    files
}

#[test]
fn v01a_05_newer_format_is_refused_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let path = dir.path().join("FORMAT");
    let text = fs::read_to_string(&path).unwrap().replace("\"version\":1", "\"version\":99");
    fs::write(&path, text).unwrap();
    fs::remove_file(dir.path().join("LOCK")).unwrap();
    let before = snapshot(dir.path());
    let result = Store::open(dir.path(), Options::default());
    assert!(matches!(result, Err(StoreError::UnsupportedFormat { found: 99, supported: 1 })));
    assert_eq!(before, snapshot(dir.path()));
}

#[test]
fn v01a_06_a_second_open_is_refused_while_the_first_serves() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let second = Store::open(dir.path(), Options::default());
    assert!(matches!(second, Err(StoreError::Locked)));
    store.check_ready().unwrap();
}

#[test]
fn a_database_without_its_format_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    fs::remove_file(dir.path().join("FORMAT")).unwrap();
    assert!(matches!(
        Store::open(dir.path(), Options::default()),
        Err(StoreError::Inconsistent(_))
    ));
}

#[test]
fn a_lost_database_is_never_recreated_empty() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    fs::remove_dir_all(dir.path().join("db")).unwrap();
    for _ in 0..2 {
        assert!(Store::open(dir.path(), Options::default()).is_err());
        assert!(!dir.path().join("db/CURRENT").exists());
    }
}

#[test]
fn an_interrupted_first_start_can_finish() {
    let dir = tempfile::tempdir().unwrap();
    let id = open(dir.path()).store_id();
    let path = dir.path().join("FORMAT");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("\"initialized\":true", "\"initialized\":false")).unwrap();
    fs::remove_dir_all(dir.path().join("db")).unwrap();
    assert_eq!(open(dir.path()).store_id(), id);
    assert_eq!(open(dir.path()).store_id(), id);
}

#[test]
fn a_nested_data_directory_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a/b/c");
    let id = open(&nested).store_id();
    assert_eq!(open(&nested).store_id(), id);
}

#[test]
fn concurrent_first_starts_agree_on_one_store() {
    let dir = tempfile::tempdir().unwrap();
    let barrier = Barrier::new(8);
    let ids: Vec<_> = thread::scope(|scope| {
        let starts: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    Store::open(dir.path(), Options::default()).map(|store| store.store_id())
                })
            })
            .collect();
        starts.into_iter().filter_map(|start| start.join().unwrap().ok()).collect()
    });
    let id = open(dir.path()).store_id();
    assert!(!ids.is_empty() && ids.iter().all(|other| *other == id));
}

#[test]
fn an_identity_from_another_store_is_denied() {
    let (first_dir, second_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (open(first_dir.path()), open(second_dir.path()));
    tenant_with_access(&first, "t1");
    tenant_with_access(&second, "t1");
    let result = second.capture(&login(&first, "t1"), &request("a"), || NOW);
    assert!(matches!(result, Err(StoreError::Denied)));
}

#[test]
fn concurrent_provisioning_leaves_one_live_credential() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let (tenant, actor) = (Uuid::from_u128(1), Principal::parse("agent:one").unwrap());
    let barrier = Barrier::new(8);
    thread::scope(|scope| {
        for index in 0..8 {
            let (store, actor, barrier) = (&store, &actor, &barrier);
            scope.spawn(move || {
                barrier.wait();
                store.provision(tenant, actor, &format!("t{index}"), &[]).unwrap();
            });
        }
    });
    let live = (0..8).filter(|index| store.authenticate(&format!("t{index}"), NOW).is_ok());
    assert_eq!(live.count(), 1);
}

#[test]
fn provisioning_restores_missing_grants_and_is_otherwise_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let (tenant, actor) = (Uuid::from_u128(1), Principal::parse("agent:one").unwrap());
    let capture = grant("agent:one", SCOPE, Action::Capture);
    let both = [capture.clone(), grant("agent:one", SCOPE, Action::Lookup)];
    store.provision(tenant, &actor, "t1", &both[..1]).unwrap();
    store.provision(tenant, &actor, "t1", &both).unwrap();
    store.put_grant(tenant, &Grant { revoked: true, ..capture }).unwrap();
    store.provision(tenant, &actor, "t1", &both).unwrap();
    let sequence = store.control_sequence().unwrap();
    store.provision(tenant, &actor, "t1", &both).unwrap();
    assert_eq!(store.control_sequence().unwrap(), sequence);
    let event = store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
    assert!(store.event(&login(&store, "t1"), event.event_id, NOW).unwrap().is_some());
}

#[test]
fn access_that_expires_while_waiting_for_the_lock_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    let expires_at = Some(Timestamp::from_micros(2_000));
    store
        .put_grant(tenant, &Grant { expires_at, ..grant("agent:one", SCOPE, Action::Capture) })
        .unwrap();
    let (identity, time) = (login(&store, "t1"), AtomicI64::new(1_000));
    let clock = || Timestamp::from_micros(time.load(Ordering::SeqCst));
    let (held, release) = (Barrier::new(2), Barrier::new(2));
    thread::scope(|scope| {
        scope.spawn(|| {
            // This capture holds the lock while its clock runs.
            let slow = || {
                held.wait();
                release.wait();
                NOW
            };
            store.capture(&identity, &request("a"), slow).unwrap();
        });
        held.wait();
        let waiting = scope.spawn(|| store.capture(&identity, &request("a"), clock));
        thread::sleep(Duration::from_millis(50));
        time.store(2_000, Ordering::SeqCst);
        release.wait();
        assert!(matches!(waiting.join().unwrap(), Err(StoreError::Denied)));
    });
}

/// Stores 20 events, then returns the live WAL's path and content.
fn store_with_wal(dir: &Path) -> (std::path::PathBuf, Vec<u8>) {
    let store = open(dir);
    tenant_with_access(&store, "t1");
    for index in 0..20 {
        let key = Some(format!("k{index}"));
        let request = CaptureRequest { idempotency_key: key, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let files = fs::read_dir(dir.join("db")).unwrap().map(|entry| entry.unwrap().path());
    let logs = files.filter(|path| path.extension().is_some_and(|extension| extension == "log"));
    let path = logs.max_by_key(|path| fs::metadata(path).unwrap().len()).unwrap();
    let bytes = fs::read(&path).unwrap();
    (path, bytes)
}

#[test]
fn a_damaged_log_stops_startup_instead_of_dropping_events() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut bytes) = store_with_wal(dir.path());
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    fs::write(path, bytes).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
}

#[test]
fn a_torn_final_record_does_not_stop_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes) = store_with_wal(dir.path());
    fs::write(path, &bytes[..bytes.len() - 5]).unwrap();
    let store = open(dir.path());
    let counts = store.record_counts(login(&store, "t1").tenant()).unwrap();
    // The damaged batch is dropped whole, never in part.
    assert_eq!(counts, RecordCounts { events: 19, receipts: 19, jobs: 19, changes: 19 });
}

#[test]
fn every_column_family_uses_lz4() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let files = fs::read_dir(dir.path().join("db")).unwrap().map(|entry| entry.unwrap().path());
    let options = files.filter(|path| path.to_string_lossy().contains("OPTIONS-")).max().unwrap();
    let text = fs::read_to_string(options).unwrap();
    for name in ["meta", "access", "events", "jobs", "changes"] {
        let (_, section) = text.split_once(&format!("[CFOptions \"{name}\"]")).unwrap();
        let section = section.split_once("[TableOptions").unwrap().0;
        assert!(section.contains("  compression=kLZ4Compression"), "{name}");
    }
}
