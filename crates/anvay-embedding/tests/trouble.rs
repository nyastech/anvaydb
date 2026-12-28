//! Texts, sizes and damage that must not hold up everything else.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{CaptureRequest, Content, Modality};
use anvay_embedding::{Progress, Totals};
use anvay_storage::{Options, Store, StoreError};
use support::*;
use tempfile::tempdir;

#[tokio::test]
async fn a_text_that_always_fails_holds_up_neither_its_tenant_nor_others() {
    let statuses = [403, 404, 409, 500].map(|status| Behaviour::FailText("poison", status));
    for trouble in statuses.into_iter().chain([Behaviour::ZeroText("poison")]) {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let (one, two) = (tenant(&store, "one"), tenant(&store, "two"));
        for words in ["alpha", "beta", "poison", "gamma", "delta"] {
            capture(&store, &one, words);
        }
        let healthy = capture(&store, &two, "alpha");
        let fake = provider().await;
        fake.set(trouble);
        let embeddings = fake.connect(&store);
        embeddings.step().await.unwrap();
        assert_eq!(find(&store, &embeddings, &two, "alpha").await, [healthy]);
        catch_up(&embeddings).await;
        assert_eq!(embeddings.lag().unwrap(), 0);
        assert_eq!(store.vector_entries(embeddings.set(), one.tenant()).unwrap().len(), 4);
        let Totals { embedded, skipped, failures } = embeddings.totals();
        assert_eq!((embedded, skipped), (5, 1));
        // Tried often enough that a short fault costs no event.
        assert!(failures >= 8, "{failures}");
        // An event that failed for a while is embedded once it works.
        let late = capture(&store, &one, "poison late");
        embeddings.step().await.unwrap();
        fake.set(Behaviour::Work);
        catch_up(&embeddings).await;
        assert_eq!(find(&store, &embeddings, &one, "late").await, [late]);
    }
}

#[tokio::test]
async fn a_backlog_drains_through_a_provider_that_is_too_slow_for_large_batches() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let (one, two) = (tenant(&store, "one"), tenant(&store, "two"));
    for n in 0..40 {
        capture(&store, &one, &format!("alpha {n}"));
    }
    let healthy = capture(&store, &two, "alpha");
    let fake = provider().await;
    fake.set(Behaviour::Most(5));
    let embeddings = fake.connect(&store);
    embeddings.step().await.unwrap();
    assert_eq!(find(&store, &embeddings, &two, "alpha").await, [healthy]);
    catch_up(&embeddings).await;
    assert_eq!(store.vector_entries(embeddings.set(), one.tenant()).unwrap().len(), 40);
    assert_eq!(embeddings.totals().skipped, 0);
}

#[tokio::test]
async fn a_backlog_drains_through_a_provider_that_still_works_on_abandoned_batches() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    for n in 0..40 {
        capture(&store, &caller, &format!("alpha {n}"));
    }
    let fake = provider().await;
    // A batch may take 1.5 seconds, and the probe behind it 0.5.
    fake.set(Behaviour::InOrder(Duration::from_millis(60)));
    let embeddings = fake.connect(&store);
    for _ in 0..40 {
        // Answers may come too late, but every round asks for less.
        let _ = embeddings.step().await;
    }
    assert_eq!(embeddings.lag().unwrap(), 0);
    assert_eq!(embeddings.totals().skipped, 0);
}

#[tokio::test]
async fn an_event_that_starts_with_much_white_space_still_gets_a_vector() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let id = capture(&store, &caller, &format!("{}alpha", " ".repeat(9_000)));
    let embeddings = provider().await.connect(&store);
    catch_up(&embeddings).await;
    assert_eq!(find(&store, &embeddings, &caller, "alpha").await, [id]);
}

#[tokio::test]
async fn an_event_that_meets_a_quota_waits_and_is_never_skipped() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let id = capture(&store, &caller, "alpha");
    let fake = provider().await;
    fake.set(Behaviour::FailText("alpha", 429));
    let mut settings = fake.settings();
    settings.retry = Duration::from_micros(10);
    let embeddings = connect(&store, settings);
    for _ in 0..30 {
        assert_eq!(embeddings.step().await.unwrap(), Progress::Applied);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(embeddings.totals().failures > 10);
    // One other failure afterwards is only the first of its kind.
    fake.set(Behaviour::FailText("alpha", 500));
    assert_eq!(embeddings.step().await.unwrap(), Progress::Applied);
    assert_eq!(embeddings.totals().skipped, 0);
    fake.set(Behaviour::Work);
    catch_up(&embeddings).await;
    assert_eq!(find(&store, &embeddings, &caller, "alpha").await, [id]);
}

