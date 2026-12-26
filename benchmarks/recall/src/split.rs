//! V08a: lessons from earlier campaigns, questions of later ones, and the fixed rule by
//! which an agent decides from what a recall returned.
//!
//! Every subject has a hidden verdict that depends on the campaign. Reviewers mostly
//! know it, sometimes err and sometimes change their mind, and other agents copy what
//! they said. Neither kind of recall sees the verdict. All of it is made up, so it does
//! not show how much a real campaign would gain.

use std::collections::BTreeMap;
use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Result;
use crate::data::{self, Random, WORKSPACES};

const SEED: u64 = 20_261_228;
const SUBJECTS: usize = 20;
const QUESTIONS: usize = 2_000;
const FROZEN: &str = include_str!("../frozen/campaign-split.jsonl");

const PRODUCTS: [&str; 4] = ["payroll", "suppliers", "insurance", "training"];
const COUNTRIES: [&str; 3] = ["us", "uk", "in"];
const SIZES: [&str; 2] = ["small", "large"];
const REVIEWERS: usize = 6;

type Campaign = BTreeMap<String, String>;

/// Whether to propose a subject in a later campaign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub workspace: usize,
    pub subject: String,
    pub campaign: Campaign,
    /// The hidden verdict: reviewers reject the subject in such a campaign.
    pub rejected: bool,
}

/// What an agent captured in an earlier campaign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lesson {
    pub workspace: usize,
    pub content: Value,
    /// Reviews are feedback, and the rest only mentions the subject.
    pub is_review: bool,
}

struct Subject {
    name: String,
    /// Where it is rejected, if anywhere. It is fine in all other campaigns.
    bad: Option<Campaign>,
    /// Where it was tried.
    tried: Campaign,
}

fn campaign(names: &[(&str, &str)]) -> Campaign {
    names.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
}

fn pick<'a>(random: &mut Random, from: &[&'a str]) -> &'a str {
    from.get(random.below(from.len())).copied().unwrap_or_default()
}

fn holds(narrow: &Campaign, wide: &Campaign) -> bool {
    narrow.iter().all(|(name, value)| wide.get(name) == Some(value))
}

fn subject(random: &mut Random, number: usize) -> Subject {
    // Each name has a word of its own, and shares the other one with many.
    let name = format!("{} {}", data::word(data::VOCABULARY + number), data::words(random, 1));
    let (product, country) = (pick(random, &PRODUCTS), pick(random, &COUNTRIES));
    let of_product = campaign(&[("product", product)]);
    let of_both = campaign(&[("product", product), ("country", country)]);
    let (bad, tried) = match random.below(20) {
        0..7 => (Some(of_product.clone()), of_product),
        7..12 => (Some(of_both.clone()), of_both),
        12..14 => (Some(Campaign::new()), Campaign::new()),
        _ => (None, of_product),
    };
    Subject { name, bad, tried }
}

fn review(
    random: &mut Random, subject: &Subject, campaign: &Campaign, reject: bool, reviewer: usize,
    day: usize,
) -> Value {
    let words = 8 + random.below(16);
    json!({ "review": {
        "subject": subject.name,
        "campaign": campaign,
        "decision": if reject { "reject" } else { "approve" },
        "reviewer": format!("user:reviewer{reviewer}"),
        "decided_at": format!("2026-{:02}-{:02}T00:00:00Z", 1 + day / 28, 1 + day % 28),
        "reason": data::words(random, words),
    } })
}

/// The reviews of one subject in one campaign, with their copies.
fn reviews(random: &mut Random, subject: &Subject, campaign: &Campaign) -> Vec<Value> {
    let truth = subject.bad.as_ref().is_some_and(|bad| holds(bad, campaign));
    let (first, mut all) = (random.below(REVIEWERS), Vec::new());
    for reviewer in 0..3 {
        let who = (first + reviewer) % REVIEWERS;
        let day = random.below(150);
        // One in seven errs, and one in ten corrects an error later.
        let reject = truth != (random.below(7) == 0);
        if random.below(10) == 0 {
            all.push(review(random, subject, campaign, !truth, who, day));
            all.push(review(random, subject, campaign, truth, who, day + 60));
        } else {
            all.push(review(random, subject, campaign, reject, who, day));
        }
    }
    let mut copied = Vec::new();
    for said in all {
        // Few reviews are passed on often. In all, half of them are copies.
        let copies = if random.below(3) == 0 { 1 + random.below(5) } else { 0 };
        copied.extend((0..=copies).map(|_| said.clone()));
    }
    copied
}

