//! Markdown files that write-back is about to replace.

use crate::sql::{limits, source_file};
use crate::{DocumentStore, MqdbError};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
struct SourceChange {
    original: Arc<str>,
    patched: Arc<str>,
}

/// New text by resolved path. A transaction keeps these until `COMMIT`.
#[derive(Clone, Default)]
pub(crate) struct SourceChanges(BTreeMap<PathBuf, SourceChange>);

impl SourceChanges {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn patched(&self, target: &Path) -> Option<&str> {
        self.0.get(target).map(|c| &*c.patched)
    }

    /// `false` if `target` is there already.
    pub(crate) fn add(&mut self, target: PathBuf, original: &str, patched: &str) -> bool {
        let change = SourceChange {
            original: original.into(),
            patched: patched.into(),
        };
        self.0.insert(target, change).is_none()
    }

    /// Puts `later` on top, keeping the text each file had before the first change.
    pub(crate) fn merge(&mut self, later: SourceChanges) {
        for (target, change) in later.0 {
            self.0
                .entry(target)
                .and_modify(|c| c.patched = Arc::clone(&change.patched))
                .or_insert(change);
        }
    }

    /// Each path with its original and its new text.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Path, &str, &str)> {
        self.0
            .iter()
            .map(|(target, c)| (target.as_path(), &*c.original, &*c.patched))
    }

    /// Checks that the files may be written. The last chance to abort.
    pub(crate) fn prepare(&self, store: &DocumentStore) -> Result<(), MqdbError> {
        if self.is_empty() {
            return Ok(());
        }

        for target in self.0.keys() {
            store.writable_path(target, false)?;
        }

        self.check_unchanged()?;
        limits::commit_point()
    }

    fn check_unchanged(&self) -> Result<(), MqdbError> {
        for (target, change) in &self.0 {
            if std::fs::read(target)? != change.original.as_bytes() {
                return Err(MqdbError::SqlExec(format!(
                    "{} changed while it was being edited; nothing was written",
                    target.display()
                )));
            }
        }

        Ok(())
    }

    /// Replaces the files, all or none. Nothing is written if one of them no longer
    /// holds the text its change was made from.
    pub(crate) fn write(&self) -> Result<(), MqdbError> {
        self.check_unchanged()?;

        for (i, (target, change)) in self.0.iter().enumerate() {
            if let Err(e) = source_file::write_atomic(target, &change.patched) {
                // The failing file may already have been replaced (e.g. the
                // directory sync after the rename failed), so restore it too.
                return Err(self.restore(i + 1, e));
            }
        }

        Ok(())
    }

    fn restore(&self, count: usize, e: MqdbError) -> MqdbError {
        let failed: Vec<String> = self
            .0
            .iter()
            .take(count)
            .filter_map(|(target, change)| {
                source_file::write_atomic(target, &change.original)
                    .err()
                    .map(|e| e.to_string())
            })
            .collect();

        if failed.is_empty() {
            e
        } else {
            MqdbError::SqlExec(format!("{e}; could not restore: {}", failed.join("; ")))
        }
    }
}
