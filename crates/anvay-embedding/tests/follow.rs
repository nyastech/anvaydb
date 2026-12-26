//! Vectors that follow the change log, with a fake provider.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use anvay_embedding::{EmbeddingError, Progress, Provider, ProviderError, SettingsError, Totals};
use anvay_storage::{Embedded, VectorUpdate};
use serde_json::json;
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

#[tokio::test]
async fn v06a_01_unusable_answers_store_nothing_and_are_tried_again() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let ids = [capture(&store, &caller, "alpha"), capture(&store, &caller, "beta")];
    let fake = provider().await;
    let embeddings = fake.connect(&store);
    let good = || vec![1.0; DIMENSION];
    let answer = |vectors: &[Vec<f64>]| {
        let item = |(index, vector)| json!({"index": index, "embedding": vector});
        json!({"data": vectors.iter().enumerate().map(item).collect::<Vec<_>>()}).to_string()
    };
    let large = answer(&[good(), good()]).replace("1.0", "1e999");
    let bad = [
        answer(&[good(), vec![1.0; DIMENSION - 1]]),
        answer(&[good(), vec![1.0; DIMENSION + 1]]),
        answer(&[good(), vec![0.0; DIMENSION]]),
        answer(&[good()]),
        answer(&[good(), good(), good()]),
        answer(&[good(), good()]).replace("\"index\":1", "\"index\":0"),
        // JSON has no infinity and no NaN, but some servers write them.
        answer(&[good(), good()]).replacen("1.0", "NaN", 1),
        answer(&[good(), good()]).replacen("1.0", "Infinity", 1),
        large,
        "not json".into(),
        String::new(),
        " ".repeat(1_000_000),
    ];
    for body in bad {
        let embeddings = fake.connect(&store);
        fake.set(Behaviour::Answer(200, body.clone()));
        // An answer that would fit a single text shows that the provider works. The
        // batch is then tried again in parts.
        let unusable = match embeddings.step().await {
            Err(EmbeddingError::Provider(ProviderError::Unusable(_))) => true,
            other => body == answer(&[good()]) && other.unwrap() == Progress::Behind,
        };
        assert!(unusable, "{body}");
        // Two changes wait, so nothing was stored.
        assert_eq!(embeddings.lag().unwrap(), 2);
        assert_eq!(embeddings.totals(), Totals { embedded: 0, skipped: 0, failures: 1 });
    }
    fake.set(Behaviour::Work);
    catch_up(&embeddings).await;
    assert_eq!(find(&store, &embeddings, &caller, "beta").await, [ids[1]]);
}

#[tokio::test]
async fn v06a_04_models_never_mix_and_the_old_one_goes_after_the_new_one_caught_up() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let fake = provider().await;
    for n in 0..100 {
        capture(&store, &caller, &format!("alpha w{n}"));
    }
    let mut embeddings = fake.connect(&store);
    catch_up(&embeddings).await;
    for (model, version) in [("other", "1"), ("other", "2")] {
        let old = embeddings.set().clone();
        let before = store.vector_entries(&old, caller.tenant()).unwrap();
        let mut settings = fake.settings();
        settings.space.model = model.into();
        settings.space.version = version.into();
        embeddings = connect(&store, settings);
        assert_eq!(find(&store, &embeddings, &caller, "alpha").await, Vec::<Uuid>::new());
        assert_eq!(embeddings.step().await.unwrap(), Progress::Behind);
        capture(&store, &caller, "alpha new");
        // Not caught up yet, so going back would still find everything.
        assert_eq!(store.vector_sets().unwrap(), [old.clone(), embeddings.set().clone()]);
        assert_eq!(store.vector_entries(&old, caller.tenant()).unwrap(), before);
        catch_up(&embeddings).await;
        assert_eq!(store.vector_sets().unwrap(), std::slice::from_ref(embeddings.set()));
        assert_eq!(store.vector_entries(&old, caller.tenant()).unwrap(), []);
        let now = store.vector_entries(embeddings.set(), caller.tenant()).unwrap();
        assert_eq!(now.len(), before.len() + 1);
    }
    // Another dimension is another space too, even for the same name.
    let mut settings = fake.settings();
    settings.space = embeddings.set().space().clone();
    settings.space.dimension += 1;
    let wider = connect(&store, settings);
    assert_ne!(wider.set(), embeddings.set());
    // The provider still gives the old one, so nothing is lost.
    wider.step().await.unwrap_err();
    assert_eq!(store.vector_sets().unwrap(), [embeddings.set().clone(), wider.set().clone()]);
    fake.dimension.store(DIMENSION + 1, std::sync::atomic::Ordering::Relaxed);
    catch_up(&wider).await;
    assert_eq!(store.vector_sets().unwrap(), std::slice::from_ref(wider.set()));
    assert_eq!(store.vector_entries(wider.set(), caller.tenant()).unwrap().len(), 102);
}

