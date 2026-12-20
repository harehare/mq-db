//! On-demand loading of per-document blocks and indexes, bounded by an LRU.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

use rustc_hash::FxHashMap;

use super::*;
use crate::{block::Block, document::Document};

/// A document's blocks and secondary index, loaded together.
pub(crate) struct LoadedDoc {
    pub(crate) blocks: Vec<Block>,
    pub(crate) index: DocumentIndex,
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
            persisted_index: storage.file_version().is_current(),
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

    fn read(&self, doc: &Document, tokenizer: TokenizerKind) -> Result<LoadedDoc, MqdbError> {
        let mut storage = self.storage.lock().unwrap();
        let blocks = storage.read_blocks(doc.first_block_page, doc.block_count)?;
        let index = if self.persisted_index
            && let Some(index_start_page) = doc.index_start_page
        {
            DocumentIndex::from_bytes(&storage.read_index_bytes(index_start_page)?)?
        } else {
            DocumentIndex::build(&blocks, tokenizer)
        };

        Ok(LoadedDoc { blocks, index })
    }

    /// Moves the document out of the cache, or reads it without caching, so
    /// promotion never holds two copies.
    fn take(&self, doc: &Document, tokenizer: TokenizerKind) -> Result<LoadedDoc, MqdbError> {
        let hit = self.cache.lock().unwrap().take(doc.id);

        match hit {
            Some(a) => Ok(Arc::try_unwrap(a).unwrap_or_else(|a| LoadedDoc {
                blocks: a.blocks.clone(),
                index: a.index.clone(),
            })),
            None => self.read(doc, tokenizer),
        }
    }

    /// The document, and whether it was already cached.
    fn load(
        &self,
        doc: &Document,
        tokenizer: TokenizerKind,
    ) -> Result<(Arc<LoadedDoc>, bool), MqdbError> {
        if let Some(hit) = self.cache.lock().unwrap().get(doc.id) {
            return Ok((hit, true));
        }

        let loaded = Arc::new(self.read(doc, tokenizer)?);

        self.cache
            .lock()
            .unwrap()
            .insert(doc.id, Arc::clone(&loaded));

        Ok((loaded, false))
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
    },
}

impl DocView<'_> {
    pub(crate) fn doc(&self) -> &Document {
        match self {
            Self::Resident { doc, .. } | Self::Lazy { doc, .. } => doc,
        }
    }

    pub(crate) fn blocks(&self) -> &[Block] {
        match self {
            Self::Resident { doc, .. } => &doc.blocks,
            Self::Lazy { data, .. } => &data.blocks,
        }
    }

    pub(crate) fn index(&self) -> &DocumentIndex {
        match self {
            Self::Resident { index, .. } => index,
            Self::Lazy { data, .. } => &data.index,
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
                let data = lazy.take(doc, self.tokenizer)?;
                self.doc_indexes[i] = Some(data.index);
                self.documents[i].blocks = data.blocks;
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

    /// Blocks and index of a lazily loaded document `i`, and whether they were
    /// already cached.
    pub(crate) fn load_lazy_doc(&self, i: usize) -> Result<(Arc<LoadedDoc>, bool), MqdbError> {
        let lazy = self
            .lazy
            .as_ref()
            .ok_or_else(|| MqdbError::Storage("store is not lazy".into()))?;
        lazy.load(&self.documents[i], self.tokenizer)
    }
}
