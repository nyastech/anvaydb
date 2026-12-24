//! Compares stored access decisions with an independent reference policy.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Identity, Options, Store, StoreError};
use serde_json::json;
use uuid::Uuid;

// These match verification/V02a/workload.toml.
const SEED: u64 = 20_261_223;
const DECISIONS: usize = 10_000;
const TENANTS: usize = 8;
const SCOPES: usize = 64;
const PRINCIPALS: usize = 32;
const GRANTS_PER_TENANT: usize = 400;
const ACTIONS: [Action; 4] = [Action::Capture, Action::Lookup, Action::Recall, Action::Operate];

/// `SplitMix64`: small, seeded and stable across platforms.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % u64::try_from(limit).unwrap()).unwrap()
    }
}

/// The expected answer, the store's answer and the nanoseconds it took. No answer
/// means the storage failed.
type Decision = (bool, Option<bool>, u64);

/// The reference: exact table lookup on plain values. It uses no product code.
/// Maps (tenant, actor, scope, action) to the first instant without access.
type Reference = HashMap<(usize, usize, usize, usize), i64>;

/// Names chosen so many are string prefixes or descendants of others.
fn scope(index: usize) -> ScopePath {
    let base = format!("org:o/ws:{}", "a".repeat(index / 4 + 1));
    let path = match index % 4 {
        0 => base,
        1 => format!("{base}/hr:private"),
        2 => format!("{base}/hr:private/user:x"),
        _ => format!("{base}/hr:privat"),
    };
    ScopePath::parse(&path).unwrap()
}

fn token(tenant: usize, actor: usize) -> String {
    format!("token-{tenant}-{actor}")
}

fn grant_all(store: &Store, tenants: &[Uuid], random: &mut Random) -> Reference {
    let mut reference = Reference::new();
    for (tenant, id) in tenants.iter().enumerate() {
        for _ in 0..GRANTS_PER_TENANT {
            let (actor, place) = (random.below(PRINCIPALS), random.below(SCOPES));
            let action = random.below(ACTIONS.len());
            let expiry = [None, Some(50), Some(100)][random.below(3)];
            let revoked = random.below(5) == 0;
            let grant = Grant {
                principal: Principal::parse(&format!("agent:{actor}")).unwrap(),
                scope: scope(place),
                action: ACTIONS[action],
                expires_at: expiry.map(Timestamp::from_micros),
                revoked,
            };
            store.put_grant(*id, &grant).unwrap();
            let until = if revoked { i64::MIN } else { expiry.unwrap_or(i64::MAX) };
            reference.insert((tenant, actor, place, action), until);
        }
    }
    reference
}

fn login_all(store: &Store, tenants: &[Uuid]) -> Vec<Vec<Identity>> {
    let login = |tenant: usize, actor: usize| {
        let principal = Principal::parse(&format!("agent:{actor}")).unwrap();
        let token = token(tenant, actor);
        store.add_credential(tenants[tenant], &principal, &token, None).unwrap();
        store.authenticate(&token, Timestamp::from_micros(0)).unwrap()
    };
    let actors = |tenant| (0..PRINCIPALS).map(|actor| login(tenant, actor)).collect();
    (0..tenants.len()).map(actors).collect()
}

