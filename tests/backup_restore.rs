//! Base backups, log archiving and point-in-time restore, end to end.

use mq_db::DocumentStore;
use mq_db::backup::{self, Target};
use mq_db::storage::page::Generation;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Paths and text of every document, read without any recovery side effects.
fn snapshot(db: &Path) -> Snap {
    let s = DocumentStore::load(db).unwrap();
    let mut v: Vec<_> = s
        .documents()
        .iter()
        .map(|d| {
            let text = d
                .blocks
                .iter()
                .map(|b| b.content.clone())
                .collect::<Vec<_>>()
                .join("|");
            (
                d.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                text,
            )
        })
        .collect();
    v.sort();
    v
}

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
    backups: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let db = root.join("s.mq-db");
    let mut s = DocumentStore::new();
    s.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    s.save(&db).unwrap();
    Env {
        backups: root.join("bk"),
        db,
        root,
        _dir: dir,
    }
}

/// Runs `n` commits, returning `(generation, snapshot, time just after)` for each.
type Snap = Vec<(String, String)>;

fn history(e: &Env, store: &mut DocumentStore, n: usize) -> Vec<(Generation, Snap, u64)> {
    let mut out = Vec::new();

    for i in 0..n {
        sleep(Duration::from_millis(8));

        match i % 3 {
            0 => drop(
                store
                    .upsert_document(Path::new(&format!("n{i}.md")), &format!("# New {i}\n"))
                    .unwrap(),
            ),
            1 => drop(
                store
                    .upsert_document(Path::new("a.md"), &format!("# A edited {i}\n"))
                    .unwrap(),
            ),
            _ => drop(
                store
                    .remove_document(Path::new(&format!("n{}.md", i - 2)))
                    .unwrap(),
            ),
        }

        sleep(Duration::from_millis(8));
        out.push((store.generation().unwrap(), snapshot(&e.db), millis()));
        sleep(Duration::from_millis(8));
    }

    out
}

fn dir_listing(dir: &Path) -> Vec<(String, u64)> {
    let mut v = Vec::new();
    fn walk(p: &Path, base: &Path, v: &mut Vec<(String, u64)>) {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            let m = e.metadata().unwrap();

            if m.is_dir() {
                walk(&e.path(), base, v);
            } else {
                v.push((
                    e.path().strip_prefix(base).unwrap().display().to_string(),
                    m.len(),
                ));
            }
        }
    }
    walk(dir, dir, &mut v);
    v.sort();
    v
}

#[test]
fn a_base_backup_restores_to_exactly_what_was_backed_up() {
    let e = env();
    let info = backup::take_backup(&e.db, &e.backups).unwrap();
    assert!(info.generation >= Generation::FIRST && info.bytes > 0 && info.sha256.len() == 64);
    assert_eq!(info.timeline, None, "no log yet");
    let out = e.root.join("r.mq-db");
    let rep = backup::restore(&e.backups, Target::Latest, &out).unwrap();
    assert_eq!((rep.generation, rep.applied_commits), (info.generation, 0));
    assert_eq!(snapshot(&out), snapshot(&e.db));
    assert!(backup::check(&out).ok);
    // It never overwrites.
    assert!(backup::restore(&e.backups, Target::Latest, &out).is_err());
}

#[test]
fn any_commit_can_be_restored_by_generation_or_by_time() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    let base = backup::take_backup(&e.db, &e.backups).unwrap();
    assert!(base.timeline.is_some());
    let hist = history(&e, &mut s, 7);
    backup::archive_wal(&e.db, &e.backups).unwrap();

    for (i, (generation, snap, after)) in hist.iter().enumerate() {
        let by_gen = e.root.join(format!("g{i}.mq-db"));
        let r = backup::restore(&e.backups, Target::Generation(*generation), &by_gen).unwrap();
        assert_eq!(
            (r.generation, r.applied_commits),
            (*generation, i as u64 + 1),
            "commit {i}"
        );
        assert_eq!(&snapshot(&by_gen), snap, "by generation, commit {i}");
        assert!(
            backup::check(&by_gen).ok,
            "{:?}",
            backup::check(&by_gen).problems
        );

        // A moment after commit i and before commit i+1 gives the same state.
        let by_time = e.root.join(format!("t{i}.mq-db"));
        backup::restore(&e.backups, Target::Time(*after), &by_time).unwrap();
        assert_eq!(&snapshot(&by_time), snap, "by time, commit {i}");
    }

    let latest = e.root.join("latest.mq-db");
    let r = backup::restore(&e.backups, Target::Latest, &latest).unwrap();
    assert_eq!(r.generation, hist.last().unwrap().0);
    assert_eq!(snapshot(&latest), snapshot(&e.db));

    // A time before the base was taken cannot be restored (and nothing is left behind).
    let early = e.root.join("early.mq-db");
    assert!(backup::restore(&e.backups, Target::Time(base.taken_unix_millis - 1), &early).is_err());
    assert!(!early.exists());
}

