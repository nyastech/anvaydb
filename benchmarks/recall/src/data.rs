//! Synthetic events over workspaces of very different sizes.

use std::path::Path;

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_storage::{Identity, Options, Store};
use serde_json::json;
use uuid::Uuid;

use crate::Result;

pub const WORKSPACES: usize = 100;
pub const TENANTS: usize = 4;
pub const VOCABULARY: usize = 5_000;
const NOW: Timestamp = Timestamp::from_micros(0);

/// A small generator (`SplitMix64`), so that a seed gives the same data anywhere.
pub struct Random(u64);

impl Random {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % (limit as u64)).unwrap_or(0)
    }

    /// The first numbers are the most likely: number n about 1/n as often as
    /// the first, like words in text or the sizes of customers.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn skewed(&mut self, limit: usize) -> usize {
        let part = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        ((((limit + 1) as f64).ln() * part).exp() as usize - 1).min(limit - 1)
    }
}

/// A different made-up word for every number.
pub fn word(number: usize) -> String {
    const START: [&str; 16] =
        ["b", "ch", "d", "f", "g", "k", "l", "m", "n", "p", "r", "s", "t", "v", "w", "z"];
    const END: [&str; 5] = ["a", "e", "i", "o", "u"];
    let mut rest = number + START.len() * END.len();
    let mut word = String::new();
    while rest > 0 {
        let part = rest % (START.len() * END.len());
        word.push_str(START.get(part / END.len()).unwrap_or(&""));
        word.push_str(END.get(part % END.len()).unwrap_or(&""));
        rest /= START.len() * END.len();
    }
    word
}

pub fn words(random: &mut Random, count: usize) -> String {
    let words: Vec<String> = (0..count).map(|_| word(random.skewed(VOCABULARY))).collect();
    words.join(" ")
}

/// Names repeat between tenants, so a missing tenant check would show.
pub fn scope(workspace: usize) -> String {
    format!("org:demo/ws:{}", workspace / TENANTS)
}

pub const fn tenant(workspace: usize) -> usize {
    workspace % TENANTS
}

pub fn token(tenant: usize) -> String {
    format!("bench-token-{tenant}")
}

/// Part of every text, to show which workspace a result really came from.
pub fn marker(workspace: usize) -> String {
    format!("workspace{workspace}x")
}

pub fn content(random: &mut Random, workspace: usize) -> Content {
    let count = 10 + random.below(40);
    let text = format!("{} {}", words(random, count), marker(workspace));
    if random.below(2) == 0 {
        Content::Text { text }
    } else {
        let company = words(random, 2);
        let score = random.below(100);
        Content::Json { data: json!({ "company": company, "note": text, "score": score }) }
    }
}

pub fn request(content: Content, workspace: usize, second: i64) -> Result<CaptureRequest> {
    Ok(CaptureRequest {
        scope: ScopePath::parse(&scope(workspace))?,
        modality: Modality::Feedback,
        content,
        observed_at: Timestamp::from_micros(1_790_000_000_000_000 + second * 1_000_000),
        labels: vec!["review".into()],
        idempotency_key: None,
    })
}

/// A store whose tenants may do everything in their workspaces.
pub fn store(dir: &Path) -> Result<(Store, Vec<Identity>)> {
    let store = Store::open(dir, Options::default())?;
    let principal = Principal::parse("agent:bench")?;
    let mut callers = Vec::new();
    for tenant in 0..TENANTS {
        let mut grants = Vec::new();
        for workspace in (tenant..WORKSPACES).step_by(TENANTS) {
            for action in [Action::Capture, Action::Lookup, Action::Recall] {
                grants.push(Grant {
                    principal: principal.clone(),
                    scope: ScopePath::parse(&scope(workspace))?,
                    action,
                    expires_at: None,
                    revoked: false,
                });
            }
        }
        store.provision(Uuid::now_v7(), &principal, &token(tenant), &grants)?;
        callers.push(store.authenticate(&token(tenant), NOW)?);
    }
    Ok((store, callers))
}

pub fn caller(callers: &[Identity], workspace: usize) -> Result<&Identity> {
    Ok(callers.get(tenant(workspace)).ok_or("no such tenant")?)
}

pub fn capture(
    store: &Store, callers: &[Identity], random: &mut Random, second: usize,
) -> Result<(usize, Uuid)> {
    let workspace = random.skewed(WORKSPACES);
    let request = request(content(random, workspace), workspace, i64::try_from(second)?)?;
    let captured = store.capture(caller(callers, workspace)?, &request, || NOW)?;
    Ok((workspace, captured.event_id))
}
