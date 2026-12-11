use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use crate::error::MqdbError;
use crate::fsio;

pub const PAGE_SIZE: usize = 8192;
pub const PAGE_HEADER_SIZE: usize = 16;
pub const PAGE_BODY_SIZE: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

pub const PAGE_TYPE_FREE: u32 = 0;
pub(crate) const PAGE_TYPE_FILE_HEADER: u32 = 1;
pub(crate) const PAGE_TYPE_CATALOG: u32 = 2;
pub(crate) const PAGE_TYPE_BLOCK_DATA: u32 = 3;
pub(crate) const PAGE_TYPE_OVERFLOW: u32 = 4;
pub(crate) const PAGE_TYPE_INDEX: u32 = 5;
pub(crate) const PAGE_TYPE_TABLE_DATA: u32 = 6;
/// Head of a custom table's segment directory.
pub(crate) const PAGE_TYPE_TABLE_DIR: u32 = 7;

const FILE_MAGIC: u32 = 0x4D51_4442;
// v7 adds the persisted tokenizer tag; a v6 reader ignores it and always
// queries as Word, so it must not accept a Bigram/Trigram store as v6.
// v8 replaces the mutable catalog head with a copy-on-write catalog rooted
// from one of two alternating superblocks.  This is deliberately a format
// bump: a v7 reader would otherwise mistake a superblock for catalog data.
// v9 adds segmented catalogs (a root that references document segments). A v8
// reader would take the segment marker for an inline entry count, so segmented
// roots are only written under v9; v8 stores stay readable and are rewritten
// by migration before any write.
pub const FILE_VERSION: u32 = 9;
const LEGACY_VERSIONS: &[u32] = &[4, 5, 6, 7, 8];
/// First version whose commit record is a superblock rather than page 0/1.
pub(crate) const SUPERBLOCK_VERSION: u32 = 8;
const CATALOG_START_PAGE: u32 = 1;

