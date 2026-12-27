//! Merging a branch back onto its base by document path.

use super::ingest::DocumentChange;
use super::*;
use crate::block::Block;
use crate::storage::Storage;
use crate::storage::catalog::CatalogData;
use crate::storage::record::BlobRef;
use rustc_hash::FxHashMap as Map;

/// What a document looks like in one of the three states.
#[derive(Clone, Copy)]
struct View {
    hash: Option<u64>,
    at: Option<BlobRef>,
    blocks: u32,
}

#[derive(Clone, Copy)]
enum Side {
    Fork,
    Head,
    Base,
}

/// The outcome of [`DocumentStore::merge_branch`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MergeReport {
    /// Paths the branch added that the base now holds.
    pub added: Vec<PathBuf>,
    pub changed: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    /// Paths whose change the base already had.
    pub already_applied: usize,
    /// Paths changed on both sides, in different ways. Nothing was merged
    /// when this is not empty.
    pub conflicts: Vec<(PathBuf, String)>,
}

/// The outcome of [`DocumentStore::revert_branch`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RevertReport {
    /// Paths the merge added that are removed again.
    pub removed: Vec<PathBuf>,
    /// Paths the merge changed that hold their earlier content again.
    pub reverted: Vec<PathBuf>,
    /// Paths the merge deleted that are back.
    pub restored: Vec<PathBuf>,
    /// Paths that already held their earlier content.
    pub already_reverted: usize,
    /// Paths changed since the merge to something else. Nothing was undone
    /// when this is not empty.
    pub conflicts: Vec<(PathBuf, String)>,
}

fn views(catalog: &CatalogData) -> Map<PathBuf, View> {
    let hashes: Map<_, _> = catalog.content_hashes.iter().copied().collect();
    catalog
        .entries
        .iter()
        .filter_map(|e| {
            let view = View {
                hash: hashes.get(&e.document_id).copied(),
                at: e.blocks_at,
                blocks: e.num_blocks,
            };
            Some((PathBuf::from(e.path.as_ref()?), view))
        })
        .collect()
}

struct Merge<'a> {
    branch: Storage,
    base: &'a mut DocumentStore,
}

impl Merge<'_> {
    fn blocks(&mut self, side: Side, v: View) -> Result<Vec<Block>, MqdbError> {
        let mut blocks = match side {
            Side::Fork | Side::Head => self.branch.read_blocks(v.at, v.blocks)?,
            Side::Base => {
                let mut guard = self.base.storage.lock().unwrap();
                let storage = guard.as_mut().ok_or_else(|| {
                    MqdbError::Storage("the base store has no backing file".into())
                })?;
                storage.read_blocks(v.at, v.blocks)?
            }
        };
        for b in &mut blocks {
            b.document_id = DocumentId::new(0);
        }
        Ok(blocks)
    }

    fn same(&mut self, a: (Side, View), b: (Side, View)) -> Result<bool, MqdbError> {
        if let (Some(x), Some(y)) = (a.1.hash, b.1.hash) {
            return Ok(x == y);
        }
        Ok(self.blocks(a.0, a.1)? == self.blocks(b.0, b.1)?)
    }
}

impl DocumentStore {
    /// Merges the commits of the branch at `branch` onto its base, which has
    /// moved on since the fork: documents are compared by path between the
    /// fork point, the branch and the base. A path changed on both sides to
    /// different results is a conflict, and then nothing is applied.
    /// Custom tables, views and vector indexes are not merged.
    pub fn merge_branch(branch: impl AsRef<Path>) -> Result<MergeReport, MqdbError> {
        let branch = branch.as_ref();
        let base_path = Storage::branch_fork_state(branch)?.0;
        // The base first: it stays locked until the result is published.
        let mut base = DocumentStore::open_merge_base(&base_path)?;
        base.merge_from(branch)
    }

    /// [`merge_branch`](Self::merge_branch) onto this store, which must be
    /// the file the branch was cut from. For a store already open, such as
    /// a served one, whose lock the other form could not take.
    pub fn merge_from(&mut self, branch: impl AsRef<Path>) -> Result<MergeReport, MqdbError> {
        let branch = branch.as_ref();
        let base = self;
        let mut storage = Storage::open(branch)?;
        let (recorded_base, root) = storage
            .fork_point()
            .ok_or_else(|| MqdbError::Storage(format!("{} is not a branch", branch.display())))?;
        let is_base = base
            .storage
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.same_backing_file(&recorded_base))
            .transpose()?
            .unwrap_or(false);

