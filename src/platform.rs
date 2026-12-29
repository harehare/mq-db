//! What differs between native targets and `wasm32`.

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::{Instant, SystemTime, UNIX_EPOCH};
#[cfg(target_arch = "wasm32")]
pub(crate) use web_time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use fs2::FileExt as FileLock;

/// Stands in for file locks in a browser, which has no other process to exclude.
#[cfg(target_arch = "wasm32")]
pub(crate) trait FileLock {
    fn try_lock_exclusive(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn lock_exclusive(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn unlock(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
impl FileLock for std::fs::File {}
