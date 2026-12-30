//! Copy-on-write branches: a new store file that reads its base's pages.

use mq_db::DocumentStore;
use mq_db::backup;
use mq_db::internal::Storage;
use mq_db::internal::page::PAGE_SIZE;
use std::path::{Path, PathBuf};

fn texts(db: &Path) -> Vec<String> {
    let s = DocumentStore::load(db).unwrap();
    let mut v: Vec<_> = s
        .documents()
        .iter()
        .map(|d| {
            let path = d.path.as_ref().map(|p| p.display().to_string());
            format!("{}:{}", path.unwrap_or_default(), d.blocks.len())
        })
        .collect();
    v.sort();
    v
}

fn base_store() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.mq-db");
    let mut s = DocumentStore::new();

    for i in 0..5 {
        s.upsert_document(
            Path::new(&format!("d{i}.md")),
            &format!("# Doc {i}\n\ntext\n"),
        )
        .unwrap();
    }

    s.save(&db).unwrap();
    (dir, db)
}

/// Drops the base's list of branches, as if they were made elsewhere or moved,
/// so a rewrite of the base is no longer refused.
fn forget_branches(db: &Path) {
    let mut name = db.as_os_str().to_owned();
    name.push(".branches");
    std::fs::remove_file(name).unwrap();
}

fn commit_to(db: &Path, path: &str, text: &str) {
    let mut s = DocumentStore::open(db).unwrap();
    s.upsert_document(Path::new(path), text).unwrap();
}

#[test]
fn a_branch_starts_as_the_base_and_then_diverges() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    let before = texts(&db);
    Storage::create_branch(&db, &br).unwrap();
    assert_eq!(texts(&br), before);

    commit_to(&br, "only-branch.md", "# B\n");
    commit_to(&db, "only-base.md", "# M\n");

    let in_branch = texts(&br);
    let in_base = texts(&db);
    assert!(in_branch.iter().any(|t| t.starts_with("only-branch.md")));
    assert!(!in_branch.iter().any(|t| t.starts_with("only-base.md")));
    assert!(in_base.iter().any(|t| t.starts_with("only-base.md")));
    assert!(!in_base.iter().any(|t| t.starts_with("only-branch.md")));
    assert!(backup::check(&db).ok);
    assert!(backup::check(&br).ok, "{:?}", backup::check(&br).problems);
}

#[test]
fn a_branch_file_holds_only_its_own_pages() {
    let (dir, db) = base_store();
    let mut s = DocumentStore::open(&db).unwrap();

    for i in 0..200 {
        let body = format!("# Big {i}\n\n{}\n", "lorem ipsum ".repeat(400));
        s.upsert_document(Path::new(&format!("big{i}.md")), &body)
            .unwrap();
    }

    drop(s);
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "x.md", "# X\n");
    let own = std::fs::metadata(&br).unwrap().len();
    let base_len = std::fs::metadata(&db).unwrap().len();
    assert!(own < base_len / 4, "{own} bytes, base is {base_len}");
}

#[test]
fn branches_stack() {
    let (dir, db) = base_store();
    let (b1, b2) = (dir.path().join("b1.mq-db"), dir.path().join("b2.mq-db"));
    Storage::create_branch(&db, &b1).unwrap();
    commit_to(&b1, "one.md", "# One\n");
    Storage::create_branch(&b1, &b2).unwrap();
    commit_to(&b2, "two.md", "# Two\n");
    let names = texts(&b2);
    assert!(names.iter().any(|t| t.starts_with("one.md")));
    assert!(names.iter().any(|t| t.starts_with("two.md")));
    assert!(!texts(&b1).iter().any(|t| t.starts_with("two.md")));
    assert!(backup::check(&b2).ok);
}

#[test]
fn an_existing_file_is_never_overwritten() {
    let (dir, db) = base_store();
    let other = dir.path().join("other.mq-db");
    std::fs::write(&other, b"keep").unwrap();
    assert!(Storage::create_branch(&db, &other).is_err());
    assert_eq!(std::fs::read(&other).unwrap(), b"keep");
}