        if !is_base {
            return Err(MqdbError::Storage(format!(
                "{} is not a branch of this store",
                branch.display()
            )));
        }

        let fork = views(&storage.catalog_at(root)?);
        let head = views(&storage.load_catalog()?);
        let current: Map<PathBuf, View> = base
            .docs
            .documents
            .iter()
            .filter_map(|d| {
                let view = View {
                    hash: base.docs.content_hashes.get(&d.id).copied(),
                    at: d.blocks_at,
                    blocks: d.block_count,
                };
                Some((d.path.clone()?, view))
            })
            .collect();
        let mut m = Merge {
            branch: storage,
            base,
        };

        let mut paths: Vec<&PathBuf> = fork.keys().chain(head.keys()).collect();

        paths.sort();
        paths.dedup();

        let mut report = MergeReport::default();
        let mut changes = Vec::new();

        for path in paths {
            let (f, h, b) = (fork.get(path), head.get(path), current.get(path));
            let untouched = match (f, h) {
                (None, None) => true,
                (Some(f), Some(h)) => m.same((Side::Fork, *f), (Side::Head, *h))?,
                _ => false,
            };

            if untouched {
                continue;
            }

            let base_is = |m: &mut Merge, s: Side, v: Option<&View>| -> Result<bool, MqdbError> {
                match (b, v) {
                    (None, None) => Ok(true),
                    (Some(b), Some(v)) => m.same((Side::Base, *b), (s, *v)),
                    _ => Ok(false),
                }
            };

            let at_fork = base_is(&mut m, Side::Fork, f)?;
            let at_head = base_is(&mut m, Side::Head, h)?;

            if at_head {
                report.already_applied += 1;
                continue;
            }

            if !at_fork {
                let why = match (f, h, b) {
                    (_, Some(_), None) => "deleted in the base, changed in the branch",
                    (_, None, Some(_)) => "deleted in the branch, changed in the base",
                    (None, Some(_), Some(_)) => "added differently on both sides",
                    _ => "changed differently on both sides",
                };
                report.conflicts.push((path.clone(), why.to_string()));
                continue;
            }

            match h {
                Some(h) => {
                    let blocks = m.blocks(Side::Head, *h)?;
                    changes.push(DocumentChange::Put {
                        path: path.clone(),
                        blocks,
                        hash: h.hash,
                    });
                    match f {
                        None => report.added.push(path.clone()),
                        Some(_) => report.changed.push(path.clone()),
                    }
                }
                None => {
                    changes.push(DocumentChange::Remove { path: path.clone() });
                    report.deleted.push(path.clone());
                }
            }
        }

        if !report.conflicts.is_empty() {
            report.added.clear();
            report.changed.clear();
            report.deleted.clear();
            return Ok(report);
        }

        if !changes.is_empty() {
            let before = m.base.catalog_root()?;
            m.base.apply_changes(changes)?;
            let (base_path, after) = m.base.backing()?;
            Storage::record_merge(&base_path, branch, before, after)?;
        }

