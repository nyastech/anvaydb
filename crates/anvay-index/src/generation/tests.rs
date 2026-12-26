//! Rewriting while something else uses the segments.
#![allow(clippy::unwrap_used)]

use super::*;

fn generation(folder: &Path, documents: usize, segments: usize) -> (Generation, Vec<Uuid>) {
    let generation = Generation::create(folder).unwrap();
    let scope = ScopePath::parse("org:demo").unwrap();
    let ids: Vec<_> = (0..documents).map(|_| Uuid::now_v7()).collect();
    // Many different words, so that merging takes longer than removing one event.
    let words = |n: usize| (n * 40..(n + 1) * 40).map(|word| format!("w{word}"));
    let texts: Vec<_> = (0..documents).map(|n| words(n).collect::<Vec<_>>().join(" ")).collect();
    let mut texts = texts.iter();
    for part in ids.chunks(documents.div_ceil(segments)) {
        let updates: Vec<_> = part
            .iter()
            .map(|event_id| Update {
                tenant: Uuid::nil(),
                event_id: *event_id,
                document: Some(Document {
                    layer: Layer::Events,
                    scope: &scope,
                    revision: 1,
                    observed_at: Timestamp::from_micros(1),
                    text: texts.next().unwrap(),
                }),
            })
            .collect();
        generation.apply(&updates, &Positions::new()).unwrap();
    }
    (generation, ids)
}

fn remove(generation: &Generation, event_id: Uuid) {
    let update = Update { tenant: Uuid::nil(), event_id, document: None };
    generation.apply(&[update], &Positions::new()).unwrap();
}

#[test]
fn v10a_12_a_merge_that_began_before_an_erasure_does_not_keep_its_text() {
    let folder = tempfile::tempdir().unwrap();
    let (generation, ids) = generation(folder.path(), 2_000, 1);
    let all = generation.index.searchable_segment_ids().unwrap();
    // Both merges can run at once. This one ends first, which makes the later one fail.
    // Its result would keep the files, so it is dropped, which does not stop the merge.
    drop(generation.with_writer(|writer| writer.merge(&all)).unwrap());
    remove(&generation, *ids.first().unwrap());
    let mut met = 0;
    while !generation.rewrite().unwrap() {
        met += 1;
        assert!(met < 30, "it never ends");
    }
    assert!(met > 0, "the merge was not in the way, so this shows nothing");
    let segments = generation.index.searchable_segment_metas().unwrap();
    assert!(!segments.iter().any(tantivy::SegmentMeta::has_deletes));
    assert_eq!(segments.iter().map(tantivy::SegmentMeta::max_doc).sum::<u32>(), 1_999);
}

#[test]
fn v10a_12_files_that_are_still_in_use_are_waited_for() {
    let folder = tempfile::tempdir().unwrap();
    let (generation, ids) = generation(folder.path(), 8, 4);
    let old = generation.index.searchable_segment_ids().unwrap();
    let left = || {
        let names = std::fs::read_dir(folder.path()).unwrap().map(|entry| entry.unwrap());
        let names: Vec<_> = names.map(|e| e.file_name().into_string().unwrap()).collect();
        old.iter().filter(|id| names.iter().any(|n| n.starts_with(&id.uuid_string()))).count()
    };
    // Whatever has these keeps the files.
    let metas = generation.index.searchable_segment_metas().unwrap();
    for id in ids {
        remove(&generation, id);
    }
    assert!(!generation.rewrite().unwrap());
    assert_eq!(left(), old.len());
    drop(metas);
    assert!(generation.rewrite().unwrap());
    assert_eq!(left(), 0);
}
