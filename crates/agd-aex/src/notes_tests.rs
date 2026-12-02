//! Notes written as derivations of the content facts of the files they are about: staleness is
//! the library's, on both kinds of store and across a restart.

use super::recall_tests::{Kind, Rig};
use super::*;
use agd_core::schema::{ObservedFile, keys};

fn proj() -> ShardId {
    ShardId::Project("notes".into())
}

/// What the tools do when a file is read: the `observed/<path>` JSON fact (with the mtime) and
/// the content fact (the hash alone).
fn observe(b: &mut AexBackend, path: &str, hash: &str, mtime: u64) {
    let rec = ObservedFile {
        relpath: path.into(),
        blake3_hex: hash.into(),
        mtime_ns: mtime,
        size: 1,
        slice: None,
    };
    b.put_in_place(
        &proj(),
        &keys::observed(path),
        Prop::Json,
        &serde_json::to_vec(&rec).unwrap(),
    )
    .unwrap();
    b.set_observed_content(&proj(), path, hash, true).unwrap();
}

fn stale(b: &AexBackend) -> Vec<(String, String)> {
    b.stale_notes(&proj())
        .unwrap()
        .into_iter()
        .map(|n| (n.key, n.changed))
        .collect()
}

fn lifecycle(kind: Kind) {
    let mut rig = Rig::new(kind);
    let mut b = rig.open();
    observe(&mut b, "src/x.rs", "h1", 100);
    observe(&mut b, "src/y.rs", "g1", 100);
    b.put_derived(
        &proj(),
        "notes/x",
        Prop::Text,
        b"x does the parsing",
        &["src/x.rs".into()],
    )
    .unwrap();
    b.put_derived(
        &proj(),
        "notes/xy",
        Prop::Summary,
        b"x and y are paired",
        &["src/x.rs".into(), "src/y.rs".into()],
    )
    .unwrap();
    b.put_in_place(&proj(), "notes/plain", Prop::Text, b"a note with no files")
        .unwrap();
    assert!(stale(&b).is_empty(), "current when written");
    assert_eq!(
        b.note_sources(&proj()).unwrap(),
        vec!["src/x.rs", "src/y.rs"]
    );

    // A touch changes the JSON fact (mtime) and not the content fact: nothing is stale.
    observe(&mut b, "src/x.rs", "h1", 999);
    assert!(
        !b.set_observed_content(&proj(), "src/x.rs", "h1", true)
            .unwrap(),
        "same hash: no write"
    );
    assert!(
        stale(&b).is_empty(),
        "an mtime-only change leaves notes current"
    );

    // A content change flags the notes written from that file, and names it; the note written
    // from another file and the note with no files are untouched.
    observe(&mut b, "src/y.rs", "g2", 1000);
    assert_eq!(
        stale(&b),
        vec![("notes/xy".to_string(), "src/y.rs".to_string())]
    );
    observe(&mut b, "src/x.rs", "h2", 1001);
    assert_eq!(
        stale(&b),
        vec![
            ("notes/x".to_string(), "src/x.rs".to_string()),
            ("notes/xy".to_string(), "src/x.rs".to_string()),
        ]
    );
    // The library's own tally agrees, without a value being read.
    let tally = b.shard_standing(&proj()).unwrap();
    assert_eq!(tally.stale, 2, "{tally:?}");
    // Nothing is rewritten or removed: the notes are listed as they were.
    let listed: Vec<String> = b
        .list_prefix(&proj(), "notes/", usize::MAX)
        .unwrap()
        .into_iter()
        .map(|f| f.key)
        .collect();
    assert_eq!(listed, vec!["notes/plain", "notes/x", "notes/xy"]);
    // The content facts are hidden from listings and recall.
    assert!(
        b.list_prefix(&proj(), "observed/", usize::MAX)
            .unwrap()
            .iter()
            .all(|f| f.prop == Prop::Json)
    );

    // A restart keeps the standing (it is in the store).
    b.flush().unwrap();
    drop(b);
    let mut b = rig.open();
    assert_eq!(
        stale(&b),
        vec![
            ("notes/x".to_string(), "src/x.rs".to_string()),
            ("notes/xy".to_string(), "src/x.rs".to_string()),
        ]
    );

    // Writing the note again from the file as it is now makes it current.
    b.put_derived(
        &proj(),
        "notes/x",
        Prop::Text,
        b"x does the parsing (still, after h2)",
        &["src/x.rs".into()],
    )
    .unwrap();
    assert_eq!(
        stale(&b),
        vec![("notes/xy".to_string(), "src/x.rs".to_string())]
    );
    // A note written again as a plain fact is a given fact: never stale, no longer a source of
    // anything.
    b.put_in_place(&proj(), "notes/xy", Prop::Summary, b"rewritten by hand")
        .unwrap();
    assert!(stale(&b).is_empty());
    assert_eq!(b.note_sources(&proj()).unwrap(), vec!["src/x.rs"]);

    // A file that is gone is a change.
    b.set_observed_content(&proj(), "src/x.rs", agd_core::backend::CONTENT_ABSENT, true)
        .unwrap();
    assert_eq!(
        stale(&b),
        vec![("notes/x".to_string(), "src/x.rs".to_string())]
    );
    // A shard without notes, and one that does not exist.
    assert!(
        b.stale_notes(&ShardId::Topic("none".into()))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_note_written_from_files_is_stale_exactly_when_their_content_changes_local() {
    lifecycle(Kind::Local);
}

#[test]
fn a_note_written_from_files_is_stale_exactly_when_their_content_changes_homed() {
    lifecycle(Kind::Homed);
}

#[test]
fn notes_do_not_disturb_recall_or_the_catalog() {
    let mut rig = Rig::new(Kind::Local);
    let mut b = rig.open();
    observe(&mut b, "a.rs", "h1", 1);
    b.put_derived(
        &proj(),
        "notes/a",
        Prop::Text,
        b"quasar zeppelin marmalade",
        &["a.rs".into()],
    )
    .unwrap();
    // The note is recallable like any other.
    let hits = b
        .recall_similar("quasar zeppelin marmalade", Some(&proj()), 3)
        .unwrap();
    assert_eq!(hits[0].key, "notes/a");
    // Rewriting it keeps one fact at the key and the index follows.
    b.put_derived(
        &proj(),
        "notes/a",
        Prop::Text,
        b"nebula gazebo",
        &["a.rs".into()],
    )
    .unwrap();
    let hits = b.recall_similar("nebula gazebo", Some(&proj()), 3).unwrap();
    assert_eq!(hits[0].key, "notes/a");
    assert_eq!(hits[0].snippet, "nebula gazebo");
    assert_eq!(
        b.list_prefix(&proj(), "notes/", usize::MAX).unwrap().len(),
        1
    );
}