#[test]
fn a_branch_cannot_be_backed_up_or_logged() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    let mut storage = Storage::create_branch(&db, &br).unwrap();
    assert!(storage.enable_wal().is_err());
    drop(storage);
    assert!(backup::take_backup(&br, &dir.path().join("bk")).is_err());
    assert!(backup::take_backup(&db, &dir.path().join("bk")).is_ok());
}

#[test]
fn vacuum_makes_a_branch_standalone() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "x.md", "# X\n");
    let want = texts(&br);
    DocumentStore::open(&br).unwrap().vacuum(&br).unwrap();
    assert_eq!(Storage::branch_base(&br).unwrap(), None);
    std::fs::remove_file(&db).unwrap();
    assert_eq!(texts(&br), want);
}

#[test]
fn a_branch_whose_base_was_vacuumed_refuses_to_open() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&db, "y.md", "# Y\n");
    forget_branches(&db);
    DocumentStore::open(&db).unwrap().vacuum(&db).unwrap();
    let err = DocumentStore::load(&br).err().expect("must not open");
    assert!(err.to_string().contains("base of this branch"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_branch_is_no_more_readable_than_its_base() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, db) = base_store();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    let mode = std::fs::metadata(&br).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn a_base_rewritten_to_the_same_layout_is_refused() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    forget_branches(&db);
    DocumentStore::open(&db).unwrap().vacuum(&db).unwrap();
    let err = DocumentStore::load(&br).err().expect("must not open");
    assert!(err.to_string().contains("base of this branch"), "{err}");
}

#[test]
fn a_branch_that_replaced_its_own_base_reports_a_cycle() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    std::fs::rename(&db, dir.path().join("old.mq-db")).unwrap();
    std::fs::copy(&br, &db).unwrap();
    let err = DocumentStore::load(&db).err().expect("must not open");
    assert!(err.to_string().contains("cycle"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_branch_is_owner_only_and_a_read_only_base_can_be_branched() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, db) = base_store();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o664)).unwrap();
    let a = dir.path().join("a.mq-db");
    Storage::create_branch(&db, &a).unwrap();
    assert_eq!(
        std::fs::metadata(&a).unwrap().permissions().mode() & 0o777,
        0o600
    );

    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o400)).unwrap();
    let b = dir.path().join("b.mq-db");
    Storage::create_branch(&db, &b).unwrap();
    assert_eq!(
        std::fs::metadata(&b).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(texts(&b), texts(&db));
}

#[test]
fn the_deepest_accepted_branch_reopens_and_the_next_leaves_no_file() {
    let (dir, db) = base_store();
    let mut last = db;
    let mut depth = 0;

    loop {
        let next = dir.path().join(format!("b{depth}.mq-db"));

        if Storage::create_branch(&last, &next).is_err() {
            assert!(!next.exists());
            break;
        }

        assert!(
            DocumentStore::load(&next).is_ok(),
            "branch {depth} must reopen"
        );
        last = next;
        depth += 1;
        assert!(depth < 100, "depth is not limited");
    }

    assert!(depth > 1);
}

#[cfg(unix)]
#[test]
fn a_failed_branch_leaves_an_existing_destination_alone() {
    let (dir, db) = base_store();

    let taken = dir.path().join("taken.mq-db");
    Storage::create_branch(&db, &taken).unwrap();
    let before = std::fs::read(&taken).unwrap();
    assert!(Storage::create_branch(&db, &taken).is_err());
    assert_eq!(std::fs::read(&taken).unwrap(), before);

    let link = dir.path().join("dangling.mq-db");
    std::os::unix::fs::symlink(dir.path().join("missing"), &link).unwrap();
    assert!(Storage::create_branch(&db, &link).is_err());
    assert!(std::fs::symlink_metadata(&link).is_ok());
}

