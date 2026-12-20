//! Merging a branch back onto its base by document path.

use super::ingest::DocumentChange;
use super::*;
use crate::block::Block;
use crate::storage::Storage;
use crate::storage::catalog::CatalogData;
use rustc_hash::FxHashMap as Map;

/// What a document looks like in one of the three states.
#[derive(Clone, Copy)]
struct View {
    hash: Option<u64>,
    first_page: Option<PageId>,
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

fn views(catalog: &CatalogData) -> Map<PathBuf, View> {
    let hashes: Map<_, _> = catalog.content_hashes.iter().copied().collect();
    catalog
        .entries
        .iter()
        .filter_map(|e| {
            let view = View {
                hash: hashes.get(&e.document_id).copied(),
                first_page: e.first_block_page,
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
            Side::Fork | Side::Head => self.branch.read_blocks(v.first_page, v.blocks)?,
            Side::Base => {
                let mut guard = self.base.storage.lock().unwrap();
                let storage = guard.as_mut().ok_or_else(|| {
                    MqdbError::Storage("the base store has no backing file".into())
                })?;
                storage.read_blocks(v.first_page, v.blocks)?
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
        let mut base = DocumentStore::open(&base_path)?;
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
            .documents
            .iter()
            .filter_map(|d| {
                let view = View {
                    hash: base.content_hashes.get(&d.id).copied(),
                    first_page: d.first_block_page,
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
            m.base.apply_changes(changes)?;
        }
        Ok(report)
    }
}
