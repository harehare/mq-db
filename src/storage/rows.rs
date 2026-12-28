//! The rows of a custom table, shared between versions of it.

use std::ops::Index;
use std::sync::{Arc, OnceLock};

use super::catalog::TableIndex;
use super::codec::Cell;
use super::key_index::{KeyGroups, KeyIndex};
use super::ordered_index::{Bound, OrderedIndexes};
use crate::sql::Value;

/// Rows per chunk; also what appending to a shared table copies at most (as
/// pointers, not cells).
const CHUNK_ROWS: usize = 1024;

/// Rows that are cheap to clone and to append to: a clone shares every row.
#[derive(Clone, Default)]
pub(crate) struct Rows {
    /// All but the last hold [`CHUNK_ROWS`] rows, and none is empty.
    chunks: Vec<Arc<Vec<Arc<Vec<Cell>>>>>,
    /// Finds rows by their `UNIQUE` keys. Built on first use, then kept up to date
    /// by every change.
    keys: OnceLock<Arc<KeyIndex>>,
    /// The same for the indexes of the table.
    indexes: OnceLock<Arc<KeyIndex>>,
    /// Built on demand and dropped by every change, unlike the two above.
    ordered: OnceLock<Arc<OrderedIndexes>>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.chunks
            .last()
            .map_or(0, |last| (self.chunks.len() - 1) * CHUNK_ROWS + last.len())
    }

    /// Both indexes, as far as they are built.
    fn built(&mut self) -> impl Iterator<Item = &mut KeyIndex> {
        [self.keys.get_mut(), self.indexes.get_mut()]
            .into_iter()
            .flatten()
            .map(Arc::make_mut)
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn push(&mut self, row: impl Into<Arc<Vec<Cell>>>) {
        self.ordered = OnceLock::new();
        let row = row.into();
        let at = self.len();

        for index in self.built() {
            index.add(at, &row);
        }

        match self.chunks.last_mut() {
            Some(last) if last.len() < CHUNK_ROWS => Arc::make_mut(last).push(row),
            _ => self.chunks.push(Arc::new(vec![row])),
        }
    }

    /// Replaces the row at `at`.
    pub fn set(&mut self, at: usize, row: Vec<Cell>) {
        self.ordered = OnceLock::new();
        let old = Arc::clone(&self[at]);

        for index in self.built() {
            index.replace(at, &old, &row);
        }

        Arc::make_mut(&mut self.chunks[at / CHUNK_ROWS])[at % CHUNK_ROWS] = Arc::new(row);
    }

    /// Removes the rows at `gone`, which is sorted; those after them move up.
    pub fn remove(&mut self, gone: &[usize]) {
        let Some(&first) = gone.first() else {
            return;
        };
        let mut left = Self {
            chunks: self.chunks[..first / CHUNK_ROWS].to_vec(),
            ..Self::default()
        };
        let mut gone_rows = gone.iter().peekable();

        for at in left.len()..self.len() {
            if gone_rows.next_if_eq(&&at).is_none() {
                left.push(Arc::clone(&self[at]));
            }
        }

        for index in self.built() {
            index.remove(gone);
        }

        left.keys = std::mem::take(&mut self.keys);
        left.indexes = std::mem::take(&mut self.indexes);

        *self = left;
    }

    /// `groups` must be the same in every call for the same table.
    fn keys(&self, groups: &KeyGroups) -> &KeyIndex {
        self.keys.get_or_init(|| {
            let groups: Vec<&[usize]> = groups.iter().map(Vec::as_slice).collect();
            Arc::new(KeyIndex::build(&groups, self.iter()))
        })
    }

    /// `indexes` must be the same in every call for the same table, unless
    /// [`forget_indexes`](Self::forget_indexes) comes between.
    fn indexes(&self, indexes: &[TableIndex]) -> &KeyIndex {
        self.indexes.get_or_init(|| {
            let groups: Vec<&[usize]> = indexes.iter().map(|i| i.columns.as_slice()).collect();
            Arc::new(KeyIndex::build(&groups, self.iter()))
        })
    }

    /// To be called when the table gets or loses an index or a key.
    pub fn forget_indexes(&mut self) {
        self.keys = OnceLock::new();
        self.indexes = OnceLock::new();
    }

    /// Like [`candidates`](Self::candidates), by `indexes[at]`.
    pub fn indexed(
        &self,
        indexes: &[TableIndex],
        at: usize,
        values: &[Value],
    ) -> impl Iterator<Item = usize> + '_ {
        self.indexes(indexes).like_values(at, values)
    }

    /// How many rows [`indexed`](Self::indexed) gives.
    pub fn count_indexed(&self, indexes: &[TableIndex], at: usize, values: &[Value]) -> usize {
        self.indexes(indexes).count(at, values)
    }

    /// Positions of the rows whose `column` can be within `bounds`; see
    /// [`OrderedIndexes::lookup`]. `value` reads that column of a row.
    pub fn in_range(
        &self,
        column: usize,
        bounds: &[Bound],
        most: usize,
        value: impl Fn(&[Cell]) -> Value,
    ) -> Option<Vec<usize>> {
        self.ordered.get_or_init(Arc::default).lookup(
            column,
            bounds,
            most,
            self.iter().map(|row| value(row)),
        )
    }

    /// Positions of the rows with the same cells as `row` in the key `groups[group]`.
    /// `NULL`s are distinct from each other, so a key holding one has none.
    pub fn holders<'a>(
        &'a self,
        groups: &'a KeyGroups,
        group: usize,
        row: &'a [Cell],
    ) -> impl Iterator<Item = usize> + 'a {
        self.keys(groups)
            .like_row(group, row)
            .filter(move |&at| groups[group].iter().all(|&c| self[at][c] == row[c]))
    }

    /// Positions of all rows whose key `groups[group]` equals `values` as SQL `=` has
    /// it, and maybe of others.
    pub fn candidates(
        &self,
        groups: &KeyGroups,
        group: usize,
        values: &[Value],
    ) -> impl Iterator<Item = usize> + '_ {
        self.keys(groups).like_values(group, values)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Vec<Cell>>> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }
}

