//! Finds the way through the ledger that ends at the mark.

use std::collections::{BTreeMap, BTreeSet};

use anvay_storage::{ControlEntry, ControlHead};

use crate::BackupError;
use crate::ledger::Part;
use crate::place::Place;
use crate::restore::isolated;

const OTHER: &str = "the ledger is not the one of this checkpoint; to restore an older one, name it and \
                     an empty folder";

/// A part on the way, and up to where it is needed. What it has after that is in the next one
/// too, and could be of another history here.
pub struct Step {
    pub part: Part,
    pub to: u64,
}

/// The parts by where they lead to.
struct Ends<'a> {
    /// By their first entries.
    parts: &'a [Part],
    /// For each part, how far it or any before it goes.
    farthest: Vec<u64>,
    by_end: BTreeMap<(u64, &'a str), Vec<&'a Part>>,
}

/// A part to try, which may have the entry that this is the head of.
type Try<'a> = (&'a Part, ControlHead);

impl<'a> Ends<'a> {
    /// They are in order, and the last of a list is tried first. That is to be the longest.
    fn new(parts: &'a [Part]) -> Self {
        let mut ends: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for part in parts.iter().rev() {
            ends.entry(part.end()).or_default().push(part);
        }
        let farthest = parts.iter().scan(0, |most, part| {
            *most = part.last.max(*most);
            Some(*most)
        });
        Self { parts, farthest: farthest.collect(), by_end: ends }
    }

    fn ending(&self, at: ControlHead) -> Vec<Try<'a>> {
        let hash = at.hash.to_string();
        let found = self.by_end.get(&(at.sequence, hash.as_str())).into_iter().flatten();
        found.map(|part| (*part, at)).collect()
    }

    /// Those that have one of these places, but go on after it. This looks at more parts, so
    /// it is only for when none that ends at one of them leads on.
    ///
    /// All places are on one way, so a part that has the lowest in it as it should be has the
    /// others too, or is of another history after it. So only that one is tried.
    fn going_on(&self, reached: &BTreeMap<u64, ControlHead>) -> Vec<Try<'a>> {
        let has = |part: &'a Part| {
            let (_, at) = reached.range(part.first..part.last).next()?;
            Some((part, *at))
        };
        let (Some((lowest, _)), Some((highest, _))) =
            (reached.first_key_value(), reached.last_key_value())
        else {
            return Vec::new();
        };
        // The others begin after all places, or end before them. Without this, a long chain of
        // parts that overlap would take a look at the whole ledger for each of them.
        let near = self.parts.partition_point(|part| part.first <= *highest);
        let near = self.parts.iter().zip(&self.farthest).take(near).rev();
        near.take_while(|(_, farthest)| *farthest > lowest)
            .filter_map(|(part, _)| has(part))
            .collect()
    }
}

/// The parts that lead from a place in the ledger to the mark, found from the end, where only
/// one hash fits. Also what each entry on the way ends with.
pub async fn marked(
    ledger: &Place, parts: &[Part], own: ControlHead, mark: ControlHead,
) -> Result<(Vec<Step>, BTreeMap<u64, ControlHead>), BackupError> {
    if mark.sequence < own.sequence {
        return Err(isolated("the mark is older than the checkpoint"));
    }
    let ends = Ends::new(parts);
    // Parts can overlap, so one that fits can lead to where another is missing. Then the next
    // one is tried. Each place is left only once, however it was reached.
    let (mut after, mut heads) = (BTreeMap::new(), BTreeMap::new());
    let (mut at, mut lowest) = (mark, mark.sequence);
    let (mut open, mut reached) = (ends.ending(mark), BTreeMap::from([(mark.sequence, mark)]));
    let mut damaged = BTreeSet::new();
    while at.sequence > own.sequence {
        let Some((part, to)) = open.pop() else {
            if reached.is_empty() {
                let missing = format!("the ledger has no intact entries up to number {lowest}");
                return Err(isolated(missing));
            }
            // Each place once, so that a lost part is found out in one pass.
            open = ends.going_on(&std::mem::take(&mut reached));
            continue;
        };
        if after.contains_key(&part.first.saturating_sub(1)) {
            continue;
        }
        let read = read(ledger, part, &mut damaged).await?;
        let Some(mut entries) = read else { continue };
        entries.retain(|entry| entry.sequence <= to.sequence);
        let (Some(first), Some(last)) = (entries.first(), entries.last()) else { continue };
        // One that goes on can be of another history.
        if last.head() != to {
            continue;
        }
        at = first.before()?;
        // Its end is on the way, and so is all that leads to it.
        heads.extend(entries.iter().map(|entry| (entry.sequence, entry.head())));
        lowest = lowest.min(at.sequence);
        after.insert(at.sequence, (part, to.sequence));
        open.extend(ends.ending(at));
        reached.insert(at.sequence, at);
    }
    // Also inside of a part. If none was read, the store is at the mark already.
    if *heads.get(&own.sequence).unwrap_or(&at) != own {
        return Err(isolated(OTHER));
    }
    Ok((in_order(&after, at.sequence, mark.sequence), heads))
}

/// A damaged part can fit many places. It is read only once.
async fn read(
    ledger: &Place, part: &Part, damaged: &mut BTreeSet<String>,
) -> Result<Option<Vec<ControlEntry>>, BackupError> {
    if damaged.contains(&part.key()) {
        return Ok(None);
    }
    let entries = part.read(ledger).await?;
    if entries.is_none() {
        damaged.insert(part.key());
    }
    Ok(entries)
}

/// The steps from one place to another, by what each comes after.
fn in_order(after: &BTreeMap<u64, (&Part, u64)>, mut from: u64, end: u64) -> Vec<Step> {
    let mut way = Vec::new();
    while let Some((part, to)) = after.get(&from).filter(|_| from < end) {
        way.push(Step { part: Part::clone(part), to: *to });
        from = *to;
    }
    way
}