#[test]
fn a_branch_resets_to_its_fork_point() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    let before = texts(&db);
    Storage::create_branch(&db, &br).unwrap();
    let fresh = std::fs::metadata(&br).unwrap().len();
    commit_to(&br, "x.md", "# X\n");
    commit_to(&br, "y.md", "# Y\n");
    commit_to(&db, "only-base.md", "# M\n");
    Storage::reset_branch_to_fork(&br).unwrap();
    assert_eq!(texts(&br), before);
    assert_eq!(std::fs::metadata(&br).unwrap().len(), fresh);
    assert!(backup::check(&br).ok, "{:?}", backup::check(&br).problems);
    commit_to(&br, "z.md", "# Z\n");
    assert!(texts(&br).iter().any(|t| t.starts_with("z.md")));
    assert!(!texts(&br).iter().any(|t| t.starts_with("x.md")));
}

#[test]
fn a_branch_resets_to_the_newest_commit_of_its_base() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "x.md", "# X\n");
    commit_to(&db, "only-base.md", "# M\n");
    Storage::reset_branch_to_base(&br).unwrap();
    assert_eq!(texts(&br), texts(&db));
    assert!(!br.with_extension("mq-db.reset").exists());
    assert!(backup::check(&br).ok);
}

#[test]
fn resetting_a_store_that_is_no_branch_is_refused() {
    let (_dir, db) = base_store();
    assert!(Storage::reset_branch_to_fork(&db).is_err());
    assert!(Storage::reset_branch_to_base(&db).is_err());
}

#[test]
fn a_branch_fast_forwards_its_base() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "x.md", "# X\n");
    commit_to(&br, "y.md", "# Y\n");
    let want = texts(&br);
    let (_, pages) = Storage::fast_forward_branch(&br).unwrap();
    assert!(pages > 0);
    assert_eq!(texts(&db), want);
    assert!(backup::check(&db).ok, "{:?}", backup::check(&db).problems);
    // the branch is still readable and can be reset onto the merged base
    assert_eq!(texts(&br), want);
    Storage::reset_branch_to_base(&br).unwrap();
    assert_eq!(texts(&br), want);
}

#[test]
fn a_branch_cannot_fast_forward_a_base_that_moved_on() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "x.md", "# X\n");
    commit_to(&db, "only-base.md", "# M\n");
    let before = texts(&db);
    assert!(Storage::fast_forward_branch(&br).is_err());
    assert_eq!(texts(&db), before);
}

#[test]
fn a_branch_without_commits_has_nothing_to_merge() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    assert!(Storage::fast_forward_branch(&br).is_err());
}

#[test]
fn a_stacked_branch_fast_forwards_onto_its_parent_branch() {
    let (dir, db) = base_store();
    let (b1, b2) = (dir.path().join("b1.mq-db"), dir.path().join("b2.mq-db"));
    Storage::create_branch(&db, &b1).unwrap();
    commit_to(&b1, "one.md", "# One\n");
    Storage::create_branch(&b1, &b2).unwrap();
    commit_to(&b2, "two.md", "# Two\n");
    let want = texts(&b2);
    Storage::fast_forward_branch(&b2).unwrap();
    assert_eq!(texts(&b1), want);
    assert!(backup::check(&b1).ok, "{:?}", backup::check(&b1).problems);
}

fn remove_from(db: &Path, path: &str) {
    let mut s = DocumentStore::open(db).unwrap();
    assert!(s.remove_document(Path::new(path)).unwrap());
}

fn names(db: &Path) -> Vec<String> {
    texts(db)
}

#[test]
fn a_diverged_branch_merges_by_document_path() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "new-b.md", "# B\n");
    commit_to(&br, "d1.md", "# Doc 1\n\na\n\nb\n\nc\n");
    remove_from(&br, "d2.md");
    commit_to(&db, "new-m.md", "# M\n");
    commit_to(&db, "d3.md", "# Doc 3\n\na\n\nb\n");

    let report = DocumentStore::merge_branch(&br).unwrap();
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert_eq!(report.added.len(), 1);
    assert_eq!(report.changed.len(), 1);
    assert_eq!(report.deleted.len(), 1);

    let merged = names(&db);
    assert!(merged.iter().any(|t| t.starts_with("new-b.md")));
    assert!(merged.iter().any(|t| t.starts_with("new-m.md")));
    assert!(!merged.iter().any(|t| t.starts_with("d2.md")));
    let blocks = |p: &str| {
        merged
            .iter()
            .find(|t| t.starts_with(p))
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(blocks("d1.md"), texts_blocks(&br, "d1.md"));
    assert_ne!(blocks("d1.md"), blocks("d0.md"));
    assert!(backup::check(&db).ok, "{:?}", backup::check(&db).problems);

    // merging again finds everything already there
    let again = DocumentStore::merge_branch(&br).unwrap();
    assert!(again.added.is_empty() && again.changed.is_empty() && again.deleted.is_empty());
    assert_eq!(again.already_applied, 3);
}

