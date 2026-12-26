//! Vector (HNSW) indexes over custom-table columns: in-memory state, lazy
//! loading from the backing file, and what is persisted in the catalog.

use super::*;
use crate::storage::catalog::VectorIndexEntry;
use std::sync::OnceLock;

use crate::vector::{HnswIndex, HnswParams, normalized, parse_vector_text};

/// One named index; `index` is loaded lazily, `first_page` of `None` means unwritten.
#[derive(Clone)]
pub(crate) struct VectorIndexState {
    pub table: String,
    pub column: String,
    /// Row count of the table when the index was built.
    pub table_rows: u32,
    pub first_page: Option<PageId>,
    /// Shared by every version, so one loading it serves all.
    index: Arc<OnceLock<Arc<HnswIndex>>>,
}

impl VectorIndexState {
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
    indexes: &mut FxHashMap<String, VectorIndexState>,
) -> Result<Vec<VectorIndexEntry>, MqdbError> {
    for state in indexes.values_mut() {
        if state.first_page.is_none()
            && let Some(index) = state.index.get()
        {
            state.first_page = Some(storage.write_index(&index.to_bytes())?);
        }
    }

    Ok(entries_of(indexes))
}

fn entries_of(map: &FxHashMap<String, VectorIndexState>) -> Vec<VectorIndexEntry> {
    let mut entries: Vec<VectorIndexEntry> = map
        .iter()
        .filter_map(|(name, s)| {
            Some(VectorIndexEntry {
                name: name.clone(),
                table: s.table.clone(),
                column: s.column.clone(),
                first_page: s.first_page?,
                table_rows: s.table_rows,
            })
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// States for catalog entries read from a file, to be loaded on first use.
pub(super) fn states_from_entries(
    entries: Vec<VectorIndexEntry>,
) -> FxHashMap<String, VectorIndexState> {
    entries
        .into_iter()
        .map(|e| {
            (
                e.name,
                VectorIndexState {
                    table: e.table,
                    column: e.column,
                    table_rows: e.table_rows,
                    first_page: Some(e.first_page),
                    index: Arc::default(),
                },
            )
        })
        .collect()
}

impl Catalog {
    /// Name of a non-stale index on `table.column`.
    pub(crate) fn find_vector_index(&self, table: &str, column: &str) -> Option<&str> {
        let rows = self.tables.get(table)?.rows.len();
        self.vector_indexes
            .iter()
            .filter(|(_, s)| {
                s.table == table
                    && s.column.eq_ignore_ascii_case(column)
                    && s.table_rows as usize == rows
            })
            .map(|(name, _)| name.as_str())
            .min()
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
                first_page: None,
                index: Arc::new(OnceLock::from(Arc::new(index))),
            },
        );
    }

    /// Removes every index on `table`, as its rows changed or it was dropped.
    pub(crate) fn drop_vector_indexes_of(&mut self, table: &str) {
        self.vector_indexes.retain(|_, s| s.table != table);
    }

    /// `(name, table, column, current)` of every index, sorted by name.
    pub(crate) fn vector_index_list(&self) -> Vec<(String, String, String, bool)> {
        let mut list: Vec<_> = self
            .vector_indexes
            .iter()
            .map(|(n, s)| {
                let current = self
                    .tables
                    .get(&s.table)
                    .is_some_and(|t| t.rows.len() == s.table_rows as usize);
                (n.clone(), s.table.clone(), s.column.clone(), current)
            })
            .collect();
        list.sort();
        list
    }
}

impl DocumentStore {
    /// Name of a non-stale committed index on `table.column`.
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

    /// Inserts the rows of `table` from `first_new_row` on into its indexes; stale or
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

        vector_indexes.retain(|name, state| {
            if state.table != table {
                return true;
            }

            let col = rows
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&state.column));
            let (true, Some(col)) = (state.table_rows as usize == first_new_row, col) else {
                return false;
            };
            let Ok(loaded) = self.load_vector_index(name, state) else {
                return false;
            };
            // Readers of the earlier version keep theirs.
            let mut index = HnswIndex::clone(&loaded);

            for row in first_new_row..rows.rows.len() {
                if let Some(vec) = rows.rows[row]
                    .get(col)
                    .and_then(|v| parse_vector_text(v.as_deref()?))
                {
                    // A vector of the wrong length or with no direction is
                    // skipped, as when the index was built.
                    index.insert(row as u32, &vec);
                }
            }

            state.set_index(index);
            state.table_rows = rows.rows.len() as u32;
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
    fn extending_an_unloaded_index_reads_it_first() {
        let (_dir, path, s) = store_with_table(30);
        index_it(&s, "emb_hnsw");
        drop(s);
        let r = DocumentStore::open(&path).unwrap();
        assert!(!r.committed().vector_indexes["emb_hnsw"].is_loaded());
        SqlEngine::new(&r)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('x', '[0.2, 0.9, 0.5, 0.25]')")
            .unwrap();
        assert_eq!(r.get_vector_index("emb_hnsw").unwrap().unwrap().len(), 31);
        assert!(r.find_vector_index("emb", "v").is_some());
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
        let mut states = FxHashMap::default();
        states.extend(states_from_entries(vec![entry.clone()]));
        assert_eq!(entries_of(&states), vec![entry]);
    }
}
