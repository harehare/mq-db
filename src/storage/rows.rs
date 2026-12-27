//! The rows of a custom table, shared between versions of it.

use std::ops::Index;
use std::sync::{Arc, OnceLock};

use super::codec::Cell;
use super::key_index::{KeyGroups, KeyIndex};
use crate::sql::Value;

/// Rows per chunk; also what appending to a shared table copies at most (as
/// pointers, not cells).
const CHUNK_ROWS: usize = 1024;

/// Rows that are cheap to clone and to append to: a clone shares every row.
#[derive(Clone, Default)]
pub(crate) struct Rows {
    /// All but the last hold [`CHUNK_ROWS`] rows, and none is empty.
    chunks: Vec<Arc<Vec<Arc<Vec<Cell>>>>>,
    /// Built on first use, then kept up to date by every change.
    keys: OnceLock<Arc<KeyIndex>>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.chunks
            .last()
            .map_or(0, |last| (self.chunks.len() - 1) * CHUNK_ROWS + last.len())
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn push(&mut self, row: impl Into<Arc<Vec<Cell>>>) {
        let row = row.into();
        let at = self.len();

        if let Some(keys) = self.keys.get_mut() {
            Arc::make_mut(keys).add(at, &row);
        }

        match self.chunks.last_mut() {
            Some(last) if last.len() < CHUNK_ROWS => Arc::make_mut(last).push(row),
            _ => self.chunks.push(Arc::new(vec![row])),
        }
    }

    /// Replaces the row at `at`.
    pub fn set(&mut self, at: usize, row: Vec<Cell>) {
        if let Some(keys) = self.keys.get_mut() {
            let old = &self.chunks[at / CHUNK_ROWS][at % CHUNK_ROWS];
            Arc::make_mut(keys).replace(at, old, &row);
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
            keys: OnceLock::new(),
        };
        let mut gone_rows = gone.iter().peekable();

        for at in left.len()..self.len() {
            if gone_rows.next_if_eq(&&at).is_none() {
                left.push(Arc::clone(&self[at]));
            }
        }

        if let Some(mut keys) = self.keys.take() {
            Arc::make_mut(&mut keys).remove(gone);
            left.keys = OnceLock::from(keys);
        }

        *self = left;
    }

    /// `groups` must be the same in every call for the same table.
    fn keys(&self, groups: &KeyGroups) -> &KeyIndex {
        self.keys
            .get_or_init(|| Arc::new(KeyIndex::build(groups, self.iter())))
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
        vec![Some(i.to_string())]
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
                Some(i.to_string()),
                (!i.is_multiple_of(7)).then(|| (i % 5).to_string()),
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