fn texts_blocks(db: &Path, path: &str) -> String {
    texts(db)
        .into_iter()
        .find(|t| t.starts_with(path))
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn the_same_path_changed_differently_on_both_sides_conflicts() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "d1.md", "# Doc 1\n\nbranch\n");
    commit_to(&br, "only-branch.md", "# B\n");
    commit_to(&db, "d1.md", "# Doc 1\n\nbase\n\nmore\n");
    let before = names(&db);
    let report = DocumentStore::merge_branch(&br).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].0, Path::new("d1.md"));
    assert!(report.added.is_empty());
    assert_eq!(names(&db), before, "a conflict merges nothing");
}

#[test]
fn a_document_deleted_on_one_side_and_changed_on_the_other_conflicts() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    remove_from(&br, "d1.md");
    commit_to(&db, "d1.md", "# Doc 1\n\nchanged\n\nmore\n");
    let report = DocumentStore::merge_branch(&br).unwrap();
    assert_eq!(report.conflicts.len(), 1);
}

#[test]
fn an_identical_change_on_both_sides_is_not_a_conflict() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "same.md", "# Same\n");
    commit_to(&db, "same.md", "# Same\n");
    commit_to(&db, "other.md", "# Other\n");
    let report = DocumentStore::merge_branch(&br).unwrap();
    assert!(report.conflicts.is_empty());
    assert_eq!(report.already_applied, 1);
}

#[test]
fn branch_fork_state_tells_whether_the_base_moved() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    assert!(Storage::branch_fork_state(&br).unwrap().1);
    commit_to(&db, "m.md", "# M\n");
    assert!(!Storage::branch_fork_state(&br).unwrap().1);
}

#[test]
fn a_base_with_a_live_branch_is_not_rewritten() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    let before = std::fs::read(&db).unwrap();
    let err = DocumentStore::open(&db).unwrap().vacuum(&db).unwrap_err();
    assert!(err.to_string().contains("exp.mq-db"), "{err}");
    assert!(DocumentStore::load(&db).unwrap().save(&db).is_err());
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(DocumentStore::load(&br).is_ok());
    assert_eq!(Storage::live_branches(&db).unwrap().len(), 1);
}

#[test]
fn a_base_can_be_rewritten_once_its_branches_are_gone_or_standalone() {
    let (dir, db) = base_store();
    let (b1, b2) = (dir.path().join("b1.mq-db"), dir.path().join("b2.mq-db"));
    Storage::create_branch(&db, &b1).unwrap();
    Storage::create_branch(&db, &b2).unwrap();
    std::fs::remove_file(&b1).unwrap();
    assert!(DocumentStore::open(&db).unwrap().vacuum(&db).is_err());
    DocumentStore::open(&b2).unwrap().vacuum(&b2).unwrap();
    assert!(Storage::live_branches(&db).unwrap().is_empty());
    DocumentStore::open(&db).unwrap().vacuum(&db).unwrap();
}

#[test]
fn a_reset_branch_is_listed_once() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    Storage::reset_branch_to_base(&br).unwrap();
    assert_eq!(Storage::live_branches(&db).unwrap().len(), 1);
}

#[test]
fn a_branch_stacked_on_a_branch_guards_that_branch() {
    let (dir, db) = base_store();
    let (b1, b2) = (dir.path().join("b1.mq-db"), dir.path().join("b2.mq-db"));
    Storage::create_branch(&db, &b1).unwrap();
    Storage::create_branch(&b1, &b2).unwrap();
    assert!(DocumentStore::open(&b1).unwrap().vacuum(&b1).is_err());
}