/// File-format versions this build can open (the current one and the older
/// ones it still recognises).
pub fn readable_versions() -> Vec<u32> {
    let mut v = LEGACY_VERSIONS.to_vec();
    v.push(FILE_VERSION);
    v
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

fn file_header_body(num_pages: u32) -> [u8; PAGE_BODY_SIZE] {
    let mut body = [0u8; PAGE_BODY_SIZE];
    body[0..4].copy_from_slice(&FILE_MAGIC.to_le_bytes());
    body[4..8].copy_from_slice(&FILE_VERSION.to_le_bytes());
    body[8..12].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    body[12..16].copy_from_slice(&num_pages.to_le_bytes());
    body[16..20].copy_from_slice(&CATALOG_START_PAGE.to_le_bytes());
    body
}

pub fn compute_checksum(page: &[u8; PAGE_SIZE]) -> u32 {
    let mut checksum = 0u32;
    for byte in &page[0..4] {
        checksum = checksum.wrapping_add(u32::from(*byte));
    }
    for byte in &page[8..PAGE_SIZE] {
        checksum = checksum.wrapping_add(u32::from(*byte));
    }
    checksum
}

pub fn verify_checksum(page: &[u8; PAGE_SIZE]) -> bool {
    let (_, checksum, _, _) = parse_page_header(page);
    checksum == compute_checksum(page)
}

pub fn parse_page_header(page: &[u8; PAGE_SIZE]) -> (u32, u32, u32, u32) {
    let page_type = u32::from_le_bytes(page[0..4].try_into().expect("page type slice"));
    let checksum = u32::from_le_bytes(page[4..8].try_into().expect("checksum slice"));
    let page_id = u32::from_le_bytes(page[8..12].try_into().expect("page id slice"));
    let next_page = u32::from_le_bytes(page[12..16].try_into().expect("next page slice"));
    (page_type, checksum, page_id, next_page)
}

pub fn make_page(page_type: u32, page_id: u32, next_page: u32, body: &[u8]) -> [u8; PAGE_SIZE] {
    let mut page = [0u8; PAGE_SIZE];
    page[0..4].copy_from_slice(&page_type.to_le_bytes());
    page[8..12].copy_from_slice(&page_id.to_le_bytes());
    page[12..16].copy_from_slice(&next_page.to_le_bytes());

    let copy_len = body.len().min(PAGE_BODY_SIZE);
    page[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + copy_len].copy_from_slice(&body[..copy_len]);

    let checksum = compute_checksum(&page);
    page[4..8].copy_from_slice(&checksum.to_le_bytes());
    page
}

pub struct PageFile {
    file: File,
    pub num_pages: u32,
    /// `true` if `num_pages` has advanced since the header page was last
    /// written to disk.  v8 deliberately never rewrites the header during a
    /// commit; the physical file length is authoritative and the selected
    /// superblock bounds the committed logical file.
    header_dirty: bool,
    /// File-format version read from the header. `FILE_VERSION` for files
    /// created by this build; an older value if `open` accepted a legacy
    /// version (see `LEGACY_VERSIONS`).
    pub version: u32,
    /// Redo log every page write is copied to, when the store has one.
    wal: Option<crate::wal::Writer>,
}

impl PageFile {
    pub fn create(path: &Path) -> Result<Self, MqdbError> {
        let file = fsio::open(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true),
            path,
        )?;
        let mut page_file = Self {
            file,
            num_pages: 1,
            header_dirty: false,
            version: FILE_VERSION,
            wal: None,
        };
        page_file.write_file_header()?;
        Ok(page_file)
    }

    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with(path, true)
    }

    /// Opens without write access, for inspecting a file on a read-only mount.
    /// Writing through the result fails at the OS level.
    pub fn open_read_only(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with(path, false)
    }

    fn open_with(path: &Path, writable: bool) -> Result<Self, MqdbError> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let mut page = [0u8; PAGE_SIZE];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut page)?;

        if !verify_checksum(&page) {
            return Err(invalid_data("invalid file header checksum"));
        }

        let (page_type, _, page_id, _) = parse_page_header(&page);
        if page_type != PAGE_TYPE_FILE_HEADER || page_id != 0 {
            return Err(invalid_data("page 0 is not a valid file header page"));
        }

        let body = &page[PAGE_HEADER_SIZE..];
        let magic = u32::from_le_bytes(body[0..4].try_into().expect("magic slice"));
        let version = u32::from_le_bytes(body[4..8].try_into().expect("version slice"));
        let page_size = u32::from_le_bytes(body[8..12].try_into().expect("page size slice"));
        let num_pages = u32::from_le_bytes(body[12..16].try_into().expect("num pages slice"));
        let catalog_start = u32::from_le_bytes(body[16..20].try_into().expect("catalog slice"));

        if magic != FILE_MAGIC {
            return Err(invalid_data("invalid MQDB magic number"));
        }
        if version != FILE_VERSION && !LEGACY_VERSIONS.contains(&version) {
            return Err(invalid_data(format!(
                "unsupported file version {version} (expected {FILE_VERSION}); run `mq-db index` to recreate the store"
            )));
        }
        if page_size != PAGE_SIZE as u32 {
            return Err(invalid_data(format!("unsupported page size: {page_size}")));
        }
        if catalog_start != CATALOG_START_PAGE {
            return Err(invalid_data(format!(
                "unexpected catalog start page: {catalog_start}"
            )));
        }
        if num_pages == 0 {
            return Err(invalid_data("invalid page count 0 in file header"));
        }

        let file_len = file.metadata()?.len();
        // v8's mutable catalog head doesn't depend on the file ending on a
        // page boundary; a concurrent append can leave a partial tail page
        // that a lock-free `open_read_only` would otherwise wrongly reject,
        // even though the committed superblock never references it. Legacy
        // formats' catalog protocol does depend on that boundary.
        if version < SUPERBLOCK_VERSION && file_len % PAGE_SIZE as u64 != 0 {
            return Err(invalid_data(
                "database file size is not aligned to page size",
            ));
        }
        if file_len < u64::from(num_pages) * PAGE_SIZE as u64 {
            return Err(invalid_data(
                "database file is shorter than file header page count",
            ));
        }

        // A v8 crash can leave unreachable pages after the last committed
        // superblock, so use physical length to inspect and recover the
        // newest valid root. Floor division also drops any partial tail
        // page left by a concurrent in-flight append.
        let physical_pages = u32::try_from(file_len / PAGE_SIZE as u64)
            .map_err(|_| invalid_data("database file has too many pages"))?;
        Ok(Self {
            file,
            // The physical length is also a safe upper bound for legacy
            // files.  Their catalog root remains page 1, while this permits
            // v8 recovery even when a deliberately downgraded header is
            // inspected by migration tooling.
            num_pages: physical_pages,
            header_dirty: false,
            version,
            wal: None,
        })
    }

    pub fn read_page(&mut self, page_id: u32) -> Result<[u8; PAGE_SIZE], MqdbError> {
        if page_id >= self.num_pages {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }

        let mut page = [0u8; PAGE_SIZE];
        self.file
            .seek(SeekFrom::Start(u64::from(page_id) * PAGE_SIZE as u64))?;
        self.file.read_exact(&mut page)?;

        if !verify_checksum(&page) {
            return Err(invalid_data(format!(
                "checksum mismatch for page {page_id}"
            )));
        }

        let (_, _, stored_page_id, _) = parse_page_header(&page);
        if stored_page_id != page_id {
            return Err(invalid_data(format!(
                "page header id mismatch: expected {page_id}, found {stored_page_id}"
            )));
        }

        Ok(page)
    }

    pub fn write_page(&mut self, page_id: u32, data: &[u8; PAGE_SIZE]) -> Result<(), MqdbError> {
        if page_id >= self.num_pages {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }
        if let Some(wal) = &mut self.wal {
            wal.log_page(page_id, data)?;
        }
        self.write_page_unlogged(page_id, data)
    }

    /// Writes a page without copying it to the redo log (the commit record
    /// carries the superblock itself).
    pub(crate) fn write_page_unlogged(
        &mut self,
        page_id: u32,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        if page_id >= self.num_pages {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }
        self.file
            .seek(SeekFrom::Start(u64::from(page_id) * PAGE_SIZE as u64))?;
        fsio::write_all(&self.file, data)?;
        Ok(())
    }

    pub fn append_page(&mut self, data: &[u8; PAGE_SIZE]) -> Result<u32, MqdbError> {
        let page_id = self.num_pages;
        if let Some(wal) = &mut self.wal {
            wal.log_page(page_id, data)?;
        }
        // Seek to the aligned logical end, not physical EOF: a crash can
        // leave a partial tail past `num_pages` (see `open`).
        self.file
            .seek(SeekFrom::Start(u64::from(page_id) * PAGE_SIZE as u64))?;
        fsio::write_all(&self.file, data)?;
        self.num_pages = self
            .num_pages
            .checked_add(1)
            .ok_or_else(|| invalid_data("page count overflow"))?;
        self.header_dirty = true;
        Ok(page_id)
    }

    /// Persists `num_pages` if it changed since the last write. Must run
    /// before the file is reopened from disk (see `Storage::flush_catalog`).
    pub fn sync_header(&mut self) -> Result<(), MqdbError> {
        if self.version >= SUPERBLOCK_VERSION {
            // The v8+ commit record is a superblock, not page 0.  Still make
            // the data durable for callers that use PageFile directly.
            fsio::sync_all(&self.file)?;
            return Ok(());
        }
        if self.header_dirty {
            self.write_file_header()?;
            self.header_dirty = false;
        }
        Ok(())
    }

    /// Writes a page at `page_id` even past the current end (growing the
    /// file), for replaying the redo log.
    pub(crate) fn redo_page(
        &mut self,
        page_id: u32,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        self.file
            .seek(SeekFrom::Start(u64::from(page_id) * PAGE_SIZE as u64))?;
        fsio::write_all(&self.file, data)?;
        self.num_pages = self.num_pages.max(page_id + 1);
        Ok(())
    }

    pub(crate) fn attach_wal(&mut self, wal: crate::wal::Writer) {
        self.wal = Some(wal);
    }

    pub(crate) fn wal_header(&self) -> Option<crate::wal::Header> {
        self.wal.as_ref().map(|w| w.header)
    }

    /// Logs the commit that is about to be published and syncs the log, so
    /// the commit is durable before the store file's superblock changes.
    pub(crate) fn wal_commit(
        &mut self,
        generation: u64,
        catalog_root: u32,
        slot: u32,
        superblock: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        if self.wal.is_none() {
            return Ok(());
        }
        let root_digest = crate::storage::catalog::catalog_fingerprint(self, catalog_root)?;
        let Some(wal) = &mut self.wal else {
            return Ok(());
        };
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        wal.commit(&crate::wal::Commit {
            generation,
            unix_millis: millis,
            committed_pages: self.num_pages,
            catalog_root,
            slot,
            root_digest,
            superblock: Box::new(*superblock),
        })
    }

    /// Durably flush appended data before publishing a new catalog root.
    pub fn sync_all(&self) -> Result<(), MqdbError> {
        fsio::sync_all(&self.file)?;
        Ok(())
    }

    fn write_file_header(&mut self) -> Result<(), MqdbError> {
        let body = file_header_body(self.num_pages);
        let page = make_page(PAGE_TYPE_FILE_HEADER, 0, 0, &body);
        self.file.seek(SeekFrom::Start(0))?;
        fsio::write_all(&self.file, &page)?;
        Ok(())
    }
}
