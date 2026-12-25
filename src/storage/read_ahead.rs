//! Read-ahead for page chains, which are mostly laid out one page after another.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};

use super::page::PAGE_SIZE;

const MAX_PAGES: usize = 16;

/// The last run of pages read, which grows only while reads are sequential.
/// The owner must [`clear`](Self::clear) it before writing.
#[derive(Default)]
pub(super) struct ReadAhead {
    offset: u64,
    bytes: Vec<u8>,
}

impl ReadAhead {
    pub(super) fn clear(&mut self) {
        self.bytes.clear();
    }

    pub(super) fn read_page(&mut self, file: &File, offset: u64) -> io::Result<[u8; PAGE_SIZE]> {
        let buffered = offset
            .checked_sub(self.offset)
            .and_then(|at| self.bytes.get(at as usize..)?.first_chunk());

        if let Some(page) = buffered {
            return Ok(*page);
        }

        let last_pages = self.bytes.len() / PAGE_SIZE;
        let sequential = last_pages > 0 && offset == self.offset + self.bytes.len() as u64;
        let pages = if sequential {
            (last_pages * 2).min(MAX_PAGES)
        } else {
            1
        };

        self.bytes.clear();
        self.offset = offset;
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.take((pages * PAGE_SIZE) as u64)
            .read_to_end(&mut self.bytes)?;
        self.bytes
            .truncate(self.bytes.len() / PAGE_SIZE * PAGE_SIZE);

        self.bytes
            .first_chunk()
            .copied()
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file_of(pages: usize, extra: usize) -> File {
        let mut file = tempfile::tempfile().unwrap();

        for i in 0..pages {
            file.write_all(&[i as u8; PAGE_SIZE]).unwrap();
        }

        file.write_all(&vec![0xff; extra]).unwrap();
        file
    }

    fn read(ahead: &mut ReadAhead, file: &File, page: usize) -> io::Result<u8> {
        ahead
            .read_page(file, (page * PAGE_SIZE) as u64)
            .map(|p| p[PAGE_SIZE - 1])
    }

    #[test]
    fn any_order_of_reads_returns_the_right_pages() {
        let file = file_of(40, 0);
        let mut ahead = ReadAhead::default();
        let order = (0..40).chain([39, 5, 6, 7, 8, 4, 30, 31, 0]).chain(0..40);

        for page in order {
            assert_eq!(read(&mut ahead, &file, page).unwrap(), page as u8);
        }
    }

    #[test]
    fn only_sequential_reads_fetch_more_than_one_page() {
        let file = file_of(40, 0);
        let mut ahead = ReadAhead::default();
        let mut fetched = |page| {
            read(&mut ahead, &file, page).unwrap();
            ahead.bytes.len() / PAGE_SIZE
        };

        assert_eq!(
            [0, 1, 2, 3, 7, 20, 21].map(&mut fetched),
            [1, 2, 2, 4, 8, 1, 2]
        );
    }

    #[test]
    fn a_partial_last_page_is_an_error_only_when_read() {
        let file = file_of(3, 100);
        let mut ahead = ReadAhead::default();

        for page in 0..3 {
            assert_eq!(read(&mut ahead, &file, page).unwrap(), page as u8);
        }

        assert!(read(&mut ahead, &file, 3).is_err());
        assert!(read(&mut ahead, &file, 9).is_err());
    }
}
