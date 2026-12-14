//! Confines the files SQL may write to a set of directories.

use crate::{DocumentStore, MqdbError};
use std::path::{Path, PathBuf};

impl DocumentStore {
    /// Limits `COPY ... TO` and write-back to files under `roots`, compared
    /// after resolving symlinks and `..`. An empty list refuses every write.
    /// The store file and its log are not affected.
    pub fn restrict_writes_to<P: AsRef<Path>>(
        &mut self,
        roots: impl IntoIterator<Item = P>,
    ) -> Result<(), MqdbError> {
        let roots = roots
            .into_iter()
            .map(|root| {
                let root = root.as_ref();
                match std::fs::canonicalize(root) {
                    Ok(dir) if dir.is_dir() => Ok(dir),
                    _ => Err(MqdbError::SqlExec(format!(
                        "allowed write root is not a directory: {}",
                        root.display()
                    ))),
                }
            })
            .collect::<Result<_, _>>()?;
        self.write_roots = Some(roots);
        Ok(())
    }

    /// The path to write instead of `path`, or an error if it is not allowed.
    pub(super) fn writable_path(&self, path: &Path) -> Result<PathBuf, MqdbError> {
        let Some(roots) = &self.write_roots else {
            return Ok(path.to_path_buf());
        };
        let refuse =
            |why: &str| MqdbError::SqlExec(format!("cannot write {}: {why}", path.display()));
        let resolved = match std::fs::canonicalize(path) {
            Ok(resolved) => resolved,
            Err(_) => {
                let name = path.file_name().ok_or_else(|| refuse("not a file name"))?;
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let new = std::fs::canonicalize(dir)
                    .map_err(|e| refuse(&e.to_string()))?
                    .join(name);
                // Writing through a dangling symlink would create its target.
                if new.symlink_metadata().is_ok() {
                    return Err(refuse("it is a link that cannot be resolved"));
                }
                new
            }
        };
        if !roots.iter().any(|root| resolved.starts_with(root)) {
            return Err(refuse("outside the allowed write directories"));
        }
        Ok(resolved)
    }
}
