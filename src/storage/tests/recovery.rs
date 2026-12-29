use super::*;

#[test]
fn recovery_uses_previous_superblock_when_latest_commit_is_torn() {
    let path = test_file_path("superblock-recovery");
    cleanup(&path);

    let mut storage = Storage::create(&path).unwrap();
    // Generation 2 lives in superblock B and is our known-good state.
    storage.flush_catalog(&CatalogRef::default()).unwrap();
    let entry = CatalogEntry {
        document_id: crate::block::DocumentId::new(42),
        path: None,
        blocks_at: None,
        num_blocks: 0,
        zone_map_bytes: vec![],
        index_at: None,
    };
    // Generation 3 is published through superblock A.
    storage
        .flush_catalog(&CatalogRef {
            entries: std::slice::from_ref(&entry),
            ..Default::default()
        })
        .unwrap();
    drop(storage);

    // Model a torn final commit-page write: the new root pages remain
    // intact, but the selected superblock fails its page checksum.
    use crate::storage::page::PAGE_SIZE;
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.seek(SeekFrom::Start(
        u64::from(Slot::A.page().get()) * PAGE_SIZE as u64 + 4,
    ))
    .unwrap();
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(
        u64::from(Slot::A.page().get()) * PAGE_SIZE as u64 + 4,
    ))
    .unwrap();
    file.write_all(&[byte[0] ^ 0xFF]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let mut recovered = Storage::open(&path).unwrap();
    let CatalogData { entries, .. } = recovered.load_catalog().unwrap();
    assert!(
        entries.is_empty(),
        "must retain the previous committed root"
    );
    drop(recovered);
    cleanup(&path);
}

#[test]
fn writable_open_after_partial_tail_does_not_corrupt_next_commit() {
    use crate::storage::page::PAGE_SIZE;
    use std::io::{Seek, SeekFrom, Write};

    let path = test_file_path("v8-partial-tail-append");
    cleanup(&path);

    let mut storage = Storage::create(&path).unwrap();
    storage.flush_catalog(&CatalogRef::default()).unwrap();
    drop(storage);

    // A crash mid-append leaves extra bytes past the committed length,
    // short of a full page.
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
    drop(file);

    let mut storage = Storage::open(&path).unwrap();
    let entry = CatalogEntry {
        document_id: crate::block::DocumentId::new(7),
        path: None,
        blocks_at: None,
        num_blocks: 0,
        zone_map_bytes: vec![],
        index_at: None,
    };
    storage
        .flush_catalog(&CatalogRef {
            entries: std::slice::from_ref(&entry),
            ..Default::default()
        })
        .unwrap();
    drop(storage);

    let mut reopened = Storage::open_read_only(&path).unwrap();
    let CatalogData { entries, .. } = reopened.load_catalog().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "the committed catalog must survive reopen"
    );
    cleanup(&path);
}

/// How a second path reaches the store that one handle already has open.
#[derive(Debug, Clone, Copy)]
enum Route {
    /// The same path again.
    SamePath,
    #[cfg(any(unix, windows))]
    Symlink,
    HardLink,
    /// A hard link in a different directory, so no path prefix is shared.
    HardLinkInAnotherDirectory,
}

#[cfg(any(unix, windows))]
fn symlink_file(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, link).unwrap();
}

/// Whichever way a second writer names the store, it is refused while the first
/// handle is open, and admitted once that handle is dropped.
#[rstest]
#[case::same_path(Route::SamePath)]
#[cfg_attr(any(unix, windows), case::symlink(Route::Symlink))]
#[case::hard_link(Route::HardLink)]
#[case::hard_link_in_another_directory(Route::HardLinkInAnotherDirectory)]
fn writable_open_is_exclusive(#[case] route: Route) {
    let path = test_file_path("exclusive-lock-target");
    cleanup(&path);
    let alias_dir = path.parent().unwrap().join("exclusive-lock-alias-dir");
    std::fs::create_dir_all(&alias_dir).unwrap();
    let alias = match route {
        Route::SamePath => path.clone(),
        Route::HardLinkInAnotherDirectory => alias_dir.join("alias.mq-db"),
        _ => test_file_path("exclusive-lock-alias"),
    };
    if !matches!(route, Route::SamePath) {
        let _ = std::fs::remove_file(&alias);
    }

    let storage = Storage::create(&path).unwrap();

    match route {
        Route::SamePath => {}
        #[cfg(any(unix, windows))]
        Route::Symlink => symlink_file(&path, &alias),
        Route::HardLink | Route::HardLinkInAnotherDirectory => {
            std::fs::hard_link(&path, &alias).unwrap();
        }
    }

    let err = Storage::open(&alias)
        .err()
        .unwrap_or_else(|| panic!("a second writer through {route:?} must fail"));
    assert!(
        err.to_string().contains("already open for writing"),
        "{err}"
    );

    drop(storage);
    Storage::open(&alias).unwrap();

    if !matches!(route, Route::SamePath) {
        std::fs::remove_file(&alias).unwrap();
    }

    cleanup(&path);
}