#[tokio::test]
async fn v06a_05_only_the_present_content_of_present_events_has_a_vector() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let tenant = caller.tenant();
    let fake = provider().await;
    let embeddings = fake.connect(&store);
    // In the first round before they are embedded, in the second one after.
    for round in 0..2 {
        let words = ["alpha", "beta"].map(|word| format!("{word}{round}"));
        let ids = words.each_ref().map(|words| capture(&store, &caller, words));
        if round == 1 {
            catch_up(&embeddings).await;
            assert_eq!(find(&store, &embeddings, &caller, &words[0]).await, [ids[0]]);
        }
        let sequence = store.replace_event(tenant, ids[0], text(&format!("gamma{round}"))).unwrap();
        store.remove_event(tenant, ids[1]).unwrap();
        catch_up(&embeddings).await;
        assert_eq!(find(&store, &embeddings, &caller, &format!("gamma{round}")).await, [ids[0]]);
        for word in &words {
            assert_eq!(find(&store, &embeddings, &caller, word).await, Vec::<Uuid>::new());
        }
        let entries = store.vector_entries(embeddings.set(), tenant).unwrap();
        assert_eq!(entries, [(ids[0], sequence)]);
        store.remove_event(tenant, ids[0]).unwrap();
        catch_up(&embeddings).await;
        assert_eq!(store.vector_entries(embeddings.set(), tenant).unwrap(), []);
    }
}

#[tokio::test]
async fn v06a_08_one_refused_event_is_skipped_and_the_others_are_embedded() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let fake = provider().await;
    fake.set(Behaviour::RefuseText("poison"));
    let embeddings = fake.connect(&store);
    for n in 0..40 {
        capture(&store, &caller, if n == 23 { "poison" } else { "alpha" });
    }
    catch_up(&embeddings).await;
    assert_eq!(embeddings.totals(), Totals { embedded: 39, skipped: 1, failures: 0 });
    assert_eq!(store.vector_entries(embeddings.set(), caller.tenant()).unwrap().len(), 39);
    let query = embeddings.query("alpha", Duration::from_secs(5)).await.unwrap();
    let nearest = store.nearest(embeddings.set(), caller.tenant(), &scope(), &query, 9, 0.0);
    assert!(nearest.unwrap().skipped);
    // Alone in its round, it is only skipped because another text still works.
    capture(&store, &caller, "poison");
    catch_up(&embeddings).await;
    assert_eq!(embeddings.totals().skipped, 2);
}

#[tokio::test]
async fn v06a_09_a_refused_key_or_model_skips_no_event() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let id = capture(&store, &caller, "alpha");
    let fake = provider().await;
    let mut settings = fake.settings();
    settings.key = Some("wrong".into());
    let wrong = connect(&store, settings);
    let error = wrong.step().await.unwrap_err();
    assert!(matches!(error, EmbeddingError::Provider(ProviderError::Status(401))), "{error}");
    let embeddings = fake.connect(&store);
    // Some providers answer like this if they do not know the model.
    fake.set(Behaviour::Answer(400, String::new()));
    embeddings.step().await.unwrap_err();
    assert_eq!(embeddings.totals().skipped, 0);
    fake.set(Behaviour::Work);
    catch_up(&embeddings).await;
    assert_eq!(find(&store, &embeddings, &caller, "alpha").await, [id]);
}

#[test]
fn unsafe_or_impossible_settings_are_refused_without_naming_the_key() {
    let settings = |url: &str, model: &str, dimension, key: &str| {
        let space =
            anvay_storage::VectorSpace { model: model.into(), version: "1".into(), dimension };
        Provider::new(anvay_embedding::Settings {
            url: url.into(),
            key: Some(key.into()),
            space,
            minimum_similarity: 0.0,
            timeout: Duration::from_secs(1),
            retry: Duration::from_secs(1),
        })
        .err()
    };
    let https = "https://example.com/v1/embeddings";
    for (url, model, dimension, key, expected) in [
        ("http://example.com/", "m", 3, KEY, SettingsError::NotEncrypted),
        ("http://127.0.0.1.example.com/", "m", 3, KEY, SettingsError::NotEncrypted),
        ("https://user:secret-provider-key@example.com/", "m", 3, KEY, SettingsError::Address),
        ("ftp://127.0.0.1/", "m", 3, KEY, SettingsError::Address),
        ("secret-provider-key", "m", 3, KEY, SettingsError::Address),
        (https, " ", 3, KEY, SettingsError::Model),
        (https, "m", 0, KEY, SettingsError::Dimension),
        (https, "m", 100_000, KEY, SettingsError::Dimension),
        (https, "m", 3, "secret-provider-key\n", SettingsError::Key),
    ] {
        let error = settings(url, model, dimension, key).unwrap();
        assert!(!format!("{error} {error:?}").contains(KEY));
        assert_eq!(error, expected, "{url}");
    }
    for url in [https, "http://localhost:1/", "http://127.0.0.2/", "http://[::1]:1/"] {
        assert_eq!(settings(url, "m", 3, KEY), None, "{url}");
    }
}

