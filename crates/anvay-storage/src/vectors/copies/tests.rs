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
        assert!(copy.places.capacity() <= 2 * copy.places.len() + TOGETHER);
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

/// Adds this many vectors, or removes them, as one write.
fn write(cache: &Cache, ids: std::ops::Range<u128>, is_removal: bool) {
    cache.begin();
    for id in ids.map(Uuid::from_u128) {
        cache.note(b"scope".to_vec(), || {
            let vector = UnitVector::new(vec![1.0; 8]).unwrap();
            if is_removal { Change::Remove(id) } else { Change::Put(id, 1, vector) }
        });
    }
    cache.apply();
    cache.written();
}

#[test]
fn v06b_03_changes_during_a_load_count_and_a_scope_that_shrinks_gets_no_copy() {
    let limits = Copies { bytes: 2 * size(10, 0, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    let read = || {
        let mut copy = Copy::new(vec![0.0; 8]);
        (0..10).for_each(|id| copy.put(Uuid::from_u128(id), 1, &[0.5; 8]));
        copy
    };
    let begin = || cache.start(b"scope", [10, 0], 8).unwrap();
    for (removed, scopes) in [(5, 1), (6, 0)] {
        let load = begin();
        write(&cache, 0..removed, true);
        load.finish(read());
        assert_eq!(cache.totals().scopes, scopes, "{removed}");
        cache.clear();
    }
    let load = begin();
    let before = cache.totals().bytes;
    write(&cache, 10..12, false);
    assert!(cache.totals().bytes > before);
    assert!(load.has_room(&read()));
    write(&cache, 12..40, false);
    assert!(!load.has_room(&read()), "it does not fit");
    // Whoever reads it still has the memory until then, but the changes are gone.
    assert_eq!(cache.totals().bytes, before);
    load.finish(read());
    assert_eq!((cache.totals().scopes, cache.totals().bytes), (0, 0));
}

#[test]
fn v06b_03_a_copy_that_grows_while_it_is_read_needs_room_for_that() {
    let limits = Copies { bytes: size(20, 0, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    let load = cache.start(b"scope", [10, 0], 8).unwrap();
    let mut copy = Copy::new(vec![0.0; 8]);
    for id in 0..20 {
        copy.put(Uuid::from_u128(id), 1, &[0.5; 8]);
        assert!(load.has_room(&copy));
    }
    assert_eq!(cache.totals().bytes, limits.bytes);
    copy.skip(Uuid::from_u128(20));
    assert!(!load.has_room(&copy));
    drop(load);
    assert_eq!(cache.totals().bytes, 0);
}

#[test]
fn v06b_03_a_copy_that_grows_does_not_take_the_room_of_waiting_changes() {
    let limits = Copies { bytes: size(20, 0, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    let load = cache.start(b"scope", [10, 0], 8).unwrap();
    write(&cache, 30..31, false);
    let mut copy = Copy::new(vec![0.0; 8]);
    (0..20).for_each(|id| copy.put(Uuid::from_u128(id), 1, &[0.5; 8]));
    assert!(!load.has_room(&copy));
}

#[test]
fn v06b_03_a_copy_that_is_gone_keeps_its_room_while_a_search_uses_it() {
    let limits = Copies { bytes: size(10, 0, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    let mut copy = Copy::new(vec![0.0; 8]);
    (0..10).for_each(|id| copy.put(Uuid::from_u128(id), 1, &[0.5; 8]));
    cache.start(b"scope", [10, 0], 8).unwrap().finish(copy);
    let search = cache.view(b"scope", || ()).unwrap();
    // One more does not fit, so this copy goes.
    write(&cache, 10..11, false);
    assert_eq!(cache.totals().scopes, 0);
    assert!(cache.totals().bytes > 0);
    assert!(cache.start(b"other", [10, 0], 8).is_none());
    drop(search);
    assert_eq!(cache.totals().bytes, 0);
    assert!(cache.start(b"other", [10, 0], 8).is_some());
}

#[test]
fn v06b_03_what_a_search_holds_counts_after_most_of_it_was_removed() {
    // What was just used does not make room for another.
    let limits = Copies { bytes: size(20, 0, 8), smallest: 10, keep: Duration::from_secs(60) };
    let cache = Cache::new(Some(limits));
    // Of 20 vectors, 12 are enough to keep the copy, and 0 are not.
    for (removed, scopes) in [(8, 1), (20, 0)] {
        let mut copy = Copy::new(vec![0.0; 8]);
        (0..20).for_each(|id| copy.put(Uuid::from_u128(id), 1, &[0.5; 8]));
        cache.start(b"scope", [20, 0], 8).unwrap().finish(copy);
        let search = cache.view(b"scope", || ()).unwrap();
        write(&cache, 0..removed, true);
        assert_eq!(cache.totals(), Copied { scopes, bytes: limits.bytes, ..Copied::default() });
        assert!(cache.start(b"other", [10, 0], 8).is_none());
        // One that begins now holds only what is left.
        let later = cache.view(b"scope", || ());
        drop(search);
        assert_eq!(cache.totals().bytes, scopes * size(12, 0, 8));
        drop(later);
        cache.clear();
    }
}

#[test]
fn v06b_03_a_copy_that_is_read_needs_room_beside_what_a_search_holds() {
    let limits = Copies { bytes: size(30, 0, 8), smallest: 10, keep: Duration::ZERO };
    let cache = Cache::new(Some(limits));
    let read = |count: u128| {
        let mut copy = Copy::new(vec![0.0; 8]);
        (0..count).for_each(|id| copy.put(Uuid::from_u128(id), 1, &[0.5; 8]));
        copy
    };
    cache.start(b"gone", [10, 0], 8).unwrap().finish(read(10));
    let search = cache.view(b"gone", || ()).unwrap();
    cache.clear();
    let begin = || cache.start(b"scope", [10, 0], 8).unwrap();
    // While it is read, with changes that wait, and once it is whole.
    let load = begin();
    assert!(load.has_room(&read(20)));
    assert!(!load.has_room(&read(21)));
    drop(load);
    let load = begin();
    assert!(load.has_room(&read(20)));
    write(&cache, 30..31, false);
    assert!(!load.has_room(&read(20)));
    drop(load);
    begin().finish(read(21));
    assert_eq!((cache.totals().scopes, cache.totals().bytes), (0, size(10, 0, 8)));
    drop(search);
    begin().finish(read(21));
    assert_eq!(cache.totals().scopes, 1);
}
