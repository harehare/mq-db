//! The page file: a store is a sequence of [`PAGE_SIZE`]-byte pages, addressed by
//! [`PageId`] (page `n` starts at byte `n * PAGE_SIZE`). All integers are little-endian.
//!
//! ## Page
//!
//! ```text
//! offset  size  field
//!      0     4  page_type   (see PAGE_TYPE_*)
//!      4     4  checksum    sum of bytes 0..4 and 8..PAGE_SIZE; verified on every read
//!      8     4  page_id     the page's own id; a mismatch means a misplaced page
//!     12     4  next_page   next page of the chain, 0 = last
//!     16  8176  body       (PAGE_BODY_SIZE)
//! ```
//!
//! ## File layout
//!
//! ```text
//! page 0      file header (FILE_HEADER)
//! page 1, 2   superblocks A and B: commit records (see `storage::Superblock`)
//! page 3..    catalog, document, index and table pages, appended by commits;
//!             a commit never overwrites a page the previous commit refers to
//! ```
//!
//! Before format v8 page 1 was the catalog root and there were no superblocks.
//!
//! ## File header body (page 0)
//!
//! ```text
//! offset  size  field
//!      0     4  magic          FILE_MAGIC, 0x4D514442 ("MQDB" as a big-endian number)
//!      4     4  version        a FormatVersion
//!      8     4  page_size      must equal PAGE_SIZE
//!     12     4  num_pages      pages in the file (authoritative only before v8; later
//!                              the file length is)
//!     16     4  catalog_start  must equal CATALOG_START_PAGE
//!     20  ...   branch record  only in a branch, see [`BranchRecord`]
//! ```
//!
//! A page's chain is followed through `next_page`; `PageId::link` turns the stored
//! 0 into `None`.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use crate::error::MqdbError;
use crate::fsio;
use crate::storage::read_ahead::ReadAhead;
use crate::storage::wire::{Decoder, PutBytes};

pub const PAGE_SIZE: usize = 8192;
pub const PAGE_HEADER_SIZE: usize = 16;
/// Byte ranges of the page header fields, each a little-endian `u32`.
mod field {
    use std::ops::Range;

    pub const TYPE: Range<usize> = 0..4;
    pub const CHECKSUM: Range<usize> = 4..8;
    pub const PAGE_ID: Range<usize> = 8..12;
    pub const NEXT_PAGE: Range<usize> = 12..16;
}

pub const PAGE_BODY_SIZE: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

/// Position of a page in the file. Page 0 is the file header, so 0 is a real
/// id; "no page" is an `Option<PageId>`, stored on disk as 0 (see [`PageId::link`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(u32);

impl PageId {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    /// Whether this is a data page, not the header or a superblock.
    pub const fn is_data_page(self) -> bool {
        self.0 >= FIRST_DATA_PAGE
    }

    /// Whether this page lies inside a file of `num_pages` pages.
    pub const fn is_within(self, num_pages: u32) -> bool {
        self.0 < num_pages
    }

    /// A chain pointer as stored on disk: 0 ends the chain.
    pub const fn link(raw: u32) -> Option<Self> {
        if raw == 0 { None } else { Some(Self(raw)) }
    }

    pub const fn raw_link(link: Option<Self>) -> u32 {
        match link {
            Some(id) => id.0,
            None => 0,
        }
    }
}

impl std::fmt::Display for PageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Identifies a file's page layout. A branch records its base's, so it only
/// opens over the file it was made from. 0 marks a file from before branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Layout(u64);

impl Layout {
    /// Files written before branch support carry none.
    pub const NONE: Self = Self(0);

    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// A new random id for a file being created.
    pub fn fresh() -> Self {
        Self(crate::wal::new_timeline_id().get())
    }

    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// Commit counter: it rises by one with every commit, and the newest valid
/// superblock is the one with the highest.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(transparent)]
pub struct Generation(u64);

impl Generation {
    /// Before any commit: files older than the superblock format have no
    /// generation, and no valid superblock carries this one.
    pub const ZERO: Self = Self(0);
    /// The commit `create` writes.
    pub const FIRST: Self = Self(1);

    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Whether this is an even generation.
    pub const fn is_even(self) -> bool {
        self.0.is_multiple_of(2)
    }