#[test]
fn resetting_a_branch_that_has_children_is_refused() {
    let (dir, db) = base_store();
    let exp = dir.path().join("exp.mq-db");
    let follow = dir.path().join("follow.mq-db");
    Storage::create_branch(&db, &exp).unwrap();
    commit_to(&exp, "own.md", "# own\n");
    Storage::create_branch(&exp, &follow).unwrap();
    let before = texts(&follow);

    assert!(Storage::reset_branch_to_fork(&exp).is_err());
    assert!(Storage::reset_branch_to_base(&exp).is_err());
    assert_eq!(texts(&follow), before);
    assert!(texts(&exp).iter().any(|t| t.starts_with("own.md")));
}

#[cfg(unix)]
#[test]
fn a_base_reached_through_a_symlink_keeps_its_branches_protected() {
    let (dir, db) = base_store();
    let link = dir.path().join("current.mq-db");
    std::os::unix::fs::symlink(&db, &link).unwrap();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&link, &br).unwrap();
    let before = texts(&br);

    for name in [&link, &db] {
        let mut s = DocumentStore::open(name).unwrap();
        assert!(s.vacuum(name).is_err());
    }
    assert_eq!(texts(&br), before);
}

#[test]
fn a_reset_leaves_no_stray_files_and_keeps_the_branch_openable() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "own.md", "# own\n");
    // A file that happens to share the old staging name is not ours to touch.
    std::fs::write(dir.path().join("exp.mq-db.reset"), b"junk").unwrap();
    Storage::reset_branch_to_base(&br).unwrap();
    Storage::reset_branch_to_base(&br).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("exp.mq-db.reset")).unwrap(),
        b"junk"
    );
    let strays = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("reset-"))
        .count();
    assert_eq!(strays, 0);
    assert!(!texts(&br).iter().any(|t| t.starts_with("own.md")));
}

#[test]
fn reset_does_not_repeat_the_branch_name_in_its_staging_path() {
    let (dir, db) = base_store();
    // A long name must reset fine; the staging path no longer repeats it.
    let br = dir.path().join(format!("{}.mq-db", "b".repeat(200)));
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "own.md", "# own\n");
    Storage::reset_branch_to_base(&br).unwrap();
    assert!(!texts(&br).iter().any(|t| t.starts_with("own.md")));
    assert!(backup::check(&br).ok);
}

#[cfg(unix)]
#[test]
fn a_branch_that_cannot_be_inspected_still_guards_its_base() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    std::fs::set_permissions(&br, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads through the mode bits, so there is nothing to test then.
    let unreadable = std::fs::File::open(&br).is_err();
    let result = Storage::live_branches(&db);
    std::fs::set_permissions(&br, std::fs::Permissions::from_mode(0o600)).unwrap();
    if unreadable {
        assert!(result.is_err());
    }
}

#[test]
fn reset_leaves_a_base_named_like_the_staging_file_alone() {
    let (dir, orig) = base_store();
    let db = dir.path().join("project.reset");
    std::fs::rename(&orig, &db).unwrap();
    let br = dir.path().join("project");
    Storage::create_branch(&db, &br).unwrap();
    Storage::reset_branch_to_base(&br).unwrap();
    assert!(db.exists());
    assert!(backup::check(&br).ok);
}

#[cfg(unix)]
#[test]
fn a_branch_reset_through_a_symlink_keeps_its_base_protected() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    let link = dir.path().join("current.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    std::os::unix::fs::symlink(&br, &link).unwrap();
    Storage::reset_branch_to_base(&link).unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        Storage::live_branches(&db)
            .unwrap()
            .contains(&br.canonicalize().unwrap())
    );
}

fn diverged() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "new-b.md", "# B\n");
    commit_to(&br, "d1.md", "# Doc 1\n\na\n\nb\n\nc\n");
    remove_from(&br, "d2.md");
    commit_to(&db, "new-m.md", "# M\n");
    (dir, db, br)
}