fn mention(random: &mut Random, subject: &Subject) -> Value {
    let (before, after) = (4 + random.below(12), 4 + random.below(12));
    let (before, after) = (data::words(random, before), data::words(random, after));
    json!({ "note": format!("{before} {} {after}", subject.name) })
}

fn shuffle<T>(random: &mut Random, items: &mut [T]) {
    for last in (1..items.len()).rev() {
        items.swap(last, random.below(last + 1));
    }
}

fn question(random: &mut Random, workspace: usize, subject: &Subject) -> Question {
    let mut campaign = campaign(&[
        ("product", pick(random, &PRODUCTS)),
        ("country", pick(random, &COUNTRIES)),
        ("size", pick(random, &SIZES)),
    ]);
    // Half of the later campaigns are like the earlier one.
    if random.below(2) == 0 {
        campaign.extend(subject.tried.clone());
    }
    let rejected = subject.bad.as_ref().is_some_and(|bad| holds(bad, &campaign));
    Question { workspace, subject: subject.name.clone(), campaign, rejected }
}

/// The lessons in the order of their capture, and the questions.
pub fn build() -> (Vec<Lesson>, Vec<Question>) {
    let mut random = Random::new(SEED);
    let (mut lessons, mut questions) = (Vec::new(), Vec::new());
    for number in 0..WORKSPACES * SUBJECTS {
        let workspace = number / SUBJECTS;
        let subject = subject(&mut random, number);
        let mut said = reviews(&mut random, &subject, &subject.tried);
        if random.below(2) == 0 {
            let mut other = subject.tried.clone();
            other.insert("product".into(), pick(&mut random, &PRODUCTS).into());
            if other != subject.tried {
                said.extend(reviews(&mut random, &subject, &other));
            }
        }
        let mentions = random.below(8);
        let mut told: Vec<_> = said.into_iter().map(|content| (content, true)).collect();
        told.extend((0..mentions).map(|_| (mention(&mut random, &subject), false)));
        let of = |(content, is_review)| Lesson { workspace, content, is_review };
        lessons.extend(told.into_iter().map(of));
        questions.push(question(&mut random, workspace, &subject));
    }
    questions.truncate(QUESTIONS);
    shuffle(&mut random, &mut lessons);
    (lessons, questions)
}

/// The lessons, and the questions as they were frozen before the code of recall.
pub fn frozen() -> Result<(Vec<Lesson>, Vec<Question>)> {
    let (lessons, _) = build();
    let mut lines = FROZEN.lines();
    if lines.next() != Some(&heading(&lessons)) {
        return Err("the lessons are not the frozen ones".into());
    }
    Ok((lessons, lines.map(serde_json::from_str).collect::<std::result::Result<_, _>>()?))
}

