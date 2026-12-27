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
    /// `in_place` writes overwrite the file itself, so hard-linked files are refused.
    pub(crate) fn writable_path(&self, path: &Path, in_place: bool) -> Result<PathBuf, MqdbError> {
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

        // Writing in place would also change the other names of a hard-linked file.
        // An existing file whose link count is unknown is refused too.
        if in_place && resolved.exists() {
            match link_count(&resolved) {
                Some(1) => {}
                Some(_) => return Err(refuse("it has several hard links")),
                None => return Err(refuse("its hard links cannot be checked")),
            }
        }

        Ok(resolved)
    }
}

#[cfg(unix)]
pub(crate) fn link_count(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(std::fs::metadata(path).ok()?.nlink())
}

#[cfg(windows)]
pub(crate) fn link_count(path: &Path) -> Option<u64> {
    // MetadataExt::number_of_links needs unstable windows_by_handle.
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFileInformationByHandle,
    };

    // Attributes-only handle: needs no read access and does not conflict with other openers.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };

    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }

    Some(info.nNumberOfLinks as u64)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn link_count(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use crate::DocumentStore;

    #[test]
    fn hard_linked_files_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "keep").unwrap();
        std::fs::hard_link(&secret, root.path().join("alias.txt")).unwrap();
        std::fs::write(root.path().join("plain.txt"), "x").unwrap();

        let mut store = DocumentStore::default();
        store.restrict_writes_to([root.path()]).unwrap();
        let alias = root.path().join("alias.txt");
        let plain = root.path().join("plain.txt");
        assert!(store.writable_path(&alias, true).is_err());
        assert!(store.writable_path(&plain, true).is_ok());
        // Atomic replacement leaves the other links untouched.
        assert!(store.writable_path(&alias, false).is_ok());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep");
    }
}