impl Index<usize> for Rows {
    type Output = Arc<Vec<Cell>>;

    fn index(&self, i: usize) -> &Self::Output {
        &self.chunks[i / CHUNK_ROWS][i % CHUNK_ROWS]
    }
}

impl<R: Into<Arc<Vec<Cell>>>> Extend<R> for Rows {
    fn extend<I: IntoIterator<Item = R>>(&mut self, rows: I) {
        for row in rows {
            self.push(row);
        }
    }
}

impl<R: Into<Arc<Vec<Cell>>>> FromIterator<R> for Rows {
    fn from_iter<I: IntoIterator<Item = R>>(rows: I) -> Self {
        let mut out = Self::default();
        out.extend(rows);
        out
    }
}

impl From<Vec<Vec<Cell>>> for Rows {
    fn from(rows: Vec<Vec<Cell>>) -> Self {
        rows.into_iter().collect()
    }
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
impl<T: AsRef<[Cell]>, const N: usize> PartialEq<[T; N]> for Rows {
    fn eq(&self, other: &[T; N]) -> bool {
        self.len() == N && self.iter().zip(other).all(|(a, b)| ***a == *b.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: usize) -> Vec<Cell> {
        vec![Some(i.to_string().into())]
    }

    #[rstest::rstest]
    fn rows_keep_their_order_and_positions(#[values(0, 1, 1023, 1024, 1025, 2048, 3000)] n: usize) {
        let rows: Rows = (0..n).map(row).collect();
        assert_eq!(rows.len(), n);
        assert_eq!(rows.is_empty(), n == 0);
        assert!(rows.iter().enumerate().all(|(i, r)| **r == row(i)));
        assert!((0..n).all(|i| *rows[i] == row(i)));
    }

    /// Checks the index kept through changes against one built from scratch.
    fn assert_indexed(rows: &Rows, groups: &KeyGroups) {
        let fresh: Rows = rows.iter().cloned().collect();

        for row in rows.iter() {
            for group in 0..groups.len() {
                let mut kept: Vec<_> = rows.holders(groups, group, row).collect();
                let mut built: Vec<_> = fresh.holders(groups, group, row).collect();
                kept.sort_unstable();
                built.sort_unstable();
                assert_eq!(kept, built);
            }
        }
    }

    #[test]
    fn the_key_index_follows_every_change() {
        let groups = [vec![0], vec![1, 0]];
        let cells = |i: usize| {
            vec![
                Some(i.to_string().into()),
                (!i.is_multiple_of(7)).then(|| (i % 5).to_string().into()),
            ]
        };
        let old: Rows = (0..3000).map(cells).collect();
        assert_eq!(
            old.holders(&groups, 0, &cells(1234)).collect::<Vec<_>>(),
            [1234]
        );
        assert_eq!(old.holders(&groups, 1, &cells(1234)).count(), 1);
        assert_eq!(old.holders(&groups, 1, &cells(7)).count(), 0);

        let mut new = old.clone();
        new.extend((3000..6000).map(cells));
        new.set(10, cells(9999));
        new.set(11, cells(12));
        new.remove(&[0, 12, 1500, 5999]);
        assert_eq!(new.len(), 5996);
        assert_eq!(
            new.holders(&groups, 0, &cells(9999)).collect::<Vec<_>>(),
            [9]
        );
        assert_eq!(new.holders(&groups, 0, &cells(10)).count(), 0);
        assert_eq!(
            new.holders(&groups, 0, &cells(5998)).collect::<Vec<_>>(),
            [5995]
        );
        assert_indexed(&new, &groups);

        assert_eq!(old.len(), 3000);
        assert_indexed(&old, &groups);
    }

    #[test]
    fn the_key_index_splits_as_it_grows() {
        let groups = [vec![0]];
        let mut rows: Rows = (0..10).map(row).collect();
        assert_eq!(rows.holders(&groups, 0, &row(3)).count(), 1);
        rows.extend((10..20_000).map(row));
        assert!((0..20_000).all(|i| rows.holders(&groups, 0, &row(i)).eq([i])));
    }

    /// Most rows have one of a few keys, which then fill many leaves.
    #[test]
    fn an_index_follows_changes_to_repeated_keys() {
        let indexes = [TableIndex {
            unique: false,
            name: "i".into(),
            columns: vec![0],
        }];
        let cells = |key: usize| vec![(key != 9).then(|| key.to_string().into())];
        let find = |rows: &Rows, key: usize| -> Vec<usize> {
            let value = [Value::str(key.to_string())];
            let found: Vec<_> = rows.indexed(&indexes, 0, &value).collect();
            assert_eq!(rows.count_indexed(&indexes, 0, &value), found.len());
            found
        };
        let mut model: Vec<usize> = (0..10_000).map(|i| [0, 0, 0, 1, 2][i % 5]).collect();
        let mut rows: Rows = model.iter().map(|k| cells(*k)).collect();
        let old = rows.clone();
        assert_eq!(find(&rows, 0).len(), 6000);
        find(&old, 0);
        let mut seed = 5usize;

        for step in 0..12_000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7fff_ffff;
            let (at, key) = ((seed >> 8) % model.len(), [0, 1, 2, 9][(seed >> 4) % 4]);

            match step % 4 {
                0 => {
                    model.push(key);
                    rows.push(cells(key));
                }
                _ if step % 3000 == 1 => {
                    let gone: Vec<usize> = (at..model.len()).step_by(3).collect();
                    for &g in gone.iter().rev() {
                        model.remove(g);
                    }

                    rows.remove(&gone);
                }
                _ => {
                    model[at] = key;
                    rows.set(at, cells(key));
                }
            }
        }

        // Empties whole leaves, then fills them again.
        for key in [1, 2] {
            for (at, held) in model.iter_mut().enumerate() {
                *held = key;
                rows.set(at, cells(key));
            }

            for key in 0..4 {
                let expected: Vec<_> = (0..model.len()).filter(|&i| model[i] == key).collect();
                assert_eq!(find(&rows, key), expected);
            }
        }

        assert_eq!(find(&old, 0).len(), 6000);
        rows.remove(&(0..model.len()).collect::<Vec<_>>());
        assert!(find(&rows, 2).is_empty());
        rows.push(cells(2));
        assert_eq!(find(&rows, 2), [0]);
    }

    #[test]
    fn appending_leaves_a_clone_alone_and_shares_the_rest() {
        let old: Rows = (0..1500).map(row).collect();
        let mut new = old.clone();
        new.push(row(1500));
        assert_eq!((old.len(), new.len()), (1500, 1501));
        assert!(Arc::ptr_eq(&old.chunks[0], &new.chunks[0]));
        assert!(Arc::ptr_eq(&old[1499], &new[1499]));
    }
}
