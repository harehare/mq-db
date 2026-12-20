//! Per-thread record of the file mutations made through [`super`].

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(crate) enum Op {
    Create {
        path: PathBuf,
        ino: u64,
    },
    Write {
        ino: u64,
        offset: u64,
        data: Vec<u8>,
    },
    SetLen {
        ino: u64,
        len: u64,
    },
    Sync {
        ino: u64,
    },
    SyncDir {
        dir: PathBuf,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Remove {
        path: PathBuf,
    },
    Link {
        from: PathBuf,
        to: PathBuf,
    },
}

thread_local! {
    static TRACE: RefCell<Option<Vec<Op>>> = const { RefCell::new(None) };
    static SKIP_SYNC: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn start() {
    TRACE.with(|t| *t.borrow_mut() = Some(Vec::new()));
    SKIP_SYNC.set(true);
}

pub(crate) fn len() -> usize {
    TRACE.with(|t| t.borrow().as_ref().map_or(0, Vec::len))
}

pub(crate) fn stop() -> Vec<Op> {
    SKIP_SYNC.set(false);
    TRACE.with(|t| t.borrow_mut().take()).unwrap_or_default()
}

/// Real syncs add nothing while tracing and dominate the run time.
pub(super) fn skip_sync() -> bool {
    SKIP_SYNC.get()
}

pub(super) fn record(op: impl FnOnce() -> Op) {
    TRACE.with(|t| {
        if let Some(ops) = t.borrow_mut().as_mut() {
            ops.push(op());
        }
    });
}

#[cfg(unix)]
pub(super) fn ino(file: &File) -> u64 {
    use std::os::unix::fs::MetadataExt;
    file.metadata().expect("fstat").ino()
}

#[cfg(not(unix))]
pub(super) fn ino(_: &File) -> u64 {
    0
}

/// The path with its directory canonicalized, so aliases compare equal.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.canonicalize().expect("canonicalize");
    }

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (dir.canonicalize(), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}