        Ok(report)
    }

    /// Undoes the newest recorded merge of the branch at `branch` on its
    /// base, which may have moved on since: each path the merge changed goes
    /// back to its content before it. A path changed since to something
    /// else is a conflict, and then nothing is undone. Only merges by
    /// document path are recorded, so a fast-forward cannot be reverted.
    pub fn revert_branch(branch: impl AsRef<Path>) -> Result<RevertReport, MqdbError> {
        let branch = branch.as_ref();
        let base_path = Storage::branch_fork_state(branch)?.0;
        let mut base = DocumentStore::open_merge_base(&base_path)?;
        base.revert_from(branch)
    }

    /// [`revert_branch`](Self::revert_branch) on this store, which must be the
    /// file the branch was cut from.
    pub fn revert_from(&mut self, branch: impl AsRef<Path>) -> Result<RevertReport, MqdbError> {
        let branch = branch.as_ref();
        let (base_path, _) = self.backing()?;
        let recorded = Storage::branch_base(branch)?
            .ok_or_else(|| MqdbError::Storage(format!("{} is not a branch", branch.display())))?;

        if !self.same_file_as(&recorded)? {
            return Err(MqdbError::Storage(format!(
                "{} is not a branch of this store",
                branch.display()
            )));
        }

        let (before, after) = Storage::last_merge(&base_path, branch)?.ok_or_else(|| {
            MqdbError::Storage(format!(
                "no merge of {} by document path is recorded; a fast-forward cannot be reverted",
                branch.display()
            ))
        })?;
        let (pre, post) = {
            let mut guard = self.storage.lock().unwrap();
            let storage = guard.as_mut().expect("backing() found the storage");
            (
                views(&storage.catalog_at(before)?),
                views(&storage.catalog_at(after)?),
            )
        };
        let current: Map<PathBuf, View> = self
            .docs
            .documents
            .iter()
            .filter_map(|d| {
                let view = View {
                    hash: self.docs.content_hashes.get(&d.id).copied(),
                    at: d.blocks_at,
                    blocks: d.block_count,
                };
                Some((d.path.clone()?, view))
            })
            .collect();

        let mut paths: Vec<&PathBuf> = pre.keys().chain(post.keys()).collect();
        paths.sort();
        paths.dedup();

        let mut report = RevertReport::default();
        let mut changes = Vec::new();

        for path in paths {
            let (p, q, c) = (pre.get(path), post.get(path), current.get(path));

            if self.same_views(p, q)? {
                continue;
            }

            if self.same_views(c, p)? {
                report.already_reverted += 1;
                continue;
            }

            if !self.same_views(c, q)? {
                report
                    .conflicts
                    .push((path.clone(), "changed since the merge".to_string()));
                continue;
            }

            match p {
                Some(p) => {
                    let blocks = self.base_blocks(*p)?;
                    changes.push(DocumentChange::Put {
                        path: path.clone(),
                        blocks,
                        hash: p.hash,
                    });
                    match q {
                        None => report.restored.push(path.clone()),
                        Some(_) => report.reverted.push(path.clone()),
                    }
                }
                None => {
                    changes.push(DocumentChange::Remove { path: path.clone() });
                    report.removed.push(path.clone());
                }
            }
        }

        if !report.conflicts.is_empty() {
            report.restored.clear();
            report.reverted.clear();
            report.removed.clear();
            return Ok(report);
        }

        if !changes.is_empty() {
            self.apply_changes(changes)?;
        }

        Storage::forget_last_merge(&base_path, branch)?;
        Ok(report)
    }

    fn backing(&self) -> Result<(PathBuf, PageId), MqdbError> {
        let guard = self.storage.lock().unwrap();
        let storage = guard
            .as_ref()
            .ok_or_else(|| MqdbError::Storage("the base store has no backing file".into()))?;
        Ok((storage.path().to_path_buf(), storage.catalog_root()))
    }

    fn catalog_root(&self) -> Result<PageId, MqdbError> {
        Ok(self.backing()?.1)
    }

    fn same_file_as(&self, path: &Path) -> Result<bool, MqdbError> {
        let guard = self.storage.lock().unwrap();
        match guard.as_ref() {
            Some(s) => s.same_backing_file(path),
            None => Ok(false),
        }
    }

    fn base_blocks(&self, v: View) -> Result<Vec<Block>, MqdbError> {
        let mut guard = self.storage.lock().unwrap();
        let storage = guard
            .as_mut()
            .ok_or_else(|| MqdbError::Storage("the base store has no backing file".into()))?;
        let mut blocks = storage.read_blocks(v.at, v.blocks)?;

        for b in &mut blocks {
            b.document_id = DocumentId::new(0);
        }
        Ok(blocks)
    }

    fn same_views(&self, a: Option<&View>, b: Option<&View>) -> Result<bool, MqdbError> {
        match (a, b) {
            (None, None) => Ok(true),
            (Some(a), Some(b)) => match (a.hash, b.hash) {
                (Some(x), Some(y)) => Ok(x == y),
                _ => Ok(self.base_blocks(*a)? == self.base_blocks(*b)?),
            },
            _ => Ok(false),
        }
    }
}
