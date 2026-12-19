//! Copy-on-write branches: a new store file that reads its base's pages.

use mq_db::DocumentStore;
use mq_db::backup;
use mq_db::storage::Storage;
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
