//! The undo journal (spec sections 3 and 6).

mod common;

use std::os::unix::fs::PermissionsExt;

use agd_permissions::journal::{ChangeKind, Drift, Journal, JournalError, JournalLimits};
use agd_permissions::{Config, Mode};
use common::*;

fn journal(tmp: &tempfile::TempDir) -> Journal {
    Journal::new(tmp.path().join("state/golem/undo"))
}

#[test]
fn write_overwrite_and_delete_are_restored_exactly() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("a.txt");

    // A write that creates the file: undo removes it.
    j.record(&f, ChangeKind::Write).unwrap();
    std::fs::write(&f, "v1").unwrap();
    // An overwrite: undo brings back v1, byte for byte, with its mode.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o750)).unwrap();
    j.record(&f, ChangeKind::Write).unwrap();
    std::fs::write(&f, "v2").unwrap();
    // A delete: undo brings v2 back.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    j.record(&f, ChangeKind::Delete).unwrap();
    std::fs::remove_file(&f).unwrap();

    let list = j.list().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].kind, ChangeKind::Delete); // newest first
    assert_eq!(
        list[0].path,
        std::fs::canonicalize(tmp.path()).unwrap().join("a.txt")
    );
    assert_eq!(list[0].size, 2);
    assert!(!list[2].existed);
    let ids: Vec<u64> = list.iter().map(|e| e.id).collect();

    j.restore(ids[0]).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
    assert_eq!(
        std::fs::metadata(&f).unwrap().permissions().mode() & 0o7777,
        0o640
    );
    std::fs::write(&f, "v3").unwrap();
    j.restore(ids[1]).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
    assert_eq!(
        std::fs::metadata(&f).unwrap().permissions().mode() & 0o7777,
        0o750
    );
    j.restore(ids[2]).unwrap();
    assert!(!f.exists(), "undoing the creating write removes the file");
    // Each restore journalled what it replaced; the originals are consumed.
    let left = j.list().unwrap();
    assert_eq!(left.len(), 3);
    assert!(left.iter().all(|e| e.kind == ChangeKind::Restore));
    assert!(matches!(
        j.restore(ids[0]),
        Err(JournalError::NoSuchEntry(_))
    ));
}

#[test]
fn binary_content_and_a_chosen_entry_restore_exactly() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let a = tmp.path().join("a.bin");
    let b = tmp.path().join("b.txt");
    let blob: Vec<u8> = (0..=255u8).chain([0, 0, 255]).collect();
    std::fs::write(&a, &blob).unwrap();
    std::fs::write(&b, "bee").unwrap();
    let id_a = j.record(&a, ChangeKind::Write).unwrap();
    std::fs::write(&a, "overwritten").unwrap();
    j.record(&b, ChangeKind::Delete).unwrap();
    std::fs::remove_file(&b).unwrap();
    // Restore the older entry first, leaving the newer one.
    j.restore(id_a).unwrap();
    assert_eq!(std::fs::read(&a).unwrap(), blob);
    assert!(!b.exists());
    assert_eq!(j.list().unwrap().len(), 2);
    let id_b = j
        .list()
        .unwrap()
        .iter()
        .find(|e| e.kind == ChangeKind::Delete)
        .unwrap()
        .id;
    j.restore(id_b).unwrap();
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "bee");
    assert!(matches!(
        j.restore(999),
        Err(JournalError::NoSuchEntry(999))
    ));
}

#[test]
fn restore_recreates_missing_parent_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let dir = tmp.path().join("d/e");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("f");
    std::fs::write(&f, "x").unwrap();
    j.record(&f, ChangeKind::Delete).unwrap();
    std::fs::remove_dir_all(tmp.path().join("d")).unwrap();
    j.restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "x");
}

#[test]
fn awkward_paths_survive_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("we ird\tna\nme %.txt");
    std::fs::write(&f, "x").unwrap();
    j.record(&f, ChangeKind::Write).unwrap();
    std::fs::write(&f, "y").unwrap();
    assert_eq!(j.list().unwrap()[0].path.file_name(), f.file_name());
    j.restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "x");
}

#[test]
fn directories_and_oversized_files_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp).with_limits(JournalLimits {
        max_age_secs: 1000,
        max_bytes: 400,
    });
    assert!(matches!(
        j.record(tmp.path(), ChangeKind::Write),
        Err(JournalError::NotAFile(_))
    ));
    let big = tmp.path().join("big");
    std::fs::write(&big, vec![0u8; 200]).unwrap();
    assert!(matches!(
        j.record(&big, ChangeKind::Write),
        Err(JournalError::TooLarge(_))
    ));
}

#[test]
fn age_limit_evicts_old_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("f");
    std::fs::write(&f, "x").unwrap();
    let day = 24 * 3600;
    let t0 = 1_000_000_000;
    j.record_at(&f, ChangeKind::Write, t0).unwrap();
    j.record_at(&f, ChangeKind::Write, t0 + 10 * day).unwrap();
    assert_eq!(j.list().unwrap().len(), 2);
    // 15 days after the first: the first (and only the first) is gone.
    j.record_at(&f, ChangeKind::Write, t0 + 15 * day).unwrap();
    let times: Vec<u64> = j.list().unwrap().iter().map(|e| e.time).collect();
    assert_eq!(times, vec![t0 + 15 * day, t0 + 10 * day]);
    // Blob files of evicted entries are gone too.
    let blobs = std::fs::read_dir(j.dir())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bin")
        })
        .count();
    assert_eq!(blobs, 2);
    assert_eq!(j.prune_at(t0 + 100 * day).unwrap(), 2);
    assert!(j.list().unwrap().is_empty());
}

