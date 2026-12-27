use super::*;
use crate::block::Block;
use crate::source_changes::SourceChanges;

pub(super) fn check_document_encodable(doc: &Document) -> Result<(), MqdbError> {
    use crate::storage::codec::{check_block_encodable, check_zone_map_encodable};
    doc.blocks.iter().try_for_each(check_block_encodable)?;
    check_zone_map_encodable(&doc.zone_maps)
}

/// One applied step of `reindex_changed`, kept to roll the batch back.
enum Undo {
    Replaced(
        DocumentId,
        Arc<Document>,
        Option<Arc<DocumentIndex>>,
        Option<u64>,
    ),
    Added(DocumentId),
    Removed(
        usize,
        Arc<Document>,
        Option<Arc<DocumentIndex>>,
        Option<u64>,
    ),
}

impl DocumentStore {
    /// Parses and adds a Markdown file, in memory only like
    /// [`add_str`](Self::add_str).
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<DocumentId, MqdbError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;

        self.add_str_with_path(&content, Some(path.to_path_buf()))
    }

    /// Parses and adds a Markdown string, in memory only: of a store opened from a
    /// file, just `save` and `vacuum` write it. See [`append_str`](Self::append_str).
    pub fn add_str(&mut self, content: &str) -> Result<DocumentId, MqdbError> {
        self.add_str_with_path(content, None)
    }

    /// Adds already-read content attributed to `path`, in memory only like
    /// [`add_str`](Self::add_str).
    pub fn add_str_with_path(
        &mut self,
        content: &str,
        path: Option<std::path::PathBuf>,
    ) -> Result<DocumentId, MqdbError> {
        self.check_not_busy(self.write_session)?;
        let doc = self.parse_document(content, path)?;
        Ok(self.push_in_memory(doc))
    }

    /// Takes the next document id for `content`; nothing is added yet.
    fn parse_document(
        &mut self,
        content: &str,
        path: Option<std::path::PathBuf>,
    ) -> Result<Document, MqdbError> {
        let md =
            Markdown::from_markdown_str(content).map_err(|e| MqdbError::Parse(e.to_string()))?;
        let doc_id = self.next_doc_id;

        self.next_doc_id = doc_id.next();

        let mut blocks = index::build_blocks(doc_id, &md.nodes);

        if !self.store_spans {
            for block in &mut blocks {
                block.span = None;
            }
        }

        Ok(Document::new(doc_id, path, blocks))
    }

    fn push_in_memory(&mut self, doc: Document) -> DocumentId {
        let doc_id = doc.id;
        self.docs.documents.push(Arc::new(doc));
        self.docs.indexes.push(None);
        doc_id
    }

    /// [`add_str_with_path`](Self::add_str_with_path), refusing a document that
    /// could not be saved.
    pub(super) fn add_storable(
        &mut self,
        content: &str,
        path: PathBuf,
    ) -> Result<DocumentId, MqdbError> {
        let doc = self.parse_document(content, Some(path))?;

        if let Err(e) = check_document_encodable(&doc) {
            self.next_doc_id = doc.id;
            return Err(e);
        }

        Ok(self.push_in_memory(doc))
    }

    /// Appends Markdown to the open `.mq-db` file; same as
    /// [`add_str`](DocumentStore::add_str) without a backing file.
    pub fn append_str(&mut self, content: &str) -> Result<DocumentId, MqdbError> {
        self.do_append(content, None, true)
    }

    /// File version of [`append_str`](DocumentStore::append_str).
    pub fn append_file(&mut self, path: impl AsRef<Path>) -> Result<DocumentId, MqdbError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;

        self.do_append(&content, Some(path.to_path_buf()), true)
    }

    /// Core of the appends. Bulk callers pass `flush = false` and flush once.
    fn do_append(
        &mut self,
        content: &str,
        md_path: Option<PathBuf>,
        flush: bool,
    ) -> Result<DocumentId, MqdbError> {
        self.check_not_busy(self.write_session)?;
        let md =
            Markdown::from_markdown_str(content).map_err(|e| MqdbError::Parse(e.to_string()))?;
        let doc_id = self.next_doc_id;

        self.next_doc_id = doc_id.next();

        let mut blocks = index::build_blocks(doc_id, &md.nodes);

        if !self.store_spans {
            for block in &mut blocks {
                block.span = None;
            }
        }
        self.append_blocks(doc_id, blocks, md_path, flush)
    }

    /// Stores `blocks` as the new document `doc_id`, which the caller took
    /// from `next_doc_id`; a failure hands the id back.
    fn append_blocks(
        &mut self,
        doc_id: DocumentId,
        blocks: Vec<Block>,
        md_path: Option<PathBuf>,
        flush: bool,
    ) -> Result<DocumentId, MqdbError> {
        let mut doc = Document::new(doc_id, md_path, blocks);

        if let Err(e) = check_document_encodable(&doc) {
            self.next_doc_id = doc_id;
            return Err(e);
        }

        let idx_opt = {
            let mut storage_guard = self.storage.lock().unwrap();

            if let Some(storage) = storage_guard.as_mut() {
                let blocks_at = storage.write_document(&doc)?;

                doc.blocks_at = Some(blocks_at);

                let idx = DocumentIndex::build(&doc.blocks, self.tokenizer);
                let index_at = storage.write_document_index(&idx.to_bytes())?;

                doc.index_at = Some(index_at);
                Some(Arc::new(idx))
            } else {
                None
            }
        };
        self.docs.indexes.push(idx_opt);
        self.docs.documents.push(Arc::new(doc));

        if flush && let Err(err) = self.flush_catalog_to_storage() {
            self.docs.documents.pop();
            self.docs.indexes.pop();
            self.next_doc_id = doc_id;
            return Err(err);
        }

        Ok(doc_id)
    }

    /// Replaces a document's content, keeping its `DocumentId`. Old pages become
    /// dead space until [`vacuum`](DocumentStore::vacuum). Without a backing file,
    /// only memory changes. Errors if `doc_id` is unknown.
    pub fn replace_document(
        &mut self,
        doc_id: DocumentId,
        content: &str,
        path: Option<PathBuf>,
    ) -> Result<(), MqdbError> {
        self.do_replace(doc_id, content, path, true)
    }

    /// Replaces several documents with one catalog flush, all or nothing.
    #[cfg(test)]
    pub(crate) fn replace_documents(
        &mut self,
        items: &[(DocumentId, String, Option<PathBuf>)],
    ) -> Result<(), MqdbError> {
        self.replace_documents_and_files(items, SourceChanges::default())
    }

    /// [`replace_documents`](Self::replace_documents) together with Markdown files,
    /// which wait for `COMMIT` in a transaction.
    pub(crate) fn replace_documents_and_files(
        &mut self,
        items: &[(DocumentId, String, Option<PathBuf>)],
        sources: SourceChanges,
    ) -> Result<(), MqdbError> {
        self.check_not_busy(self.write_session)?;
        let mut saved = Vec::with_capacity(items.len());

        for (id, _, _) in items {
            let pos = self
                .docs
                .documents
                .iter()
                .position(|d| d.id == *id)
                .ok_or_else(|| MqdbError::Storage(format!("no such document: {id}")))?;
            saved.push((
                pos,
                self.docs.documents[pos].clone(),
                self.docs.indexes[pos].clone(),
            ));
        }

        let saved_hashes: Vec<_> = items
            .iter()
            .map(|(id, _, _)| (*id, self.docs.content_hashes.get(id).copied()))
            .collect();
        let result = items
            .iter()
            .zip(&saved)
            .try_for_each(|((id, content, path), (pos, _, _))| {
                self.do_replace_at(*pos, *id, content, path.clone(), false)?;
                // Keep the hash in step so the file stays verified.
                if path.is_some() {
                    self.docs
                        .content_hashes
                        .insert(*id, super::hash_bytes(content.as_bytes()));
                }

                Ok(())
            })
            .and_then(|()| {
                let next = Catalog::clone(&self.catalog_for(self.write_session));
                self.store_catalog_and_files(self.write_session, next, sources)
            });

        if result.is_err() {
            for (id, hash) in saved_hashes {
                match hash {
                    Some(h) => self.docs.content_hashes.insert(id, h),
                    None => self.docs.content_hashes.remove(&id),
                };
            }

            for (pos, doc, idx) in saved {
                self.docs.documents[pos] = doc;
                self.docs.indexes[pos] = idx;
            }
        }

        result
    }

    /// Core of [`replace_document`](Self::replace_document). See
    /// [`do_append`](Self::do_append) for what `flush` controls and why.
    fn do_replace(
        &mut self,
        doc_id: DocumentId,
        content: &str,
        path: Option<PathBuf>,
        flush: bool,
    ) -> Result<(), MqdbError> {
        self.check_not_busy(self.write_session)?;
        let pos = self
            .docs
            .documents
            .iter()
            .position(|d| d.id == doc_id)
            .ok_or_else(|| MqdbError::Storage(format!("no such document: {doc_id}")))?;
        self.do_replace_at(pos, doc_id, content, path, flush)
    }

    /// [`do_replace`](Self::do_replace) by position in `documents`.
    fn do_replace_at(
        &mut self,
        pos: usize,
        doc_id: DocumentId,
        content: &str,
        path: Option<PathBuf>,
        flush: bool,
    ) -> Result<(), MqdbError> {
        let md =
            Markdown::from_markdown_str(content).map_err(|e| MqdbError::Parse(e.to_string()))?;
        let mut blocks = index::build_blocks(doc_id, &md.nodes);

        if !self.store_spans {
            for block in &mut blocks {
                block.span = None;
            }
        }
        self.replace_blocks_at(pos, doc_id, blocks, path, flush)
    }

    /// [`do_replace_at`](Self::do_replace_at) for blocks already built.
    fn replace_blocks_at(
        &mut self,
        pos: usize,
        doc_id: DocumentId,
        blocks: Vec<Block>,
        path: Option<PathBuf>,
        flush: bool,
    ) -> Result<(), MqdbError> {
        let mut doc = Document::new(doc_id, path, blocks);
        check_document_encodable(&doc)?;

        let idx_opt = {
            let mut storage_guard = self.storage.lock().unwrap();

            if let Some(storage) = storage_guard.as_mut() {
                let blocks_at = storage.write_document(&doc)?;
                doc.blocks_at = Some(blocks_at);

                let idx = DocumentIndex::build(&doc.blocks, self.tokenizer);
                let index_at = storage.write_document_index(&idx.to_bytes())?;

                doc.index_at = Some(index_at);
                Some(Arc::new(idx))
            } else {
                None
            }
        };

        let previous_doc = std::mem::replace(&mut self.docs.documents[pos], Arc::new(doc));
        let previous_idx = std::mem::replace(&mut self.docs.indexes[pos], idx_opt);

        if flush && let Err(err) = self.flush_catalog_to_storage() {
            self.docs.documents[pos] = previous_doc;
            self.docs.indexes[pos] = previous_idx;
            return Err(err);
        }

        Ok(())
    }

    /// Adds or replaces the document at the logical `path` and flushes. Returns the
    /// id and whether it is new. Never touches the file system.
    pub fn upsert_document(
        &mut self,
        path: &Path,
        content: &str,
    ) -> Result<(DocumentId, bool), MqdbError> {
        self.check_not_busy(self.write_session)?;
        let hash = hash_bytes(content.as_bytes());
        let existing = self
            .docs
            .documents
            .iter()
            .find(|d| d.path.as_deref() == Some(path))
            .map(|d| d.id);

        // The flush publishes the hash, so set it first.
        match existing {
            Some(id) => {
                let previous = self.docs.content_hashes.insert(id, hash);

                if let Err(e) = self.do_replace(id, content, Some(path.to_path_buf()), true) {
                    match previous {
                        Some(h) => self.docs.content_hashes.insert(id, h),
                        None => self.docs.content_hashes.remove(&id),
                    };
                    return Err(e);
                }

                Ok((id, false))
            }
            None => {
                let id = self.next_doc_id;

                self.docs.content_hashes.insert(id, hash);

                let added = if self.storage.lock().unwrap().is_some() {
                    self.do_append(content, Some(path.to_path_buf()), true)
                } else {
                    self.add_str_with_path(content, Some(path.to_path_buf()))
                };

                match added {
                    Ok(got) => {
                        debug_assert_eq!(got, id);
                        Ok((id, true))
                    }
                    Err(e) => {
                        self.docs.content_hashes.remove(&id);
                        Err(e)
                    }
                }
            }
        }
    }

    /// Applies `changes` with one catalog flush, all or nothing. A put of a
    /// path the store holds replaces that document; otherwise it adds one.
    /// Blocks are renumbered to the document they land in.
    pub fn apply_changes(&mut self, changes: Vec<DocumentChange>) -> Result<(), MqdbError> {
        self.check_not_busy(self.write_session)?;
        let saved = (
            self.docs.documents.clone(),
            self.docs.indexes.clone(),
            self.docs.content_hashes.clone(),
            self.next_doc_id,
        );
        let result = changes
            .into_iter()
            .try_for_each(|change| self.apply_change(change))
            .and_then(|()| self.flush_catalog_to_storage());
        if result.is_err() {
            (
                self.docs.documents,
                self.docs.indexes,
                self.docs.content_hashes,
                self.next_doc_id,
            ) = saved;
        }
        result
    }

    fn apply_change(&mut self, change: DocumentChange) -> Result<(), MqdbError> {
        let position = |s: &Self, path: &Path| {
            s.docs
                .documents
                .iter()
                .position(|d| d.path.as_deref() == Some(path))
        };
        match change {
            DocumentChange::Remove { path } => {
                if let Some(pos) = position(self, &path) {
                    let doc = self.docs.documents.remove(pos);
                    self.docs.indexes.remove(pos);
                    self.docs.content_hashes.remove(&doc.id);
                }
                Ok(())
            }
            DocumentChange::Put {
                path,
                mut blocks,
                hash,
            } => {
                let id = match position(self, &path) {
                    Some(pos) => self.docs.documents[pos].id,
                    None => self.next_doc_id,
                };
                for block in &mut blocks {
                    block.document_id = id;
                }
                match position(self, &path) {
                    Some(pos) => self.replace_blocks_at(pos, id, blocks, Some(path), false)?,
                    None => {
                        self.next_doc_id = id.next();
                        self.append_blocks(id, blocks, Some(path), false)?;
                    }
                }
                match hash {
                    Some(h) => self.docs.content_hashes.insert(id, h),
                    None => self.docs.content_hashes.remove(&id),
                };
                Ok(())
            }
        }
    }

    /// The id of the document at `path` and the hash of its Markdown, which is
    /// `None` for one added without recording it.
    pub fn find_document(&self, path: &Path) -> Option<(DocumentId, Option<u64>)> {
        let doc = self
            .docs
            .documents
            .iter()
            .find(|d| d.path.as_deref() == Some(path))?;

        Some((doc.id, self.docs.content_hashes.get(&doc.id).copied()))
    }

    /// Removes the document at `path` and flushes; `false` if absent. A failed
    /// flush leaves the store unchanged.
    pub fn remove_document(&mut self, path: &Path) -> Result<bool, MqdbError> {
        self.check_not_busy(self.write_session)?;
        let Some(pos) = self
            .docs
            .documents
            .iter()
            .position(|d| d.path.as_deref() == Some(path))
        else {
            return Ok(false);
        };

        let doc = self.docs.documents.remove(pos);
        let idx = self.docs.indexes.remove(pos);
        let hash = self.docs.content_hashes.remove(&doc.id);

        if let Err(err) = self.flush_catalog_to_storage() {
            if let Some(h) = hash {
                self.docs.content_hashes.insert(doc.id, h);
            }

            self.docs.documents.insert(pos, doc);
            self.docs.indexes.insert(pos, idx);
            return Err(err);
        }

        Ok(true)
    }

    /// Brings just `paths` up to date with the file system: a path that no longer
    /// exists is removed, an unchanged one (by content hash) is skipped, a changed
    /// one replaced in place and a new one added. Other documents are not read.
    /// One flush covers the batch; if it fails the store is as it was. Paths are
    /// matched against stored document paths as given.
    pub fn reindex_changed(&mut self, paths: &[PathBuf]) -> Result<ReindexReport, MqdbError> {
        self.check_not_busy(self.write_session)?;
        self.check_sources_written()?;
        let mut report = ReindexReport::default();
        let mut seen = HashSet::with_capacity(paths.len());
        let paths: Vec<&PathBuf> = paths.iter().filter(|p| seen.insert(*p)).collect();
        // Each read stays paired with its path: files may appear or vanish
        // while the batch is processed.
        let was_present: Vec<bool> = paths.iter().map(|p| !is_missing(p)).collect();
        let to_read: Vec<PathBuf> = paths
            .iter()
            .zip(&was_present)
            .filter(|(_, present)| **present)
            .map(|(p, _)| (*p).clone())
            .collect();
        let mut results = read_files_parallel(&to_read).into_iter();
        let reads: Vec<Option<Result<String, MqdbError>>> = was_present
            .iter()
            .map(|present| if *present { results.next() } else { None })
            .collect();
        let mut undo: Vec<Undo> = Vec::new();

        for (path, read) in paths.into_iter().zip(reads) {
            let position = self
                .docs
                .documents
                .iter()
                .position(|d| d.path.as_deref() == Some(path.as_path()));
            // `None`: the file is gone.
            let read = match read {
                Some(Err(MqdbError::Io(e)))
                    if e.kind() == std::io::ErrorKind::NotFound && is_missing(path) =>
                {
                    None
                }
                // Dangling symlink: the entry remains, so keep the document.
                Some(Err(MqdbError::Io(e))) if e.kind() == std::io::ErrorKind::NotFound => {
                    if position.is_some() {
                        report.unchanged += 1;
                    }

                    continue;
                }
                Some(r) => Some(r),
                None if is_missing(path) => None,
                None => Some(std::fs::read_to_string(path).map_err(MqdbError::from)),
            };
            let Some(content) = read else {
                if let Some(pos) = position {
                    let doc = self.docs.documents.remove(pos);
                    let idx = self.docs.indexes.remove(pos);
                    let hash = self.docs.content_hashes.remove(&doc.id);
                    report.removed.push(path.clone());
                    undo.push(Undo::Removed(pos, doc, idx, hash));
                }

                continue;
            };
            let result = (|| -> Result<(), MqdbError> {
                let content = content?;
                let hash = hash_bytes(content.as_bytes());

                match position {
                    Some(pos)
                        if self.docs.content_hashes.get(&self.docs.documents[pos].id)
                            == Some(&hash) =>
                    {
                        report.unchanged += 1;
                    }
                    Some(pos) => {
                        let id = self.docs.documents[pos].id;
                        let old_doc = self.docs.documents[pos].clone();
                        let old_idx = self.docs.indexes[pos].clone();
                        let old_hash = self.docs.content_hashes.get(&id).copied();
                        self.do_replace_at(pos, id, &content, Some(path.clone()), false)?;
                        self.docs.content_hashes.insert(id, hash);
                        undo.push(Undo::Replaced(id, old_doc, old_idx, old_hash));
                        report.updated.push(path.clone());
                    }
                    None => {
                        let id = if self.storage.lock().unwrap().is_some() {
                            self.do_append(&content, Some(path.clone()), false)?
                        } else {
                            self.add_storable(&content, path.clone())?
                        };
                        self.docs.content_hashes.insert(id, hash);
                        undo.push(Undo::Added(id));
                        report.added.push(path.clone());
                    }
                }

                Ok(())
            })();
            if let Err(e) = result {
                report.failed.push((path.clone(), e.to_string()));
            }
        }

        if undo.is_empty() {
            return Ok(report);
        }

        if let Err(err) = self.flush_catalog_to_storage() {
            for step in undo.into_iter().rev() {
                match step {
                    Undo::Replaced(id, doc, idx, hash) => {
                        if let Some(pos) = self.docs.documents.iter().position(|d| d.id == id) {
                            self.docs.documents[pos] = doc;
                            self.docs.indexes[pos] = idx;
                        }

                        restore_hash(&mut self.docs.content_hashes, id, hash);
                    }
                    Undo::Added(id) => {
                        if let Some(pos) = self.docs.documents.iter().position(|d| d.id == id) {
                            self.docs.documents.remove(pos);
                            self.docs.indexes.remove(pos);
                        }

                        self.docs.content_hashes.remove(&id);
                    }
                    Undo::Removed(pos, doc, idx, hash) => {
                        restore_hash(&mut self.docs.content_hashes, doc.id, hash);
                        self.docs.documents.insert(pos, doc);
                        self.docs.indexes.insert(pos, idx);
                    }
                }
            }

            return Err(err);
        }

        Ok(report)
    }

    /// Indexes `files`: unchanged ones (by content hash) are skipped, changed ones
    /// replaced in place, new ones added. With `prune`, documents whose path is not
    /// in `files` are dropped; pathless documents are untouched.
    pub fn reindex_paths(
        &mut self,
        files: &[PathBuf],
        prune: bool,
    ) -> Result<ReindexReport, MqdbError> {
        self.check_not_busy(self.write_session)?;
        self.check_sources_written()?;
        let mut report = ReindexReport::default();
        let mut seen: HashSet<PathBuf> = HashSet::with_capacity(files.len());
        let contents = read_files_parallel(files);
        let documents_snapshot = self.docs.documents.clone();
        let content_hashes_snapshot = self.docs.content_hashes.clone();

        // Avoids an O(N) scan per file.
        let mut by_path: FxHashMap<PathBuf, (DocumentId, usize)> = self
            .docs
            .documents
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.path.clone().map(|p| (p, (d.id, i))))
            .collect();

        for (path, content) in files.iter().zip(contents) {
            seen.insert(path.clone());
            let result = (|| -> Result<(), MqdbError> {
                let content = content?;
                let hash = hash_bytes(content.as_bytes());

                let existing = by_path.get(path).copied();

                match existing {
                    Some((doc_id, _)) if self.docs.content_hashes.get(&doc_id) == Some(&hash) => {
                        report.unchanged += 1;
                    }
                    Some((doc_id, pos)) => {
                        self.do_replace_at(pos, doc_id, &content, Some(path.clone()), false)?;
                        self.docs.content_hashes.insert(doc_id, hash);
                        report.updated.push(path.clone());
                    }
                    None => {
                        let doc_id = if self.storage.lock().unwrap().is_some() {
                            self.do_append(&content, Some(path.clone()), false)?
                        } else {
                            self.add_storable(&content, path.clone())?
                        };
                        self.docs.content_hashes.insert(doc_id, hash);
                        by_path.insert(path.clone(), (doc_id, self.docs.documents.len() - 1));
                        report.added.push(path.clone());
                    }
                }

                Ok(())
            })();

            if let Err(e) = result {
                report.failed.push((path.clone(), e.to_string()));
            }
        }

        if prune {
            let to_remove: Vec<(usize, DocumentId)> = self
                .docs
                .documents
                .iter()
                .enumerate()
                .filter(|(_, d)| d.path.as_ref().is_some_and(|p| !seen.contains(p)))
                .map(|(i, d)| (i, d.id))
                .collect();
            // Remove back-to-front so earlier indices stay valid.
            for (i, doc_id) in to_remove.into_iter().rev() {
                let removed_doc = self.docs.documents.remove(i);
                self.docs.indexes.remove(i);
                self.docs.content_hashes.remove(&doc_id);

                if let Some(p) = removed_doc.path.clone() {
                    report.removed.push(p);
                }
            }
        }

        if let Err(err) = self.flush_catalog_to_storage() {
            self.docs.documents = documents_snapshot;
            self.docs.indexes = vec![None; self.docs.documents.len()];
            self.docs.content_hashes = content_hashes_snapshot;
            return Err(err);
        }

        Ok(report)
    }
}

