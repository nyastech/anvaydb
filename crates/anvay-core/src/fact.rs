//! What a fact is, and how a correction changes what is known. See
//! `docs/decisions/0009-facts-and-time.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{InvalidInput, Principal, ScopePath, Timestamp};

const MAX_NAME_BYTES: usize = 256;
const MAX_QUALIFIERS: usize = 8;
const MAX_VALUE_BYTES: usize = 4 * 1024;
const MAX_SOURCES: usize = 16;
const MAX_REASON_BYTES: usize = 1024;

/// From `from` up to, but not including, `to`. Without an end, until further
/// notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub from: Timestamp,
    pub to: Option<Timestamp>,
}

impl Span {
    #[must_use]
    pub fn contains(&self, moment: Timestamp) -> bool {
        self.from <= moment && self.to.is_none_or(|to| moment < to)
    }

    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.to.is_none_or(|to| other.from < to) && other.to.is_none_or(|to| self.from < to)
    }

    fn is_empty(&self) -> bool {
        self.to.is_some_and(|to| to <= self.from)
    }

    /// The parts of this span before and after `cut`, which overlaps it.
    fn without(&self, cut: &Self) -> impl Iterator<Item = Self> + use<> {
        let before = Self { from: self.from, to: Some(cut.from) };
        let after = cut.to.map(|from| Self { from, to: self.to });
        [Some(before), after].into_iter().flatten().filter(|part| !part.is_empty())
    }

    /// # Errors
    /// Returns an error if nothing is inside, or an end cannot be written as text.
    pub fn validate(&self) -> Result<(), InvalidInput> {
        if self.is_empty() {
            return Err(InvalidInput::new("valid", "must end after it starts"));
        }
        self.from.to_rfc3339()?;
        self.to.map_or(Ok(()), |to| to.to_rfc3339().map(|_| ()))
    }
}

/// What a fact is about. Its value is not part of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Claim {
    pub subject: String,
    pub predicate: String,
    pub qualifiers: BTreeMap<String, String>,
}

/// Whether a character can break a line, or controls something else. Unicode does
/// not count its own two separators as control characters.
#[must_use]
pub const fn breaks_or_controls(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

fn check_name(name: &str, field: &'static str) -> Result<(), InvalidInput> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(InvalidInput::new(field, "must be 1 to 256 bytes"));
    }
    if name.trim() != name || name.contains(breaks_or_controls) {
        return Err(InvalidInput::new(
            field,
            "has outer spaces, line breaks or control characters",
        ));
    }
    Ok(())
}

/// Checks the names of a claim, or of a question about claims.
///
/// # Errors
/// Returns the first field that breaks a limit.
pub fn check_names(
    subject: &str, predicate: Option<&str>, qualifiers: &BTreeMap<String, String>,
) -> Result<(), InvalidInput> {
    check_name(subject, "subject")?;
    predicate.map_or(Ok(()), |predicate| check_name(predicate, "predicate"))?;
    if qualifiers.len() > MAX_QUALIFIERS {
        return Err(InvalidInput::new("qualifiers", "must have at most 8 entries"));
    }
    qualifiers.iter().try_for_each(|(name, value)| {
        check_name(name, "qualifiers")?;
        check_name(value, "qualifiers")
    })
}

impl Claim {
    /// # Errors
    /// Returns the first field that breaks a limit.
    pub fn validate(&self) -> Result<(), InvalidInput> {
        check_names(&self.subject, Some(&self.predicate), &self.qualifiers)
    }

    /// The same for equal claims of one scope, and only for them.
    #[must_use]
    pub fn id(&self, scope: &ScopePath) -> Uuid {
        let mut hash = Sha256::new();
        let named = self.qualifiers.iter().flat_map(<[&String; 2]>::from);
        for part in [scope.as_str(), &self.subject, &self.predicate]
            .into_iter()
            .chain(named.map(String::as_str))
        {
            // The length keeps neighbouring parts from running together.
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        let mut id = [0; 16];
        id.iter_mut().zip(hash.finalize()).for_each(|(to, from)| *to = from);
        uuid::Builder::from_custom_bytes(id).into_uuid()
    }
}

/// How many verified values a claim can have at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    One,
    Many,
}

/// Line breaks and tabs are the only control characters in a text. Others have no
/// use, and take six times their size in a reply.
fn is_text(text: &str, most: usize) -> bool {
    let odd = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    !text.trim().is_empty() && text.len() <= most && !text.chars().any(odd)
}

