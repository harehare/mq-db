//! Finds the rows of a custom table by its `UNIQUE` columns.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use super::codec::Cell;
use crate::sql::{Value, hash_key_text, hash_key_value};

/// Entries per shard when built, and so about how many a change copies.
const SHARD_ENTRIES: usize = 512;
/// Entries per shard on average that make the index split again.
const MAX_SHARD_ENTRIES: usize = 2048;

/// The key columns, by position, of each `UNIQUE` group of a table.
pub(crate) type KeyGroups = [Vec<usize>];

/// `(hash, position)` of every row without a `NULL` in the key. Equal hashes only
/// suggest equal keys.
type Entry = (u64, u32);

/// One key. A clone shares its shards until they change.
#[derive(Clone)]
struct Positions {
    columns: Vec<usize>,
    /// A power of two of them, each sorted, picked by the low bits of the hash.
    shards: Vec<Arc<Vec<Entry>>>,
    len: usize,
}

/// An index on every `UNIQUE` group of a table.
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
    fn build(columns: Vec<usize>, entries: Vec<Entry>) -> Self {
        let len = entries.len();
        let count = (len / SHARD_ENTRIES).next_power_of_two();
        let mut shards = vec![Vec::new(); count];

        for entry in entries {
            shards[entry.0 as usize & (count - 1)].push(entry);
        }

        for shard in &mut shards {
            shard.sort_unstable();
        }

        Self {
            columns,
            shards: shards.into_iter().map(Arc::new).collect(),
            len,
        }
    }

    fn shard_of(&self, hash: u64) -> usize {
        hash as usize & (self.shards.len() - 1)
    }

    fn with_hash(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let shard = &self.shards[self.shard_of(hash)];
        let start = shard.partition_point(|e| e.0 < hash);

        shard[start..]
            .iter()
            .take_while(move |e| e.0 == hash)
            .map(|e| e.1 as usize)
    }

    fn add(&mut self, entry: Entry) {
        if self.len >= self.shards.len() * MAX_SHARD_ENTRIES {
            let entries = self.shards.iter().flat_map(|s| s.iter().copied()).collect();
            *self = Self::build(std::mem::take(&mut self.columns), entries);
        }

        let at = self.shard_of(entry.0);
        let shard = Arc::make_mut(&mut self.shards[at]);

        if let Err(i) = shard.binary_search(&entry) {
            shard.insert(i, entry);
            self.len += 1;
        }
    }

    fn remove(&mut self, entry: Entry) {
        let at = self.shard_of(entry.0);

        if let Ok(i) = self.shards[at].binary_search(&entry) {
            Arc::make_mut(&mut self.shards[at]).remove(i);
            self.len -= 1;
        }
    }
}

impl KeyIndex {
    pub(super) fn build<'a>(
        groups: &KeyGroups,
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
                .map(|(columns, entries)| Positions::build(columns.clone(), entries))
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

    /// Rows whose key in `group` may equal `values`; none if one is `NULL`.
    pub(super) fn like_values(
        &self,
        group: usize,
        values: &[Value],
    ) -> impl Iterator<Item = usize> + '_ {
        let mut state = self.hasher.build_hasher();
        let hash = values
            .iter()
            .all(|v| hash_key_value(v, &mut state))
            .then(|| std::hash::Hasher::finish(&state));

        hash.into_iter()
            .flat_map(move |h| self.keys[group].with_hash(h))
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
            key.len = 0;

            for shard in &mut key.shards {
                let left: Vec<Entry> = shard
                    .iter()
                    .filter_map(|&(hash, at)| {
                        let before = gone.binary_search(&(at as usize)).err()?;
                        Some((hash, at - before as u32))
                    })
                    .collect();
                key.len += left.len();
                *shard = Arc::new(left);
            }
        }
    }
}