/// The file becomes evidence, also when decisions were wrong. Nothing is written
/// for a store in memory, whose timing does not count.
fn write_metrics(dir: &Path, decisions: &[Decision]) {
    let kind = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output().unwrap();
    if !kind.status.success() || [&b"tmpfs"[..], b"ramfs"].contains(&kind.stdout.trim_ascii()) {
        return;
    }
    let mut times: Vec<u64> = decisions.iter().map(|decision| decision.2).collect();
    times.sort_unstable();
    // The nearest-rank percentile, as in the capture benchmark.
    let p95 = Duration::from_nanos(times[(times.len() * 95).div_ceil(100) - 1]);
    let mismatches = decisions.iter().filter(|(expected, actual, _)| *actual != Some(*expected));
    let report = json!({
        "metrics": {
            "policy_mismatches": mismatches.count(),
            "policy_decisions": decisions.len(),
            "check_p95_ms": p95.as_secs_f64() * 1_000.0,
        },
        "decisions": decisions,
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v02a-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
}

fn decide(
    store: &Store, identity: &Identity, place: &ScopePath, action: Action, now: i64, expected: bool,
) -> Decision {
    let started = Instant::now();
    let result = store.check_access(identity, place, action, || Timestamp::from_micros(now));
    let time = u64::try_from(started.elapsed().as_nanos()).unwrap();
    // A storage failure is not a denial, so it is neither answer.
    let actual = match result {
        Ok(()) => Some(true),
        Err(StoreError::Denied) => Some(false),
        Err(_) => None,
    };
    (expected, actual, time)
}

#[test]
fn ten_thousand_decisions_match_the_reference_policy() {
    // Beside the build, since the system folder for temporary files may be in memory.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let mut random = Random(SEED);
    let tenants: Vec<Uuid> = (0..TENANTS).map(|_| store.create_tenant().unwrap()).collect();
    let identities = login_all(&store, &tenants);
    let reference = grant_all(&store, &tenants, &mut random);
    let granted: Vec<_> = {
        let mut keys: Vec<_> = reference.keys().copied().collect();
        keys.sort_unstable();
        keys
    };

    let mut decisions: Vec<Decision> = Vec::with_capacity(DECISIONS);
    let mut mismatches = Vec::new();
    for _ in 0..DECISIONS {
        // Half start from a real grant, then half of those change one part.
        let mut key = granted[random.below(granted.len())];
        match random.below(8) {
            0..=3 => {
                key = (random.below(TENANTS), random.below(PRINCIPALS), random.below(SCOPES), 0);
            }
            4 => key.0 = random.below(TENANTS),
            5 => key.2 = random.below(SCOPES),
            _ => {}
        }
        let now = [0, 49, 50, 99, 100][random.below(5)];
        let expected = reference.get(&key).is_some_and(|until| now < *until);
        let identity = &identities[key.0][key.1];
        let decision = decide(&store, identity, &scope(key.2), ACTIONS[key.3], now, expected);
        if decision.1 != Some(expected) {
            mismatches.push(format!("{key:?} at {now}: {decision:?}"));
        }
        decisions.push(decision);
    }
    write_metrics(dir.path(), &decisions);
    assert!(mismatches.is_empty(), "{mismatches:?}");
    let allowed = decisions.iter().filter(|decision| decision.0).count();
    // Guards against a workload that only tests one answer.
    assert!((1_000..9_000).contains(&allowed), "{allowed}");
}

/// Each round revokes a credential and only then adds the grant, so the two are
/// never live together and every concurrent check must be denied.
#[test]
fn credential_and_grant_are_checked_at_the_same_moment() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    let (principal, now) = (Principal::parse("agent:one").unwrap(), Timestamp::from_micros(0));
    for round in 0..200 {
        let (token, place) =
            (format!("t{round}"), ScopePath::parse(&format!("ws:{round}")).unwrap());
        store.add_credential(tenant, &principal, &token, None).unwrap();
        let identity = store.authenticate(&token, now).unwrap();
        let done = AtomicBool::new(false);
        thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    while !done.load(Ordering::Acquire) {
                        let result = store.check_access(&identity, &place, Action::Lookup, || now);
                        assert!(matches!(result, Err(StoreError::Denied)), "{result:?}");
                    }
                });
            }
            store.revoke_credential(&token).unwrap();
            let grant = Grant {
                principal: principal.clone(),
                scope: place.clone(),
                action: Action::Lookup,
                expires_at: None,
                revoked: false,
            };
            store.put_grant(tenant, &grant).unwrap();
            done.store(true, Ordering::Release);
        });
    }
}

/// Actor `n` holds one grant only: `ACTIONS[n]` on `ws:a`.
#[test]
fn v02a_02_07_a_grant_covers_only_its_own_scope_and_action() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let (tenant, now) = (store.create_tenant().unwrap(), Timestamp::from_micros(0));
    for (actor, granted) in ACTIONS.into_iter().enumerate() {
        let principal = Principal::parse(&format!("agent:{actor}")).unwrap();
        store.add_credential(tenant, &principal, &token(0, actor), None).unwrap();
        let scope = ScopePath::parse("ws:a").unwrap();
        let grant = Grant { principal, scope, action: granted, expires_at: None, revoked: false };
        store.put_grant(tenant, &grant).unwrap();
        let identity = store.authenticate(&token(0, actor), now).unwrap();
        for place in ["ws:a", "ws:ab", "ws:a/user:x"] {
            for action in ACTIONS {
                let scope = ScopePath::parse(place).unwrap();
                let result = store.check_access(&identity, &scope, action, || now);
                if place == "ws:a" && action == granted {
                    assert!(result.is_ok(), "{granted:?}: {result:?}");
                } else {
                    let denied = matches!(result, Err(StoreError::Denied));
                    assert!(denied, "{granted:?} grant, {action:?} on {place}: {result:?}");
                }
            }
        }
    }
}

#[test]
fn v02a_03_department_access_does_not_reach_a_restricted_hr_scope() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let (tenant, now) = (store.create_tenant().unwrap(), Timestamp::from_micros(0));
    let principal = Principal::parse("user:member").unwrap();
    store.add_credential(tenant, &principal, "member", None).unwrap();
    let department = ScopePath::parse("org:o/dept:people").unwrap();
    for action in ACTIONS {
        let (principal, scope) = (principal.clone(), department.clone());
        let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
        store.put_grant(tenant, &grant).unwrap();
    }
    let member = store.authenticate("member", now).unwrap();
    for action in ACTIONS {
        assert!(store.check_access(&member, &department, action, || now).is_ok());
        for restricted in ["org:o/dept:people/hr:restricted", "org:o/hr:restricted"] {
            let scope = ScopePath::parse(restricted).unwrap();
            let result = store.check_access(&member, &scope, action, || now);
            assert!(matches!(result, Err(StoreError::Denied)), "{restricted}: {result:?}");
        }
    }
}