/// Who stands behind a version, on what grounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Basis {
    pub actor: Principal,
    /// Events that support it.
    pub sources: Vec<Uuid>,
    pub reason: Option<String>,
}

impl Basis {
    /// # Errors
    /// Returns the first field that breaks a limit.
    pub fn validate(&self) -> Result<(), InvalidInput> {
        if self.sources.len() > MAX_SOURCES {
            return Err(InvalidInput::new("sources", "must have at most 16 entries"));
        }
        let reason = self.reason.as_deref();
        if reason.is_some_and(|text| !is_text(text, MAX_REASON_BYTES)) {
            return Err(InvalidInput::new(
                "reason",
                "must be 1 to 1024 bytes without control characters",
            ));
        }
        Ok(())
    }
}

/// One value of a claim, with when it held and when this was known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub value: Value,
    pub valid: Span,
    pub recorded: Span,
    pub verified: bool,
    pub basis: Basis,
    /// Who ended that it is known, and why.
    pub closed_by: Option<Basis>,
}

impl Version {
    #[must_use]
    pub fn holds(&self, valid_at: Timestamp, known_at: Timestamp) -> bool {
        self.valid.contains(valid_at) && self.recorded.contains(known_at)
    }
}

/// # Errors
/// Returns an error unless this is a text, number or boolean of moderate size.
pub fn check_value(value: &Value) -> Result<(), InvalidInput> {
    let fits = match value {
        Value::String(text) => is_text(text, MAX_VALUE_BYTES),
        Value::Number(_) | Value::Bool(_) => true,
        Value::Null | Value::Array(_) | Value::Object(_) => false,
    };
    if fits {
        Ok(())
    } else {
        Err(InvalidInput::new(
            "value",
            "must be a number, a boolean, or a text of 1 to 4096 bytes without control characters",
        ))
    }
}

/// Writes a whole number in one way, so that 5 and 5.0 are the same value.
#[must_use]
pub fn normalize(value: Value) -> Value {
    let whole = value.as_f64().filter(|number| value.is_f64() && number.fract() == 0.0);
    // The shortest digits that name this number, which are those that were sent.
    // Adding zero takes the sign from a zero.
    let same = whole.and_then(|number| serde_json::from_str(&(number + 0.0).to_string()).ok());
    match same {
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => Value::Number(number),
        _ => value,
    }
}

/// A change to the verified versions of a claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Correction {
    /// Nothing withdraws the claim for the span.
    pub value: Option<Value>,
    pub valid: Span,
    /// With many values, the only one that is replaced.
    pub replaces: Option<Value>,
}

impl Correction {
    /// Whether it takes the place of a version, instead of only adding one.
    #[must_use]
    pub fn replaces_any(&self, known: &[Version]) -> bool {
        known.iter().any(|version| {
            let meant = self.replaces.as_ref().is_none_or(|replaced| *replaced == version.value);
            version.verified && meant && version.valid.overlaps(&self.valid)
        })
    }
}

/// The versions known now, after a correction, and those it closed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Positions in the versions given.
    pub closed: Vec<usize>,
    pub added: Vec<Version>,
}

/// Applies a correction that becomes known at `now`. `known` holds the versions
/// known until then, and `now` is later than the start of each.
#[must_use]
pub fn correct(
    known: &[Version], correction: &Correction, basis: &Basis, now: Timestamp,
) -> Outcome {
    let Correction { value, valid, replaces } = correction;
    let recorded = Span { from: now, to: None };
    let mut outcome = Outcome::default();
    for (position, version) in known.iter().enumerate() {
        let meant = replaces.as_ref().is_none_or(|replaced| *replaced == version.value)
            // One value never overlaps itself.
            || value.as_ref() == Some(&version.value);
        if !version.verified || !meant || !version.valid.overlaps(valid) {
            continue;
        }
        outcome.closed.push(position);
        let kept = version.valid.without(valid);
        outcome.added.extend(kept.map(|valid| Version { valid, recorded, ..version.clone() }));
    }
    if let Some(value) = value {
        let (value, valid, basis) = (value.clone(), *valid, basis.clone());
        let version = Version { value, valid, recorded, verified: true, basis, closed_by: None };
        outcome.added.push(version);
    }
    outcome
}

/// Whether recording `value` for `valid` would contradict or repeat a verified
/// version known now.
#[must_use]
pub fn conflicts(known: &[Version], cardinality: Cardinality, value: &Value, valid: &Span) -> bool {
    known.iter().any(|version| {
        let competes = cardinality == Cardinality::One || version.value == *value;
        version.verified && competes && version.valid.overlaps(valid)
    })
}