#[test]
fn restoring_never_changes_the_backup_directory() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    backup::take_backup(&e.db, &e.backups).unwrap();
    history(&e, &mut s, 3);
    backup::archive_wal(&e.db, &e.backups).unwrap();
    let before = dir_listing(&e.backups);
    backup::restore(&e.backups, Target::Latest, &e.root.join("r.mq-db")).unwrap();
    assert_eq!(dir_listing(&e.backups), before);
}

#[test]
fn archiving_is_incremental_and_a_backup_can_start_from_a_later_base() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    backup::take_backup(&e.db, &e.backups).unwrap();
    let h1 = history(&e, &mut s, 3);
    let a = backup::archive_wal(&e.db, &e.backups).unwrap();
    assert_eq!(a[0].commits, 3);
    let again = backup::archive_wal(&e.db, &e.backups).unwrap();
    assert_eq!(again, a, "nothing new: nothing copied");

    // A second base in the middle of the history.
    sleep(Duration::from_millis(8));
    let mid = backup::take_backup(&e.db, &e.backups).unwrap();
    assert_eq!(mid.generation, h1.last().unwrap().0);
    let h2 = history(&e, &mut s, 3);
    let a2 = backup::archive_wal(&e.db, &e.backups).unwrap();
    assert_eq!(a2[0].commits, 6);

    // The newest base is used when it is closest; an older one still serves older targets.
    let late = e.root.join("late.mq-db");
    let r = backup::restore(&e.backups, Target::Generation(h2[1].0), &late).unwrap();
    assert_eq!((r.base_generation, r.applied_commits), (mid.generation, 2));
    assert_eq!(snapshot(&late), h2[1].1);
    let early = e.root.join("early.mq-db");
    let r = backup::restore(&e.backups, Target::Generation(h1[1].0), &early).unwrap();
    assert_eq!(r.applied_commits, 2);
    assert_eq!(snapshot(&early), h1[1].1);
    let l = backup::list_backups(&e.backups).unwrap();
    assert_eq!((l.bases.len(), l.logs.len(), l.logs[0].commits), (2, 1, 6));
}

#[test]
fn a_backup_can_be_taken_while_a_writer_has_the_store_open() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap(); // holds the write lock
    s.upsert_document(Path::new("live.md"), "# Live\n").unwrap();
    let info = backup::take_backup(&e.db, &e.backups).unwrap();
    s.upsert_document(Path::new("after.md"), "# After\n")
        .unwrap();
    let out = e.root.join("r.mq-db");
    let r = backup::restore(&e.backups, Target::Latest, &out).unwrap();
    assert_eq!(r.generation, info.generation);
    let names: Vec<_> = snapshot(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(
        names,
        ["a.md", "live.md"],
        "the copy is of one commit, not a mixture"
    );
}

#[test]
fn a_vacuum_starts_a_new_timeline_and_older_backups_still_restore() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    let b1 = backup::take_backup(&e.db, &e.backups).unwrap();
    let h1 = history(&e, &mut s, 3);
    s.vacuum(&e.db).unwrap();
    let post = snapshot(&e.db);
    let b2 = backup::take_backup(&e.db, &e.backups).unwrap();
    assert_ne!(b1.timeline, b2.timeline);
    s.upsert_document(Path::new("post.md"), "# Post\n").unwrap();
    let arch = backup::archive_wal(&e.db, &e.backups).unwrap();
    assert_eq!(arch.len(), 2, "the old log is archived too");

    // The old timeline: restore from the first base to its last commit, after the vacuum.
    let old = e.root.join("old.mq-db");
    let r = backup::restore(&e.backups, Target::Generation(h1.last().unwrap().0), &old).unwrap();
    assert_eq!(r.base, b1.file);
    assert_eq!(snapshot(&old), h1.last().unwrap().1);
    // The new one.
    let new = e.root.join("new.mq-db");
    let r = backup::restore(&e.backups, Target::Latest, &new).unwrap();
    assert_eq!(r.base, b2.file);
    assert_eq!(r.applied_commits, 1);
    assert_eq!(snapshot(&new).len(), post.len() + 1);
}

#[test]
fn a_damaged_base_is_refused_and_leaves_nothing_behind() {
    let e = env();
    let info = backup::take_backup(&e.db, &e.backups).unwrap();
    let base = e.backups.join(&info.file);
    let mut b = std::fs::read(&base).unwrap();
    let n = b.len();
    b[n - 10] ^= 0xff;
    std::fs::write(&base, b).unwrap();
    let out = e.root.join("r.mq-db");
    let err = backup::restore(&e.backups, Target::Latest, &out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("recorded checksum"), "{err}");
    assert!(!out.exists());
    assert!(!e.root.join("r.mq-db.restoring").exists());
}

#[test]
fn a_gap_in_the_archived_log_stops_the_restore_before_it() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    backup::take_backup(&e.db, &e.backups).unwrap();
    let h = history(&e, &mut s, 4);
    backup::archive_wal(&e.db, &e.backups).unwrap();
    // Damage the archived log in its last commit: restore stops at the commit before.
    let mirror = std::fs::read_dir(e.backups.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "wal"))
        .unwrap();
    let mut bytes = std::fs::read(&mirror).unwrap();
    let n = bytes.len();
    bytes[n - 200] ^= 0xff;
    std::fs::write(&mirror, bytes).unwrap();
    let out = e.root.join("r.mq-db");
    let r = backup::restore(&e.backups, Target::Latest, &out).unwrap();
    assert_eq!(r.generation, h[2].0);
    assert_eq!(snapshot(&out), h[2].1);
}