    /// The generation after this one; `None` on overflow.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
}

impl std::fmt::Display for Generation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Fingerprint of a file's catalog. A superblock alone can repeat across
/// same-shaped files, so a log or branch is tied to this as well.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct CatalogDigest(u64);

impl CatalogDigest {
    /// What a file with no readable catalog fingerprints as.
    pub const NONE: Self = Self(0);

    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for CatalogDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// On-disk page kind (header bytes 0..4). A page read from disk can carry any
/// value, so those this build doesn't know are kept in [`Unknown`](Self::Unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageType {
    Free,
    FileHeader,
    Catalog,
    BlockData,
    Overflow,
    Index,
    TableData,
    /// Head of a custom table's segment directory. Earlier builds also wrote a
    /// commit record with this value, so it is accepted as a superblock when reading.
    TableDir,
    /// Commit record in page slot 1 or 2.
    Superblock,
    /// Document records back to back (see `storage::record`).
    Packed,
    Unknown(u32),
}

impl PageType {
    pub const fn raw(self) -> u32 {
        match self {
            Self::Free => 0,
            Self::FileHeader => 1,
            Self::Catalog => 2,
            Self::BlockData => 3,
            Self::Overflow => 4,
            Self::Index => 5,
            Self::TableData => 6,
            Self::TableDir => 7,
            Self::Superblock => 8,
            Self::Packed => 9,
            Self::Unknown(raw) => raw,
        }
    }

    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Self::Free,
            1 => Self::FileHeader,
            2 => Self::Catalog,
            3 => Self::BlockData,
            4 => Self::Overflow,
            5 => Self::Index,
            6 => Self::TableData,
            7 => Self::TableDir,
            8 => Self::Superblock,
            9 => Self::Packed,
            raw => Self::Unknown(raw),
        }
    }
}

impl std::fmt::Display for PageType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.raw().fmt(f)
    }
}

const FILE_MAGIC: u32 = 0x4D51_4442;
/// Version of the file format, from the file header. A version is bumped whenever
/// an older build could misread or rewrite the file, so each build opens only the
/// versions it knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum FormatVersion {
    V4 = 4,
    V5 = 5,
    V6 = 6,
    V7 = 7,
    /// Persisted tokenizer tag.
    V8 = 8,
    /// Segmented catalogs, table constraints and hashed content keys in secondary indexes.
    V9 = 9,
    /// Documents share pages.
    V10 = 10,
}

impl FormatVersion {
    /// What this build writes; every other readable version is migrated to it.
    pub const CURRENT: Self = Self::V10;

    const ALL: [Self; 7] = [
        Self::V4,
        Self::V5,
        Self::V6,
        Self::V7,
        Self::V8,
        Self::V9,
        Self::V10,
    ];

    pub const fn get(self) -> u32 {
        self as u32
    }

    /// `None` for a version this build cannot open.
    pub fn from_raw(raw: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.get() == raw)
    }

    /// Every version this build can open, oldest first.
    pub fn readable() -> [Self; 7] {
        Self::ALL
    }

    pub fn is_current(self) -> bool {
        self == Self::CURRENT
    }

    /// Whether page 0 may record a branch's base and a page-layout id.
    pub fn has_branches(self) -> bool {
        self >= Self::V9
    }

    /// Whether documents are stored as records in shared pages.
    pub fn has_packed_records(self) -> bool {
        self >= Self::V10
    }

    /// Whether stored secondary indexes can be read, rather than rebuilt from blocks.
    pub fn has_current_index(self) -> bool {
        self >= Self::V9
    }

    /// Whether commits are recorded in the two superblocks (page 1 and 2) rather
    /// than by rewriting page 0 and the catalog in place. Introduced with v8.
    pub fn has_superblocks(self) -> bool {
        self >= Self::V8
    }
}

impl std::fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

pub const FILE_VERSION: u32 = FormatVersion::CURRENT.get();
const CATALOG_START_PAGE: u32 = 1;

