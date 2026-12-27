//! V08b: what is accepted of a model's answer.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs;
use std::path::Path;
use std::time::Duration;

use anvay_core::Decision;
use anvay_embedding::{SettingsError, Suggester, Suggestion, SuggestionSettings, read_answer};
use serde_json::{Value, json};

const SEED: u64 = 20_261_230;
const ANSWERS: usize = 5_000;
/// Characters of one to four bytes, some of which change length in lower case.
const WORDS: [&str; 12] = [
    "lists",
    "Vendors",
    "नहीं",
    "отзыв",
    "İstanbul",
    "名簿",
    "👩‍💻",
    "e\u{301}tat",
    "\"quoted\"",
    "{}",
    "two\nlines",
    "x",
];

/// `SplitMix64`: small, seeded and stable across platforms.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((mixed ^ (mixed >> 31)) % limit as u64).unwrap()
    }
}

/// What the independent check expects of one proposal.
#[derive(PartialEq, Eq, Clone, Debug)]
struct Expected {
    subject: String,
    country: Option<&'static str>,
    decision: Decision,
    quote: String,
    start: usize,
}

/// The first place of `quote` in `text`, found by comparing characters.
fn place(text: &[char], quote: &[char]) -> usize {
    text.windows(quote.len()).position(|window| window == quote).unwrap()
}

/// A proposal, and what should come of it.
fn proposal(random: &mut Random, text: &[char]) -> (Value, Option<Expected>) {
    let subject = ["Company  Directories", "job boards", " Referrals "][random.below(3)];
    let country = [None, Some("us"), Some("uk")][random.below(3)];
    let decision = [Decision::Approve, Decision::Reject][random.below(2)];
    let (mut from, length) = (random.below(text.len()), 1 + random.below(12));
    while text[from].is_whitespace() {
        from = (from + 1) % text.len();
    }
    let quote = &text[from..text.len().min(from + length)];
    let mut campaign = json!({});
    if let Some(country) = country {
        campaign["Country"] = json!(country.to_uppercase());
    }
    let words: String = quote.iter().collect();
    let mut proposal =
        json!({ "subject": subject, "decision": decision, "campaign": campaign, "quote": words });
    let damage = random.below(16);
    match damage {
        0 => proposal["quote"] = json!(format!("{words}§")),
        1 => proposal["quote"] = json!(" \n"),
        2 => proposal["decision"] = json!("Reject!"),
        3 => proposal["reviewer"] = json!("user:asha"),
        4 => proposal["subject"] = json!("two\nlines"),
        5 => drop(proposal.as_object_mut().unwrap().remove("campaign")),
        6 => proposal["campaign"] = json!({ "country": "US", "COUNTRY": "UK" }),
        7 => proposal = json!([subject, decision, campaign, words]),
        _ => {}
    }
    let expected = Expected {
        subject: subject.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase(),
        country,
        decision,
        quote: words,
        start: place(text, quote),
    };
    (proposal, (damage > 7).then_some(expected))
}

fn equals(given: &Suggestion, expected: &Expected) -> bool {
    let country = given.topic.campaign.get("country").map(String::as_str);
    given.topic.subject == expected.subject
        && country == expected.country
        && given.topic.campaign.len() == usize::from(expected.country.is_some())
        && (given.decision, &given.quote, given.start)
            == (expected.decision, &expected.quote, expected.start)
}

/// The numbers of one answer: proposed, returned, whether that is wrong, and unsupported.
fn round(random: &mut Random) -> [usize; 4] {
    let words: Vec<&str> = (0..=random.below(40)).map(|_| WORDS[random.below(12)]).collect();
    let text = words.join(" ");
    let characters: Vec<char> = text.chars().collect();
    let count = random.below(24);
    let (proposals, checked): (Vec<_>, Vec<_>) =
        (0..count).map(|_| proposal(random, &characters)).unzip();
    let mut expected: Vec<Expected> = Vec::new();
    for each in checked.into_iter().flatten() {
        let same = |other: &Expected| {
            (&other.subject, other.country, other.decision)
                == (&each.subject, each.country, each.decision)
        };
        if !expected.iter().any(same) {
            expected.push(each);
        }
    }
    expected.truncate(8);
    let mut answer = json!({ "suggestions": proposals }).to_string();
    let broken = random.below(20) == 0;
    if broken {
        answer.pop();
    }
    if random.below(4) == 0 {
        answer = format!("```json\n{answer}\n```\n");
    }
    let Ok(given) = read_answer(&text, &answer) else {
        return [count, 0, usize::from(!broken), 0];
    };
    let right = !broken
        && given.suggestions.len() == expected.len()
        && given.left_out == count - expected.len()
        && given.suggestions.iter().zip(&expected).all(|(given, wanted)| equals(given, wanted));
    let unsupported = given.suggestions.iter().filter(|suggestion| {
        let there = characters.get(suggestion.start..suggestion.end);
        there.map(|there| there.iter().collect::<String>()).as_ref() != Some(&suggestion.quote)
    });
    [count, given.suggestions.len(), usize::from(!right), unsupported.count()]
}