#[test]
fn size_limit_evicts_oldest_first() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp).with_limits(JournalLimits {
        max_age_secs: 1_000_000,
        max_bytes: 400,
    });
    for (i, name) in ["a", "b", "c", "d"].iter().enumerate() {
        let f = tmp.path().join(name);
        std::fs::write(&f, vec![b'x'; 100]).unwrap();
        j.record_at(&f, ChangeKind::Write, 10 + i as u64).unwrap();
    }
    assert_eq!(j.list().unwrap().len(), 4);
    let f = tmp.path().join("e");
    std::fs::write(&f, vec![b'x'; 100]).unwrap();
    j.record_at(&f, ChangeKind::Write, 20).unwrap();
    let names: Vec<_> = j
        .list()
        .unwrap()
        .iter()
        .map(|e| e.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["e", "d", "c", "b"], "the oldest (a) went first");
}

#[test]
fn the_journal_is_private() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("f");
    std::fs::write(&f, "secret-ish").unwrap();
    j.record(&f, ChangeKind::Write).unwrap();
    assert_eq!(
        std::fs::metadata(j.dir()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for e in std::fs::read_dir(j.dir()).unwrap() {
        let m = std::fs::metadata(e.unwrap().path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o600);
    }
}

#[test]
fn the_journal_path_is_unreadable_to_the_mind_in_readonly_and_auto() {
    let fx = fixture();
    let j = Journal::new(fx.dirs.journal_dir());
    std::fs::write(fx.ws.join("f"), "x").unwrap();
    j.record(&fx.ws.join("f"), ChangeKind::Write).unwrap();
    for mode in [Mode::Readonly, Mode::Auto] {
        let c: Config = mode_cfg(mode);
        for p in [
            fx.dirs.journal_dir(),
            fx.dirs.journal_dir().join("index"),
            fx.dirs.journal_dir().join("1.bin"),
        ] {
            let p = p.to_string_lossy().into_owned();
            for req in [read(&p), stat(&p), search(&p), write(&p, None)] {
                assert!(fx.decide_cfg(&req, &c).is_deny(), "{mode:?} {req:?}");
            }
        }
    }
    // Through a symlink inside the workspace too.
    std::os::unix::fs::symlink(fx.dirs.journal_dir(), fx.ws.join("j")).unwrap();
    assert!(
        fx.decide_cfg(&read(&fx.ws_str("j/index")), &mode_cfg(Mode::Auto))
            .is_deny()
    );
}

#[test]
fn a_journalled_delete_helper_saves_then_removes() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("f");
    std::fs::write(&f, "keep me").unwrap();
    j.remove_file_journalled(&f).unwrap();
    assert!(!f.exists());
    j.restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "keep me");
}

#[test]
fn symlinked_targets_are_journalled_under_their_real_path() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let real = tmp.path().join("real.txt");
    let link = tmp.path().join("link.txt");
    std::fs::write(&real, "orig").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    j.record(&link, ChangeKind::Write).unwrap();
    std::fs::write(&real, "new").unwrap();
    j.restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "orig");
    assert!(link.is_symlink(), "the link itself is untouched");
}

#[test]
fn undo_is_undoable_and_journals_the_state_it_replaces() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("a.txt");
    std::fs::write(&f, "one").unwrap();
    let id = j.record(&f, ChangeKind::Write).unwrap();
    std::fs::write(&f, "two").unwrap();
    j.seal(id, &f);
    let r = j.restore_last().unwrap();
    assert!(!r.changed_since);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "one");
    let undo = r.undo_id.expect("the replaced state is journalled");
    let list = j.list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, undo);
    assert_eq!(list[0].kind, ChangeKind::Restore);
    // Undoing the undo brings "two" back; and that is undoable in turn.
    let r = j.restore_last().unwrap();
    assert!(!r.changed_since, "sealed after the first restore");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
    j.restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "one");
}

#[test]
fn restore_reports_a_file_that_changed_since_the_journalled_write() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("a.txt");
    std::fs::write(&f, "one").unwrap();
    let id = j.record(&f, ChangeKind::Write).unwrap();
    // Not sealed yet: unknown.
    assert_eq!(j.drift(id).unwrap(), Drift::Unknown);
    std::fs::write(&f, "two").unwrap();
    j.seal(id, &f);
    assert_eq!(j.drift(id).unwrap(), Drift::Unchanged);
    // Somebody edits the file afterwards (different length, so the fingerprint differs).
    std::fs::write(&f, "edited by hand").unwrap();
    assert_eq!(j.drift(id).unwrap(), Drift::Changed);
    let r = j.restore(id).unwrap();
    assert!(r.changed_since);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "one");
    // The hand edit is not lost: it is journalled and can be put back.
    j.restore(r.undo_id.unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "edited by hand");
}

#[test]
fn a_restore_that_cannot_journal_the_current_state_restores_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let j = journal(&tmp);
    let f = tmp.path().join("a.txt");
    std::fs::write(&f, "one").unwrap();
    let id = j.record(&f, ChangeKind::Write).unwrap();
    std::fs::remove_file(&f).unwrap();
    // A directory now sits where the file was: it cannot be journalled, so nothing happens.
    std::fs::create_dir(&f).unwrap();
    assert!(j.restore(id).is_err());
    assert!(f.is_dir());
    assert_eq!(j.list().unwrap().len(), 1);
}