/// File-format versions this build can open (the current one and the older
/// ones it still recognises).
pub fn readable_versions() -> Vec<u32> {
    FormatVersion::readable().map(FormatVersion::get).to_vec()
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

/// Marks a header that records a branch's base (see [`BranchRecord`]).
const BRANCH_MAGIC: &[u8; 4] = b"MQBR";
/// Pages 0 to 2 are the header and the two superblocks; data starts here, and
/// a branch never shares the pages before it with its base.
const FIRST_DATA_PAGE: u32 = 3;

/// Where a branch's shared pages live: pages `3..pages` of its file are read
/// from `base`, which must still hold the catalog `digest` at `root` and carry
/// the page-layout id `layout`.
///
/// Stored in the file header body, after the fixed fields:
///
/// ```text
/// offset  size  field
///     20     4  magic   the bytes "MQBR" (BRANCH_MAGIC)
///     24     4  pages   the base's committed pages when the branch was made
///     28     4  root    catalog root in the base
///     32     8  digest  catalog fingerprint of the base at `root`
///     40     8  layout  page-layout id of the base
///     48     2  len     byte length of the path
///     50   len  base    path of the base store, UTF-8
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchRecord {
    pub base: PathBuf,
    pub pages: u32,
    pub root: PageId,
    pub digest: CatalogDigest,
    pub layout: Layout,
}

/// Where a file header keeps its page-layout id.
/// The page-layout id closes the header page: a `u64`.
const LAYOUT_LEN: usize = 8;
const LAYOUT_AT: usize = PAGE_BODY_SIZE - LAYOUT_LEN;
/// Longest chain of branches opened one through another.
const MAX_BRANCH_DEPTH: usize = 32;

impl BranchRecord {
    // Widths of the fields, in bytes.
    const PAGE_COUNT_LEN: usize = 4;
    const PAGE_ID_LEN: usize = 4;
    const DIGEST_LEN: usize = 8;
    const PATH_SIZE_LEN: usize = 2;

    /// A branch record before the base path: magic | pages | root | digest | layout | path_size
    const FIXED: usize = BRANCH_MAGIC.len()
        + Self::PAGE_COUNT_LEN
        + Self::PAGE_ID_LEN
        + Self::DIGEST_LEN
        + LAYOUT_LEN
        + Self::PATH_SIZE_LEN;

    /// The record as it follows the [`FileHeader`] in page 0's body.
    fn encode(&self) -> Result<Vec<u8>, MqdbError> {
        let path = self
            .base
            .to_str()
            .ok_or_else(|| invalid_data("the base path of a branch must be valid UTF-8"))?
            .as_bytes();
        let len = u16::try_from(path.len())
            .ok()
            .filter(|l| FileHeader::LEN + BranchRecord::FIXED + usize::from(*l) <= LAYOUT_AT)
            .ok_or_else(|| invalid_data("the base path of a branch is too long"))?;
        let mut out = Vec::with_capacity(BranchRecord::FIXED + path.len());
        out.put_magic(BRANCH_MAGIC);
        out.put_u32(self.pages);
        out.put_page(self.root);
        out.put_digest(self.digest);
        out.put_u64(self.layout.get());
        out.put_u16(len);
        out.extend_from_slice(path);
        Ok(out)
    }

    /// `None` when the body has no branch record after its [`FileHeader`].
    fn decode(body: &[u8]) -> Result<Option<Self>, MqdbError> {
        let damaged = || invalid_data("the branch record in the file header is damaged");
        let mut d = Decoder::new(&body[FileHeader::LEN..LAYOUT_AT]);

        if !d.read_magic(BRANCH_MAGIC)? {
            return Ok(None);
        }

        let pages = d.read_u32().map_err(|_| damaged())?;
        let root = d.read_page().map_err(|_| damaged())?;
        let digest = d.read_digest().map_err(|_| damaged())?;
        let layout = Layout::new(d.read_u64().map_err(|_| damaged())?);
        let len = usize::from(d.read_u16().map_err(|_| damaged())?);
        let path = d
            .read_bytes(len)
            .ok()
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(damaged)?;
        let record = Self {
            base: PathBuf::from(path),
            pages,
            root,
            digest,
            layout,
        };
        if record.pages <= FIRST_DATA_PAGE || !record.root.is_data_page() {
            return Err(damaged());
        }

        Ok(Some(record))
    }
}

/// The fixed start of page 0's body, laid out in the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileHeader {
    magic: u32,
    /// Raw, so an unknown version can be reported rather than refused as damage.
    version: u32,
    page_size: u32,
    num_pages: u32,
    catalog_start: u32,
}

impl FileHeader {
    // Widths of the fields, in bytes.
    const MAGIC_LEN: usize = 4;
    const VERSION_LEN: usize = 4;
    const PAGE_SIZE_LEN: usize = 4;
    const NUM_PAGES_LEN: usize = 4;
    const CATALOG_START_LEN: usize = 4;

    /// Where a [`BranchRecord`] starts.
    /// magic | version | page_size | num_pages | catalog_start
    const LEN: usize = Self::MAGIC_LEN
        + Self::VERSION_LEN
        + Self::PAGE_SIZE_LEN
        + Self::NUM_PAGES_LEN
        + Self::CATALOG_START_LEN;

    fn current(num_pages: u32) -> Self {
        Self {
            magic: FILE_MAGIC,
            version: FILE_VERSION,
            page_size: PAGE_SIZE as u32,
            num_pages,
            catalog_start: CATALOG_START_PAGE,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::LEN);
        out.put_u32(self.magic);
        out.put_u32(self.version);
        out.put_u32(self.page_size);
        out.put_u32(self.num_pages);
        out.put_u32(self.catalog_start);
        out
    }

    /// Reads the fields without judging them.
    fn decode(body: &[u8]) -> Result<Self, MqdbError> {
        let mut d = Decoder::new(body);
        Ok(Self {
            magic: d.read_u32()?,
            version: d.read_u32()?,
            page_size: d.read_u32()?,
            num_pages: d.read_u32()?,
            catalog_start: d.read_u32()?,
        })
    }

