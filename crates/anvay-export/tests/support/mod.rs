//! A store with everything that one can have, and all that can be asked about it.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anvay_core::{Action, CaptureRequest, Claim, Grant, Principal, Timestamp};
use anvay_export::{ExportError, Exported, Identities, Imported, Wanted, export, import};
use anvay_storage::{FactRequest, Identity, Options, Question, Store, StoreError};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

use super::store::erasures::{erase, purge};
use super::store::facts::{at, correct, guess, record, scope, span};
use super::store::reviews::{
    POLICIES, agent, person, promotion, rejection, review_request, topic, with,
};
use super::store::{NOW, SCOPE, grant, open, request};

/// Words that only erased events, or what rested on them, have.
pub const SECRETS: [&str; 4] = ["w4Kd9Tq2", "m8Zp3Vx6", "h5Jn7Rc1", "b2Ys6Lf0"];
pub const LATER: Timestamp = Timestamp::from_micros(9_000_000);

pub struct Folders(TempDir);

impl Folders {
    pub fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    pub fn export(&self, store: &Store) -> Exported {
        export(store, None, &self.at("export"), LATER).unwrap()
    }

    pub fn import(&self, name: &str) -> Result<Imported, ExportError> {
        self.import_as(name, Wanted::default())
    }

    pub fn import_as(&self, name: &str, wanted: Wanted) -> Result<Imported, ExportError> {
        import(&self.at("export"), &self.at(name), wanted, LATER)
    }
}

pub fn contents(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    let files = fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path());
    files.map(|path| (name(&path), fs::read(path).unwrap())).collect()
}

/// Every file but the manifest, which has the time and the ID of the store.
pub fn records(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = contents(folder);
    files.retain(|name, _| !name.starts_with("manifest."));
    files
}

pub fn renamed(names: &[(&str, &str)]) -> Identities {
    let names: BTreeMap<_, _> = names.iter().copied().collect();
    Identities::parse(&serde_json::to_vec(&names).unwrap()).unwrap()
}

/// Gives both callers of [`fill`] new tokens, since an import brings none.
pub fn give_tokens(store: &Store, tenant: Uuid, names: [&str; 2]) -> [Identity; 2] {
    names.map(|name| {
        let token = format!("new token of {name}");
        let _ = store.add_credential(tenant, &Principal::parse(name).unwrap(), &token, None);
        store.authenticate(&token, NOW).unwrap()
    })
}

pub const CALLERS: [&str; 2] = ["agent:one", "user:lena"];

fn labelled(text: &str, label: &str) -> CaptureRequest {
    let labels = vec![label.to_owned()];
    CaptureRequest { labels, idempotency_key: Some(text.to_owned()), ..request(text) }
}

pub fn about(subject: &str, sources: &[Uuid], fact: FactRequest) -> FactRequest {
    let claim = Claim { subject: subject.to_owned(), ..fact.claim };
    let key = format!("{subject} {:?}", fact.change);
    FactRequest { claim, sources: sources.to_vec(), idempotency_key: Some(key), ..fact }
}

/// What [`fill`] has stored.
pub struct Filled {
    pub agent: Identity,
    pub person: Identity,
    pub events: Vec<Uuid>,
    pub erased: Vec<Uuid>,
}

