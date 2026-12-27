//! All file mutations go through here so crash tests can record and replay them.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use crate::stats;

mod private;

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) mod trace;

#[cfg(test)]
use trace::{Op, record, skip_sync};

pub(crate) fn open(options: &OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(test)]
    let before = std::fs::metadata(path).ok().map(|m| m.len());
    let file = options.open(path)?;
    #[cfg(test)]
    match before {
        None => record(|| Op::Create {
            path: trace::resolve(path),
            ino: trace::ino(&file),
        }),
        Some(len) if len > 0 && file.metadata()?.len() == 0 => record(|| Op::SetLen {
            ino: trace::ino(&file),
            len: 0,
        }),
        Some(_) => {}
    }

    Ok(file)
}

/// Creates `path` for reading and writing, replacing any file there. Only the
/// current user may open it, whatever its directory allows.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    if path.try_exists()? {
        remove_file(path)?;
    }

    let file = private::create_new(path)?;
    #[cfg(test)]
    record(|| Op::Create {
        path: trace::resolve(path),
        ino: trace::ino(&file),
    });
    Ok(file)
}

/// Opens a lock file, creating it if needed. Not recorded, as it holds no data.
pub(crate) fn open_lock_file(path: &Path) -> io::Result<File> {
    private::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Creates `tmp` with `existing`'s permissions and group before writing data,
/// so a replaced store never becomes more readable.
pub(crate) fn create_like(tmp: &Path, existing: &Path) -> std::io::Result<()> {
    let Ok(meta) = std::fs::metadata(existing) else {
        return Ok(());
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(meta.permissions().mode() & 0o7777);
    }
    open(&opts, tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // A setgid directory gives `tmp` its own group; restore the original.
        // If that is not allowed, drop group/other access instead.
        if std::os::unix::fs::chown(tmp, None, Some(meta.gid())).is_err() {
            let mode = meta.permissions().mode() & 0o700;
            return std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode));
        }
    }
    // After chown: it can clear setuid/setgid bits.
    std::fs::set_permissions(tmp, meta.permissions())
}

pub(crate) fn write_all(mut file: &File, buf: &[u8]) -> io::Result<()> {
    file.write_all(buf)?;
    #[cfg(test)]
    {
        use std::io::Seek;
        // Position after the write, which also covers append mode.
        let end = file.stream_position()?;
        record(|| Op::Write {
            ino: trace::ino(file),
            offset: end - buf.len() as u64,
            data: buf.to_vec(),
        });
    }
    Ok(())
}

/// Like `std::io::copy` into `file`.
pub(crate) fn copy(from: &mut impl Read, file: &File) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0;

    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                write_all(file, &buf[..n])?;
                total += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn set_len(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)?;
    #[cfg(test)]
    record(|| Op::SetLen {
        ino: trace::ino(file),
        len,
    });
    Ok(())
}

pub(crate) fn sync_all(file: &File) -> io::Result<()> {
    #[cfg(test)]
    {
        record(|| Op::Sync {
            ino: trace::ino(file),
        });
        if skip_sync() {
            return Ok(());
        }
    }
    stats::FSYNC.time(|| file.sync_all())
}

pub(crate) fn sync_data(file: &File) -> io::Result<()> {
    #[cfg(test)]
    {
        record(|| Op::Sync {
            ino: trace::ino(file),
        });
        if skip_sync() {
            return Ok(());
        }
    }
    stats::FSYNC.time(|| file.sync_data())
}

/// Makes creations, renames and removals in `dir` durable. A no-op on Windows,
/// where `File::open` cannot open a directory; [`rename`] writes through instead.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }

    sync_dir_handle(&File::open(dir)?, dir)
}

/// [`sync_dir`] on a directory the caller already opened.
pub(crate) fn sync_dir_handle(handle: &File, _dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        record(|| Op::SyncDir {
            dir: trace::resolve(_dir),
        });
        if skip_sync() {
            return Ok(());
        }
    }
    stats::FSYNC.time(|| handle.sync_all())
}

#[cfg(not(windows))]
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Returns only once the move is on disk, as far as the drive honours it.
#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let (old, new) = (wide(from)?, wide(to)?);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: both are NUL-terminated and outlive the call.
    if unsafe { MoveFileExW(old.as_ptr(), new.as_ptr(), flags) } != 0 {
        return Ok(());
    }

    let error = io::Error::last_os_error();

    if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
        // std can still replace a read-only or open target, without write-through.
        return std::fs::rename(from, to);
    }

    Err(error)
}

/// `path` as a NUL-terminated verbatim string, which has no `MAX_PATH` limit.
#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    const SEP: u16 = b'\\' as u16;
    const QUERY: u16 = b'?' as u16;
    const DOT: u16 = b'.' as u16;

    let full: Vec<u16> = std::path::absolute(path)?
        .as_os_str()
        .encode_wide()
        .collect();
    if full.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    let (prefix, skip) = match full.as_slice() {
        [SEP, SEP, QUERY | DOT, SEP, ..] => ("", 0),
        [SEP, SEP, ..] => (r"\\?\UNC\", 2),
        _ => (r"\\?\", 0),
    };
    Ok(prefix
        .encode_utf16()
        .chain(full[skip..].iter().copied())
        .chain([0])
        .collect())
}

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    let resolved = (trace::resolve(from), trace::resolve(to));
    replace(from, to)?;
    #[cfg(test)]
    record(|| Op::Rename {
        from: resolved.0,
        to: resolved.1,
    });
    Ok(())
}

pub(crate) fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::hard_link(from, to)?;
    #[cfg(test)]
    record(|| Op::Link {
        from: trace::resolve(from),
        to: trace::resolve(to),
    });
    Ok(())
}

pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    let resolved = trace::resolve(path);
    std::fs::remove_file(path)?;
    #[cfg(test)]
    record(|| Op::Remove { path: resolved });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_file_replaces_one_that_others_may_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, "stale").unwrap();

        let file = create_private(&path).unwrap();
        write_all(&file, b"new").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn rename_replaces_a_file_at_a_long_path() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a".repeat(150)).join("b".repeat(150));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("from"), dir.join("to"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();

        rename(&from, &to).unwrap();

        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(!from.exists());
    }
}
