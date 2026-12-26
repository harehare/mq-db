//! Document records: a document's blocks and its index, packed back to back
//! into shared pages so that a small document doesn't take a page of its own.

use crate::{
    MqdbError, Storage,
    storage::page::{
        PAGE_BODY_SIZE, PAGE_HEADER_SIZE, PageHeader, PageId, PageType, make_page,
        parse_page_header,
    },
};

/// Where a document's blocks or index are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobRef {
    /// A page chain of its own, as written up to format v9.
    Chain(PageId),
    /// `len` bytes from `offset` in the body of `page`, continued on the pages it links to.
    Packed { page: PageId, offset: u16, len: u32 },
}

impl BlobRef {
    /// The page the bytes start on.
    pub const fn first_page(self) -> PageId {
        match self {
            Self::Chain(page) | Self::Packed { page, .. } => page,
        }
    }
}

/// The page records are being added to, held in memory until it is full or committed.
///
/// Its contents reach the redo log only once: replaying an earlier image over a
/// committed page would expose it half-filled to readers until the later one.
pub(crate) struct OpenPage {
    id: PageId,
    body: Vec<u8>,
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

impl Storage {
    /// Appends `bytes` after the previous record. A failed page write can lose
    /// earlier records, so it closes this handle.
    pub(crate) fn write_packed(&mut self, bytes: &[u8]) -> Result<BlobRef, MqdbError> {
        let len = u32::try_from(bytes.len()).map_err(|_| invalid_data("record is too large"))?;
        self.append_record(bytes, len)
            .inspect_err(|_| self.must_reopen = true)
    }

    fn append_record(&mut self, bytes: &[u8], len: u32) -> Result<BlobRef, MqdbError> {
        let mut open = match self.open_page.take() {
            Some(open) if open.body.len() < PAGE_BODY_SIZE => open,
            Some(full) => {
                self.write_open_page(&full, None)?;
                self.new_open_page()?
            }
            None => self.new_open_page()?,
        };
        let start = BlobRef::Packed {
            page: open.id,
            offset: open.body.len() as u16,
            len,
        };
        let mut rest = bytes;

        loop {
            let (now, later) = rest.split_at(rest.len().min(PAGE_BODY_SIZE - open.body.len()));
            open.body.extend_from_slice(now);
            rest = later;

            if rest.is_empty() {
                break;
            }

            let next = self.new_open_page()?;
            self.write_open_page(&open, Some(next.id))?;
            open = next;
        }

        self.open_page = Some(open);
        Ok(start)
    }

    /// Writes out the records still held in memory. Later ones start a new page.
    pub(crate) fn flush_records(&mut self) -> Result<(), MqdbError> {
        match self.open_page.take() {
            Some(open) => self
                .write_open_page(&open, None)
                .inspect_err(|_| self.must_reopen = true),
            None => Ok(()),
        }
    }

    pub(crate) fn read_packed(
        &mut self,
        page: PageId,
        offset: u16,
        len: u32,
    ) -> Result<Vec<u8>, MqdbError> {
        let len = len as usize;
        let mut at = usize::from(offset);

        // Bounds the allocation and the walk when the catalog is damaged.
        if at >= PAGE_BODY_SIZE || len > self.num_pages() as usize * PAGE_BODY_SIZE {
            return Err(invalid_data(format!(
                "record of {len} bytes at offset {offset} does not fit the store"
            )));
        }

        let mut bytes = Vec::with_capacity(len);
        let mut page_id = page;

        loop {
            let page = match &self.open_page {
                Some(open) if open.id == page_id => {
                    make_page(PageType::Packed, open.id, None, &open.body)
                }
                _ => self.page_file.read_page(page_id)?,
            };
            let PageHeader {
                page_type,
                page_id: stored_page_id,
                next_page,
                ..
            } = parse_page_header(&page);

            if page_type != PageType::Packed {
                return Err(invalid_data(format!(
                    "unexpected page type {page_type} in record; expected {}",
                    PageType::Packed
                )));
            }

            if stored_page_id != page_id {
                return Err(invalid_data(format!(
                    "record page header mismatch: expected {page_id}, found {stored_page_id}"
                )));
            }

            let body = &page[PAGE_HEADER_SIZE + at..];
            bytes.extend_from_slice(&body[..body.len().min(len - bytes.len())]);

            if bytes.len() == len {
                return Ok(bytes);
            }

            page_id = next_page.ok_or_else(|| invalid_data("record ends before its length"))?;
            at = 0;
        }
    }

    /// Takes the next page of the file, so later appends can't claim its id.
    fn new_open_page(&mut self) -> Result<OpenPage, MqdbError> {
        #[cfg(test)]
        self.injected_record_failure()?;
        let id = PageId::new(self.num_pages());
        // Not logged: the page is logged with its contents, once they are known.
        self.page_file
            .append_page_unlogged(&make_page(PageType::Packed, id, None, &[]))?;
        Ok(OpenPage {
            id,
            body: Vec::with_capacity(PAGE_BODY_SIZE),
        })
    }

    #[cfg(test)]
    fn injected_record_failure(&mut self) -> Result<(), MqdbError> {
        match self.fail_record_io_after.take() {
            Some(0) => Err(std::io::Error::other("injected record page failure").into()),
            left => {
                self.fail_record_io_after = left.map(|n| n - 1);
                Ok(())
            }
        }
    }

    fn write_open_page(&mut self, open: &OpenPage, next: Option<PageId>) -> Result<(), MqdbError> {
        #[cfg(test)]
        self.injected_record_failure()?;
        let page = make_page(PageType::Packed, open.id, next, &open.body);
        self.page_file.write_page(open.id, &page)
    }
}
