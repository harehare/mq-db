//! `<db>.undo`: the text Markdown files had before a commit that also replaces them.
//!
//! It is written before the files and removed after the commit, so one found when
//! opening a store means a crash in between. If the commit is missing, the files are
//! put back, and the journal stays until all of them are. It names the store file it
//! belongs to: one that arrives with a copied or downloaded store never writes to this
//! machine's files.

use crate::error::MqdbError;
use crate::source_changes::SourceChanges;
use crate::storage::page::{Generation, PAGE_BODY_SIZE, PageId};
use crate::storage::wire::{Decoder, PutBytes};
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

/// What a store records about its journal, for when it is opened by another name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JournalNote {
    /// The store file the note was written in. A copy has the note too, but must not
    /// follow it.
    store: String,
    path: PathBuf,
}

impl JournalNote {
    pub(crate) fn new(db: &Path, store: String) -> Self {
        Self {
            store,
            path: path_for(db),
        }
    }

    /// `store_len u16 | store | path_len u16 | path`, the path as the system has it.
    /// Fails if that does not fit in a page.
    pub(crate) fn encode(&self) -> Result<Vec<u8>, MqdbError> {
        let path = path_to_bytes(&self.path).filter(|p| {
            let lengths = 2 * size_of::<u16>();
            lengths + self.store.len() + p.len() <= PAGE_BODY_SIZE
        });
        let path = path.ok_or_else(|| {
            MqdbError::Storage(format!(
                "cannot change Markdown files: the store cannot record the path {}",
                self.path.display()
            ))
        })?;
        let mut out = Vec::new();
        out.put_str_u16(&self.store, "store identity");
        out.put_len_u16(path.len(), "journal path");
        out.extend_from_slice(&path);
        Ok(out)
    }

    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        let mut d = Decoder::new(body);
        let store = d.read_str_u16().ok()?;
        let len = d.read_u16().ok()?;
        let path = path_from_bytes(d.read_bytes(len.into()).ok()?)?;
        Some(Self { store, path })
    }
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Some(std::ffi::OsStr::from_bytes(bytes).into())
}

/// UTF-16, which may be ill-formed.
#[cfg(windows)]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::windows::ffi::OsStrExt;
    Some(
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect(),
    )
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let wide: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    Some(std::ffi::OsString::from_wide(&wide).into())
}

#[cfg(not(any(unix, windows)))]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    path.to_str().map(|p| p.as_bytes().to_vec())
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Reads a regular file. Anything else, such as a pipe, could block and is no journal.
fn read_regular(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if !std::fs::metadata(path)?.is_file() {
        return Ok(None);
    }

    std::fs::read(path).map(Some)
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

    /// The journal of `db`, if there is a readable one. If the store was given another
    /// name since, `note` leads to it: to the path noted, or to that file name beside
    /// `db` if the directory was moved.
    pub(crate) fn find(
        db: &Path,
        store: Option<&str>,
        note: Option<&JournalNote>,
    ) -> Result<Option<Self>, MqdbError> {
        let path = path_for(db);
        let matches = |journal: &Self| store == Some(&*journal.store);
        let own = Self::read(&path)?;

        if own.as_ref().is_some_and(matches) {
            return Ok(own);
        }

        // The path in the note of another store file is not to be touched.
        let Some(note) = note.filter(|n| store == Some(&*n.store)) else {
            return Ok(own);
        };
        let moved = note
            .path
            .file_name()
            .map(|name| directory_of(&path).join(name));

        for candidate in std::iter::once(&note.path).chain(&moved) {
            if let Some(journal) = Self::read(candidate)?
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
        use std::io::ErrorKind::{NotADirectory, NotFound};
        let bytes = match read_regular(path) {
            Ok(bytes) => bytes.unwrap_or_default(),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok(None),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn note(path: impl Into<PathBuf>) -> JournalNote {
        JournalNote {
            store: "u1.2".into(),
            path: path.into(),
        }
    }

    #[test]
    fn a_note_reads_back() {
        let note = note("/dir/s.mq-db.undo");
        assert_eq!(JournalNote::decode(&note.encode().unwrap()), Some(note));
    }

    #[cfg(unix)]
    #[test]
    fn a_note_keeps_a_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let note = note(std::ffi::OsString::from_vec(b"/dir/\xff.undo".to_vec()));
        assert_eq!(JournalNote::decode(&note.encode().unwrap()), Some(note));
    }

    #[test]
    fn a_path_too_long_to_note_is_an_error() {
        assert!(note("x".repeat(PAGE_BODY_SIZE)).encode().is_err());
    }

    #[test]
    fn a_note_cut_short_is_none() {
        let bytes = note("/dir/s.mq-db.undo").encode().unwrap();
        assert_eq!(JournalNote::decode(&bytes[..bytes.len() - 1]), None);
    }
}
