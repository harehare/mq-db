//! `<db>.undo`: the text Markdown files had before a commit that also replaces them.
//!
//! It is written before the files and removed after the commit, so one found when
//! opening a store means a crash in between. If the commit is missing, the files are
//! put back. The journal names the store file it belongs to: one that arrives with a
//! copied or downloaded store never writes to this machine's files.

use crate::error::MqdbError;
use crate::source_changes::SourceChanges;
use crate::storage::page::{Generation, PageId};
use crate::wal::private_options;
use crate::{fsio, sql};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// Which commit a store file is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CommitId {
    generation: u64,
    catalog_root: u32,
}

impl CommitId {
    pub(crate) fn new(generation: Generation, catalog_root: PageId) -> Self {
        Self {
            generation: generation.get(),
            catalog_root: catalog_root.get(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    path: PathBuf,
    original: String,
    patched_sha256: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct UndoJournal {
    version: u32,
    store: String,
    before: CommitId,
    after: CommitId,
    files: Vec<SavedFile>,
}

fn path_for(db: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let mut s = resolved.into_os_string();
    s.push(".undo");
    PathBuf::from(s)
}

fn directory_of(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

fn digest(text: &[u8]) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    if tmp.try_exists()? {
        fsio::remove_file(&tmp)?;
    }

    let file = fsio::open(private_options().write(true).create_new(true), &tmp)?;
    fsio::write_all(&file, bytes)?;
    fsio::sync_all(&file)?;
    drop(file);
    fsio::rename(&tmp, path)?;
    fsio::sync_dir(directory_of(path))
}

impl UndoJournal {
    /// Makes the original text of `changes` durable.
    pub(crate) fn write(
        db: &Path,
        store: String,
        before: CommitId,
        after: CommitId,
        changes: &SourceChanges,
    ) -> Result<(), MqdbError> {
        let path = path_for(db);
        let dir = directory_of(&path);
        let files = changes
            .iter()
            .map(|(target, original, patched)| SavedFile {
                path: target.strip_prefix(dir).unwrap_or(target).to_path_buf(),
                original: original.to_string(),
                patched_sha256: digest(patched.as_bytes()),
            })
            .collect();
        let journal = Self {
            version: VERSION,
            store,
            before,
            after,
            files,
        };
        let bytes = serde_json::to_vec(&journal)
            .map_err(|e| MqdbError::Storage(format!("cannot write {}: {e}", path.display())))?;
        write_new(&path, &bytes).inspect_err(|_| Self::remove(db))?;
        Ok(())
    }

    /// The journal beside `db`, if there is a readable one.
    pub(crate) fn read(db: &Path) -> Result<Option<Self>, MqdbError> {
        let path = path_for(db);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(MqdbError::Storage(format!(
                    "cannot read {}: {e}",
                    path.display()
                )));
            }
        };

        match serde_json::from_slice::<Self>(&bytes) {
            Ok(journal) if journal.version == VERSION => Ok(Some(journal)),
            _ => {
                eprintln!("mq-db: ignoring {}: not a journal", path.display());
                Ok(None)
            }
        }
    }

    /// Best effort: a journal left behind is recognised as outdated.
    pub(crate) fn remove(db: &Path) {
        let _ = fsio::remove_file(&path_for(db));
    }

    /// Whether the commit it was written for is the one the store is at.
    pub(crate) fn is_committed(&self, store: Option<&str>, now: CommitId) -> bool {
        store == Some(&*self.store) && now == self.after
    }

    /// Puts the files back if the store is still at the commit before. A file edited
    /// since is left alone, and one that cannot be written is reported: indexing it
    /// again brings the store in step.
    pub(crate) fn undo(&self, db: &Path, store: Option<&str>, now: CommitId) {
        if store != Some(&*self.store) || now != self.before {
            return;
        }

        let journal = path_for(db);

        for file in &self.files {
            let target = directory_of(&journal).join(&file.path);
            let replaced =
                std::fs::read(&target).is_ok_and(|text| digest(&text) == file.patched_sha256);

            if replaced && let Err(e) = sql::source_file::write_atomic(&target, &file.original) {
                eprintln!("mq-db: could not undo an unfinished commit: {e}");
            }
        }
    }
}