/// Fills a store with some of everything. Of its erasures, one is purged, and the other has
/// only hidden its events.
pub fn fill(store: &Store) -> Filled {
    let agent = agent(store);
    let lena = person(store, &agent);
    let tenant = agent.tenant();
    let ended = Grant { expires_at: Some(at(1)), ..grant("agent:two", SCOPE, Action::Recall) };
    store.put_grant(tenant, &ended).unwrap();
    let withdrawn = Grant { revoked: true, ..grant("agent:one", POLICIES, Action::Capture) };
    store.put_grant(tenant, &withdrawn).unwrap();
    let send = |request: &CaptureRequest| store.capture(&agent, request, || NOW).unwrap().event_id;
    let mut events: Vec<_> =
        ["the first", "the second", "the third"].map(|text| send(&labelled(text, "run:7"))).into();
    let erased: Vec<_> = SECRETS.map(|word| send(&labelled(word, "run:7"))).into();
    let tell = |now, fact: &FactRequest| {
        store.change_fact(&agent, fact, || at(now)).unwrap();
    };
    tell(2_000, &about("launch", &events[..2], record(json!(5), span(0, 100))));
    tell(3_000, &about("launch", &events[2..], correct(Some(json!(7.25)), span(20, 50), 1)));
    tell(4_000, &about("launch", &[], correct(None, span(30, 40), 2)));
    tell(5_000, &about("launch", &[], guess(json!("perhaps"))));
    // One that keeps a source, one that loses a version, and one of which nothing is left.
    tell(2_000, &about("shared", &[events[0], erased[0]], record(json!(true), span(0, 100))));
    tell(2_000, &about("partly", &[events[0]], record(json!("kept"), span(0, 50))));
    let secret = record(json!(format!("partly {}", SECRETS[1])), span(50, 100));
    tell(3_000, &about("partly", &[erased[1]], secret));
    let secret = record(json!(format!("only {}", SECRETS[2])), span(0, 100));
    tell(3_000, &about("gone", &[erased[2]], secret));
    // Two reviewers, one of whom has changed the decision in a review that is erased.
    let review = |changes, key| review_request(&with(rejection(), changes), Some(key));
    events.push(send(&review(json!({}), "asha")));
    events.push(send(&review(json!({ "reviewer": "user:lena", "id": "r1" }), "lena")));
    events.push(send(&review(json!({ "reviewer": "user:omar", "id": "r2" }), "omar")));
    let changed = json!({
        "reviewer": "user:omar", "id": "r2", "decision": "approve",
        "decided_at": "2026-02-01T00:00:00Z", "reason": SECRETS[3],
    });
    let changed = send(&review(changed, "changed"));
    let lesson = promotion(topic(&rejection()).id(&scope(SCOPE)));
    events.push(store.promote(&lena, &lesson, || at(6_000)).unwrap().event_id);
    erase(store, &agent, &[erased[0], erased[1], changed]);
    purge(store);
    erase(store, &agent, &[erased[2], erased[3]]);
    let erased = erased.into_iter().chain([changed]).collect();
    Filled { agent, person: lena, events, erased }
}

const ACTIONS: [Action; 8] = [
    Action::Capture,
    Action::Lookup,
    Action::Recall,
    Action::Operate,
    Action::Assert,
    Action::Decide,
    Action::Erase,
    Action::Promote,
];

pub fn hex(hash: &[u8]) -> String {
    hash.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}

/// All answers of a store about its only tenant, as text. `callers` are those of [`CALLERS`].
pub fn answers(store: &Store, callers: &[Identity; 2], subjects: &[&str]) -> String {
    let known: Vec<_> = (0..40).map(|at| Some(at * 250)).chain([None]).collect();
    answers_at(store, callers, subjects, &known)
}

/// The same with what was known at these moments.
pub fn answers_at(
    store: &Store, callers: &[Identity; 2], subjects: &[&str], known: &[Option<i64>],
) -> String {
    let mut text = String::new();
    let mut say = |what: String| writeln!(text, "{what}").unwrap();
    let tenant = callers[0].tenant();
    for caller in callers {
        for id in store.event_ids_after(tenant, None, 10_000).unwrap() {
            say(format!("{:?}", store.event(caller, id, || NOW).unwrap()));
        }
        for id in store.belief_ids_after(tenant, None, 10_000).unwrap() {
            say(format!("{:?}", store.belief(caller, id, || NOW).unwrap()));
        }
        for path in [SCOPE, POLICIES] {
            let episode = store.episode(caller, &scope(path), "run:7", 100, || NOW);
            say(format!("{episode:?}"));
            for subject in subjects {
                for valid in [0, 10, 25, 35, 45, 75] {
                    for known in known {
                        let question = Question {
                            subject: (*subject).to_owned(),
                            predicate: None,
                            qualifiers: [].into(),
                            valid_at: Some(at(valid)),
                            known_at: known.map(at),
                            limit: 100,
                        };
                        let answer = store.ask(caller, &scope(path), &question, || NOW);
                        say(format!("{subject} {valid} {known:?} {answer:?}"));
                    }
                }
            }
            for action in ACTIONS {
                let access = store.check_access(caller, &scope(path), action, || NOW);
                say(format!("{path} {action:?} {access:?}"));
            }
        }
    }
    text
}

pub const SUBJECTS: [&str; 5] = ["launch", "shared", "partly", "gone", "list vendors"];

/// A store that [`fill`] has filled, and its export.
pub fn exported() -> (Folders, Store, Filled) {
    let folders = Folders::new();
    let store = open(&folders.at("data"));
    let filled = fill(&store);
    folders.export(&store);
    (folders, store, filled)
}

/// Requires that no server opens what an import has left.
pub fn assert_isolated(folders: &Folders) {
    let opened = Store::open(&folders.at("new"), Options::default());
    assert!(matches!(opened, Err(StoreError::Isolated)));
}