fn is_missing(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn restore_hash(hashes: &mut FxHashMap<DocumentId, u64>, id: DocumentId, hash: Option<u64>) {
    match hash {
        Some(h) => hashes.insert(id, h),
        None => hashes.remove(&id),
    };
}

#[cfg(test)]
mod replace_documents_tests {
    use crate::DocumentStore;

    #[test]
    fn a_failing_batch_leaves_every_document_as_it_was() {
        let mut store = DocumentStore::new();
        store.add_str("# One\n").unwrap();
        store.add_str("# Two\n").unwrap();
        let before: Vec<_> = store.documents().to_vec();
        let items = vec![
            (
                crate::block::DocumentId::new(0),
                "# Changed\n".to_string(),
                None,
            ),
            (
                crate::block::DocumentId::new(99),
                "# Missing\n".to_string(),
                None,
            ),
        ];
        assert!(store.replace_documents(&items).is_err());
        assert_eq!(store.documents(), &before[..]);
    }

    #[test]
    fn a_batch_replaces_all_documents() {
        let mut store = DocumentStore::new();
        store.add_str("# One\n").unwrap();
        store.add_str("# Two\n").unwrap();
        let items = vec![
            (crate::block::DocumentId::new(0), "# A\n".to_string(), None),
            (crate::block::DocumentId::new(1), "# B\n".to_string(), None),
        ];
        store.replace_documents(&items).unwrap();
        assert_ne!(store.documents()[0].blocks, store.documents()[1].blocks);
    }
}

#[cfg(test)]
mod upsert_tests {
    use crate::DocumentStore;
    use std::path::Path;

    fn paths(store: &DocumentStore) -> Vec<String> {
        store
            .documents()
            .iter()
            .filter_map(|d| d.path.as_ref().map(|p| p.display().to_string()))
            .collect()
    }

    #[test]
    fn upsert_adds_then_replaces_in_place_keeping_the_id() {
        let mut store = DocumentStore::new();
        let (id, created) = store.upsert_document(Path::new("a.md"), "# One\n").unwrap();
        assert!(created);
        let (again, created) = store.upsert_document(Path::new("a.md"), "# Two\n").unwrap();
        assert!(!created);
        assert_eq!(id, again);
        assert_eq!(store.len(), 1);
        let (other, _) = store.upsert_document(Path::new("b.md"), "# B\n").unwrap();
        assert_ne!(other, id);
        assert_eq!(paths(&store), ["a.md", "b.md"]);
    }

    #[test]
    fn remove_drops_only_the_named_document() {
        let mut store = DocumentStore::new();
        store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        store.upsert_document(Path::new("b.md"), "# B\n").unwrap();
        assert!(store.remove_document(Path::new("a.md")).unwrap());
        assert!(!store.remove_document(Path::new("a.md")).unwrap());
        assert_eq!(paths(&store), ["b.md"]);
    }

    #[test]
    fn changes_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut seed = DocumentStore::new();
        seed.upsert_document(Path::new("keep.md"), "# Keep\n")
            .unwrap();
        seed.upsert_document(Path::new("gone.md"), "# Gone\n")
            .unwrap();
        seed.save(&db).unwrap();

        let mut store = DocumentStore::open(&db).unwrap();
        store
            .upsert_document(Path::new("keep.md"), "# Kept, edited\n")
            .unwrap();
        store
            .upsert_document(Path::new("new.md"), "# New\n")
            .unwrap();
        assert!(store.remove_document(Path::new("gone.md")).unwrap());
        drop(store);

        let mut again = DocumentStore::open(&db).unwrap();
        again.load_all_blocks().unwrap();
        assert_eq!(paths(&again), ["keep.md", "new.md"]);
        let text: String = again.documents()[0]
            .blocks
            .iter()
            .map(|b| b.content.clone())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("edited"), "{text}");
    }
}

