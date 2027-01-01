//! The documents of a store as a version, like the [`Catalog`](super::Catalog):
//! whoever holds one keeps reading it while the store moves on.

use super::lazy::{DocView, LazySource};
use super::*;
use crate::indexes::CorpusStats;
use rustc_hash::FxHashSet;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::OnceLock;

/// One version. Cloning is cheap: documents and indexes are shared.
#[derive(Clone, Default)]
pub(crate) struct DocumentVersion {
    pub documents: Vec<Arc<Document>>,
    /// Index cache, parallel to `documents`; `None` = not built yet.
    pub indexes: Vec<Option<Arc<DocumentIndex>>>,
    /// Source content hashes for [`DocumentStore::reindex_paths`]; a missing entry
    /// means "always reindex".
    pub content_hashes: FxHashMap<DocumentId, u64>,
    /// Set by [`DocumentStore::open_lazy`]: documents with no blocks in memory are
    /// read from here on demand.
    pub lazy: Option<Arc<LazySource>>,
    pub derived: Derived,
}

/// What queries work out from a version's documents, each on first use.
#[derive(Clone, Default)]
pub(crate) struct Derived {
    /// For ranking with BM25.
    pub corpus: OnceLock<Arc<CorpusStats>>,
    /// Normalized path to position, for resolving relative links.
    pub link_paths: OnceLock<Arc<FxHashMap<PathBuf, usize>>>,
    positions: OnceLock<Arc<Positions>>,
}

#[derive(Default)]
struct Positions {
    by_id: FxHashMap<DocumentId, BlockSlot>,
    /// In scan order, so sorted by `first_block` too.
    slots: Vec<BlockSlot>,
}

/// Where a document is in its version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockSlot {
    pub position: usize,
    /// The `id` of the document's first block in `blocks`.
    pub first_block: u32,
}

impl DocumentVersion {
    /// `version` to change, copied first if it is shared.
    pub fn edit(version: &mut Arc<Self>) -> &mut Self {
        let version = Arc::make_mut(version);
        version.derived = Derived::default();
        version
    }

    /// Every document's slot, in scan order.
    pub fn slots(&self) -> impl Iterator<Item = BlockSlot> + '_ {
        (0..self.documents.len()).scan(0u32, |next, position| {
            let first_block = *next;
            *next += self.block_len(position) as u32;
            Some(BlockSlot {
                position,
                first_block,
            })
        })
    }

    /// The slots of the documents `ids` names, in scan order.
    pub fn slots_of(&self, ids: &FxHashSet<i64>) -> Vec<BlockSlot> {
        let by_id = &self.positions().by_id;
        let mut slots: Vec<BlockSlot> = ids
            .iter()
            .filter_map(|&id| u32::try_from(id).ok())
            .filter_map(|id| by_id.get(&DocumentId::new(id)).copied())
            .collect();

        slots.sort_unstable_by_key(|s| s.position);
        slots
    }

    /// The slots that can hold a block `ids` names, in scan order.
    pub fn slots_holding(&self, ids: &FxHashSet<i64>) -> Vec<BlockSlot> {
        let all = &self.positions().slots;
        let mut slots: Vec<BlockSlot> = ids
            .iter()
            .filter_map(|&id| u32::try_from(id).ok())
            // The last to start at or before `id`: empty documents share a start.
            .filter_map(|id| all.partition_point(|s| s.first_block <= id).checked_sub(1))
            .map(|i| all[i])
            .collect();

        slots.sort_unstable_by_key(|s| s.position);
        slots.dedup();
        slots
    }

    fn positions(&self) -> &Positions {
        self.derived.positions.get_or_init(|| {
            let slots: Vec<BlockSlot> = self.slots().collect();
            let by_id = slots
                .iter()
                .map(|s| (self.documents[s.position].id, *s))
                .collect();
            Arc::new(Positions { by_id, slots })
        })
    }

    /// Whether document `i` has no blocks in memory and must be read on demand.
    pub fn is_lazy_doc(&self, i: usize) -> bool {
        self.lazy.is_some() && {
            let d = &self.documents[i];
            d.blocks.is_empty() && d.block_count > 0
        }
    }

    /// Whether document `i` has blocks that were never read and cannot be.
    pub fn is_unloaded_doc(&self, i: usize) -> bool {
        let d = &self.documents[i];
        self.lazy.is_none() && d.blocks.is_empty() && d.block_count > 0
    }

    /// Block count of document `i` without loading it.
    pub fn block_len(&self, i: usize) -> usize {
        if self.is_lazy_doc(i) || self.is_unloaded_doc(i) {
            self.documents[i].block_count as usize
        } else {
            self.documents[i].blocks.len()
        }
    }

    /// A view of the lazily loaded document `i`, and whether it was already cached.
    pub fn lazy_view(
        &self,
        i: usize,
        tokenizer: TokenizerKind,
    ) -> Result<(DocView<'_>, bool), MqdbError> {
        let source = self
            .lazy
            .as_ref()
            .ok_or_else(|| MqdbError::Storage("store is not lazy".into()))?;

        Ok(source.view(&self.documents[i], tokenizer))
    }
}

/// The version a store works on. Changing it copies it first if it is shared.
#[derive(Clone, Default)]
pub(crate) struct Documents(Arc<DocumentVersion>);

impl Documents {
    pub fn new(version: DocumentVersion) -> Self {
        Self(Arc::new(version))
    }

    pub fn version(&self) -> Arc<DocumentVersion> {
        Arc::clone(&self.0)
    }
}

impl From<Arc<DocumentVersion>> for Documents {
    fn from(version: Arc<DocumentVersion>) -> Self {
        Self(version)
    }
}

impl Deref for Documents {
    type Target = DocumentVersion;

    fn deref(&self) -> &DocumentVersion {
        &self.0
    }
}

impl DerefMut for Documents {
    fn deref_mut(&mut self) -> &mut DocumentVersion {
        DocumentVersion::edit(&mut self.0)
    }
}

impl DocumentStore {
    /// The last committed documents: those from before the open transaction, if any.
    pub(crate) fn committed_documents(&self) -> Arc<DocumentVersion> {
        match self.transaction.lock().unwrap().as_ref() {
            Some(tx) => Arc::clone(&tx.documents),
            None => self.docs.version(),
        }
    }

    /// The documents `session` sees, as [`catalog_for`](Self::catalog_for) has it for
    /// tables. They stay the same while the store is borrowed, as changing documents
    /// takes the store exclusively.
    pub(crate) fn documents_for(&self, session: u64) -> Arc<DocumentVersion> {
        if self.in_transaction_of(session) {
            return self.docs.version();
        }

        self.read_documents(session)
            .unwrap_or_else(|| self.committed_documents())
    }
}
