//! The rows of a custom table, shared between versions of it.

use std::ops::Index;
use std::sync::Arc;

use super::codec::Cell;

/// Rows per chunk; also what appending to a shared table copies at most (as
/// pointers, not cells).
const CHUNK_ROWS: usize = 1024;

/// Rows that are cheap to clone and to append to: a clone shares every row.
#[derive(Clone, Default)]
pub(crate) struct Rows {
    /// All but the last hold [`CHUNK_ROWS`] rows, and none is empty.
    chunks: Vec<Arc<Vec<Arc<Vec<Cell>>>>>,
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
        match self.chunks.last_mut() {
            Some(last) if last.len() < CHUNK_ROWS => Arc::make_mut(last).push(row.into()),
            _ => self.chunks.push(Arc::new(vec![row.into()])),
        }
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