#[tokio::test]
async fn a_text_too_long_for_the_model_is_cut_and_not_skipped() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let id = capture(&store, &caller, &"alpha ".repeat(2_000));
    let fake = provider().await;
    fake.set(Behaviour::Longest(600));
    let embeddings = fake.connect(&store);
    catch_up(&embeddings).await;
    assert_eq!(embeddings.totals(), Totals { embedded: 1, skipped: 0, failures: 0 });
    assert_eq!(find(&store, &embeddings, &caller, "alpha").await, [id]);
}

#[tokio::test]
async fn an_event_without_words_is_neither_sent_nor_reported_as_skipped() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let request = CaptureRequest {
        scope: scope(),
        modality: Modality::Feedback,
        content: Content::Json { data: serde_json::json!([""]) },
        observed_at: NOW,
        labels: Vec::new(),
        idempotency_key: None,
    };
    store.capture(&caller, &request, || NOW).unwrap();
    let fake = provider().await;
    let embeddings = fake.connect(&store);
    catch_up(&embeddings).await;
    assert_eq!(embeddings.totals(), Totals { embedded: 0, skipped: 0, failures: 0 });
    assert_eq!(fake.requests.lock().unwrap().len(), 0);
    let query = embeddings.query("alpha", Duration::from_secs(5)).await.unwrap();
    let nearest = store.nearest(embeddings.set(), caller.tenant(), &scope(), &query, 9, 0.0);
    assert!(!nearest.unwrap().skipped);
}

/// Deletes the change with this number from a closed store.
fn lose_change(dir: &std::path::Path, tenant: uuid::Uuid, sequence: u64) {
    let (options, path) = (rocksdb::Options::default(), dir.join("db"));
    let names = rocksdb::DB::list_cf(&options, &path).unwrap();
    let db = rocksdb::DB::open_cf(&options, &path, names).unwrap();
    let family = db.cf_handle("changes").unwrap();
    let keys = db.iterator_cf(family, rocksdb::IteratorMode::Start).map(|entry| entry.unwrap().0);
    let number = sequence.to_be_bytes();
    let lost = |key: &[u8]| {
        key.windows(16).any(|part| part == tenant.as_bytes())
            && key.windows(8).any(|part| part == number)
    };
    let keys: Vec<_> = keys.filter(|key| lost(key)).collect();
    assert_eq!(keys.len(), 1);
    db.delete_cf(family, &keys[0]).unwrap();
}

#[tokio::test]
async fn a_damaged_change_log_stops_only_its_own_tenant() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let (one, two) = (tenant(&store, "one"), tenant(&store, "two"));
    for _ in 0..3 {
        capture(&store, &one, "alpha");
    }
    let fake = provider().await;
    let embeddings = fake.connect(&store);
    catch_up(&embeddings).await;
    let old = embeddings.set().clone();
    let vectors = store.vector_entries(&old, one.tenant()).unwrap();
    assert_eq!(vectors.len(), 3);
    drop((embeddings, store));
    lose_change(dir.path(), one.tenant(), 2);
    let store = open(dir.path());
    let mut settings = fake.settings();
    settings.space.version = "2".into();
    let embeddings = connect(&store, settings);
    assert!(store.vector_sets().unwrap().contains(&old));
    assert_eq!(embeddings.step().await.unwrap(), Progress::Idle);
    // They could not be made again.
    assert_eq!(store.vector_entries(&old, one.tenant()).unwrap(), vectors);
    assert_eq!(embeddings.totals().failures, 1);
    let healthy = capture(&store, &two, "alpha");
    assert_eq!(embeddings.step().await.unwrap(), Progress::Applied);
    assert_eq!(find(&store, &embeddings, &two, "alpha").await, [healthy]);
    assert!(embeddings.lag().unwrap() > 0);
}

#[tokio::test]
async fn nothing_is_sent_once_writes_have_stopped() {
    let dir = tempdir().unwrap();
    let broken = Arc::new(AtomicBool::new(false));
    let fails = Arc::clone(&broken);
    let fault = move |_| {
        if fails.load(Ordering::Relaxed) { Err(StoreError::Corrupt) } else { Ok(()) }
    };
    let options = Options { vectors: true, fault: Some(Box::new(fault)), ..Options::default() };
    let store = Arc::new(Store::open(dir.path(), options).unwrap());
    let caller = tenant(&store, "token");
    capture(&store, &caller, "alpha");
    let fake = provider().await;
    let embeddings = fake.connect(&store);
    broken.store(true, Ordering::Relaxed);
    store.check_ready().unwrap_err();
    for _ in 0..3 {
        embeddings.step().await.unwrap_err();
    }
    assert_eq!(fake.requests.lock().unwrap().len(), 0);
    assert_eq!(embeddings.totals().embedded, 0);
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    capture(&store, &tenant(&store, "token"), "alpha");
    let (fake, elsewhere) = (provider().await, provider().await);
    fake.set(Behaviour::Redirect(elsewhere.url.clone()));
    let embeddings = fake.connect(&store);
    embeddings.step().await.unwrap_err();
    embeddings.query("alpha", Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(elsewhere.requests.lock().unwrap().len(), 0);
}