#[test]
fn v08b_00_what_is_accepted_equals_an_independent_check() {
    let mut random = Random(SEED);
    let answers: Vec<[usize; 4]> = (0..ANSWERS).map(|_| round(&mut random)).collect();
    let sum = |place: usize| answers.iter().map(|answer| answer[place]).sum::<usize>();
    assert_eq!((sum(2), sum(3)), (0, 0));
    assert!(sum(1) > ANSWERS && sum(0) > 2 * sum(1), "{} of {}", sum(1), sum(0));
    let report = json!({
        "metrics": {
            "answers": answers.len(),
            "answer_mismatches": sum(2),
            "unsupported_suggestions": sum(3),
        },
        "answers": answers,
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v08b-metrics.json");
    fs::write(path, report.to_string()).unwrap();
}

#[test]
fn an_answer_that_is_not_a_list_is_a_failure_and_an_empty_list_is_not() {
    for answer in
        ["", "I cannot help with that.", "[]", "[[]]", "{}", r#"{"suggestions": {}}"#, "```"]
    {
        read_answer("text", answer).unwrap_err();
    }
    // Neither may use up the stack.
    for (open, close) in [("[", "]"), (r#"{"campaign":"#, "}")] {
        let deep = format!("{}0{}", open.repeat(20_000), close.repeat(20_000));
        let found = read_answer("text", &format!(r#"{{"suggestions": [{deep}]}}"#)).unwrap();
        assert_eq!((found.suggestions.len(), found.left_out), (0, 1));
    }
    assert_eq!(read_answer("text", r#"{"suggestions": []}"#).unwrap().left_out, 0);
    let long = "a".repeat(2_000);
    let proposal = json!({ "subject": "a", "decision": "reject", "campaign": {}, "quote": long });
    let answer = json!({ "suggestions": [proposal] }).to_string();
    assert_eq!(read_answer(&long, &answer).unwrap().left_out, 1, "a quote of the whole text");
}

#[test]
fn a_proposal_that_contradicts_itself_is_left_out() {
    for proposal in [
        r#"{"subject":"a","decision":"approve","decision":"reject","campaign":{},"quote":"text"}"#,
        r#"{"subject":"a","decision":"reject","campaign":{"c":"US","c":"UK"},"quote":"text"}"#,
        r#"{"subject":"a","decision":{"reject":null},"campaign":{},"quote":"text"}"#,
    ] {
        let answer = format!(r#"{{"suggestions": [{proposal}]}}"#);
        let found = read_answer("text", &answer).unwrap();
        assert_eq!((found.suggestions.len(), found.left_out), (0, 1), "{proposal}");
    }
}

#[test]
fn of_a_very_long_list_only_the_beginning_is_checked() {
    let of = |subject: &str, quote: &str| json!({ "subject": subject, "decision": "reject", "campaign": {}, "quote": quote });
    for (before, accepted) in [(63, 1), (64, 0)] {
        let mut proposals = vec![of("a", "invented"); before];
        proposals.push(of("b", "text"));
        let answer = json!({ "suggestions": proposals }).to_string();
        let found = read_answer("text", &answer).unwrap();
        assert_eq!((found.suggestions.len(), found.left_out), (accepted, before + 1 - accepted));
    }
}

#[test]
fn unusable_settings_are_refused_without_naming_the_key() {
    const KEY: &str = "secret-provider-key";
    let settings = |url: &str, model: &str, key: &str| {
        let timeout = Duration::from_secs(1);
        let (url, key, model) = (url.into(), Some(key.into()), model.into());
        Suggester::new(SuggestionSettings { url, key, model, timeout }).err()
    };
    let https = "https://example.com/v1/chat/completions";
    for (url, model, key, expected) in [
        ("http://example.com/", "m", KEY, SettingsError::NotEncrypted),
        ("https://user:secret-provider-key@example.com/", "m", KEY, SettingsError::Address),
        ("secret-provider-key", "m", KEY, SettingsError::Address),
        (https, " ", KEY, SettingsError::Model),
        (https, "m", "secret-provider-key\n", SettingsError::Key),
    ] {
        let error = settings(url, model, key).unwrap();
        assert!(!format!("{error} {error:?}").contains(KEY));
        assert_eq!(error, expected, "{url}");
    }
    assert_eq!(settings(https, "m", KEY), None);
}