#[test]
fn check_passes_a_healthy_store_and_reports_a_damaged_one() {
    let e = env();
    let ok = backup::check(&e.db);
    assert!(ok.ok, "{:?}", ok.problems);
    assert_eq!(
        (ok.documents, ok.store_format),
        (Some(1), Some(mq_db::storage::page::FILE_VERSION))
    );
    assert!(ok.readable_formats.contains(&8) && ok.readable_formats.contains(&4));
    assert!(ok.wal.is_none());

    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(s);
    let w = backup::check(&e.db).wal.unwrap();
    assert_eq!(w.state, "in_sync");

    // Flip a byte inside a block page (past the two superblocks and catalog).
    let mut b = std::fs::read(&e.db).unwrap();
    let page = 8192;
    let target = b.len() - page * 2 + 100;
    b[target] ^= 0xff;
    let bad = e.root.join("bad.mq-db");
    std::fs::write(&bad, b).unwrap();
    let r = backup::check(&bad);
    assert!(!r.ok);
    assert!(!r.problems.is_empty());

    let missing = backup::check(&e.root.join("nope.mq-db"));
    assert!(!missing.ok);
}

#[test]
fn an_archive_that_is_not_a_prefix_of_the_log_is_refused() {
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    backup::take_backup(&e.db, &e.backups).unwrap();
    history(&e, &mut s, 2);
    backup::archive_wal(&e.db, &e.backups).unwrap();
    // The archive now disagrees with the live log about what was written.
    let mirror = std::fs::read_dir(e.backups.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "wal"))
        .unwrap();
    let mut b = std::fs::read(&mirror).unwrap();
    let n = b.len();
    b[n - 50] ^= 0xff;
    std::fs::write(&mirror, b).unwrap();
    history(&e, &mut s, 1);
    let err = backup::archive_wal(&e.db, &e.backups)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not continue"), "{err}");
}

#[test]
#[cfg(unix)]
fn a_read_only_backup_still_replays_its_archived_commits() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let mut s = DocumentStore::open(&e.db).unwrap();
    s.enable_wal().unwrap();
    let base = backup::take_backup(&e.db, &e.backups).unwrap();
    let h = history(&e, &mut s, 2);
    backup::archive_wal(&e.db, &e.backups).unwrap();

    let set_mode = |file_mode: u32, dir_mode: u32| {
        for entry in walk_files(&e.backups) {
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(file_mode)).unwrap();
        }

        for entry in walk_dirs(&e.backups) {
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(dir_mode)).unwrap();
        }
    };
    set_mode(0o444, 0o555);
    let out = e.root.join("ro.mq-db");
    let r = backup::restore(&e.backups, Target::Latest, &out);
    set_mode(0o644, 0o755);
    let r = r.unwrap();
    assert_eq!(r.base_generation, base.generation);
    assert_eq!(r.applied_commits, 2);
    assert_eq!(snapshot(&out), h[1].1);
}

#[cfg(unix)]
fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();

    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.metadata().unwrap().is_dir() {
            v.extend(walk_files(&e.path()));
        } else {
            v.push(e.path());
        }
    }

    v
}

#[cfg(unix)]
fn walk_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![dir.to_path_buf()];

    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.metadata().unwrap().is_dir() {
            v.extend(walk_dirs(&e.path()));
        }
    }

    v
}

#[test]
#[cfg(any(unix, windows))]
fn a_store_served_through_a_symlink_is_logged_beside_its_target() {
    let e = env();
    let alias = e.root.join("alias.mq-db");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&e.db, &alias).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&e.db, &alias).unwrap();
    {
        let s = DocumentStore::open(&e.db).unwrap();
        s.enable_wal().unwrap();
    }
    backup::take_backup(&e.db, &e.backups).unwrap();
    {
        let mut s = DocumentStore::open(&alias).unwrap();
        s.upsert_document(Path::new("via-link.md"), "# Link\n")
            .unwrap();
    }
    backup::archive_wal(&e.db, &e.backups).unwrap();
    let out = e.root.join("r.mq-db");
    backup::restore(&e.backups, Target::Latest, &out).unwrap();
    let names: Vec<_> = snapshot(&out).into_iter().map(|p| p.0).collect();
    assert!(names.contains(&"via-link.md".to_string()), "{names:?}");
    assert!(!e.root.join("alias.mq-db.wal").exists());
}

#[cfg(unix)]
#[test]
fn a_restored_store_is_owner_only_even_with_a_stale_staging_file() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    backup::take_backup(&e.db, &e.backups).unwrap();
    let out = e.root.join("private.mq-db");
    let stale = e.root.join("private.mq-db.restoring");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644)).unwrap();
    backup::restore(&e.backups, Target::Latest, &out).unwrap();
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}