#[tokio::test]
async fn v06a_11_a_backlog_of_one_tenant_does_not_hold_up_another() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let (large, small) = (tenant(&store, "large"), tenant(&store, "small"));
    for n in 0..300 {
        capture(&store, &large, &format!("alpha {n}"));
    }
    let id = capture(&store, &small, "alpha");
    let embeddings = provider().await.connect(&store);
    assert_eq!(embeddings.lag().unwrap(), 301);
    embeddings.step().await.unwrap();
    assert_eq!(find(&store, &embeddings, &small, "alpha").await, [id]);
    assert!(embeddings.lag().unwrap() > 200);
}

#[tokio::test]
async fn v06a_13_an_event_that_changes_while_its_text_is_away_keeps_no_late_vector() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let tenant = caller.tenant();
    let ids = ["alpha", "beta"].map(|words| capture(&store, &caller, words));
    let fake = provider().await;
    fake.set(Behaviour::Hang);
    let embeddings = Arc::new(fake.connect(&store));
    let set = embeddings.set().clone();
    let stepping = Arc::clone(&embeddings);
    let step = tokio::spawn(async move { stepping.step().await });
    while fake.requests.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let texts = fake.requests.lock().unwrap()[0].clone();
    assert_eq!(texts, ["alpha", "beta"]);
    step.abort();
    // The rest of that step, with the answer that was on its way.
    let late = |event_id, sequence, words: &str| {
        let vector = anvay_storage::UnitVector::new(embed(words)).unwrap();
        VectorUpdate { event_id, embedded: Some((sequence, Embedded::Vector(vector))) }
    };
    store.replace_event(tenant, ids[0], text("gamma")).unwrap();
    store.remove_event(tenant, ids[1]).unwrap();
    let updates = [late(ids[0], 1, "alpha"), late(ids[1], 2, "beta")];
    store.store_vectors(&set, tenant, 2, &updates).unwrap();
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), []);
    fake.set(Behaviour::Work);
    catch_up(&embeddings).await;
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), [(ids[0], 3)]);
    assert_eq!(find(&store, &embeddings, &caller, "gamma").await, [ids[0]]);
}

#[tokio::test]
async fn v10a_09_a_refused_text_is_not_sent_again_once_its_event_is_gone() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    // Long enough to be sent again in shorter parts.
    let id = capture(&store, &caller, &"alpha ".repeat(1_000));
    let fake = provider().await;
    fake.set(Behaviour::RefuseLate(0, Duration::from_millis(300)));
    let embeddings = Arc::new(fake.connect(&store));
    let stepping = Arc::clone(&embeddings);
    let step = tokio::spawn(async move { stepping.step().await });
    while fake.requests.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    store.remove_event(caller.tenant(), id).unwrap();
    let _ = step.await.unwrap();
    let requests = fake.requests.lock().unwrap().clone();
    let with_text = requests.iter().flatten().filter(|text| text.contains("alpha"));
    assert_eq!(with_text.count(), 1, "it was sent again");
}

#[tokio::test]
async fn v10a_09_an_erased_event_without_words_costs_no_other_its_vector() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let id = capture(&store, &caller, &"alpha ".repeat(1_000));
    let blank = capture(&store, &caller, "beta");
    let nothing = anvay_core::Content::Json { data: serde_json::json!([""]) };
    store.replace_event(caller.tenant(), blank, nothing).unwrap();
    let fake = provider().await;
    fake.set(Behaviour::RefuseLate(600, Duration::from_millis(300)));
    let embeddings = Arc::new(fake.connect(&store));
    let stepping = Arc::clone(&embeddings);
    let step = tokio::spawn(async move { stepping.step().await });
    while fake.requests.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    store.remove_event(caller.tenant(), blank).unwrap();
    step.await.unwrap().unwrap();
    catch_up(&embeddings).await;
    assert_eq!(embeddings.totals().skipped, 0);
    assert_eq!(find(&store, &embeddings, &caller, "alpha").await, [id]);
}
