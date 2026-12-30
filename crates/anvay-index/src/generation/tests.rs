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

/// Returns whether the merge that began before the erasure ended after it.
fn erase_during_merge() -> bool {
    let folder = tempfile::tempdir().unwrap();
    let (generation, ids) = generation(folder.path(), 500, 1);
    let all = generation.index.searchable_segment_ids().unwrap();
    // Both merges can run at once. This one ends first, which makes the later one fail.
    // Its result would keep the files, so it is dropped, which does not stop the merge.
    drop(generation.with_writer(|writer| writer.merge(&all)).unwrap());
    remove(&generation, *ids.first().unwrap());
    let mut failed = 0;
    while !generation.rewrite().unwrap() {
        failed += 1;
        assert!(failed < 30, "it never ends");
    }
    let segments = generation.index.searchable_segment_metas().unwrap();
    assert!(!segments.iter().any(tantivy::SegmentMeta::has_deletes));
    assert_eq!(segments.iter().map(tantivy::SegmentMeta::max_doc).sum::<u32>(), 499);
    failed > 0
}

#[test]
fn v10a_12_a_merge_that_began_before_an_erasure_does_not_keep_its_text() {
    // Which one ends first is not certain. They met in two of three tries or more, also on
    // a busy computer.
    assert!((0..20).any(|_| erase_during_merge()), "they never met, so this shows nothing");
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

/// The names of deletion files have the number of the operation. It is the same again if two
/// servers in a row are the first to apply a change after they started.
#[test]
fn v05a_03_a_crash_while_deletions_are_written_does_not_stop_the_index() {
    let crashed = tempfile::tempdir().unwrap();
    let id = crash_while_deleting(crashed.path(), 8, 1);
    let restarted = Generation::open(crashed.path()).unwrap();
    remove(&restarted, id);
    assert_eq!(restarted.entries().unwrap().len(), 7);
}

/// Leaves what a server leaves that was killed while it removed the returned event.
fn crash_while_deleting(crashed: &Path, documents: usize, segments: usize) -> Uuid {
    let folder = tempfile::tempdir().unwrap();
    let (generation, ids) = generation(folder.path(), documents, segments);
    let copy = |name: &std::ffi::OsStr| {
        std::fs::copy(folder.path().join(name), crashed.join(name)).unwrap();
    };
    for entry in std::fs::read_dir(folder.path()).unwrap() {
        copy(&entry.unwrap().file_name());
    }
    drop(generation);
    // The other server had just started too. It got further, but was killed before its commit.
    remove(&Generation::open(folder.path()).unwrap(), ids[0]);
    copy(FILE_LIST.as_ref());
    let names = std::fs::read_dir(folder.path()).unwrap().map(|entry| entry.unwrap().file_name());
    let begun: Vec<_> = names.filter(|name| name.to_string_lossy().ends_with(".del")).collect();
    assert_eq!(begun.len(), 1);
    std::fs::write(crashed.join(&begun[0]), b"half").unwrap();
    ids[0]
}

const FULL_DISK: &str = "ANVAY_TEST_FULL_DISK";

/// Does nothing unless the test below starts it, with a limit for the size of files.
#[test]
fn full_disk_child() {
    let Some(folder) = std::env::var_os(FULL_DISK) else { return };
    let folder = Path::new(&folder);
    let generation = Generation::open(folder).unwrap();
    assert!(generation.writer.lock().unwrap().is_none(), "deleting worked, so this shows nothing");
    assert_eq!(generation.entries().unwrap().len(), 14);
}

#[test]
fn v05a_03_an_index_with_leftovers_still_opens_on_a_full_disk() {
    let crashed = tempfile::tempdir().unwrap();
    // With one more segment, they would be merged.
    let id = crash_while_deleting(crashed.path(), 14, 7);
    // The list of files is larger than one block. It is written again after a deletion.
    assert!(std::fs::metadata(crashed.path().join(FILE_LIST)).unwrap().len() > 1024);
    let child = std::process::Command::new("sh")
        .args([
            "-c",
            r#"trap '' XFSZ; ulimit -f 1; exec "$0" --exact generation::tests::full_disk_child"#,
        ])
        .arg(std::env::current_exe().unwrap())
        .env(FULL_DISK, crashed.path())
        .output()
        .unwrap();
    assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
    let restarted = Generation::open(crashed.path()).unwrap();
    remove(&restarted, id);
    assert_eq!(restarted.entries().unwrap().len(), 13);
}