/// A lock taken on a path no longer covers it once another file is renamed over
/// the name, so an opener holding the old inode lock can tell and retry.
#[test]
fn inode_lock_does_not_cover_a_replaced_path() {
    let path = test_file_path("replaced-lock-target");
    let other = test_file_path("replaced-lock-other");
    cleanup(&path);
    cleanup(&other);
    drop(Storage::create(&path).unwrap());
    drop(Storage::create(&other).unwrap());

    let lock = Storage::acquire_write_lock(&path).unwrap();
    assert!(lock.covers(&path));
    std::fs::rename(&other, &path).unwrap();
    assert!(!lock.covers(&path));

    drop(lock);
    cleanup(&path);
    cleanup(&other);
}

/// An opener already waiting on the old inode lock must end up holding the
/// replacement's lock once the path is replaced and the old lock is released.
#[test]
fn waiting_opener_relocks_the_replacement_inode() {
    let path = test_file_path("waiting-opener-target");
    let other = test_file_path("waiting-opener-other");
    cleanup(&path);
    cleanup(&other);
    drop(Storage::create(&path).unwrap());
    drop(Storage::create(&other).unwrap());

    let old_key = inode_key(&path).unwrap();
    let old_lock = open_and_lock(&inode_lock_path(&old_key)).unwrap();
    let waiter = {
        let path = path.clone();
        std::thread::spawn(move || DatabaseLock::acquire(&path).map(|lock| lock.covers(&path)))
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::rename(&other, &path).unwrap();
    drop(old_lock);

    assert!(waiter.join().unwrap().unwrap());
    cleanup(&path);
    cleanup(&other);
}

/// The lock must match the inode actually opened, not whatever the path names later.
#[test]
fn open_with_a_lock_for_another_inode_is_refused() {
    let path = test_file_path("open-foreign-lock-target");
    let other = test_file_path("open-foreign-lock-other");
    cleanup(&path);
    cleanup(&other);
    drop(Storage::create(&path).unwrap());
    drop(Storage::create(&other).unwrap());

    let lock = DatabaseLock::acquire(&other).unwrap();
    let err = Storage::open_with_lock(&path, Some(lock)).err().unwrap();
    assert!(err.to_string().contains("replaced while opening"));
    cleanup(&path);
    cleanup(&other);
}

#[cfg(unix)]
#[test]
fn inode_key_does_not_block_on_a_fifo_without_a_writer() {
    let path = test_file_path("fifo-inode-key");
    cleanup(&path);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );

    assert!(inode_key(&path).is_some());
    assert!(same_file(&path, &path));

    cleanup(&path);
}

#[test]
fn dropping_a_lock_releases_it_while_a_duplicate_handle_is_open() {
    let path = test_file_path("unlock-on-drop");
    cleanup(&path);
    drop(Storage::create(&path).unwrap());

    // A spawned child holds such duplicates until it execs.
    let lock = DatabaseLock::acquire(&path).unwrap();
    let _duplicates = [
        lock._file.try_clone().unwrap(),
        lock._inode_file.as_ref().unwrap().try_clone().unwrap(),
    ];
    drop(lock);

    DatabaseLock::acquire(&path).unwrap();
    cleanup(&path);
}

#[test]
fn a_reader_opened_before_two_commits_still_finds_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.mq-db");
    let mut storage = Storage::create(&path).unwrap();
    let mut reader = PageFile::open_read_only(&path).unwrap();

    for _ in 0..2 {
        storage.flush_catalog(&CatalogRef::default()).unwrap();
    }

    let (generation, ..) = newest_superblock(&mut reader).expect("a commit is there");
    assert_eq!(generation, storage.generation());
}

#[cfg(unix)]
#[test]
fn a_branch_whose_path_would_split_its_list_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("s.mq-db");
    drop(Storage::create(&base).unwrap());
    let branch = dir.path().join("a\nb.mq-db");

    assert!(Storage::create_branch(&base, &branch).is_err());
    assert!(!branch.exists());
}

#[test]
fn a_wait_cut_short_by_the_deadline_is_followed_by_one_more_attempt() {
    let poll = Duration::from_secs(60);
    let deadline = Instant::now() + Duration::from_millis(5);

    assert!(sleep_before(Some(deadline), poll));
    assert!(Instant::now() >= deadline);
    assert!(!sleep_before(Some(deadline), poll));
}

#[test]
fn an_inode_lock_released_during_a_short_wait_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.mq-db");
    let alias = dir.path().join("alias.mq-db");
    drop(Storage::create(&path).unwrap());
    std::fs::hard_link(&path, &alias).unwrap();

    // Several rounds, as a busy machine may release the lock too late.
    let taken = (0..20).any(|_| {
        let holder = DatabaseLock::acquire(&path).unwrap();
        // Shorter than the wait between two attempts.
        let deadline = Instant::now() + Duration::from_millis(8);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(3));
            drop(holder);
        });
        let result = DatabaseLock::acquire_within(&alias, Some(deadline));

        release.join().unwrap();
        result.is_ok()
    });

    assert!(taken);
}
