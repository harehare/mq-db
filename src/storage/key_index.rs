//! Finds the rows of a custom table by the values of some columns.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use super::codec::Cell;
use crate::sql::{Value, hash_key_text, hash_key_value};

/// Entries per leaf when built.
const LEAF_ENTRIES: usize = 512;
/// Most entries in a leaf, and so in what a change copies.
const MAX_LEAF_ENTRIES: usize = 1024;

/// The key columns, by position, of each `UNIQUE` group of a table.
pub(crate) type KeyGroups = [Vec<usize>];

/// `(hash, position)` of every row without a `NULL` in the key. Equal hashes only
/// suggest equal keys.
type Entry = (u64, u32);

/// One key. A clone shares its leaves until they change.
#[derive(Clone)]
struct Positions {
    columns: Vec<usize>,
    /// All entries in order, cut anywhere, as many rows may have the same key. None
    /// is empty. Each comes with its first entry at the time it was cut, which every
    /// leaf before it stays below.
    leaves: Vec<(Entry, Arc<Vec<Entry>>)>,
}

/// An index on several keys of a table.
#[derive(Clone)]
pub(super) struct KeyIndex {
    hasher: RandomState,
    keys: Vec<Positions>,
}

fn hash_row(hasher: &RandomState, columns: &[usize], row: &[Cell]) -> Option<u64> {
    let mut state = hasher.build_hasher();

    for &column in columns {
        hash_key_text(row.get(column)?.as_deref()?, &mut state);
    }

    Some(std::hash::Hasher::finish(&state))
}

impl Positions {
    fn build(columns: Vec<usize>, sorted: &[Entry]) -> Self {
        Self {
            columns,
            leaves: sorted
                .chunks(LEAF_ENTRIES)
                .map(|leaf| (leaf[0], Arc::new(leaf.to_vec())))
                .collect(),
        }
    }

    /// The leaf that has `entry`, or would get it.
    fn leaf_of(&self, entry: Entry) -> usize {
        self.leaves
            .partition_point(|(first, _)| *first <= entry)
            .saturating_sub(1)
    }

    /// The entries of each leaf that has any with `hash`.
    fn runs(&self, hash: u64) -> impl Iterator<Item = &[Entry]> {
        self.leaves[self.leaf_of((hash, 0))..]
            .iter()
            .map(move |(_, leaf)| {
                let start = leaf.partition_point(|e| e.0 < hash);
                let end = start + leaf[start..].partition_point(|e| e.0 == hash);
                (&leaf[start..end], end == leaf.len())
            })
            // Those of the next leaf follow only the end of this one.
            .scan(true, |more, (run, to_end)| {
                std::mem::replace(more, to_end).then_some(run)
            })
    }

    fn with_hash(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        self.runs(hash).flatten().map(|e| e.1 as usize)
    }

    fn add(&mut self, entry: Entry) {
        let at = self.leaf_of(entry);
        let Some((_, leaf)) = self.leaves.get_mut(at) else {
            self.leaves.push((entry, Arc::new(vec![entry])));
            return;
        };
        let leaf = Arc::make_mut(leaf);

        if let Err(i) = leaf.binary_search(&entry) {
            leaf.insert(i, entry);
        }

        if leaf.len() > MAX_LEAF_ENTRIES {
            let right = leaf.split_off(leaf.len() / 2);
            self.leaves.insert(at + 1, (right[0], Arc::new(right)));
        }
    }

    fn remove(&mut self, entry: Entry) {
        let at = self.leaf_of(entry);
        let Some((_, leaf)) = self.leaves.get_mut(at) else {
            return;
        };

        if let Ok(i) = leaf.binary_search(&entry) {
            Arc::make_mut(leaf).remove(i);
        }

        if leaf.is_empty() {
            self.leaves.remove(at);
        }
    }
}

impl KeyIndex {
    pub(super) fn build<'a>(
        groups: &[&[usize]],
        rows: impl Iterator<Item = &'a Arc<Vec<Cell>>>,
    ) -> Self {
        let hasher = RandomState::new();
        let mut entries: Vec<Vec<Entry>> = vec![Vec::new(); groups.len()];

        for (at, row) in rows.enumerate() {
            for (columns, entries) in groups.iter().zip(&mut entries) {
                entries.extend(hash_row(&hasher, columns, row).map(|h| (h, at as u32)));
            }
        }

        Self {
            hasher,
            keys: groups
                .iter()
                .zip(entries)
                .map(|(columns, mut entries)| {
                    entries.sort_unstable();
                    Positions::build(columns.to_vec(), &entries)
                })
                .collect(),
        }
    }

    /// Rows that may hold the key that `row` has in `group`; none if it has a `NULL`.
    pub(super) fn like_row(&self, group: usize, row: &[Cell]) -> impl Iterator<Item = usize> + '_ {
        let key = &self.keys[group];

        hash_row(&self.hasher, &key.columns, row)
            .into_iter()
            .flat_map(|h| key.with_hash(h))
    }

    fn hash_values(&self, values: &[Value]) -> Option<u64> {
        let mut state = self.hasher.build_hasher();

        values
            .iter()
            .all(|v| hash_key_value(v, &mut state))
            .then(|| std::hash::Hasher::finish(&state))
    }

    /// Rows whose key in `group` may equal `values`; none if one is `NULL`.
    pub(super) fn like_values(
        &self,
        group: usize,
        values: &[Value],
    ) -> impl Iterator<Item = usize> + '_ {
        self.hash_values(values)
            .into_iter()
            .flat_map(move |h| self.keys[group].with_hash(h))
    }

    /// How many rows [`like_values`](Self::like_values) gives.
    pub(super) fn count(&self, group: usize, values: &[Value]) -> usize {
        self.hash_values(values)
            .map_or(0, |h| self.keys[group].runs(h).map(<[Entry]>::len).sum())
    }

    pub(super) fn add(&mut self, at: usize, row: &[Cell]) {
        for key in &mut self.keys {
            if let Some(hash) = hash_row(&self.hasher, &key.columns, row) {
                key.add((hash, at as u32));
            }
        }
    }

    pub(super) fn replace(&mut self, at: usize, old: &[Cell], new: &[Cell]) {
        for key in &mut self.keys {
            if key.columns.iter().all(|&c| old.get(c) == new.get(c)) {
                continue;
            }

            if let Some(hash) = hash_row(&self.hasher, &key.columns, old) {
                key.remove((hash, at as u32));
            }

            if let Some(hash) = hash_row(&self.hasher, &key.columns, new) {
                key.add((hash, at as u32));
            }
        }
    }

    /// Forgets the rows at `gone`, which is sorted, and moves up those after them.
    pub(super) fn remove(&mut self, gone: &[usize]) {
        for key in &mut self.keys {
            // Rows keep their order, and so do the entries.
            let left: Vec<Entry> = key
                .leaves
                .iter()
                .flat_map(|(_, leaf)| leaf.iter())
                .filter_map(|&(hash, at)| {
                    let before = gone.binary_search(&(at as usize)).err()?;
                    Some((hash, at - before as u32))
                })
                .collect();
            *key = Positions::build(std::mem::take(&mut key.columns), &left);
        }
    }
}