#[cfg(test)]
mod durability_tests {
    use crate::DocumentStore;
    use std::path::Path;

    fn seeded() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut seed = DocumentStore::new();
        seed.upsert_document(Path::new("a.md"), "# Original\n")
            .unwrap();
        seed.save(&db).unwrap();
        (dir, db)
    }

    fn text(db: &Path) -> Vec<String> {
        let mut s = DocumentStore::open(db).unwrap();
        s.load_all_blocks().unwrap();
        s.documents()
            .iter()
            .map(|d| {
                d.blocks
                    .iter()
                    .map(|b| b.content.clone())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    // Each operation alone must be on disk when it returns: a later write
    // would flush the catalog again and hide a missing flush.
    #[test]
    fn a_replace_alone_is_durable() {
        let (_d, db) = seeded();
        DocumentStore::open(&db)
            .unwrap()
            .upsert_document(Path::new("a.md"), "# Edited\n")
            .unwrap();
        assert_eq!(text(&db).len(), 1);
        assert!(text(&db)[0].contains("Edited"));
    }

    #[test]
    fn an_add_alone_is_durable() {
        let (_d, db) = seeded();
        DocumentStore::open(&db)
            .unwrap()
            .upsert_document(Path::new("b.md"), "# B\n")
            .unwrap();
        assert_eq!(text(&db).len(), 2);
    }

    #[test]
    fn a_remove_alone_is_durable() {
        let (_d, db) = seeded();
        assert!(
            DocumentStore::open(&db)
                .unwrap()
                .remove_document(Path::new("a.md"))
                .unwrap()
        );
        assert!(text(&db).is_empty());
    }
}

#[cfg(test)]
mod vacuum_then_write_tests {
    use crate::DocumentStore;
    use std::path::Path;

    #[test]
    fn writing_after_a_vacuum_in_the_same_process_keeps_the_store_readable() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut seed = DocumentStore::new();
        seed.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        seed.save(&db).unwrap();

        let mut store = DocumentStore::open(&db).unwrap();
        store.upsert_document(Path::new("b.md"), "# B\n").unwrap();
        store.upsert_document(Path::new("c.md"), "# C\n").unwrap();
        store.remove_document(Path::new("b.md")).unwrap();
        store.vacuum(&db).unwrap();
        store.upsert_document(Path::new("d.md"), "# D\n").unwrap();
        store
            .upsert_document(Path::new("a.md"), "# A edited\n")
            .unwrap();
        drop(store);

        DocumentStore::verify(&db).unwrap();
        let again = DocumentStore::load(&db).unwrap();
        let mut paths: Vec<_> = again
            .documents()
            .iter()
            .map(|d| d.path.clone().unwrap().display().to_string())
            .collect();
        paths.sort();
        assert_eq!(paths, ["a.md", "c.md", "d.md"]);
    }
}

/// One document's change, for [`DocumentStore::apply_changes`].
#[derive(Debug, Clone)]
pub enum DocumentChange {
    /// Adds or replaces the document at `path` with `blocks`; `hash` is the
    /// content hash of its source, if known.
    Put {
        path: PathBuf,
        blocks: Vec<Block>,
        hash: Option<u64>,
    },
    Remove {
        path: PathBuf,
    },
}
