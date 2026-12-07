use super::*;

fn check_document_encodable(doc: &Document) -> Result<(), MqdbError> {
    use crate::storage::codec::{check_block_encodable, check_zone_map_encodable};
    doc.blocks.iter().try_for_each(check_block_encodable)?;
    check_zone_map_encodable(&doc.zone_maps)
}

impl DocumentStore {
    /// Parses and adds a Markdown file from disk.
    ///
    /// Returns the assigned `DocumentId` on success.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<DocumentId, MqdbError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;
        self.add_str_with_path(&content, Some(path.to_path_buf()))
    }

    /// Parses and adds Markdown content from a string.
    ///
    /// Returns the assigned `DocumentId` on success.
    pub fn add_str(&mut self, content: &str) -> Result<DocumentId, MqdbError> {
        self.add_str_with_path(content, None)
    }

    /// Parses and adds already-read Markdown content, attributing it to
    /// `path`. For callers that read files concurrently and want to skip
    /// [`add_file`](Self::add_file)'s own read.
    pub fn add_str_with_path(
        &mut self,
        content: &str,
        path: Option<std::path::PathBuf>,
    ) -> Result<DocumentId, MqdbError> {
        let md =
            Markdown::from_markdown_str(content).map_err(|e| MqdbError::Parse(e.to_string()))?;

        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;

        let mut blocks = index::build_blocks(doc_id, &md.nodes);
        if !self.store_spans {
            for block in &mut blocks {
                block.span = None;
            }
        }
        let doc = Document::new(doc_id, path, blocks);
        self.documents.push(doc);
        self.doc_indexes.push(None);

        Ok(doc_id)
    }

    /// Append a Markdown string to the existing `.mq-db` file (in-place).
    ///
    /// Works only when the store was opened via [`DocumentStore::open`] (i.e.
    /// `self.storage` is `Some`).  New block pages and an index page chain are
    /// appended to the file and the catalog is rewritten to include the new
    /// entry.
    ///
    /// When called on an in-memory store (no backing file) this behaves
    /// identically to [`add_str`](DocumentStore::add_str).
    pub fn append_str(&mut self, content: &str) -> Result<DocumentId, MqdbError> {
        self.do_append(content, None, true)
    }

    /// Append a Markdown file to the existing `.mq-db` file (in-place).
    ///
    /// See [`append_str`](DocumentStore::append_str) for full semantics.
    pub fn append_file(&mut self, path: impl AsRef<Path>) -> Result<DocumentId, MqdbError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;
        self.do_append(&content, Some(path.to_path_buf()), true)
    }

    /// Core of [`append_str`](Self::append_str)/[`append_file`](Self::append_file).
    ///
    /// `flush` rewrites the on-disk catalog immediately if `true`. Bulk
    /// callers like [`reindex_paths`](Self::reindex_paths) pass `false` and
    /// flush once after the whole batch instead.
    fn do_append(
        &mut self,
        content: &str,
        md_path: Option<PathBuf>,
        flush: bool,
    ) -> Result<DocumentId, MqdbError> {
        let md =
            Markdown::from_markdown_str(content).map_err(|e| MqdbError::Parse(e.to_string()))?;
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;

        let mut blocks = index::build_blocks(doc_id, &md.nodes);
        if !self.store_spans {
            for block in &mut blocks {
                block.span = None;
            }
        }
        let mut doc = Document::new(doc_id, md_path, blocks);
        if let Err(e) = check_document_encodable(&doc) {
            self.next_doc_id -= 1;
            return Err(e);
        }

        let idx_opt = {
            let mut storage_guard = self.storage.lock().unwrap();
            if let Some(storage) = storage_guard.as_mut() {
                let first_block_page = storage.write_document(&doc)?;
                doc.first_block_page = first_block_page;

                let idx = DocumentIndex::build(&doc.blocks, self.tokenizer);
                let index_start_page = storage.write_index(&idx.to_bytes())?;
                doc.index_start_page = index_start_page;

                Some(idx)
            } else {
                None
            }
        };
        self.doc_indexes.push(idx_opt);
        self.documents.push(doc);

        if flush && let Err(err) = self.flush_catalog_to_storage() {
            self.documents.pop();
            self.doc_indexes.pop();
            self.next_doc_id -= 1;
            return Err(err);
        }
        Ok(doc_id)
    }

    /// Replace the content of an existing document in place, keeping its
    /// `DocumentId` stable (so any external references to it, e.g. `mq()`
    /// join columns, application code holding the id, stay valid).
    ///
    /// Re-parses `content`, writes fresh block/index page chains to the
    /// backing storage file (if one is open) and overwrites that document's
    /// catalog entry; the old page chains become orphaned dead space (no
    /// compaction yet; a future `vacuum` command could reclaim them).
    ///
    /// For in-memory-only stores (no backing file open), this only updates
    /// in-memory state; call [`save`](DocumentStore::save) afterward to
    /// persist.
    ///
    /// Returns an error if no document with `doc_id` exists.
    pub fn replace_document(
        &mut self,
        doc_id: DocumentId,
        content: &str,
        path: Option<PathBuf>,
    ) -> Result<(), MqdbError> {
        self.do_replace(doc_id, content, path, true)
    }

    /// Replaces several documents and publishes them with one catalog flush.
    /// If any replacement or the flush fails, every in-memory entry is put
    /// back to its original and the catalog on disk still references the
    /// original page chains (nothing is rewritten to recover).
    pub(crate) fn replace_documents(
        &mut self,
        items: &[(DocumentId, String, Option<PathBuf>)],
    ) -> Result<(), MqdbError> {
        let mut saved = Vec::with_capacity(items.len());
        for (id, _, _) in items {
            let pos = self
                .documents
                .iter()
                .position(|d| d.id == *id)
                .ok_or_else(|| MqdbError::Storage(format!("no such document: {id}")))?;
            saved.push((
                pos,
                self.documents[pos].clone(),
                self.doc_indexes[pos].clone(),
            ));
        }
        let saved_hashes: Vec<_> = items
            .iter()
            .map(|(id, _, _)| (*id, self.content_hashes.get(id).copied()))
            .collect();
        let result = items
            .iter()
            .zip(&saved)
            .try_for_each(|((id, content, path), (pos, _, _))| {
                self.do_replace_at(*pos, *id, content, path.clone(), false)?;
                // The file now holds `content`; keep its hash in step so the
                // document stays eligible as a verified file.
                if path.is_some() {
                    self.content_hashes
                        .insert(*id, super::hash_bytes(content.as_bytes()));
                }
                Ok(())
            })
            .and_then(|()| self.flush_catalog_to_storage());
        if result.is_err() {
            for (id, hash) in saved_hashes {
                match hash {
                    Some(h) => self.content_hashes.insert(id, h),
                    None => self.content_hashes.remove(&id),
                };
            }
            for (pos, doc, idx) in saved {
                self.documents[pos] = doc;
                self.doc_indexes[pos] = idx;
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
        let pos = self
            .documents
            .iter()
            .position(|d| d.id == doc_id)
            .ok_or_else(|| MqdbError::Storage(format!("no such document: {doc_id}")))?;
        self.do_replace_at(pos, doc_id, content, path, flush)
    }

    /// Like [`do_replace`](Self::do_replace) but takes the document's index
    /// in `self.documents` directly instead of scanning for it.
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
        let mut doc = Document::new(doc_id, path, blocks);
        check_document_encodable(&doc)?;

        let idx_opt = {
            let mut storage_guard = self.storage.lock().unwrap();
            if let Some(storage) = storage_guard.as_mut() {
                let first_block_page = storage.write_document(&doc)?;
                doc.first_block_page = first_block_page;

                let idx = DocumentIndex::build(&doc.blocks, self.tokenizer);
                let index_start_page = storage.write_index(&idx.to_bytes())?;
                doc.index_start_page = index_start_page;

                Some(idx)
            } else {
                None
            }
        };

        let previous_doc = std::mem::replace(&mut self.documents[pos], doc);
        let previous_idx = std::mem::replace(&mut self.doc_indexes[pos], idx_opt);

        if flush && let Err(err) = self.flush_catalog_to_storage() {
            self.documents[pos] = previous_doc;
            self.doc_indexes[pos] = previous_idx;
            return Err(err);
        }
        Ok(())
    }

    /// Stores `content` under the logical `path`: replaces the document that
    /// already has that path (same `DocumentId`) or appends a new one, and
    /// flushes the catalog so the change is durable when a backing file is
    /// open. Returns the id and whether the document is new.
    ///
    /// Unlike [`reindex_paths`](Self::reindex_paths) this never touches the
    /// file system: `path` is only a name.
    pub fn upsert_document(
        &mut self,
        path: &Path,
        content: &str,
    ) -> Result<(DocumentId, bool), MqdbError> {
        let hash = hash_bytes(content.as_bytes());
        let existing = self
            .documents
            .iter()
            .find(|d| d.path.as_deref() == Some(path))
            .map(|d| d.id);
        // The hash is part of the catalog the flush publishes, so it must be
        // in place before the flush and rolled back if the flush fails.
        match existing {
            Some(id) => {
                let previous = self.content_hashes.insert(id, hash);
                if let Err(e) = self.do_replace(id, content, Some(path.to_path_buf()), true) {
                    match previous {
                        Some(h) => self.content_hashes.insert(id, h),
                        None => self.content_hashes.remove(&id),
                    };
                    return Err(e);
                }
                Ok((id, false))
            }
            None => {
                let id = self.next_doc_id;
                self.content_hashes.insert(id, hash);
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
                        self.content_hashes.remove(&id);
                        Err(e)
                    }
                }
            }
        }
    }

    /// Removes the document stored under `path` and flushes the catalog.
    /// Returns `false` if there is none. Its pages become dead space until
    /// [`vacuum`](Self::vacuum). On a failed flush the store is unchanged.
    pub fn remove_document(&mut self, path: &Path) -> Result<bool, MqdbError> {
        let Some(pos) = self
            .documents
            .iter()
            .position(|d| d.path.as_deref() == Some(path))
        else {
            return Ok(false);
        };
        let doc = self.documents.remove(pos);
        let idx = self.doc_indexes.remove(pos);
        let hash = self.content_hashes.remove(&doc.id);
        if let Err(err) = self.flush_catalog_to_storage() {
            if let Some(h) = hash {
                self.content_hashes.insert(doc.id, h);
            }
            self.documents.insert(pos, doc);
            self.doc_indexes.insert(pos, idx);
            return Err(err);
        }
        Ok(true)
    }

    /// Index `files`, skipping any whose content hash matches what's already
    /// catalogued (see `content_hashes`), replacing changed ones in place via
    /// [`replace_document`](DocumentStore::replace_document) (same
    /// `DocumentId`), and adding new ones exactly like
    /// [`append_file`](DocumentStore::append_file)/[`add_file`](DocumentStore::add_file)
    /// depending on whether a backing file is open.
    ///
    /// When `prune` is `true`, any catalogued document whose path is not
    /// present in `files` is dropped from the store.
    ///
    /// Documents with no path (added via `add_str`) are left untouched and
    /// are never counted as "removed" by `prune`.
    pub fn reindex_paths(
        &mut self,
        files: &[PathBuf],
        prune: bool,
    ) -> Result<ReindexReport, MqdbError> {
        let mut report = ReindexReport::default();
        let mut seen: HashSet<PathBuf> = HashSet::with_capacity(files.len());
        let contents = read_files_parallel(files);
        let documents_snapshot = self.documents.clone();
        let content_hashes_snapshot = self.content_hashes.clone();

        // Path -> (DocumentId, position), for O(1) lookup instead of an
        // O(N) scan per file below.
        let mut by_path: FxHashMap<PathBuf, (DocumentId, usize)> = self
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
                    Some((doc_id, _)) if self.content_hashes.get(&doc_id) == Some(&hash) => {
                        report.unchanged += 1;
                    }
                    Some((doc_id, pos)) => {
                        self.do_replace_at(pos, doc_id, &content, Some(path.clone()), false)?;
                        self.content_hashes.insert(doc_id, hash);
                        report.updated.push(path.clone());
                    }
                    None => {
                        let doc_id = if self.storage.lock().unwrap().is_some() {
                            self.do_append(&content, Some(path.clone()), false)?
                        } else {
                            self.add_str_with_path(&content, Some(path.clone()))?
                        };
                        self.content_hashes.insert(doc_id, hash);
                        by_path.insert(path.clone(), (doc_id, self.documents.len() - 1));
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
                .documents
                .iter()
                .enumerate()
                .filter(|(_, d)| d.path.as_ref().is_some_and(|p| !seen.contains(p)))
                .map(|(i, d)| (i, d.id))
                .collect();
            // Remove back-to-front so earlier indices stay valid.
            for (i, doc_id) in to_remove.into_iter().rev() {
                let removed_doc = self.documents.remove(i);
                self.doc_indexes.remove(i);
                self.content_hashes.remove(&doc_id);
                if let Some(p) = removed_doc.path {
                    report.removed.push(p);
                }
            }
        }

        if let Err(err) = self.flush_catalog_to_storage() {
            self.documents = documents_snapshot;
            self.doc_indexes = vec![None; self.documents.len()];
            self.content_hashes = content_hashes_snapshot;
            return Err(err);
        }
        Ok(report)
    }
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
            (0, "# Changed\n".to_string(), None),
            (99, "# Missing\n".to_string(), None),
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
            (0, "# A\n".to_string(), None),
            (1, "# B\n".to_string(), None),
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
