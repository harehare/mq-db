//! Vector (HNSW) indexes over custom-table columns: in-memory state, lazy
//! loading from the backing file, and what is persisted in the catalog.

use super::*;
use crate::storage::catalog::VectorIndexEntry;
use crate::storage::page::FormatVersion;
use std::sync::OnceLock;

use crate::vector::{HnswIndex, HnswParams, dot, normalized, parse_vector_text};

/// Row numbers and unit vectors.
type RowVectors = Vec<(u32, Arc<[f32]>)>;

/// How many rows may follow the `indexed` ones before the index takes them in, which
/// copies and rewrites it whole. Until then a search compares them one by one.
fn max_unindexed(indexed: u32) -> u32 {
    (indexed / 8).clamp(64, 1024)
}

/// One named index; `index` is loaded lazily, `first_page` of `None` means unwritten.
#[derive(Clone)]
pub(crate) struct VectorIndexState {
    pub table: String,
    pub column: String,
    /// Rows of the table the index describes; any other count means it is stale.
    pub table_rows: u32,
    /// How many of them `index` holds. The rest, appended later, are in `recent`.
    pub indexed_rows: u32,
    pub first_page: Option<PageId>,
    /// Shared by every version, so one loading it serves all.
    index: Arc<OnceLock<Arc<HnswIndex>>>,
    /// The vectors after `indexed_rows`, parsed on first use.
    recent: Arc<OnceLock<RowVectors>>,
}

/// The vectors in `rows`, skipping values that are not one.
fn row_vectors(table: &CustomTableState, column: usize, rows: std::ops::Range<u32>) -> RowVectors {
    rows.filter_map(|row| {
        let text = table.rows[row as usize].get(column)?.as_deref()?;
        Some((row, normalized(&parse_vector_text(text)?)?.into()))
    })
    .collect()
}

impl VectorIndexState {
    fn describes(&self, table: &CustomTableState) -> bool {
        self.table_rows as usize == table.rows.len()
    }

    fn column_in(&self, table: &CustomTableState) -> Option<usize> {
        table
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&self.column))
    }

    pub(super) fn set_index(&mut self, index: HnswIndex) {
        self.index = Arc::new(OnceLock::from(Arc::new(index)));
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        self.index.get().is_some()
    }
}

/// Writes every index blob not yet in `storage`, then returns the catalog
/// entries for all indexes.
pub(super) fn persist_unsaved_vector_indexes(
    storage: &mut Storage,
    catalog: &mut Catalog,
) -> Result<Vec<VectorIndexEntry>, MqdbError> {
    for state in catalog.vector_indexes.values_mut() {
        if state.first_page.is_none()
            && let Some(index) = state.index.get()
        {
            state.first_page = Some(storage.write_index(&index.to_bytes())?);
        }
    }

    Ok(entries_of(catalog))
}