    fn check_magic(&self) -> Result<(), MqdbError> {
        if self.magic != FILE_MAGIC {
            return Err(invalid_data("invalid MQDB magic number"));
        }

        Ok(())
    }
}

/// The branch record of the store file at `path`, read from its header alone.
pub(crate) fn read_branch_record(path: &Path) -> Result<Option<BranchRecord>, MqdbError> {
    let mut file = File::open(path)?;
    let mut page = [0u8; PAGE_SIZE];
    file.read_exact(&mut page)?;

    if !verify_checksum(&page) {
        return Err(invalid_data("invalid file header checksum"));
    }

    BranchRecord::decode(&page[PAGE_HEADER_SIZE..])
}

fn file_header_body(
    version: FormatVersion,
    num_pages: u32,
    layout: Layout,
    branch: Option<&BranchRecord>,
) -> Result<[u8; PAGE_BODY_SIZE], MqdbError> {
    let mut bytes = FileHeader {
        version: version.get(),
        ..FileHeader::current(num_pages)
    }
    .encode();

    if let Some(branch) = branch {
        bytes.extend_from_slice(&branch.encode()?);
    }

    let mut body = [0u8; PAGE_BODY_SIZE];
    body[..bytes.len()].copy_from_slice(&bytes);
    body[LAYOUT_AT..].copy_from_slice(&layout.get().to_le_bytes());
    Ok(body)
}

pub fn compute_checksum(page: &[u8; PAGE_SIZE]) -> u32 {
    let mut checksum = 0u32;
    // The checksum field itself is not summed.
    for byte in &page[field::TYPE] {
        checksum = checksum.wrapping_add(u32::from(*byte));
    }

    for byte in &page[field::PAGE_ID.start..] {
        checksum = checksum.wrapping_add(u32::from(*byte));
    }

    checksum
}

pub fn verify_checksum(page: &[u8; PAGE_SIZE]) -> bool {
    parse_page_header(page).checksum == compute_checksum(page)
}

/// The 16-byte header of every page: type, checksum, own id, next page in the chain.
#[derive(Debug, Clone, Copy)]
pub struct PageHeader {
    pub page_type: PageType,
    pub checksum: u32,
    pub page_id: PageId,
    pub next_page: Option<PageId>,
}

pub fn parse_page_header(page: &[u8; PAGE_SIZE]) -> PageHeader {
    let word =
        |at: std::ops::Range<usize>| u32::from_le_bytes(page[at].try_into().expect("header word"));
    PageHeader {
        page_type: PageType::from_raw(word(field::TYPE)),
        checksum: word(field::CHECKSUM),
        page_id: PageId(word(field::PAGE_ID)),
        next_page: PageId::link(word(field::NEXT_PAGE)),
    }
}