#[test]
fn a_merge_by_document_path_can_be_reverted() {
    let (_dir, db, br) = diverged();
    let before = names(&db);
    DocumentStore::merge_branch(&br).unwrap();
    assert_ne!(names(&db), before);

    let report = DocumentStore::revert_branch(&br).unwrap();
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.reverted.len(), 1);
    assert_eq!(report.restored.len(), 1);
    assert_eq!(names(&db), before);
    assert!(backup::check(&db).ok, "{:?}", backup::check(&db).problems);
}

#[test]
fn a_revert_leaves_what_the_base_committed_after_the_merge() {
    let (_dir, db, br) = diverged();
    DocumentStore::merge_branch(&br).unwrap();
    commit_to(&db, "later.md", "# Later\n");
    DocumentStore::revert_branch(&br).unwrap();
    let after = names(&db);
    assert!(after.iter().any(|t| t.starts_with("later.md")));
    assert!(after.iter().any(|t| t.starts_with("d2.md")));
    assert!(!after.iter().any(|t| t.starts_with("new-b.md")));
}

#[test]
fn a_path_changed_after_the_merge_blocks_the_revert() {
    let (_dir, db, br) = diverged();
    DocumentStore::merge_branch(&br).unwrap();
    commit_to(&db, "new-b.md", "# B edited\n\nmore\n");
    let merged = names(&db);
    let report = DocumentStore::revert_branch(&br).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(names(&db), merged, "a conflict reverts nothing");
}

#[test]
fn a_merge_is_reverted_once_and_survives_a_branch_reset() {
    let (_dir, db, br) = diverged();
    let before = names(&db);
    DocumentStore::merge_branch(&br).unwrap();
    Storage::reset_branch_to_base(&br).unwrap();
    DocumentStore::revert_branch(&br).unwrap();
    assert_eq!(names(&db), before);
    assert!(DocumentStore::revert_branch(&br).is_err());
}

#[test]
fn a_fast_forward_cannot_be_reverted() {
    let (dir, db) = base_store();
    let br = dir.path().join("exp.mq-db");
    Storage::create_branch(&db, &br).unwrap();
    commit_to(&br, "new-b.md", "# B\n");
    Storage::fast_forward_branch(&br).unwrap();
    let err = DocumentStore::revert_branch(&br).unwrap_err().to_string();
    assert!(err.contains("fast-forward"), "{err}");
}

/// The `branch` command as a program runs it.
mod cli {
    use super::*;
    use std::process::{Command, Output};

    const BIN: &str = env!("CARGO_BIN_EXE_mq-db");

    fn run(args: &[&std::ffi::OsStr]) -> Output {
        Command::new(BIN).args(args).output().unwrap()
    }

