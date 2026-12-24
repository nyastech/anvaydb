use std::cmp::Reverse;
use std::collections::HashMap;

use uuid::Uuid;

/// Weakens the lead of the first ranks, so that being in both lists counts more
/// than being first in one.
const OFFSET: u32 = 60;

/// Merges rankings of events by the sum of `1 / (60 + rank)`. Equal sums go by
/// the highest ID. Each event comes with the number of its newest change that a
/// ranking has seen.
pub fn merge(rankings: [Vec<(Uuid, u64)>; 2]) -> Vec<(Uuid, u64)> {
    let mut events = HashMap::<Uuid, (f64, u64)>::new();
    for ranking in rankings {
        for (rank, (event_id, revision)) in (OFFSET + 1..).zip(ranking) {
            let (score, newest) = events.entry(event_id).or_default();
            *score += f64::from(rank).recip();
            *newest = revision.max(*newest);
        }
    }
    let mut merged: Vec<_> = events.into_iter().collect();
    merged.sort_unstable_by_key(|(event_id, _)| Reverse(*event_id));
    // Stable, so that equal scores keep that order.
    merged.sort_by(|(_, (left, _)), (_, (right, _))| right.total_cmp(left));
    merged.into_iter().map(|(event_id, (_, revision))| (event_id, revision)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranking(ids: &[u128]) -> Vec<(Uuid, u64)> {
        ids.iter().map(|id| (Uuid::from_u128(*id), 1)).collect()
    }

    fn merged(text: &[u128], near: &[u128]) -> Vec<u128> {
        let merged = merge([ranking(text), ranking(near)]);
        merged.into_iter().map(|(id, _)| id.as_u128()).collect()
    }

    #[test]
    fn v09b_01_rankings_merge_by_reciprocal_rank_then_by_the_highest_id() {
        assert_eq!(merged(&[], &[]), []);
        assert_eq!(merged(&[5, 9, 1], &[]), [5, 9, 1]);
        assert_eq!(merged(&[], &[5, 9, 1]), [5, 9, 1]);
        // First in one list ties with first in the other.
        assert_eq!(merged(&[1, 2], &[3, 4]), [3, 1, 4, 2]);
        // 1/62 + 1/63 is more than 1/61.
        assert_eq!(merged(&[1, 2, 3], &[4, 3, 2]), [3, 2, 4, 1]);
        // The same ranks the other way round are the same sum.
        assert_eq!(merged(&[7, 8, 9], &[9, 8, 7]), [9, 7, 8]);
        let text: Vec<u128> = (0..70).collect();
        let near: Vec<u128> = (35..105).rev().collect();
        let mut expected: Vec<u128> = (0..105).collect();
        // Over a common denominator, so without any rounding.
        let part = |ranking: &[u128], id| {
            let rank = ranking.iter().position(|other| *other == id);
            rank.map(|rank| u128::try_from(61 + rank).unwrap_or(1))
        };
        let score = |id: u128| match (part(&text, id), part(&near, id)) {
            (Some(a), Some(b)) => (a + b, a * b),
            (Some(a), None) | (None, Some(a)) => (1, a),
            (None, None) => (0, 1),
        };
        expected.sort_by(|a, b| {
            let ((an, ad), (bn, bd)) = (score(*a), score(*b));
            (bn * ad).cmp(&(an * bd)).then(b.cmp(a))
        });
        assert_eq!(merged(&text, &near), expected);
    }

    #[test]
    fn the_newest_change_that_either_ranking_saw_is_kept() {
        let id = Uuid::from_u128(1);
        assert_eq!(merge([vec![(id, 4)], vec![(id, 9)]]), [(id, 9)]);
        assert_eq!(merge([vec![(id, 9)], vec![(id, 4)]]), [(id, 9)]);
    }
}
