//! What a directory can hold after a crash.
//!
//! A process crash keeps every completed operation. A power loss keeps what
//! was synced (file data by `fsync` of the file; creations, renames and
//! removals by `fsync` of the directory) and any subset of the rest. The
//! subsets tried are: all or none of the unsynced data, crossed with all or
//! none of the unsynced names; each unsynced data operation lost or surviving
//! alone; and the interrupted write cut short.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::fsio::trace::Op;

/// Files of a directory tree by relative path. Lock files are left out.
#[derive(Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct Image(BTreeMap<PathBuf, Vec<u8>>);

fn files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
        let path = entry.path();

        if path.is_dir() {
            files(root, &path, out);
        } else if path.extension().is_none_or(|e| e != "lock") {
            out.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

impl Image {
    pub(super) fn read(root: &Path) -> Self {
        let mut names = Vec::new();
        files(root, root, &mut names);
        Self(
            names
                .into_iter()
                .map(|n| {
                    let data = std::fs::read(root.join(&n)).unwrap();
                    (n, data)
                })
                .collect(),
        )
    }

    /// Makes `root` hold exactly these files. The store is rewritten in place
    /// so it keeps one inode, and so one lock file, across crash images; other
    /// files are recreated because recovery may have hard-linked them.
    pub(super) fn write(&self, root: &Path) {
        let mut old = Vec::new();
        files(root, root, &mut old);

        for name in old {
            if !self.0.contains_key(&name) || name != Path::new(super::DB) {
                std::fs::remove_file(root.join(name)).unwrap();
            }
        }

        for (name, data) in &self.0 {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
    }
}

pub(super) struct Point {
    /// Operations before this one completed.
    pub(super) at: usize,
    keep_data: bool,
    keep_names: bool,
    /// An unsynced operation treated the opposite way from the rest.
    flip: Option<usize>,
    /// Bytes of operation `at`, a write, that landed.
    torn: Option<usize>,
}

/// A directory before the first recorded operation.
pub(super) struct Initial {
    image: Image,
    inodes: HashMap<u64, PathBuf>,
}

impl Initial {
    pub(super) fn read(root: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        let image = Image::read(root);
        let inodes = image
            .0
            .keys()
            .map(|n| {
                let ino = std::fs::metadata(root.join(n)).unwrap().ino();
                (ino, n.clone())
            })
            .collect();
        Self { image, inodes }
    }
}

pub(super) struct Recording {
    root: PathBuf,
    initial: Initial,
    ops: Vec<Op>,
}

#[derive(Default)]
struct Disk {
    names: BTreeMap<PathBuf, usize>,
    files: Vec<Vec<u8>>,
    /// Inode to file; a new creation may reuse an inode.
    inodes: HashMap<u64, usize>,
}

impl Disk {
    fn file(&mut self, ino: u64) -> &mut Vec<u8> {
        let id = *self.inodes.entry(ino).or_insert_with(|| {
            self.files.push(Vec::new());
            self.files.len() - 1
        });
        &mut self.files[id]
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) {
        let file = self.file(ino);
        let (start, end) = (offset as usize, offset as usize + data.len());

        if file.len() < end {
            file.resize(end, 0);
        }

        file[start..end].copy_from_slice(data);
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap()
}

impl Recording {
    pub(super) fn new(root: &Path, initial: Initial, ops: Vec<Op>) -> Self {
        Self {
            root: root.to_path_buf(),
            initial,
            ops,
        }
    }

    fn synced(&self, j: usize, at: usize) -> bool {
        let later = &self.ops[j + 1..at];

        match &self.ops[j] {
            Op::Write { ino, .. } | Op::SetLen { ino, .. } => later
                .iter()
                .any(|o| matches!(o, Op::Sync { ino: s } if s == ino)),
            Op::Create { path, .. }
            | Op::Remove { path }
            | Op::Rename { to: path, .. }
            | Op::Link { to: path, .. } => later
                .iter()
                .any(|o| matches!(o, Op::SyncDir { dir } if dir == parent(path))),
            Op::Sync { .. } | Op::SyncDir { .. } => true,
        }
    }

    pub(super) fn crash_points(&self) -> Vec<Point> {
        let mut points = Vec::new();

        for at in 0..=self.ops.len() {
            let point = |keep_data, keep_names, flip, torn| Point {
                at,
                keep_data,
                keep_names,
                flip,
                torn,
            };
            for data in [true, false] {
                for names in [true, false] {
                    points.push(point(data, names, None, None));
                }
            }

            for j in 0..at {
                if matches!(self.ops[j], Op::Write { .. } | Op::SetLen { .. })
                    && !self.synced(j, at)
                {
                    points.push(point(true, true, Some(j), None));
                    points.push(point(false, true, Some(j), None));
                }
            }

            if let Some(Op::Write { data, .. }) = self.ops.get(at) {
                let n = data.len();

                for len in [1, (n / 2).next_multiple_of(512), n.saturating_sub(1)] {
                    if len > 0 && len < n {
                        points.push(point(true, true, None, Some(len)));
                        points.push(point(false, false, None, Some(len)));
                    }
                }
            }
        }

        points
    }

    pub(super) fn image(&self, p: &Point) -> Image {
        let mut disk = Disk::default();

        for (ino, name) in &self.initial.inodes {
            disk.files.push(self.initial.image.0[name].clone());
            disk.inodes.insert(*ino, disk.files.len() - 1);
            disk.names
                .insert(self.root.join(name), disk.files.len() - 1);
        }

        for (j, op) in self.ops[..p.at].iter().enumerate() {
            let is_data = matches!(op, Op::Write { .. } | Op::SetLen { .. });
            let unsynced = if is_data { p.keep_data } else { p.keep_names };
            let keep = self.synced(j, p.at) || (unsynced != (p.flip == Some(j)));

            match op {
                // The inode exists either way; only its name can be lost.
                Op::Create { path, ino } => {
                    disk.files.push(Vec::new());
                    disk.inodes.insert(*ino, disk.files.len() - 1);

                    if keep {
                        disk.names.insert(path.clone(), disk.files.len() - 1);
                    }
                }
                Op::Write { ino, offset, data } if keep => disk.write(*ino, *offset, data),
                Op::SetLen { ino, len } if keep => disk.file(*ino).resize(*len as usize, 0),
                Op::Rename { from, to } if keep => {
                    if let Some(id) = disk.names.remove(from) {
                        disk.names.insert(to.clone(), id);
                    }
                }
                Op::Link { from, to } if keep => {
                    if let Some(id) = disk.names.get(from).copied() {
                        disk.names.insert(to.clone(), id);
                    }
                }
                Op::Remove { path } if keep => {
                    disk.names.remove(path);
                }
                _ => {}
            }
        }

        if let (Some(len), Some(Op::Write { ino, offset, data })) = (p.torn, self.ops.get(p.at)) {
            disk.write(*ino, *offset, &data[..len]);
        }

        Image(
            disk.names
                .iter()
                .map(|(path, id)| {
                    (
                        path.strip_prefix(&self.root).unwrap().to_path_buf(),
                        disk.files[*id].clone(),
                    )
                })
                .collect(),
        )
    }

    /// The directory with every operation applied.
    pub(super) fn everything(&self) -> Image {
        self.image(&Point {
            at: self.ops.len(),
            keep_data: true,
            keep_names: true,
            flip: None,
            torn: None,
        })
    }

    pub(super) fn name(&self, p: &Point) -> String {
        let op = |j: usize| match self.ops.get(j) {
            None => "the end".to_string(),
            Some(Op::Write { offset, data, .. }) => {
                format!("write of {} bytes at {offset}", data.len())
            }
            Some(op) => format!("{op:?}").replace(&format!("{}/", self.root.display()), ""),
        };
        let mut s = format!(
            "crash before op {}/{} ({}), unsynced data {}, names {}",
            p.at,
            self.ops.len(),
            op(p.at),
            if p.keep_data { "kept" } else { "lost" },
            if p.keep_names { "kept" } else { "lost" },
        );
        if let Some(j) = p.flip {
            s += &format!(", except op {j} ({})", op(j));
        }

        if let Some(len) = p.torn {
            s += &format!(", torn at {len}");
        }

        s
    }
}
