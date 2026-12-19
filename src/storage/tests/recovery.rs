use super::*;

#[test]
fn recovery_uses_previous_superblock_when_latest_commit_is_torn() {
    let path = test_file_path("superblock-recovery");
    cleanup(&path);

    let mut storage = Storage::create(&path).unwrap();
    // Generation 2 lives in superblock B and is our known-good state.
    storage
        .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
        .unwrap();
    let entry = CatalogEntry {
        document_id: 42,
        path: None,
        first_block_page: None,
        num_blocks: 0,
        zone_map_bytes: vec![],
        index_start_page: None,
    };
    // Generation 3 is published through superblock A.
    storage
        .flush_catalog(
            std::slice::from_ref(&entry),
            &[],
            &[],
            &[],
            TokenizerKind::Word,
            &[],
        )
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
        u64::from(SUPERBLOCK_A.get()) * PAGE_SIZE as u64 + 4,
    ))
    .unwrap();
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(
        u64::from(SUPERBLOCK_A.get()) * PAGE_SIZE as u64 + 4,
    ))
    .unwrap();
    file.write_all(&[byte[0] ^ 0xFF]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let mut recovered = Storage::open(&path).unwrap();
    let (entries, _, _, _, _, _) = recovered.load_catalog().unwrap();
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
    storage
        .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
        .unwrap();
    drop(storage);

    // A crash mid-append leaves extra bytes past the committed length,
    // short of a full page.
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
    drop(file);

    let mut storage = Storage::open(&path).unwrap();
    let entry = CatalogEntry {
        document_id: 7,
        path: None,
        first_block_page: None,
        num_blocks: 0,
        zone_map_bytes: vec![],
        index_start_page: None,
    };
    storage
        .flush_catalog(
            std::slice::from_ref(&entry),
            &[],
            &[],
            &[],
            TokenizerKind::Word,
            &[],
        )
        .unwrap();
    drop(storage);

    let mut reopened = Storage::open_read_only(&path).unwrap();
    let (entries, _, _, _, _, _) = reopened.load_catalog().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "the committed catalog must survive reopen"
    );
    cleanup(&path);
}

#[test]
fn writable_open_is_exclusive_across_storage_handles() {
    let path = test_file_path("exclusive-lock");
    cleanup(&path);

    let storage = Storage::create(&path).unwrap();
    let err = Storage::open(&path).err().expect("second writer must fail");
    assert!(err.to_string().contains("already open for writing"));
    drop(storage);

    Storage::open(&path).unwrap();
    cleanup(&path);
}

#[cfg(any(unix, windows))]
fn symlink_file(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, link).unwrap();
}

#[test]
#[cfg(any(unix, windows))]
fn writable_open_is_exclusive_through_a_symlink_alias() {
    let path = test_file_path("symlink-lock-target");
    cleanup(&path);
    let alias = test_file_path("symlink-lock-alias");
    let _ = std::fs::remove_file(&alias);

    let storage = Storage::create(&path).unwrap();
    symlink_file(&path, &alias);
    let err = Storage::open(&alias)
        .err()
        .expect("second writer through the symlink must fail");
    assert!(err.to_string().contains("already open for writing"));

    drop(storage);
    std::fs::remove_file(&alias).unwrap();
    cleanup(&path);
}

#[test]
fn writable_open_is_exclusive_through_a_hard_link_alias() {
    let path = test_file_path("hardlink-lock-target");
    cleanup(&path);
    let alias = test_file_path("hardlink-lock-alias");
    let _ = std::fs::remove_file(&alias);

    let storage = Storage::create(&path).unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let err = Storage::open(&alias)
        .err()
        .expect("second writer through the hard link must fail");
    assert!(err.to_string().contains("already open for writing"));

    drop(storage);
    std::fs::remove_file(&alias).unwrap();
    cleanup(&path);
}

#[test]
fn writable_open_is_exclusive_through_a_hard_link_in_another_directory() {
    let path = test_file_path("hardlink-cross-dir-target");
    cleanup(&path);
    let other_dir = path.parent().unwrap().join("hardlink-cross-dir-alias-dir");
    std::fs::create_dir_all(&other_dir).unwrap();
    let alias = other_dir.join("alias.mq-db");
    let _ = std::fs::remove_file(&alias);

    let storage = Storage::create(&path).unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let err = Storage::open(&alias)
        .err()
        .expect("second writer through the cross-directory hard link must fail");
    assert!(err.to_string().contains("already open for writing"));

    drop(storage);
    std::fs::remove_file(&alias).unwrap();
    cleanup(&path);
}