/// The lessons take too much space, so the file only has their number and digest (FNV-1a).
fn heading(lessons: &[Lesson]) -> String {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    for lesson in lessons {
        let line = format!("{} {} {}\n", lesson.workspace, lesson.is_review, lesson.content);
        for byte in line.bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    json!({ "lessons": lessons.len(), "digest": format!("{digest:016x}") }).to_string()
}

/// One question per line.
pub fn write(mut out: impl Write) -> Result<()> {
    let (lessons, questions) = build();
    writeln!(out, "{}", heading(&lessons))?;
    for question in questions {
        writeln!(out, "{}", serde_json::to_string(&question)?)?;
    }
    Ok(())
}

// ==============================================================
// The rule
// ==============================================================

/// What one returned item says about a subject, whether it is an event or a belief.
#[derive(Debug, PartialEq, Eq)]
pub struct Says {
    subject: String,
    campaign: Campaign,
    reject: bool,
}

/// Reads an event as an agent would: from the text that recall returned. Nothing if the
/// text is not a review or was cut before it said enough.
pub fn read_event(event: &Value) -> Option<Says> {
    let text = event.get("text")?.as_str()?;
    let after = |name: &str| text.split_once(name).map(|(_, rest)| rest);
    let decision = after("decision: ")?;
    let subject = after("subject: ")?.split([';', ')']).next()?.to_owned();
    let campaign = after("campaign: (").and_then(|rest| rest.split(')').next()).unwrap_or_default();
    let names = campaign.split("; ").filter_map(|pair| pair.split_once(": "));
    let campaign = names.map(|(name, value)| (name.to_owned(), value.to_owned())).collect();
    Some(Says { subject, campaign, reject: decision.starts_with("reject") })
}

/// Nothing if the reviewers disagree.
pub fn read_belief(belief: &Value) -> Option<Says> {
    let campaign = serde_json::from_value(belief.get("campaign")?.clone()).ok()?;
    let subject = belief.get("subject")?.as_str()?.to_owned();
    Some(Says { subject, campaign, reject: belief.get("decision")?.as_str()? == "reject" })
}

/// Whether the agent proposes the subject: unless more of what it was told rejects it in
/// campaigns that include this one than approves it. What is about other campaigns does
/// not count, also if it comes from an event.
pub fn proposes(question: &Question, told: &[Says]) -> bool {
    let applies = |says: &&Says| {
        says.subject == question.subject && holds(&says.campaign, &question.campaign)
    };
    let (rejecting, approving): (Vec<_>, Vec<_>) =
        told.iter().filter(applies).partition(|says| says.reject);
    rejecting.len() <= approving.len()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn v08a_05_the_split_is_the_one_that_was_frozen() {
        let mut now = Vec::new();
        write(&mut now).unwrap();
        assert!(String::from_utf8(now).unwrap() == FROZEN);
        let (lessons, questions) = frozen().unwrap();
        assert_eq!(questions.len(), QUESTIONS);
        let rejected = questions.iter().filter(|question| question.rejected).count();
        assert!((500..1_200).contains(&rejected), "{rejected}");
        let reviews = lessons.iter().filter(|lesson| lesson.is_review).count();
        assert!((8_000..25_000).contains(&reviews), "{reviews}");
    }

    #[test]
    fn the_rule_treats_events_and_beliefs_alike() {
        let asked = campaign(&[("product", "payroll"), ("country", "us")]);
        let question =
            Question { workspace: 0, subject: "a b".into(), campaign: asked, rejected: true };
        let event = |decision: &str, product: &str| {
            let text = format!(
                "review: (campaign: (country: us; product: {product}); decided_at: 2026; \
                 decision: {decision}; reason: x; reviewer: user:y; subject: a b)"
            );
            read_event(&json!({ "text": text })).unwrap()
        };
        let belief = |decision: &str, product: &str| {
            let campaign = json!({ "country": "us", "product": product });
            let belief = json!({ "subject": "a b", "campaign": campaign, "decision": decision });
            read_belief(&belief).unwrap()
        };
        assert_eq!(event("reject", "payroll"), belief("reject", "payroll"));
        assert!(!proposes(&question, &[event("reject", "payroll")]));
        assert!(proposes(&question, &[event("reject", "payroll"), event("approve", "payroll")]));
        assert!(proposes(&question, &[belief("reject", "suppliers")]));
        assert!(proposes(&question, &[]));
        assert_eq!(read_event(&json!({ "text": "note: a b" })), None);
        let tied = json!({ "subject": "a b", "campaign": {}, "decision": null });
        assert_eq!(read_belief(&tied), None);
        let everywhere = "review: (decision: reject; subject: a b)";
        assert!(!proposes(&question, &[read_event(&json!({ "text": everywhere })).unwrap()]));
    }
}
