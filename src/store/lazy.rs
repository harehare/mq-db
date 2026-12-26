//! On-demand loading of per-document blocks and indexes, bounded by an LRU.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

use rustc_hash::FxHashMap;

use super::*;
use crate::{block::Block, document::Document, indexes::IndexHint};

/// A document's blocks and secondary index, each read on first use: a full scan
/// needs no index, and an index lookup without hits needs no blocks.
#[derive(Default)]
pub(crate) struct LoadedDoc {
    blocks: OnceLock<Vec<Block>>,
    index: OnceLock<DocumentIndex>,
}

struct DocCache {
    capacity: usize,
    tick: u64,
    entries: FxHashMap<DocumentId, (u64, Arc<LoadedDoc>)>,
    /// `tick -> id`, oldest first, so eviction is `O(log n)`.
    by_age: BTreeMap<u64, DocumentId>,
    #[cfg(test)]
    loads: usize,
}

impl DocCache {
    fn get(&mut self, id: DocumentId) -> Option<Arc<LoadedDoc>> {
        self.tick += 1;

        let tick = self.tick;
        let (old, doc) = self.entries.get_mut(&id)?;

        self.by_age.remove(old);
        *old = tick;
        self.by_age.insert(tick, id);

        Some(Arc::clone(doc))
    }

    fn take(&mut self, id: DocumentId) -> Option<Arc<LoadedDoc>> {
        let (tick, doc) = self.entries.remove(&id)?;
        self.by_age.remove(&tick);
        Some(doc)
    }

    fn insert(&mut self, id: DocumentId, doc: Arc<LoadedDoc>) {
        if let Some((old, _)) = self.entries.remove(&id) {
            self.by_age.remove(&old);
        }

        while self.entries.len() >= self.capacity
            && let Some((_, oldest)) = self.by_age.pop_first()
        {
            self.entries.remove(&oldest);
        }

        #[cfg(test)]
        {
            self.loads += 1;
        }

        self.tick += 1;
        self.by_age.insert(self.tick, id);
        self.entries.insert(id, (self.tick, doc));
    }
}

/// Read handle plus cache behind a store opened by
/// [`DocumentStore::open_lazy`].
pub(crate) struct LazySource {
    storage: Mutex<Storage>,
    cache: Mutex<DocCache>,
    /// Persisted index bytes are only trusted for current-format files.
    persisted_index: bool,
}

impl LazySource {
    pub(super) fn new(storage: Storage) -> Self {
        Self {
            persisted_index: storage.file_version().has_current_index(),
            storage: Mutex::new(storage),
            cache: Mutex::new(DocCache {
                capacity: usize::MAX,
                tick: 0,
                entries: FxHashMap::default(),
                by_age: BTreeMap::new(),
                #[cfg(test)]
                loads: 0,
            }),
        }
    }

    fn blocks<'d>(&self, doc: &Document, data: &'d LoadedDoc) -> Result<&'d [Block], MqdbError> {
        if let Some(blocks) = data.blocks.get() {
            return Ok(blocks);
        }

        let blocks = self
            .storage
            .lock()
            .unwrap()
            .read_blocks(doc.blocks_at, doc.block_count)?;
        Ok(data.blocks.get_or_init(|| blocks))
    }

    fn index<'d>(
        &self,
        doc: &Document,
        data: &'d LoadedDoc,
        tokenizer: TokenizerKind,
    ) -> Result<&'d DocumentIndex, MqdbError> {
        if let Some(index) = data.index.get() {
            return Ok(index);
        }

        let index = match doc.index_at.filter(|_| self.persisted_index) {
            Some(page) => {
                let bytes = self.storage.lock().unwrap().read_document_index(page)?;
                DocumentIndex::from_bytes(&bytes)?
            }
            None => DocumentIndex::build(self.blocks(doc, data)?, tokenizer),
        };
        Ok(data.index.get_or_init(|| index))
    }

    /// Moves the document out of the cache, or reads it without caching, so
    /// promotion never holds two copies.
    fn take(
        &self,
        doc: &Document,
        tokenizer: TokenizerKind,
    ) -> Result<(Vec<Block>, DocumentIndex), MqdbError> {
        let data = self.cache.lock().unwrap().take(doc.id).unwrap_or_default();
        self.blocks(doc, &data)?;
        self.index(doc, &data, tokenizer)?;

        let LoadedDoc { blocks, index } =
            Arc::try_unwrap(data).unwrap_or_else(|shared| LoadedDoc {
                blocks: shared.blocks.clone(),
                index: shared.index.clone(),
            });
        Ok((
            blocks.into_inner().expect("blocks were just read"),
            index.into_inner().expect("the index was just read"),
        ))
    }

    /// The document's cache entry, and whether it was already cached.
    fn entry(&self, id: DocumentId) -> (Arc<LoadedDoc>, bool) {
        let mut cache = self.cache.lock().unwrap();

        if let Some(hit) = cache.get(id) {
            return (hit, true);
        }

        let data = Arc::new(LoadedDoc::default());
        cache.insert(id, Arc::clone(&data));
        (data, false)
    }
}

/// A document with its blocks and index, whether resident or loaded on demand.
pub(crate) enum DocView<'a> {
    Resident {
        doc: &'a Document,
        index: &'a DocumentIndex,
    },
    Lazy {
        doc: &'a Document,
        data: Arc<LoadedDoc>,
        source: &'a LazySource,
        tokenizer: TokenizerKind,
    },
}