    fn json(o: &Output) -> serde_json::Value {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stdout)))
    }

    fn os(s: &str) -> &std::ffi::OsStr {
        std::ffi::OsStr::new(s)
    }

    #[test]
    fn create_reset_and_merge_print_json() {
        let (dir, db) = base_store();
        let br = dir.path().join("exp.mq-db");

        let made = json(&run(&[
            os("branch"),
            os("--json"),
            os("--db"),
            db.as_os_str(),
            os("--to"),
            br.as_os_str(),
        ]));
        assert_eq!(made["base"], db.display().to_string());
        assert!(made["generation"].is_u64() && made["shared_pages"].is_u64());

        commit_to(&br, "new.md", "# New\n");
        let ff = json(&run(&[
            os("branch"),
            os("merge"),
            os("--json"),
            br.as_os_str(),
        ]));
        assert_eq!(ff["strategy"], "fast-forward");
        assert!(ff["pages_merged"].as_u64().unwrap() > 0);
        assert!(names(&db).iter().any(|t| t.starts_with("new.md")));

        let reset = json(&run(&[
            os("branch"),
            os("reset"),
            os("--json"),
            br.as_os_str(),
        ]));
        assert_eq!(reset["to_fork"], false);
    }

    #[test]
    fn a_merge_by_path_lists_what_it_applied() {
        let (dir, db) = base_store();
        let br = dir.path().join("exp.mq-db");
        Storage::create_branch(&db, &br).unwrap();
        commit_to(&br, "from-branch.md", "# B\n");
        commit_to(&db, "from-base.md", "# M\n");

        let out = json(&run(&[
            os("branch"),
            os("merge"),
            br.as_os_str(),
            os("--json"),
        ]));
        assert_eq!(out["strategy"], "by document path");
        assert_eq!(out["added"], serde_json::json!(["from-branch.md"]));
        assert_eq!(out["changed"], serde_json::json!([]));
        assert_eq!(out["deleted"], serde_json::json!([]));
        assert_eq!(out["already_applied"], 0);
    }

    #[test]
    fn a_conflict_is_json_on_stdout_and_status_2() {
        let (dir, db) = base_store();
        let br = dir.path().join("exp.mq-db");
        Storage::create_branch(&db, &br).unwrap();
        commit_to(&br, "d1.md", "# One way\n");
        commit_to(&db, "d1.md", "# Another way\n");
        let before = names(&db);

        let o = run(&[os("branch"), os("merge"), os("--json"), br.as_os_str()]);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(out["conflicts"][0]["path"], "d1.md");
        assert!(
            out["conflicts"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("both sides")
        );
        assert_eq!(names(&db), before, "a conflict merges nothing");
    }

    #[test]
    fn another_failure_is_status_1_and_not_a_conflict() {
        let (dir, _) = base_store();
        let nowhere = dir.path().join("no-such.mq-db");

        let o = run(&[os("branch"), os("merge"), os("--json"), nowhere.as_os_str()]);
        assert_eq!(o.status.code(), Some(1));
        assert!(o.stdout.is_empty());
    }

    #[test]
    fn without_json_the_output_is_as_it_was() {
        let (dir, db) = base_store();
        let br = dir.path().join("exp.mq-db");
        let o = run(&[
            os("branch"),
            os("--db"),
            db.as_os_str(),
            os("--to"),
            br.as_os_str(),
        ]);
        assert!(o.status.success());
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(
            text.contains("Shared pages") && !text.trim_start().starts_with('{'),
            "{text}"
        );
    }
}

/// A v9 base with a branch off it, each holding a document the fork did not.
fn v9_branch() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.mq-db");
    let br = dir.path().join("exp.mq-db");
    let mut s = DocumentStore::new();
    s.upsert_document(Path::new("base.md"), "# Base\n\ntext\n")
        .unwrap();
    s.save_as_v9(&db).unwrap();
    Storage::create_branch_as_v9(&db, &br).unwrap();
    DocumentStore::open_as_v9(&br)
        .unwrap()
        .upsert_document(Path::new("branch.md"), "# Branch\n")
        .unwrap();
    (dir, db, br)
}

#[test]
fn a_v9_branch_can_still_be_read() {
    let (_dir, db, br) = v9_branch();
    assert_eq!(DocumentStore::file_version(&br).unwrap(), 9);
    assert_eq!(texts(&db), ["base.md:2"]);
    assert_eq!(texts(&br), ["base.md:2", "branch.md:1"]);
}

#[test]
fn a_v9_branch_can_still_be_merged() {
    let (_dir, db, br) = v9_branch();
    Storage::fast_forward_branch(&br).unwrap();
    assert_eq!(texts(&db), ["base.md:2", "branch.md:1"]);
    assert_eq!(DocumentStore::file_version(&db).unwrap(), 9);
}

#[test]
fn a_v9_branch_and_its_base_can_be_migrated_one_after_the_other() {
    let (_dir, db, br) = v9_branch();
    assert!(DocumentStore::migrate(&db).is_err());

    DocumentStore::migrate(&br).unwrap();
    DocumentStore::migrate(&db).unwrap();

    assert_eq!(texts(&br), ["base.md:2", "branch.md:1"]);
    assert_eq!(texts(&db), ["base.md:2"]);
    assert!(Storage::branch_base(&br).unwrap().is_none());
}

#[test]
fn a_v9_branch_can_still_be_reset() {
    let (_dir, db, br) = v9_branch();
    Storage::reset_branch_to_base(&br).unwrap();
    assert_eq!(texts(&br), texts(&db));
}

