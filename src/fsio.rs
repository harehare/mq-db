//! All file mutations go through here so crash tests can record and replay them.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use crate::stats;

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
/// where `File::open` cannot open a directory.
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

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    let resolved = (trace::resolve(from), trace::resolve(to));
    std::fs::rename(from, to)?;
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