impl DocView<'_> {
    pub(crate) fn doc(&self) -> &Document {
        match self {
            Self::Resident { doc, .. } | Self::Lazy { doc, .. } => doc,
        }
    }

    pub(crate) fn blocks(&self) -> Result<&[Block], MqdbError> {
        match self {
            Self::Resident { doc, .. } => Ok(&doc.blocks),
            Self::Lazy {
                doc, data, source, ..
            } => source.blocks(doc, data),
        }
    }

    pub(crate) fn index(&self) -> Result<&DocumentIndex, MqdbError> {
        match self {
            Self::Resident { index, .. } => Ok(index),
            Self::Lazy {
                doc,
                data,
                source,
                tokenizer,
            } => source.index(doc, data, *tokenizer),
        }
    }

    /// Positions of the blocks `hint` selects, or `None` for a full scan. Blocks not
    /// yet read are scanned, except for `match()`: reading the index costs more.
    pub(crate) fn candidates(&self, hint: &IndexHint) -> Result<Option<Vec<u32>>, MqdbError> {
        let first_read = matches!(self, Self::Lazy { data, .. } if data.blocks.get().is_none());

        match hint {
            IndexHint::FullScan => Ok(None),
            IndexHint::TermMatch(_) => Ok(hint.resolve(self.index()?)),
            _ if first_read => Ok(None),
            _ => Ok(hint.resolve(self.index()?)),
        }
    }
}

impl DocumentStore {
    /// Opens a file read-only, loading documents on demand into an LRU (see
    /// [`set_doc_cache_capacity`](Self::set_doc_cache_capacity)), so those ruled out
    /// by zone maps are never read.
    ///
    /// [`documents`](Self::documents) have empty `blocks`; read through
    /// [`SqlEngine`](crate::SqlEngine), and call
    /// [`make_resident`](Self::make_resident) before mutating.
    pub fn open_lazy(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        Self::load_catalog_with(path.as_ref(), true)
    }

    /// Whether documents are still loaded on demand.
    pub(crate) fn is_lazy(&self) -> bool {
        self.lazy.is_some()
    }

    /// Whether every document is in memory, as changes need. See
    /// [`make_resident`](Self::make_resident).
    pub fn is_resident(&self) -> bool {
        !self.is_lazy()
    }

    /// Bounds how many lazily loaded documents stay in memory. Ignored by
    /// stores that are not lazy. Defaults to unbounded.
    pub fn set_doc_cache_capacity(&self, capacity: usize) {
        if let Some(lazy) = &self.lazy {
            let mut cache = lazy.cache.lock().unwrap();

            cache.capacity = capacity.max(1);

            while cache.entries.len() > cache.capacity
                && let Some((_, oldest)) = cache.by_age.pop_first()
            {
                cache.entries.remove(&oldest);
            }
        }
    }

    /// Reads every lazily loaded document into memory and ends lazy mode.
    pub fn make_resident(&mut self) -> Result<(), MqdbError> {
        // Keep the source until all loads succeed.
        let Some(lazy) = self.lazy.as_ref() else {
            return Ok(());
        };

        for i in 0..self.documents.len() {
            let doc = &self.documents[i];

            if doc.blocks.is_empty() && doc.block_count > 0 {
                let (blocks, index) = lazy.take(doc, self.tokenizer)?;
                self.doc_indexes[i] = Some(Arc::new(index));
                Arc::make_mut(&mut self.documents[i]).blocks = blocks;
            }
        }

        self.lazy = None;
        Ok(())
    }

    /// Documents currently held by the lazy cache.
    #[cfg(test)]
    pub(crate) fn lazy_loaded_count(&self) -> usize {
        self.lazy
            .as_ref()
            .map_or(0, |l| l.cache.lock().unwrap().entries.len())
    }

    /// Documents read from disk so far.
    #[cfg(test)]
    pub(crate) fn lazy_load_total(&self) -> usize {
        self.lazy
            .as_ref()
            .map_or(0, |l| l.cache.lock().unwrap().loads)
    }

    /// Whether document `i` has no blocks in memory and must be read on demand.
    pub(crate) fn is_lazy_doc(&self, i: usize) -> bool {
        self.lazy.is_some() && {
            let d = &self.documents[i];
            d.blocks.is_empty() && d.block_count > 0
        }
    }

    /// Block count of document `i` without loading it.
    pub(crate) fn doc_block_len(&self, i: usize) -> usize {
        if self.is_lazy_doc(i) {
            self.documents[i].block_count as usize
        } else {
            self.documents[i].blocks.len()
        }
    }

    /// A view of the lazily loaded document `i`, and whether it was already cached.
    pub(crate) fn lazy_doc_view(&self, i: usize) -> Result<(DocView<'_>, bool), MqdbError> {
        let source = self
            .lazy
            .as_ref()
            .ok_or_else(|| MqdbError::Storage("store is not lazy".into()))?;
        let doc = &self.documents[i];
        let (data, cached) = source.entry(doc.id);
        let view = DocView::Lazy {
            doc,
            data,
            source,
            tokenizer: self.tokenizer,
        };

        Ok((view, cached))
    }
}