#[test]
fn a_v9_branch_merges_onto_a_base_that_moved_on() {
    let (_dir, db, br) = v9_branch();
    DocumentStore::open_as_v9(&db)
        .unwrap()
        .upsert_document(Path::new("main.md"), "# Main\n")
        .unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mq-db"))
        .args(["branch", "merge"])
        .arg(&br)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(texts(&db), ["base.md:2", "branch.md:1", "main.md:1"]);
    assert_eq!(DocumentStore::file_version(&db).unwrap(), 9);
    assert!(
        backup::check(&br)
            .problems
            .iter()
            .all(|p| p.contains("older"))
    );

    DocumentStore::revert_branch(&br).unwrap();
    assert_eq!(texts(&db), ["base.md:2", "main.md:1"]);
}

#[test]
fn merging_into_a_logged_v9_base_is_logged() {
    for diverged in [false, true] {
        let (dir, db, br) = v9_branch();
        let mut storage = Storage::open(&db).unwrap();
        // v9 builds enabled the log this way; this build only continues it.
        storage.enable_wal_as_v9().unwrap();
        drop(storage);
        let snapshot = dir.path().join("snapshot.mq-db");
        std::fs::copy(&db, &snapshot).unwrap();

        if diverged {
            DocumentStore::merge_branch(&br).unwrap();
        } else {
            Storage::fast_forward_branch(&br).unwrap();
        }

        // Replaying the log onto the copy from before the merge brings it back.
        std::fs::copy(
            mq_db::internal::wal::path_for(&db),
            mq_db::internal::wal::path_for(&snapshot),
        )
        .unwrap();
        DocumentStore::migrate_replaying_legacy_log(&snapshot).unwrap();
        assert_eq!(texts(&snapshot), ["base.md:2", "branch.md:1"], "{diverged}");
    }
}

#[test]
fn a_v9_base_whose_log_does_not_continue_it_is_left_alone() {
    let (_dir, db, br) = v9_branch();
    let mut storage = Storage::open(&db).unwrap();
    storage.enable_wal_as_v9().unwrap();
    drop(storage);
    // An unlogged commit puts the file ahead of its log.
    DocumentStore::open_as_v9(&db)
        .unwrap()
        .upsert_document(Path::new("main.md"), "# Main\n")
        .unwrap();
    // An interrupted write leaves part of a record at the end of the log.
    let wal = mq_db::internal::wal::path_for(&db);
    let mut log = std::fs::read(&wal).unwrap();
    log.extend_from_slice(&[1, 0, 0]);
    std::fs::write(&wal, &log).unwrap();
    let before = std::fs::read(&db).unwrap();

    let err = DocumentStore::merge_branch(&br).unwrap_err().to_string();
    assert!(err.contains("Nothing was merged"), "{err}");
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert_eq!(std::fs::read(&wal).unwrap(), log);
}

#[test]
fn a_v9_branch_with_a_torn_superblock_can_be_migrated() {
    for slot in [1, 2] {
        let (_dir, _db, br) = v9_branch();
        let mut bytes = std::fs::read(&br).unwrap();
        bytes[slot * PAGE_SIZE + 100] ^= 0xff;
        std::fs::write(&br, bytes).unwrap();
        let readable = texts(&br);

        let out = std::process::Command::new(env!("CARGO_BIN_EXE_mq-db"))
            .args(["--yes", "list", "-d"])
            .arg(&br)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "slot {slot}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(texts(&br), readable, "slot {slot}");
        let backup = PathBuf::from(format!("{}.v9.bak", br.display()));
        assert_eq!(texts(&backup), readable, "slot {slot}");
    }
}

#[test]
fn the_backup_of_a_migrated_branch_outlives_its_old_base() {
    let (_dir, db, br) = v9_branch();
    for store in [&br, &db] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_mq-db"))
            .args(["--yes", "list", "-d"])
            .arg(store)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let backup = PathBuf::from(format!("{}.v9.bak", br.display()));
    assert_eq!(DocumentStore::file_version(&backup).unwrap(), 9);
    assert!(Storage::branch_base(&backup).unwrap().is_none());
    assert_eq!(texts(&backup), ["base.md:2", "branch.md:1"]);
}
