//! `<db>.undo`: the text Markdown files had before a commit that also replaces them.
//!
//! It is written before the files and removed after the commit, so one found when
//! opening a store means a crash in between. If the commit is missing, the files are
//! put back, and the journal stays until all of them are. It names the store file it
//! belongs to: one that arrives with a copied or downloaded store never writes to this
//! machine's files.

use crate::error::MqdbError;
use crate::source_changes::SourceChanges;
use crate::sql::write_roots::link_count;
use crate::storage::page::{Generation, PageId};
use crate::{fsio, sql, wal};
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
    /// Where it was read from; the files are relative to its directory.
    #[serde(skip)]
    path: PathBuf,
}

/// Where the journal of `db` goes.
pub(crate) fn path_for(db: &Path) -> PathBuf {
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
    let file = fsio::create_private(&tmp)?;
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
            path,
        };
        let bytes = serde_json::to_vec(&journal).map_err(|e| {
            MqdbError::Storage(format!("cannot write {}: {e}", journal.path.display()))
        })?;
        write_new(&journal.path, &bytes).inspect_err(|_| Self::remove(db))?;
        Ok(())
    }

    /// The journal of `db`, if there is a readable one. If the store file has several
    /// names, its journal may be under another one: at `noted`, the place recorded in
    /// the store, or beside `db` if the directory was moved since.
    pub(crate) fn find(
        db: &Path,
        store: Option<&str>,
        noted: Option<&Path>,
    ) -> Result<Option<Self>, MqdbError> {
        let path = path_for(db);
        let matches = |journal: &Self| store == Some(&*journal.store);
        let own = Self::read(&path)?;

        if own.as_ref().is_some_and(matches) {
            return Ok(own);
        }

        if let Some(noted) = noted
            && let Some(journal) = Self::read(noted)?
            && matches(&journal)
        {
            return Ok(Some(journal));
        }

        if link_count(db).is_none_or(|n| n < 2) {
            return Ok(own);
        }

        for entry in std::fs::read_dir(directory_of(&path))? {
            let other = entry?.path();

            if other.extension().is_some_and(|e| e == "undo")
                && let Some(journal) = Self::read(&other)?
                && matches(&journal)
            {
                return Ok(Some(journal));
            }
        }

        Ok(own)
    }

    /// Fails if the journal is under another name of the store that has a write-ahead
    /// log. The log may hold the commit, and only opening that name replays it.
    pub(crate) fn check_log(&self, db: &Path, now: CommitId) -> Result<(), MqdbError> {
        if self.path == path_for(db) || (now != self.before && now != self.after) {
            return Ok(());
        }

        let name = self.path.with_extension("");

        if !wal::path_for(&name).try_exists()? {
            return Ok(());
        }

        Err(MqdbError::Storage(format!(
            "an unfinished commit must be recovered under the name it was made with: open {} \
             for writing first (rename the store back if it was moved), or delete {} to leave \
             the Markdown files as they are",
            name.display(),
            self.path.display()
        )))
    }

    fn read(path: &Path) -> Result<Option<Self>, MqdbError> {
        let bytes = match std::fs::read(path) {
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
            Ok(journal) if journal.version == VERSION => Ok(Some(Self {
                path: path.to_path_buf(),
                ..journal
            })),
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

    /// [`remove`](Self::remove) for a journal that was found.
    pub(crate) fn discard(self) {
        let _ = fsio::remove_file(&self.path);
    }

    /// Whether the commit it was written for is the one the store is at.
    pub(crate) fn is_committed(&self, store: Option<&str>, now: CommitId) -> bool {
        store == Some(&*self.store) && now == self.after
    }

    /// Puts the files back if the store is still at the commit before. A file edited
    /// since is left alone. Fails if any may still hold the text of the unfinished
    /// commit; the journal is then needed to try again.
    pub(crate) fn undo(&self, store: Option<&str>, now: CommitId) -> Result<(), MqdbError> {
        if store != Some(&*self.store) || now != self.before {
            return Ok(());
        }

        let dir = directory_of(&self.path);
        let failed: Vec<String> = self
            .files
            .iter()
            .filter_map(|file| {
                let patched = |text: &[u8]| digest(text) == file.patched_sha256;
                sql::source_file::put_back(&dir.join(&file.path), &file.original, patched)
                    .err()
                    .map(|e| e.to_string())
            })
            .collect();

        if failed.is_empty() {
            return Ok(());
        }

        Err(MqdbError::Storage(format!(
            "cannot undo an unfinished commit: {}; make the files writable and try again, \
             or delete {} to leave them as they are",
            failed.join("; "),
            self.path.display()
        )))
    }
}