fn entries_of(catalog: &Catalog) -> Vec<VectorIndexEntry> {
    let mut entries: Vec<VectorIndexEntry> = catalog
        .current_vector_indexes()
        .filter_map(|(name, s)| {
            Some(VectorIndexEntry {
                name: name.clone(),
                table: s.table.clone(),
                column: s.column.clone(),
                first_page: s.first_page?,
                table_rows: s.indexed_rows,
            })
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// States for catalog entries read from a file of format `version`, to be loaded on
/// first use.
pub(super) fn states_from_entries(
    entries: Vec<VectorIndexEntry>,
    tables: &FxHashMap<String, Arc<CustomTableState>>,
    version: FormatVersion,
) -> FxHashMap<String, VectorIndexState> {
    entries
        .into_iter()
        .map(|e| {
            let rows = tables.get(&e.table).map_or(0, |t| t.rows.len() as u32);
            // Older files also kept an index whose table had changed.
            let appended = version >= FormatVersion::V10 && e.table_rows <= rows;
            let state = VectorIndexState {
                table: e.table,
                column: e.column,
                table_rows: if appended { rows } else { e.table_rows },
                indexed_rows: e.table_rows,
                first_page: Some(e.first_page),
                index: Arc::default(),
                recent: Arc::default(),
            };
            (e.name, state)
        })
        .collect()
}

impl Catalog {
    /// Name of a non-stale index on `table.column`.
    pub(crate) fn find_vector_index(&self, table: &str, column: &str) -> Option<&str> {
        self.current_vector_indexes()
            .filter(|(_, s)| s.table == table && s.column.eq_ignore_ascii_case(column))
            .map(|(name, _)| name.as_str())
            .min()
    }

    /// Every index that is not stale. Only these are stored.
    pub(super) fn current_vector_indexes(
        &self,
    ) -> impl Iterator<Item = (&String, &VectorIndexState)> {
        self.vector_indexes
            .iter()
            .filter(|(_, s)| self.tables.get(&s.table).is_some_and(|t| s.describes(t)))
    }

    /// Builds an index over JSON-array values. The first valid vector fixes the
    /// dimension. Returns the index, skipped rows and row count.
    pub(crate) fn build_vector_index(
        &self,
        table: &str,
        column: &str,
        params: HnswParams,
    ) -> Result<(HnswIndex, usize, u32), MqdbError> {
        let state = self.table(table)?;
        let col = state
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(column))
            .ok_or_else(|| {
                MqdbError::SqlExec(format!("table '{table}' has no column '{column}'"))
            })?;
        let mut index: Option<HnswIndex> = None;
        let mut skipped = 0usize;

        for (row_no, row) in state.rows.iter().enumerate() {
            if crate::sql::limits::stop() {
                crate::sql::limits::check()?;
            }

            let Some(vec) = row.get(col).and_then(|v| parse_vector_text(v.as_deref()?)) else {
                skipped += 1;
                continue;
            };
            // Only a vector with a direction can fix the dimension.
            if index.is_none() && normalized(&vec).is_none() {
                skipped += 1;
                continue;
            }

            let idx = index.get_or_insert_with(|| HnswIndex::new(vec.len(), params));

            if !idx.insert(row_no as u32, &vec) {
                skipped += 1;
            }
        }

        let index = index.filter(|i| !i.is_empty()).ok_or_else(|| {
            MqdbError::SqlExec(format!(
                "'{table}.{column}' holds no vectors (expected JSON arrays such as [0.1, 0.2])"
            ))
        })?;
        Ok((index, skipped, state.rows.len() as u32))
    }

    /// Registers a built index. It is written to the backing file, if any, when
    /// this version is stored.
    pub(crate) fn put_vector_index(
        &mut self,
        name: String,
        table: String,
        column: String,
        table_rows: u32,
        index: HnswIndex,
    ) {
        self.vector_indexes.insert(
            name,
            VectorIndexState {
                table,
                column,
                table_rows,
                indexed_rows: table_rows,
                first_page: None,
                index: Arc::new(OnceLock::from(Arc::new(index))),
                recent: Arc::default(),
            },
        );
    }

    /// Removes every index on `table`, as its rows changed or it was dropped.
    pub(crate) fn drop_vector_indexes_of(&mut self, table: &str) {
        self.vector_indexes.retain(|_, s| s.table != table);
    }

    /// Removes the indexes on `columns` of `table`, given by position.
    pub(crate) fn drop_vector_indexes_on(&mut self, table: &str, columns: &[usize]) {
        let Some(state) = self.tables.get(table) else {
            return;
        };

        self.vector_indexes.retain(|_, s| {
            s.table != table || s.column_in(state).is_some_and(|c| !columns.contains(&c))
        });
    }

    /// `(name, table, column, current)` of every index, sorted by name.
    pub(crate) fn vector_index_list(&self) -> Vec<(String, String, String, bool)> {
        let mut list: Vec<_> = self
            .vector_indexes
            .iter()
            .map(|(n, s)| {
                let current = self.tables.get(&s.table).is_some_and(|t| s.describes(t));
                (n.clone(), s.table.clone(), s.column.clone(), current)
            })
            .collect();
        list.sort();
        list
    }
}

impl DocumentStore {
    /// Name of a non-stale committed index on `table.column`.
    #[cfg(any(test, feature = "embed"))]
    pub(crate) fn find_vector_index(&self, table: &str, column: &str) -> Option<String> {
        self.committed()
            .find_vector_index(table, column)
            .map(str::to_string)
    }

    /// The committed index `name`, or `None` if there is none.
    #[cfg(test)]
    pub(crate) fn get_vector_index(&self, name: &str) -> Result<Option<Arc<HnswIndex>>, MqdbError> {
        self.committed()
            .vector_indexes
            .get(name)
            .map(|state| self.load_vector_index(name, state))
            .transpose()
    }

    /// The index of `state`, read from the backing file the first time.
    pub(crate) fn load_vector_index(
        &self,
        name: &str,
        state: &VectorIndexState,
    ) -> Result<Arc<HnswIndex>, MqdbError> {
        if let Some(index) = state.index.get() {
            return Ok(Arc::clone(index));
        }

        let first_page = state.first_page.ok_or_else(|| {
            MqdbError::Storage(format!("vector index '{name}' has no stored pages"))
        })?;
        let mut storage_guard = self.storage.lock().unwrap();
        let storage = storage_guard.as_mut().ok_or_else(|| {
            MqdbError::Storage(format!(
                "vector index '{name}' is not loaded and the store has no backing file"
            ))
        })?;
        let index = Arc::new(HnswIndex::from_bytes(
            &storage.read_index_bytes(first_page)?,
        )?);

        Ok(Arc::clone(state.index.get_or_init(|| index)))
    }

    /// The `k` rows most similar to `query` by the index `name` of `catalog`, best first;
    /// none if the index is for vectors of another length.
    pub(crate) fn search_vector_index(
        &self,
        catalog: &Catalog,
        name: &str,
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> Result<Vec<(usize, f32)>, MqdbError> {
        let state = &catalog.vector_indexes[name];
        let table = catalog.table(&state.table)?;
        let index = self.load_vector_index(name, state)?;
        let (Some(column), Some(unit)) = (state.column_in(table), normalized(query)) else {
            return Ok(Vec::new());
        };

        if index.dim() != query.len() {
            return Ok(Vec::new());
        }

        let mut hits = index.search(query, k, ef);
        let recent = state
            .recent
            .get_or_init(|| row_vectors(table, column, state.indexed_rows..state.table_rows));

        if !recent.is_empty() {
            hits.extend(
                recent
                    .iter()
                    .filter(|(_, v)| v.len() == unit.len())
                    .map(|(row, v)| (*row, dot(v, &unit))),
            );
            hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            hits.truncate(k);
        }

        Ok(hits
            .into_iter()
            .map(|(row, score)| (row as usize, score))
            .filter(|(row, _)| *row < table.rows.len())
            .collect())
    }

    /// Adds the rows of `table` from `first_new_row` on to its indexes; stale or
    /// unloadable ones are dropped, as a wrong index is worse than none.
    pub(crate) fn extend_vector_indexes(
        &self,
        catalog: &mut Catalog,
        table: &str,
        first_new_row: usize,
    ) {
        let Catalog {
            tables,
            vector_indexes,
            ..
        } = catalog;
        let Some(rows) = tables.get(table) else {
            return;
        };
        let total = rows.rows.len() as u32;

        vector_indexes.retain(|name, state| {
            if state.table != table {
                return true;
            }

            let (true, Some(column)) = (
                state.table_rows as usize == first_new_row,
                state.column_in(rows),
            ) else {
                return false;
            };

            if total - state.indexed_rows <= max_unindexed(state.indexed_rows) {
                // Not parsed yet: the first search does it.
                state.recent = match state.recent.get() {
                    Some(recent) => {
                        let mut recent = recent.clone();
                        recent.extend(row_vectors(rows, column, state.table_rows..total));
                        Arc::new(OnceLock::from(recent))
                    }
                    None => Arc::default(),
                };
                state.table_rows = total;
                return true;
            }

            let Ok(loaded) = self.load_vector_index(name, state) else {
                return false;
            };
            // Readers of the earlier version keep theirs.
            let mut index = HnswIndex::clone(&loaded);

            for (row, vector) in row_vectors(rows, column, state.indexed_rows..total) {
                // One of the wrong length is skipped, as when the index was built.
                index.insert(row, &vector);
            }

            state.set_index(index);
            state.recent = Arc::default();
            state.table_rows = total;
            state.indexed_rows = total;
            state.first_page = None;
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqlEngine;

    fn vector_text(i: usize) -> String {
        // Distinct directions on a circle in 2-D, padded to 4-D.
        let a = i as f32 * 0.37;
        format!("[{}, {}, 0.5, 0.25]", a.cos(), a.sin())
    }

    /// A file-backed store whose table `emb(id, v)` has `n` vectors, opened
    /// lazily like the CLI does.
    fn store_with_table(n: usize) -> (tempfile::TempDir, std::path::PathBuf, DocumentStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.mq-db");
        let mut s = DocumentStore::new();
        s.add_str("# T\n\nbody\n").unwrap();
        s.save(&path).unwrap();
        let s = DocumentStore::open(&path).unwrap();
        let e = SqlEngine::new(&s).unwrap();
        e.execute("CREATE TABLE emb (id TEXT, v TEXT)").unwrap();
        if n > 0 {
            let values: Vec<String> = (0..n)
                .map(|i| format!("('{i}', '{}')", vector_text(i)))
                .collect();
            e.execute(&format!("INSERT INTO emb VALUES {}", values.join(", ")))
                .unwrap();
        }
        drop(e);
        (dir, path, s)
    }

    fn index_it(s: &DocumentStore, name: &str) {
        SqlEngine::new(s)
            .unwrap()
            .execute(&format!("CREATE INDEX {name} ON emb USING hnsw (v)"))
            .unwrap();
    }

    fn nearest(s: &DocumentStore, name: &str, i: usize) -> u32 {
        let idx = s.get_vector_index(name).unwrap().unwrap();
        let q = crate::vector::parse_vector_text(&vector_text(i)).unwrap();
        idx.search(&q, 1, 32)[0].0
    }

    #[test]
    fn index_survives_reopen_and_loads_lazily() {
        let (_dir, path, s) = store_with_table(60);
        index_it(&s, "emb_hnsw");
        drop(s);

        let r = DocumentStore::open(&path).unwrap();
        assert_eq!(
            r.committed().vector_index_list(),
            vec![("emb_hnsw".into(), "emb".into(), "v".into(), true)]
        );
        assert!(
            !r.committed().vector_indexes["emb_hnsw"].is_loaded(),
            "not read until used"
        );
        assert_eq!(nearest(&r, "emb_hnsw", 17), 17);
        assert!(r.committed().vector_indexes["emb_hnsw"].is_loaded());
        assert_eq!(r.find_vector_index("emb", "V").as_deref(), Some("emb_hnsw"));
    }

    #[test]
    fn read_only_load_reads_the_index_eagerly() {
        let (_dir, path, s) = store_with_table(30);
        index_it(&s, "emb_hnsw");
        drop(s);
        let r = DocumentStore::load(&path).unwrap();
        assert_eq!(nearest(&r, "emb_hnsw", 5), 5);
    }

    #[test]
    fn index_is_stale_once_the_row_count_differs() {
        let (_dir, _path, s) = store_with_table(20);
        index_it(&s, "emb_hnsw");
        assert!(s.find_vector_index("emb", "v").is_some());
        // Changed behind the store's back (no SQL hook drops the index).
        s.push_row_for_test("emb", vec![Some("x".into()), Some("[1,0,0,0]".into())]);
        assert_eq!(s.find_vector_index("emb", "v"), None);
        assert!(
            s.committed().vector_indexes.contains_key("emb_hnsw"),
            "still listed until dropped"
        );
        assert!(
            !s.committed().vector_index_list()[0].3,
            "reported as not current"
        );
    }

    #[test]
    fn updates_and_deletes_drop_the_index_outright() {
        for sql in [
            "UPDATE emb SET v = '[0,0,0,1]' WHERE id = '3'",
            "DELETE FROM emb WHERE id = '3'",
        ] {
            let (_dir, _path, s) = store_with_table(20);
            index_it(&s, "emb_hnsw");
            SqlEngine::new(&s).unwrap().execute(sql).unwrap();
            assert!(
                !s.committed().vector_indexes.contains_key("emb_hnsw"),
                "{sql}"
            );
        }
    }

    #[test]
    fn an_insert_does_not_read_the_index() {
        let (_dir, path, s) = store_with_table(30);
        index_it(&s, "emb_hnsw");
        drop(s);
        let r = DocumentStore::open(&path).unwrap();
        assert!(!r.committed().vector_indexes["emb_hnsw"].is_loaded());
        SqlEngine::new(&r)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('x', '[0.2, 0.9, 0.5, 0.25]')")
            .unwrap();
        assert!(!r.committed().vector_indexes["emb_hnsw"].is_loaded());
        assert_eq!(search(&r, "[0.2, 0.9, 0.5, 0.25]", 1)[0], "x");
        assert_eq!(r.get_vector_index("emb_hnsw").unwrap().unwrap().len(), 30);
    }

    fn search(s: &DocumentStore, vector: &str, k: usize) -> Vec<String> {
        let sql = format!("SELECT id FROM vector_search('emb', 'v', '{vector}', {k})");
        let out = SqlEngine::new(s).unwrap().execute(&sql).unwrap();
        let mut ids: Vec<String> = out.text_rows().into_iter().map(|r| r[0].clone()).collect();
        // Rows on either side of the query tie.
        ids.sort();
        ids
    }

    #[test]
    fn rows_after_the_index_are_found_like_the_others() {
        let (_dir, path, s) = store_with_table(30);
        index_it(&s, "emb_hnsw");
        let insert = |s: &DocumentStore, i: usize| {
            let sql = format!("INSERT INTO emb VALUES ('{i}', '{}')", vector_text(i));
            SqlEngine::new(s).unwrap().execute(&sql).unwrap();
        };
        // One before the first search parses the rows, one after.
        insert(&s, 30);
        assert_eq!(search(&s, &vector_text(30), 1), ["30"]);
        insert(&s, 31);
        SqlEngine::new(&s)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('null', NULL), ('short', '[1,0]')")
            .unwrap();
        let expected = |s: &DocumentStore, i: usize| {
            let exact = format!(
                "SELECT id FROM emb WHERE length(v) > 9 \
                 ORDER BY cosine_similarity(v, '{}') DESC LIMIT 5",
                vector_text(i)
            );
            let out = SqlEngine::new(s).unwrap().execute(&exact).unwrap();
            let mut ids: Vec<_> = out.text_rows().into_iter().map(|r| r[0].clone()).collect();
            ids.sort();
            ids
        };

        for i in [3, 30, 31] {
            assert_eq!(search(&s, &vector_text(i), 5), expected(&s, i));
        }

        drop(s);
        let mut r = DocumentStore::open(&path).unwrap();
        r.load_all_blocks().unwrap();
        r.load_all_indexes().unwrap();
        assert_eq!(r.committed().vector_indexes["emb_hnsw"].indexed_rows, 30);

        for i in [3, 30, 31] {
            assert_eq!(search(&r, &vector_text(i), 5), expected(&r, i));
        }

        r.vacuum(&path).unwrap();
        assert_eq!(search(&r, &vector_text(31), 5), expected(&r, 31));
        let loaded = DocumentStore::load(&path).unwrap();
        assert_eq!(search(&loaded, &vector_text(31), 5), expected(&loaded, 31));
    }

    #[test]
    fn the_index_takes_in_the_rows_after_it_once_there_are_many() {
        let (_dir, path, s) = store_with_table(30);
        index_it(&s, "emb_hnsw");
        let stored = |s: &DocumentStore| {
            let state = s.committed().vector_indexes["emb_hnsw"].clone();
            (state.first_page, state.indexed_rows, state.table_rows)
        };
        let (page, ..) = stored(&s);
        let insert = |rows: std::ops::Range<usize>| {
            let values: Vec<_> = rows
                .map(|i| format!("('{i}', '{}')", vector_text(i)))
                .collect();
            SqlEngine::new(&s)
                .unwrap()
                .execute(&format!("INSERT INTO emb VALUES {}", values.join(", ")))
                .unwrap();
        };
        insert(30..94);
        assert_eq!(stored(&s), (page, 30, 94));
        insert(94..95);
        let (rewritten, indexed, rows) = stored(&s);
        assert!(rewritten.is_some() && rewritten != page);
        assert_eq!((indexed, rows), (95, 95));
        drop(s);

        let r = DocumentStore::open(&path).unwrap();
        assert_eq!(r.get_vector_index("emb_hnsw").unwrap().unwrap().len(), 95);
        assert_eq!(nearest(&r, "emb_hnsw", 90), 90);
    }

    #[test]
    fn only_a_current_file_may_have_rows_after_the_index() {
        let entry = VectorIndexEntry {
            name: "n".into(),
            table: "t".into(),
            column: "c".into(),
            first_page: PageId::new(7),
            table_rows: 3,
        };
        let mut table = CustomTableState {
            columns: vec!["c".into()],
            ..Default::default()
        };
        table.rows.extend(vec![vec![None]; 5]);
        let tables = FxHashMap::from_iter([("t".to_string(), Arc::new(table))]);

        for (version, current) in [(FormatVersion::CURRENT, true), (FormatVersion::V9, false)] {
            let catalog = Catalog {
                vector_indexes: states_from_entries(vec![entry.clone()], &tables, version),
                tables: tables.clone(),
                ..Catalog::default()
            };
            assert_eq!(catalog.find_vector_index("t", "c").is_some(), current);
            assert_eq!(entries_of(&catalog).len(), usize::from(current));
        }
    }

    #[test]
    fn build_skips_invalid_rows_and_rejects_a_column_without_vectors() {
        let (_dir, _path, s) = store_with_table(0);
        let e = SqlEngine::new(&s).unwrap();
        e.execute("INSERT INTO emb VALUES ('a', '[1,0]'), ('b', 'oops'), ('c', '[1,0,0]'), ('d', '[0,0]'), ('e', '[0,1]')")
            .unwrap();
        let (index, skipped, rows) = s
            .committed()
            .build_vector_index("emb", "v", HnswParams::default())
            .unwrap();
        assert_eq!((index.len(), skipped, rows), (2, 3, 5));
        assert_eq!(index.dim(), 2);

        let err = s
            .committed()
            .build_vector_index("emb", "id", HnswParams::default())
            .err()
            .unwrap();
        assert!(err.to_string().contains("no vectors"));
        assert!(
            s.committed()
                .build_vector_index("emb", "nope", HnswParams::default())
                .is_err()
        );
        assert!(
            s.committed()
                .build_vector_index("nope", "v", HnswParams::default())
                .is_err()
        );
    }

    #[test]
    fn an_empty_or_zero_first_vector_does_not_fix_the_dimension() {
        let (_dir, _path, s) = store_with_table(0);
        SqlEngine::new(&s)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('e', '[]'), ('z', '[0,0]'), ('v', '[1,0]')")
            .unwrap();
        let (index, skipped, _) = s
            .committed()
            .build_vector_index("emb", "v", HnswParams::default())
            .unwrap();
        assert_eq!((index.len(), index.dim(), skipped), (1, 2, 2));
    }

    #[test]
    fn index_is_carried_into_a_saved_copy() {
        let (dir, _path, s) = store_with_table(40);
        index_it(&s, "emb_hnsw");
        let copy = dir.path().join("copy.mq-db");
        s.save(&copy).unwrap();
        let r = DocumentStore::open(&copy).unwrap();
        assert_eq!(nearest(&r, "emb_hnsw", 9), 9);
    }

    #[test]
    fn index_survives_vacuum_and_a_following_write() {
        let (_dir, path, s) = store_with_table(40);
        index_it(&s, "emb_hnsw");
        drop(s);
        let mut s = DocumentStore::open(&path).unwrap();
        s.load_all_blocks().unwrap();
        s.load_all_indexes().unwrap();
        s.vacuum(&path).unwrap();
        // A catalog-only write after vacuum must not publish stale pages.
        SqlEngine::new(&s)
            .unwrap()
            .execute("CREATE VIEW v1 AS SELECT 1")
            .unwrap();
        drop(s);
        let r = DocumentStore::open(&path).unwrap();
        assert_eq!(nearest(&r, "emb_hnsw", 21), 21);
        assert!(r.find_vector_index("emb", "v").is_some());
    }

    #[test]
    fn rollback_restores_the_index_set() {
        let (_dir, _path, mut s) = store_with_table(20);
        index_it(&s, "keep");
        for sql in [
            "BEGIN",
            "DROP INDEX keep",
            "CREATE INDEX temp ON emb USING hnsw (v)",
            "ROLLBACK",
        ] {
            s.execute_sql_mut(sql).unwrap();
        }

        let names: Vec<String> = s
            .committed()
            .vector_index_list()
            .into_iter()
            .map(|t| t.0)
            .collect();
        assert_eq!(names, vec!["keep".to_string()]);
        assert_eq!(nearest(&s, "keep", 3), 3);
    }

    #[test]
    fn dropping_a_table_removes_its_indexes_only() {
        let (_dir, _path, s) = store_with_table(10);
        index_it(&s, "emb_hnsw");
        let e = SqlEngine::new(&s).unwrap();
        e.execute("CREATE TABLE other (x INT)").unwrap();
        e.execute("DROP TABLE other").unwrap();
        assert_eq!(s.committed().vector_index_list().len(), 1);
        e.execute("DROP TABLE emb").unwrap();
        assert!(s.committed().vector_index_list().is_empty());
    }

    #[test]
    fn catalog_without_vector_indexes_is_unchanged_and_with_them_round_trips() {
        use crate::storage::catalog::VectorIndexEntry;
        let (_dir, path, s) = store_with_table(10);
        // No indexes: nothing is written for the section.
        s.flush_catalog_to_storage().unwrap();
        drop(s);
        assert!(
            DocumentStore::open(&path)
                .unwrap()
                .committed()
                .vector_index_list()
                .is_empty()
        );

        let entry = VectorIndexEntry {
            name: "n".into(),
            table: "t".into(),
            column: "c".into(),
            first_page: crate::storage::page::PageId::new(7),
            table_rows: 3,
        };
        let mut table = CustomTableState {
            columns: vec!["c".into()],
            ..Default::default()
        };
        table.rows.extend(vec![vec![None]; 5]);
        let tables = FxHashMap::from_iter([("t".to_string(), Arc::new(table))]);
        let states = states_from_entries(vec![entry.clone()], &tables, FormatVersion::CURRENT);
        let catalog = Catalog {
            tables,
            vector_indexes: states,
            ..Catalog::default()
        };
        assert_eq!(entries_of(&catalog), vec![entry]);
    }
}
