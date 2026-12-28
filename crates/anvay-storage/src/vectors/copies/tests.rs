use super::*;

#[test]
fn v06b_03_a_copy_takes_hardly_more_memory_than_is_counted() {
    let mut copy = Copy::new(vec![0.0; 64]);
    let ids: Vec<_> = (0..1_000).map(Uuid::from_u128).collect();
    let check = |copy: &Copy| {
        let used: usize = copy.groups.iter().map(|group| group.numbers.capacity()).sum();
        assert!(used <= (copy.places.len() + 2 * GROWTH) * 64, "{} {used}", copy.places.len());
    };
    for id in &ids {
        // A search that uses the copy makes the change copy the last group.
        let _in_use = copy.groups.clone();
        copy.put(*id, 1, &[0.5; 64]);
        check(&copy);
    }
    for id in ids {
        copy.change(Change::Remove(id));
        check(&copy);
        assert!(copy.places.capacity() <= 8 * copy.places.len() + 2 * TOGETHER);
    }
    assert!(copy.len() == 0 && copy.groups.is_empty());
}

#[test]
fn v06b_03_a_copy_is_begun_only_if_all_of_it_fits() {
    let limits = Copies { bytes: size(10, 5, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    for (count, fits) in [([10, 5], true), ([10, 6], false), ([11, 5], false), ([9, 5], false)] {
        assert_eq!(cache.start(b"scope", count, 8).is_some(), fits, "{count:?}");
    }
    let load = cache.start(b"scope", [10, 5], 8);
    assert_eq!(cache.totals().bytes, limits.bytes);
    assert!(cache.start(b"other", [10, 0], 8).is_none(), "only one at a time");
    // One that is given up leaves nothing behind.
    drop(load);
    assert_eq!(cache.totals().bytes, 0);
    assert!(cache.start(b"other", [10, 0], 8).is_some());
}