pub fn make_page(
    page_type: PageType,
    page_id: PageId,
    next_page: Option<PageId>,
    body: &[u8],
) -> [u8; PAGE_SIZE] {
    let mut page = [0u8; PAGE_SIZE];
    page[field::TYPE].copy_from_slice(&page_type.raw().to_le_bytes());
    page[field::PAGE_ID].copy_from_slice(&page_id.get().to_le_bytes());
    page[field::NEXT_PAGE].copy_from_slice(&PageId::raw_link(next_page).to_le_bytes());

    let copy_len = body.len().min(PAGE_BODY_SIZE);
    page[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + copy_len].copy_from_slice(&body[..copy_len]);

    let checksum = compute_checksum(&page);
    page[field::CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
    page
}

pub struct PageFile {
    file: File,
    read_ahead: ReadAhead,
    pub num_pages: u32,
    /// Whether `num_pages` grew since the header was written. Commits never rewrite
    /// the header; file length is authoritative.
    header_dirty: bool,
    /// File-format version from the header.
    pub version: FormatVersion,
    /// Redo log every page write is copied to, when the store has one.
    wal: Option<crate::wal::Writer>,
    /// Ids of pages referenced, while the integrity check is collecting them.
    pub(crate) read_log: Option<Vec<PageId>>,
    /// For a branch: where its shared pages are and the file they are read from.
    branch: Option<(BranchRecord, Box<PageFile>)>,
    /// Identifies this file's page layout. Commits append and keep it; every
    /// rewrite draws a new one. 0 for files that predate it.
    layout: Layout,
}

impl PageFile {
    /// The open handle, to check which inode was actually opened.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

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
            read_ahead: ReadAhead::default(),
            num_pages: 1,
            header_dirty: false,
            version: FormatVersion::CURRENT,
            wal: None,
            read_log: None,
            branch: None,
            layout: Layout::fresh(),
        };
        page_file.write_file_header()?;
        Ok(page_file)
    }

    /// Creates the file of a branch off `base`, whose pages `3..record.pages`
    /// it will read from there. The caller writes the two superblocks, then
    /// calls [`share_base_pages`](Self::share_base_pages).
    pub(crate) fn create_branch(
        path: &Path,
        record: BranchRecord,
        base: PageFile,
    ) -> Result<Self, MqdbError> {
        // Owner-only: the base's mode and group say nothing of its ACLs, so
        // copying them could widen access. Never fails on a read-only base.
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = fsio::open(&opts, path)?;
        let mut page_file = Self {
            file,
            read_ahead: ReadAhead::default(),
            num_pages: 1,
            header_dirty: false,
            version: base.version,
            wal: None,
            read_log: None,
            branch: Some((record, Box::new(base))),
            layout: Layout::fresh(),
        };
        // The file is ours from here on; a failed open above leaves `path` alone.
        if let Err(e) = page_file.write_file_header() {
            drop(page_file);
            let _ = fsio::remove_file(path);
            return Err(e);
        }

        Ok(page_file)
    }

    /// Numbers the next page after the shared range. The file does not hold
    /// that range: see [`offset`](Self::offset).
    pub(crate) fn share_base_pages(&mut self) -> Result<(), MqdbError> {
        let Some((record, _)) = &self.branch else {
            return Err(invalid_data("not a branch"));
        };
        if self.num_pages != FIRST_DATA_PAGE {
            return Err(invalid_data("a branch's superblocks must be written first"));
        }

        self.num_pages = record.pages;
        Ok(())
    }

    /// Pages a branch's file leaves out because its base holds them.
    fn skipped(&self) -> u32 {
        self.branch
            .as_ref()
            .map_or(0, |(r, _)| r.pages - FIRST_DATA_PAGE)
    }

    /// Where `page_id` sits in this file. A branch keeps pages 0 to 2 and then
    /// its own pages, closed up behind them, so it costs no space for the rest.
    fn offset(&self, page_id: PageId) -> u64 {
        let page_id = page_id.get();
        let slot = if page_id < FIRST_DATA_PAGE {
            page_id
        } else {
            page_id - self.skipped()
        };
        u64::from(slot) * PAGE_SIZE as u64
    }

    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    pub(crate) fn branch_record(&self) -> Option<&BranchRecord> {
        self.branch.as_ref().map(|(record, _)| record)
    }

    /// Drops every page this branch added, keeping the header and superblocks.
    pub(crate) fn truncate_own_pages(&mut self) -> Result<(), MqdbError> {
        let Some((record, _)) = &self.branch else {
            return Err(invalid_data("not a branch"));
        };
        let pages = record.pages;
        self.read_ahead.clear();
        self.file
            .set_len(u64::from(FIRST_DATA_PAGE) * PAGE_SIZE as u64)?;
        fsio::sync_all(&self.file)?;
        self.num_pages = pages;
        Ok(())
    }

    /// Whether `page_id` is read from the base rather than from this file.
    fn is_shared(&self, page_id: PageId) -> bool {
        self.branch
            .as_ref()
            .is_some_and(|(r, _)| (FIRST_DATA_PAGE..r.pages).contains(&page_id.get()))
    }

    /// Opens the base of a branch and checks it is still the file the branch
    /// was cut from.
    fn open_base(record: &BranchRecord, chain: &[PathBuf]) -> Result<Box<PageFile>, MqdbError> {
        let gone = |why: &str| {
            invalid_data(format!(
                "the base of this branch ({}) {why}; the branch cannot be read. \
                 Vacuuming, restoring or migrating a base replaces its pages",
                record.base.display()
            ))
        };
        let mut base = Self::open_chain(&record.base, false, chain)
            .map_err(|e| gone(&format!("cannot be opened ({e})")))?;
        if base.layout != record.layout {
            return Err(gone("has been rewritten"));
        }

        if base.num_pages < record.pages {
            return Err(gone("is shorter than when the branch was created"));
        }

        let digest = crate::storage::catalog::catalog_fingerprint(&mut base, record.root)
            .map_err(|_| gone("has changed"))?;
        if digest != record.digest {
            return Err(gone("has changed"));
        }

        Ok(Box::new(base))
    }

    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with(path, true)
    }

    /// Opens without write access, for inspecting a file on a read-only mount.
    /// Writing through the result fails at the OS level.
    pub fn open_read_only(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with(path, false)
    }

    /// Opens `base` read-only with one level reserved for the branch `child`
    /// about to be created on it, so the child can be reopened.
    pub(crate) fn open_as_branch_base(base: &Path, child: &Path) -> Result<Self, MqdbError> {
        Self::open_chain(base, false, &[child.to_path_buf()])
    }

    fn open_with(path: &Path, writable: bool) -> Result<Self, MqdbError> {
        Self::open_chain(path, writable, &[])
    }

    /// Opens `path`, whose branch ancestry so far is `chain`, refusing a base
    /// that is already in it.
    fn open_chain(path: &Path, writable: bool, chain: &[PathBuf]) -> Result<Self, MqdbError> {
        if chain
            .iter()
            .any(|seen| crate::storage::same_file(seen, path))
        {
            return Err(invalid_data(format!(
                "the branch bases form a cycle at {}",
                path.display()
            )));
        }
        if chain.len() >= MAX_BRANCH_DEPTH {
            return Err(invalid_data("too many branches stacked on one another"));
        }

        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let mut page = [0u8; PAGE_SIZE];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut page)?;

        if !verify_checksum(&page) {
            return Err(invalid_data("invalid file header checksum"));
        }

        let PageHeader {
            page_type, page_id, ..
        } = parse_page_header(&page);
        if page_type != PageType::FileHeader || page_id != PageId::new(0) {
            return Err(invalid_data("page 0 is not a valid file header page"));
        }

        let body = &page[PAGE_HEADER_SIZE..];
        let header = FileHeader::decode(body)?;
        let record =
            if FormatVersion::from_raw(header.version).is_some_and(FormatVersion::has_branches) {
                BranchRecord::decode(body)?
            } else {
                None
            };

        header.check_magic()?;
        let FileHeader {
            version: raw_version,
            page_size,
            num_pages,
            catalog_start,
            ..
        } = header;
        let version = FormatVersion::from_raw(raw_version).ok_or_else(|| {
            let hint = if raw_version > FILE_VERSION {
                "a newer mq-db wrote it, so update mq-db to open it"
            } else {
                "run `mq-db index` to recreate the store"
            };
            invalid_data(format!(
                "unsupported file version {raw_version} (expected {FILE_VERSION}); {hint}"
            ))
        })?;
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
        // Since v8 a concurrent append may leave a partial tail page; legacy formats
        // require page alignment.
        if !version.has_superblocks() && file_len % PAGE_SIZE as u64 != 0 {
            return Err(invalid_data(
                "database file size is not aligned to page size",
            ));
        }

        if file_len < u64::from(num_pages) * PAGE_SIZE as u64 {
            return Err(invalid_data(
                "database file is shorter than file header page count",
            ));
        }

        // Use the physical length: a crash may leave pages past the last commit.
        let physical_pages = u32::try_from(file_len / PAGE_SIZE as u64)
            .map_err(|_| invalid_data("database file has too many pages"))?;
        let layout = if version.has_branches() {
            Layout::new(u64::from_le_bytes(
                body[LAYOUT_AT..]
                    .try_into()
                    .expect("a layout id is LAYOUT_LEN bytes"),
            ))
        } else {
            Layout::NONE
        };
        let branch = match record {
            Some(record) => {
                let mut chain = chain.to_vec();
                chain.push(path.to_path_buf());
                let base = Self::open_base(&record, &chain)?;
                Some((record, base))
            }
            None => None,
        };
        Ok(Self {
            file,
            read_ahead: ReadAhead::default(),
            // Also a safe upper bound for legacy files.
            num_pages: physical_pages
                + branch
                    .as_ref()
                    .map_or(0, |(r, _)| r.pages - FIRST_DATA_PAGE),
            header_dirty: false,
            version,
            wal: None,
            read_log: None,
            branch,
            layout,
        })
    }

    /// Takes in pages appended since the file was opened.
    pub(crate) fn refresh_len(&mut self) -> Result<(), MqdbError> {
        self.read_ahead.clear();
        let pages = self.file.metadata()?.len() / PAGE_SIZE as u64 + u64::from(self.skipped());
        self.num_pages = self.num_pages.max(u32::try_from(pages).unwrap_or(u32::MAX));
        Ok(())
    }

    pub fn read_page(&mut self, page_id: PageId) -> Result<[u8; PAGE_SIZE], MqdbError> {
        let page = self.probe_page(page_id)?;

        if let Some(log) = &mut self.read_log {
            log.push(page_id);
        }

        Ok(page)
    }

    /// [`read_page`](Self::read_page) for a look that is not a reference.
    pub(crate) fn probe_page(&mut self, page_id: PageId) -> Result<[u8; PAGE_SIZE], MqdbError> {
        if !page_id.is_within(self.num_pages) {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }

        if self.is_shared(page_id)
            && let Some((_, base)) = &mut self.branch
        {
            return base.probe_page(page_id);
        }

        let offset = self.offset(page_id);

        // The header and superblocks change in place, so they are always read afresh.
        if page_id.get() < FIRST_DATA_PAGE {
            self.read_ahead.clear();
        }

        let page = self.read_ahead.read_page(&self.file, offset)?;

        if !verify_checksum(&page) {
            return Err(invalid_data(format!(
                "checksum mismatch for page {page_id}"
            )));
        }

        let PageHeader {
            page_id: stored_page_id,
            ..
        } = parse_page_header(&page);
        if stored_page_id != page_id {
            return Err(invalid_data(format!(
                "page header id mismatch: expected {page_id}, found {stored_page_id}"
            )));
        }

        Ok(page)
    }

    pub fn write_page(&mut self, page_id: PageId, data: &[u8; PAGE_SIZE]) -> Result<(), MqdbError> {
        if !page_id.is_within(self.num_pages) {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }

        if self.is_shared(page_id) {
            return Err(invalid_data(format!(
                "page {page_id} belongs to the base of this branch and cannot be changed"
            )));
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
        page_id: PageId,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        if !page_id.is_within(self.num_pages) {
            return Err(invalid_data(format!("page out of bounds: {page_id}")));
        }

        if self.is_shared(page_id) {
            return Err(invalid_data(format!(
                "page {page_id} belongs to the base of this branch and cannot be changed"
            )));
        }

        self.write_at(self.offset(page_id), data)?;
        Ok(())
    }

    fn write_at(&mut self, offset: u64, page: &[u8; PAGE_SIZE]) -> Result<(), MqdbError> {
        self.read_ahead.clear();
        self.file.seek(SeekFrom::Start(offset))?;
        fsio::write_all(&self.file, page)?;
        Ok(())
    }

    pub fn append_page(&mut self, data: &[u8; PAGE_SIZE]) -> Result<PageId, MqdbError> {
        let page_id = PageId(self.num_pages);

        if let Some(wal) = &mut self.wal {
            wal.log_page(page_id, data)?;
        }

        self.append_page_unlogged(data)
    }

    /// Appends without copying to the redo log, for a page whose contents are
    /// logged when it is rewritten.
    pub(crate) fn append_page_unlogged(
        &mut self,
        data: &[u8; PAGE_SIZE],
    ) -> Result<PageId, MqdbError> {
        let page_id = PageId(self.num_pages);
        // Not physical EOF: a partial tail may exist past `num_pages`.
        self.write_at(self.offset(page_id), data)?;
        self.num_pages = self
            .num_pages
            .checked_add(1)
            .ok_or_else(|| invalid_data("page count overflow"))?;
        self.header_dirty = true;
        Ok(page_id)
    }

    /// Copies the first `pages` pages to `out` as a file with no base. `slot`
    /// gets `superblock`; the other slot is blank if a torn write left it unreadable.
    pub(crate) fn write_standalone(
        &mut self,
        out: &Path,
        pages: u32,
        slot: crate::storage::Slot,
        superblock: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        let mut copy = Self::create(out)?;

        for id in (1..pages).map(PageId::new) {
            let page = if id == slot.page() {
                *superblock
            } else if id.get() < FIRST_DATA_PAGE {
                self.read_page(id)
                    .unwrap_or_else(|_| make_page(PageType::Superblock, id, None, &[]))
            } else {
                self.read_page(id)?
            };
            copy.append_page(&page)?;
        }

        copy.set_version(self.version)?;
        copy.sync_all()
    }

    /// Declares the file to be in `version`, for writing fixtures in an older format.
    pub(crate) fn set_version(&mut self, version: FormatVersion) -> Result<(), MqdbError> {
        // A branch's header must keep the page count it was created with.
        if self.version == version {
            return Ok(());
        }
        self.version = version;
        self.write_file_header()
    }

    /// Persists `num_pages` if it changed since the last write. Must run
    /// before the file is reopened from disk (see `Storage::flush_catalog`).
    pub fn sync_header(&mut self) -> Result<(), MqdbError> {
        if self.version.has_superblocks() {
            // Still make data durable for direct `PageFile` users.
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
        page_id: PageId,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        let pages = page_id
            .get()
            .checked_add(1)
            .ok_or_else(|| invalid_data("page count overflow"))?;
        self.write_at(self.offset(page_id), data)?;
        self.num_pages = self.num_pages.max(pages);
        Ok(())
    }

    pub(crate) fn attach_wal(&mut self, wal: crate::wal::Writer) {
        self.wal = Some(wal);
    }

    pub(crate) fn wal_header(&self) -> Option<crate::wal::Header> {
        self.wal.as_ref().map(|w| w.header)
    }

    /// The log record for a commit, or `None` without a redo log.
    pub(crate) fn wal_record(
        &mut self,
        generation: Generation,
        catalog_root: PageId,
        slot: crate::storage::Slot,
        superblock: &[u8; PAGE_SIZE],
    ) -> Result<Option<crate::wal::Commit>, MqdbError> {
        if self.wal.is_none() {
            return Ok(None);
        }

        let root_digest = crate::storage::catalog::catalog_fingerprint(self, catalog_root)?;
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Ok(Some(crate::wal::Commit {
            generation,
            unix_millis: millis,
            committed_pages: self.num_pages,
            catalog_root,
            slot,
            root_digest,
            superblock: Box::new(*superblock),
        }))
    }

    /// Logs and syncs the commit.
    pub(crate) fn wal_commit(&mut self, record: &crate::wal::Commit) -> Result<(), MqdbError> {
        match &mut self.wal {
            Some(wal) => wal.commit(record),
            None => Ok(()),
        }
    }

    /// Durably flush appended data before publishing a new catalog root.
    pub fn sync_all(&self) -> Result<(), MqdbError> {
        fsio::sync_all(&self.file)?;
        Ok(())
    }

    fn write_file_header(&mut self) -> Result<(), MqdbError> {
        let body = file_header_body(
            self.version,
            self.num_pages,
            self.layout,
            self.branch.as_ref().map(|(r, _)| r),
        )?;
        let page = make_page(PageType::FileHeader, PageId::new(0), None, &body);
        self.write_at(0, &page)?;
        Ok(())
    }
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn only_pages_from_the_third_on_are_data_pages() {
        assert!(!PageId::new(0).is_data_page());
        assert!(!PageId::new(2).is_data_page());
        assert!(PageId::new(3).is_data_page());
    }

    #[test]
    fn a_page_is_within_a_file_when_below_its_page_count() {
        assert!(PageId::new(4).is_within(5));
        assert!(!PageId::new(5).is_within(5));
        assert!(!PageId::new(0).is_within(0));
    }

    #[test]
    fn generations_alternate_between_even_and_odd() {
        assert!(!Generation::FIRST.is_even());
        assert!(Generation::new(2).is_even());
        assert!(Generation::ZERO.is_even());
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;
    use proptest::prelude::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn branch(base: &str) -> BranchRecord {
        BranchRecord {
            base: PathBuf::from(base),
            pages: 5,
            root: PageId::new(4),
            digest: CatalogDigest::new(0x0102_0304_0506_0708),
            layout: Layout::new(0x1112_1314_1516_1718),
        }
    }

    #[test]
    fn a_branch_header_is_laid_out_as_documented() {
        let body = file_header_body(
            FormatVersion::CURRENT,
            7,
            Layout::NONE,
            Some(&branch("/b.x")),
        )
        .unwrap();
        assert_eq!(
            hex(&body[..FileHeader::LEN + BranchRecord::FIXED + 4]),
            concat!(
                "4244514d",         // magic
                "0a000000",         // version 10
                "00200000",         // page size 8192
                "07000000",         // num_pages
                "01000000",         // catalog_start
                "4d514252",         // "MQBR"
                "05000000",         // pages
                "04000000",         // root
                "0807060504030201", // digest
                "1817161514131211", // layout
                "0400",             // path length
                "2f622e78",         // "/b.x"
            )
        );
    }

    #[test]
    fn a_header_without_a_branch_has_no_branch_record() {
        let body = file_header_body(FormatVersion::CURRENT, 3, Layout::NONE, None).unwrap();
        assert_eq!(BranchRecord::decode(&body).unwrap(), None);
    }

    #[test]
    fn a_branch_record_cut_short_is_damage() {
        let mut body = file_header_body(
            FormatVersion::CURRENT,
            7,
            Layout::NONE,
            Some(&branch("/b.x")),
        )
        .unwrap();
        // Claim a path longer than the page.
        let len_at = FileHeader::LEN + BranchRecord::FIXED - BranchRecord::PATH_SIZE_LEN;
        body[len_at..len_at + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(BranchRecord::decode(&body).is_err());
    }

    proptest! {
        #[test]
        fn headers_round_trip(
            num_pages in 1u32..,
            pages in 4u32..,
            root in 3u32..,
            digest in any::<u64>(),
            layout in any::<u64>().prop_map(Layout::new),
            base in "[a-zA-Z0-9/._ -]{1,200}",
        ) {
            let record = BranchRecord {
                base: PathBuf::from(&base),
                pages,
                root: PageId::new(root),
                digest: CatalogDigest::new(digest),
                layout,
            };
            let body = file_header_body(FormatVersion::CURRENT, num_pages, layout, Some(&record)).unwrap();
            let header = FileHeader::decode(&body).unwrap();
            prop_assert_eq!(header, FileHeader::current(num_pages));
            prop_assert_eq!(BranchRecord::decode(&body).unwrap(), Some(record));
        }
    }
}
