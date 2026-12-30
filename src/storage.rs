pub mod catalog;
pub mod codec;
pub(crate) mod integrity;
mod key_index;
pub(crate) mod ordered_index;
pub mod page;
mod read_ahead;
pub mod record;
pub(crate) mod rows;
#[cfg(test)]
pub(crate) mod testutil;
pub(crate) mod wire;

use self::rows::Rows;
use crate::platform::FileLock;
use crate::sql::write_roots::link_count;
use crate::undo_journal::{CommitId, JournalNote, UndoJournal};
use crate::{
    block::Block,
    document::Document,
    error::MqdbError,
    source_changes::SourceChanges,
    storage::{
        catalog::{
            CatalogData, CatalogRef, CatalogSegment, append_catalog, catalog_fingerprint,
            read_catalog, read_catalog_segments,
        },
        codec::{Cell, decode_blocks, decode_table_rows, encode_block, encode_table_rows},
        page::{
            BranchRecord, CatalogDigest, FormatVersion, Generation, PAGE_BODY_SIZE,
            PAGE_HEADER_SIZE, PageFile, PageHeader, PageId, PageType, make_page, parse_page_header,
        },
        record::BlobRef,
        wire::{Decoder, PutBytes},
    },
};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Usable bytes per table-row page, reserving 2 bytes for the page's real
/// (unpadded) chunk length. See [`Storage::write_table_row_chunks`].
const TABLE_ROW_PAGE_CAPACITY: usize = PAGE_BODY_SIZE - 2;

/// One independently stored slice of a custom table's rows.
/// `first_page == None` marks a slice whose rows changed since it was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowSegment {
    pub first_page: Option<PageId>,
    pub len: u32,
}

/// Encoded size at which a new row segment is closed.
const SEGMENT_TARGET_BYTES: usize = 32 * 1024;
const MAX_SEGMENT_ROWS: usize = 256;

pub struct Storage {
    page_file: PageFile,
    /// Lock on a sidecar, which unlike an inode lock survives `save()`'s rename.
    _lock: Option<DatabaseLock>,
    path: PathBuf,
    catalog_root: PageId,
    generation: Generation,
    /// Document segments of the committed catalog, reused by the next commit.
    catalog_segments: Vec<CatalogSegment>,
    /// A write whose fate is unknown closed this handle: a commit that may or may
    /// not be durable, or pages a failed sync or record write may have lost.
    /// Shared with the store, whose readers check it without locking the storage.
    must_reopen: Arc<AtomicBool>,
    /// Records not yet committed; see [`record`].
    open_page: Option<record::OpenPage>,
    writes_v9: bool,
    #[cfg(test)]
    fail_superblock_write: bool,
    #[cfg(test)]
    fail_superblock_sync: bool,
    #[cfg(test)]
    fail_page_sync: bool,
    #[cfg(test)]
    fail_record_io_after: Option<u32>,
}

const SUPERBLOCK_MAGIC: u32 = 0x4D51_5342; // "MQSB"

/// One of the two pages (1 and 2) that hold commit records. Commits alternate
/// between them, so a torn write leaves the previous commit intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub(crate) const BOTH: [Slot; 2] = [Slot::A, Slot::B];

    /// The page this slot lives on.
    pub const fn page(self) -> PageId {
        match self {
            Slot::A => PageId::new(1),
            Slot::B => PageId::new(2),
        }
    }

    /// `A` for odd generations, `B` for even ones.
    pub(crate) fn for_generation(generation: Generation) -> Self {
        if generation.is_even() {
            Slot::B
        } else {
            Slot::A
        }
    }

    /// `None` for any page that is not a superblock slot.
    pub(crate) fn from_page(page: PageId) -> Option<Self> {
        Self::BOTH.into_iter().find(|slot| slot.page() == page)
    }

    /// Position in [`Slot::BOTH`].
    pub(crate) const fn index(self) -> usize {
        match self {
            Slot::A => 0,
            Slot::B => 1,
        }
    }
}

const REPLACED_WHILE_OPENING: &str = "database was replaced while opening";

pub(crate) struct DatabaseLock {
    _file: LockFile,
    /// Inode-keyed lock so hard links contend too; `None` if the file didn't exist.
    _inode_file: Option<LockFile>,
    /// The key `_inode_file` locks, to detect the path being replaced.
    inode_key: Option<String>,
}

/// Filesystem identity of a database path; hard-link aliases share `Inode`.
#[derive(Clone, PartialEq, Eq)]
enum FileIdentity {
    /// Device + inode (Unix) / volume + file index (Windows) of an existing file.
    Inode(String),
    /// Normalized path, used only when the file doesn't exist yet.
    Path(PathBuf),
}

/// Unix uses `metadata` rather than `open`: opening a FIFO blocks until a writer appears.
#[cfg(unix)]
fn inode_key(path: &Path) -> Option<String> {
    Some(unix_inode_key(&std::fs::metadata(path).ok()?))
}

#[cfg(not(unix))]
fn inode_key(path: &Path) -> Option<String> {
    file_inode_key(&std::fs::File::open(path).ok()?)
}

#[cfg(unix)]
fn unix_inode_key(meta: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("u{:x}.{:x}", meta.dev(), meta.ino())
}

#[cfg(unix)]
pub(crate) fn file_inode_key(file: &File) -> Option<String> {
    Some(unix_inode_key(&file.metadata().ok()?))
}

#[cfg(windows)]
pub(crate) fn file_inode_key(file: &File) -> Option<String> {
    // MetadataExt::volume_serial_number/file_index need unstable windows_by_handle.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };

    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }

    let file_index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some(format!("w{:x}.{:x}", info.dwVolumeSerialNumber, file_index))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_inode_key(_file: &File) -> Option<String> {
    None
}

fn journal_identity(file: &File) -> Option<String> {
    // Crash tests rebuild the store as another file.
    if cfg!(test) {
        return Some("test".into());
    }

    file_inode_key(file)
}

/// True if both paths exist and name the same file, including through links.
#[doc(hidden)]
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (inode_key(a), inode_key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y),
    }
}

fn normalized_path_identity(path: &Path) -> Result<PathBuf, MqdbError> {
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }

    let file_name = path.file_name().ok_or_else(|| {
        invalid_data(format!(
            "database path has no file name: {}",
            path.display()
        ))
    })?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let canonical_parent = match parent {
        Some(parent) => parent.canonicalize()?,
        None => std::env::current_dir()?,
    };
    Ok(canonical_parent.join(file_name))
}

fn resolve_identity(path: &Path) -> Result<FileIdentity, MqdbError> {
    if let Some(key) = inode_key(path) {
        return Ok(FileIdentity::Inode(key));
    }

    Ok(FileIdentity::Path(normalized_path_identity(path)?))
}

/// Unlocks on drop: closing alone keeps the lock while a child being spawned
/// still holds a duplicate of the handle.
pub(crate) struct LockFile(File);

impl std::ops::Deref for LockFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = FileLock::unlock(&self.0);
    }
}

fn open_and_lock(lock_path: &Path) -> Result<LockFile, MqdbError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // Never erase the lock file while merely trying to lock it.
        .truncate(false)
        .open(lock_path)?;
    file.try_lock_exclusive()
        .map_err(|source| MqdbError::Locked {
            path: lock_path.to_path_buf(),
            source,
        })?;
    Ok(LockFile(file))
}

/// Retries briefly: an inode number freed by a rename can be reused while its
/// previous owner still holds the key, until that owner adopts its replacement.
/// Gives up after a last attempt at `deadline` if that comes first.
fn open_and_lock_settling(
    lock_path: &Path,
    deadline: Option<Instant>,
) -> Result<LockFile, MqdbError> {
    const ATTEMPTS: u32 = 20;
    const POLL: Duration = Duration::from_millis(10);
    let mut attempt = 1;

    loop {
        match open_and_lock(lock_path) {
            Err(e @ MqdbError::Locked { .. }) if attempt < ATTEMPTS => {
                attempt += 1;

                if !sleep_before(deadline, POLL) {
                    return Err(e);
                }
            }
            result => return result,
        }
    }
}

/// Sleeps for `poll`, or until `deadline` if that is sooner. Returns whether to try
/// again: `false` only if `deadline` had already passed, so that a lock released
/// during the last sleep is still taken.
pub(crate) fn sleep_before(deadline: Option<Instant>, poll: Duration) -> bool {
    let Some(deadline) = deadline else {
        std::thread::sleep(poll);
        return true;
    };

    let left = deadline.saturating_duration_since(Instant::now());

    if left.is_zero() {
        return false;
    }

    std::thread::sleep(poll.min(left));
    true
}

/// Directory for inode lock sidecars, independent of any hard link's parent.
fn inode_lock_dir() -> PathBuf {
    std::env::temp_dir()
}

fn inode_lock_path(key: &str) -> PathBuf {
    inode_lock_dir().join(format!(".{key}.mq-db.lock"))
}

impl DatabaseLock {
    fn acquire(path: &Path) -> Result<Self, MqdbError> {
        Self::acquire_within(path, None)
    }

    /// [`acquire`](Self::acquire), waiting for no lock past `deadline`.
    fn acquire_within(path: &Path, deadline: Option<Instant>) -> Result<Self, MqdbError> {
        let path_identity = normalized_path_identity(path)?;
        let file = open_and_lock(&PathBuf::from(format!(
            "{}.lock",
            path_identity.to_string_lossy()
        )))?;
        let mut lock = Self {
            _file: file,
            _inode_file: None,
            inode_key: None,
        };
        lock.acquire_inode_lock(path, deadline)?;
        Ok(lock)
    }

    /// Takes the inode lock too; a no-op if held or `path` doesn't exist. If the
    /// path is replaced while waiting, the stale lock is dropped and the new
    /// inode is locked instead.
    fn acquire_inode_lock(
        &mut self,
        path: &Path,
        deadline: Option<Instant>,
    ) -> Result<(), MqdbError> {
        if self._inode_file.is_some() {
            return Ok(());
        }

        const ATTEMPTS: u32 = 20;

        for _ in 0..ATTEMPTS {
            let Some(key) = inode_key(path) else {
                return Ok(());
            };
            let file = open_and_lock_settling(&inode_lock_path(&key), deadline)?;

            if inode_key(path).as_deref() == Some(key.as_str()) {
                self._inode_file = Some(file);
                self.inode_key = Some(key);
                return Ok(());
            }
        }

        Err(MqdbError::Storage(format!(
            "database was replaced while locking: {}",
            path.display()
        )))
    }

    /// Whether `path` still names the inode this lock covers.
    #[cfg(test)]
    fn covers(&self, path: &Path) -> bool {
        self.inode_key.is_none() || inode_key(path) == self.inode_key
    }

    /// Whether the already-open `file` is the inode this lock covers.
    fn covers_file(&self, file: &File) -> bool {
        self.inode_key.is_none() || file_inode_key(file) == self.inode_key
    }

    fn take_inode_lock(&mut self) -> Option<(LockFile, Option<String>)> {
        let file = self._inode_file.take()?;
        Some((file, self.inode_key.take()))
    }

    /// Adopts a held inode lock, avoiding a re-acquire gap.
    fn adopt_inode_lock(&mut self, inode: Option<(LockFile, Option<String>)>) {
        (self._inode_file, self.inode_key) = match inode {
            Some((file, key)) => (Some(file), key),
            None => (None, None),
        };
    }
}

/// A table row page's body is `chunk_size | chunk`; the width of `chunk_size`.
const TABLE_CHUNK_SIZE_LEN: usize = 2;

const SEGMENT_FIRST_PAGE_LEN: usize = 4;
const SEGMENT_ROWS_LEN: usize = 4;
/// A segment directory entry: first_page | rows
const SEGMENT_ENTRY_LEN: usize = SEGMENT_FIRST_PAGE_LEN + SEGMENT_ROWS_LEN;

/// A commit record. Body layout, after the 16-byte page header:
/// `magic u32 | generation u64 | catalog_root u32 | committed_pages u32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Superblock {
    pub generation: Generation,
    pub catalog_root: PageId,
    pub committed_pages: u32,
}

/// The page that notes where the undo journal is. No commit overwrites it, so a torn
/// one cannot lose the note.
fn journal_note_page(page_file: &mut PageFile) -> Option<[u8; page::PAGE_SIZE]> {
    let (newest, ..) = newest_commit(page_file)?;
    let last = PageId::new(page_file.num_pages.checked_sub(1)?);

    if last.is_within(newest.committed_pages) {
        return None;
    }

    let page = page_file.probe_page(last).ok()?;
    (parse_page_header(&page).page_type == PageType::JournalNote).then_some(page)
}

/// Best effort: a note without its journal is ignored.
fn remove_journal_note(page_file: &mut PageFile) {
    if journal_note_page(page_file).is_some() {
        let _ = page_file.drop_last_page();
    }
}

/// The body fields of a superblock page as stored, before any validation.
#[derive(Clone, Copy)]
pub(crate) struct SuperblockFields {
    pub magic: u32,
    pub generation: Generation,
    pub catalog_root: PageId,
    pub committed_pages: u32,
}

impl SuperblockFields {
    /// Whether the page carries the superblock magic.
    pub(crate) fn has_magic(&self) -> bool {
        self.magic == SUPERBLOCK_MAGIC
    }

    /// Whether the page was never written as a superblock.
    pub(crate) fn is_blank(&self) -> bool {
        self.magic == 0
    }

    pub(crate) fn read(page: &[u8; page::PAGE_SIZE]) -> Option<Self> {
        let mut d = Decoder::new(&page[PAGE_HEADER_SIZE..]);
        Some(Self {
            magic: d.read_u32().ok()?,
            generation: d.read_generation().ok()?,
            catalog_root: d.read_page().ok()?,
            committed_pages: d.read_u32().ok()?,
        })
    }
}

impl Superblock {
    pub(crate) fn encode(&self, slot: Slot) -> [u8; page::PAGE_SIZE] {
        let mut body = Vec::with_capacity(PAGE_BODY_SIZE);
        body.put_u32(SUPERBLOCK_MAGIC);
        body.put_generation(self.generation);
        body.put_page(self.catalog_root);
        body.put_u32(self.committed_pages);
        body.resize(PAGE_BODY_SIZE, 0);
        make_page(PageType::Superblock, slot.page(), None, &body)
    }

    /// `None` unless `page` is a valid superblock for `slot` that fits in `physical_pages`.
    pub(crate) fn decode(
        slot: Slot,
        page: &[u8; page::PAGE_SIZE],
        physical_pages: u32,
    ) -> Option<Self> {
        let header = parse_page_header(page);

        // `TableDir` is how earlier builds wrote a commit record; never written now.
        if !matches!(header.page_type, PageType::Superblock | PageType::TableDir)
            || header.page_id != slot.page()
            || header.next_page.is_some()
        {
            return None;
        }

        let fields = SuperblockFields::read(page)?;

        if !fields.has_magic() {
            return None;
        }

        let sb = Self {
            generation: fields.generation,
            catalog_root: fields.catalog_root,
            committed_pages: fields.committed_pages,
        };

        if sb.generation == Generation::ZERO
            || !sb.catalog_root.is_data_page()
            || !sb.catalog_root.is_within(sb.committed_pages)
            || sb.committed_pages > physical_pages
        {
            return None;
        }
        Some(sb)
    }

    fn catalog_root_of(image: &[u8; page::PAGE_SIZE]) -> PageId {
        SuperblockFields::read(image)
            .expect("a page holds a superblock body")
            .catalog_root
    }
}

/// The file beside a base that lists the branches cut from it, one path a line.
fn branch_registry(base: &Path) -> PathBuf {
    // Keyed by the real file, so every name for the base finds the same list.
    let base = normalized_path_identity(base).unwrap_or_else(|_| base.to_path_buf());
    let mut name = base.into_os_string();
    name.push(".branches");
    PathBuf::from(name)
}

fn merge_log(base: &Path) -> PathBuf {
    let mut name = branch_registry(base).into_os_string();
    name.push(".merges");
    PathBuf::from(name)
}

fn merge_key(branch: &Path) -> Result<String, MqdbError> {
    let branch = branch
        .canonicalize()
        .unwrap_or_else(|_| branch.to_path_buf());
    branch
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid_data("a branch path must be valid UTF-8"))
}

fn merge_records(base: &Path) -> Result<Vec<(String, u32, u32)>, MqdbError> {
    let text = match std::fs::read_to_string(merge_log(base)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut parts = line.rsplitn(3, '\t');
            let after = parts.next()?.parse().ok()?;
            let before = parts.next()?.parse().ok()?;
            Some((parts.next()?.to_owned(), before, after))
        })
        .collect())
}

fn write_merge_records(base: &Path, records: &[(String, u32, u32)]) -> Result<(), MqdbError> {
    let log = merge_log(base);
    if records.is_empty() {
        return match std::fs::remove_file(&log) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    let text: String = records
        .iter()
        .map(|(branch, before, after)| format!("{branch}\t{before}\t{after}\n"))
        .collect();
    let mut tmp = log.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &log)?;
    Ok(())
}

/// Held while a base's branch list is read and the base is rewritten or
/// branched, so a rewrite cannot slip past a branch being created. It is not
/// the writer lock: branches can be cut while a service appends to the base.
pub(crate) struct BranchRegistryLock(#[allow(dead_code)] LockFile);

impl BranchRegistryLock {
    pub(crate) fn acquire(base: &Path) -> Result<Self, MqdbError> {
        let mut name = branch_registry(base).into_os_string();
        name.push(".lock");
        open_and_lock_settling(Path::new(&name), None)
            .map(Self)
            .map_err(|_| {
                invalid_data(format!(
                    "the branches of {} are being changed; try again",
                    base.display()
                ))
            })
    }
}

fn register_branch(base: &Path, branch: &Path) -> Result<(), MqdbError> {
    use std::io::Write;
    let branch = branch.canonicalize()?;
    let line = branch
        .to_str()
        .ok_or_else(|| invalid_data("a branch path must be valid UTF-8"))?;
    // It would read back as two entries, and the base would forget the branch.
    if line.contains(['\n', '\r']) {
        return Err(invalid_data("a branch path must not contain line breaks"));
    }

    let registry = branch_registry(base);
    if std::fs::read_to_string(&registry).is_ok_and(|text| text.lines().any(|l| l == line)) {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&registry)?;
    writeln!(file, "{line}")?;
    file.sync_all()?;
    Ok(())
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

/// The newest valid superblock: `(generation, slot, page image)`. Takes in pages
/// appended since the file was opened, which a newer commit may refer to.
fn newest_superblock(
    page_file: &mut PageFile,
) -> Option<(Generation, Slot, Box<[u8; crate::storage::page::PAGE_SIZE]>)> {
    newest_commit(page_file).map(|(sb, slot, page)| (sb.generation, slot, page))
}

/// [`newest_superblock`] with the superblock decoded.
fn newest_commit(
    page_file: &mut PageFile,
) -> Option<(Superblock, Slot, Box<[u8; page::PAGE_SIZE]>)> {
    let read = Slot::BOTH.map(|slot| (slot, page_file.read_page(slot.page())));
    // After the superblocks: a commit's pages are in the file before it is.
    let _ = page_file.refresh_len();

    read.into_iter()
        .filter_map(|(slot, page)| {
            let page = page.ok()?;
            let sb = Superblock::decode(slot, &page, page_file.num_pages)?;
            Some((sb, slot, Box::new(page)))
        })
        .max_by_key(|(sb, ..)| sb.generation)
}

/// Fingerprint of the file's current catalog (0 if it has none): what
/// a log header records to say which file its first commit builds on.
fn file_fingerprint(page_file: &mut PageFile) -> CatalogDigest {
    let db = newest_superblock(page_file);
    superblock_fingerprint(&db, page_file)
}

fn superblock_fingerprint(
    db: &Option<(Generation, Slot, Box<[u8; crate::storage::page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
) -> CatalogDigest {
    let Some((_, _, image)) = db else {
        return CatalogDigest::NONE;
    };
    let root = Superblock::catalog_root_of(image);
    crate::storage::catalog::catalog_fingerprint(page_file, root).unwrap_or(CatalogDigest::NONE)
}

/// Whether the file is at log commit `c`. Also compares the catalog root,
/// since superblocks alone repeat across same-shaped files.
fn commit_matches_file(
    c: &crate::wal::Commit,
    slot: Slot,
    image: &crate::wal::PageImage,
    page_file: &mut PageFile,
) -> bool {
    let root = Superblock::catalog_root_of(image);
    c.slot == slot
        && c.superblock[..] == image[..]
        && crate::storage::catalog::catalog_fingerprint(page_file, root)
            .is_ok_and(|d| d == c.root_digest)
}

/// Whether the log at `wal_path` provably continues the file at `store`.
pub fn log_continues_store(wal_path: &Path, store: &Path) -> bool {
    use crate::wal;
    let Ok(mut page_file) = PageFile::open_read_only(store) else {
        return false;
    };
    let Some((generation, slot, image)) = newest_superblock(&mut page_file) else {
        return false;
    };
    let Ok(mut groups) = wal::Groups::open(wal_path) else {
        return false;
    };
    let header = groups.header;
    let mut proven = header.base_generation == generation
        && header.base_digest == file_fingerprint(&mut page_file);
    while let Some(g) = groups.next_group() {
        if g.commit.generation == generation {
            proven |= commit_matches_file(&g.commit, slot, &image, &mut page_file);
        }
    }

    proven
}

/// Outcome of [`redo_pending_commit`].
#[derive(Debug, PartialEq, Eq)]
enum Redo {
    /// The log does not continue this file.
    No,
    Done,
    /// Only the header fingerprint, which ignores table rows, ties the log to the
    /// file. Nothing was applied.
    Ambiguous,
}

/// Redoes the log's last commit if the file is exactly one behind. Header-only
/// proof needs `allow_weak`, else [`Redo::Ambiguous`].
fn redo_pending_commit(
    wal_path: &Path,
    header: crate::wal::Header,
    last: &Option<crate::wal::Commit>,
    db: &Option<(Generation, Slot, Box<[u8; crate::storage::page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
    allow_weak: bool,
) -> Result<Redo, MqdbError> {
    let Some((g, weak)) = pending_commit(wal_path, header, last, db, page_file)? else {
        return Ok(Redo::No);
    };
    if weak && !allow_weak {
        return Ok(Redo::Ambiguous);
    }

    for (id, image) in &g.pages {
        page_file.redo_page(*id, image)?;
    }

    page_file.redo_page(g.commit.slot.page(), &g.commit.superblock)?;
    page_file.sync_all()?;
    Ok(Redo::Done)
}

fn pending_commit(
    wal_path: &Path,
    header: crate::wal::Header,
    last: &Option<crate::wal::Commit>,
    db: &Option<(Generation, Slot, Box<[u8; crate::storage::page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
) -> Result<Option<(crate::wal::Group, bool)>, MqdbError> {
    use crate::wal;
    let db_generation = db.as_ref().map_or(Generation::ZERO, |(g, _, _)| *g);
    let Some(c) = last else { return Ok(None) };

    if Some(c.generation) != db_generation.next() || db_generation == Generation::ZERO {
        return Ok(None);
    }

    let mut groups = wal::Groups::open(wal_path)?;
    let mut redo = None;
    let mut at_store = None;

    while let Some(g) = groups.next_group() {
        if g.commit.generation == db_generation {
            at_store = Some(g.commit.clone());
        }

        redo = Some(g);
    }

    // Redo only if the log provably continues this file.
    let weak = log_continuation(header, at_store.as_ref(), db, page_file);
    Ok(redo.zip(weak))
}

/// Whether a log continues the file, judged by its last commit at the file's
/// generation, else by its header. `Some(true)` if only the header vouches.
fn log_continuation(
    header: crate::wal::Header,
    at_store: Option<&crate::wal::Commit>,
    db: &Option<(Generation, Slot, Box<[u8; crate::storage::page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
) -> Option<bool> {
    let (generation, slot, image) = db.as_ref()?;

    match at_store {
        Some(c) => commit_matches_file(c, *slot, image, page_file).then_some(false),
        None => (header.base_generation == *generation
            && header.base_digest == superblock_fingerprint(db, page_file))
        .then_some(true),
    }
}

/// For migration: applies a commit left only in an old-format store's log.
/// The caller holds the write lock. Without `replay_unproven`, a log tied only
/// by header fingerprint refuses the migration (see [`Redo::Ambiguous`]).
pub(crate) fn recover_legacy_commit(path: &Path, replay_unproven: bool) -> Result<(), MqdbError> {
    use crate::wal;
    let wal_path = wal::path_for(path);

    if !wal_path.exists() {
        return Ok(());
    }

    let mut page_file = PageFile::open(path)?;

    let header = wal::read_header(&wal_path)?;
    let last = wal::last_commit(&wal_path)?;
    let db = newest_superblock(&mut page_file);
    if redo_pending_commit(
        &wal_path,
        header,
        &last,
        &db,
        &mut page_file,
        replay_unproven,
    )? == Redo::Ambiguous
    {
        return Err(invalid_data(format!(
            "the write-ahead log {} cannot be matched to this v{} store: it may hold a commit a crash left unapplied, or belong to a file that replaced the store. The log was left untouched; migrate with log replay confirmed to apply it, or move the log aside to discard it",
            wal_path.display(),
            page_file.version
        )));
    }
    wal::repair(&wal_path)?;
    Ok(())
}

/// Reconciles the store with `<db>.wal` and returns a log writer, if any.
/// A log one commit ahead is redone; any other mismatch sets the log aside as
/// `<db>.wal.<timeline>.old` and starts a new timeline.
fn recover_wal(
    path: &Path,
    page_file: &mut PageFile,
) -> Result<Option<crate::wal::Writer>, MqdbError> {
    use crate::wal;
    let wal_path = wal::path_for(path);

    if !wal_path.exists() {
        return Ok(None);
    }

    let header = wal::read_header(&wal_path)?;
    let last = wal::repair(&wal_path)?;
    let db = newest_superblock(page_file);
    let db_generation = db.as_ref().map_or(Generation::ZERO, |(g, _, _)| *g);

    if log_in_step(header, &last, &db, page_file) {
        return Ok(Some(wal::Writer::open(&wal_path)?));
    }

    if redo_pending_commit(&wal_path, header, &last, &db, page_file, true)? == Redo::Done {
        return Ok(Some(wal::Writer::open(&wal_path)?));
    }

    wal::rotate(
        &wal_path,
        wal::Header {
            timeline: wal::new_timeline_id(),
            base_generation: db_generation,
            base_digest: file_fingerprint(page_file),
        },
    )?;
    Ok(Some(wal::Writer::open(&wal_path)?))
}

/// Whether the log ends at the file's newest commit.
fn log_in_step(
    header: crate::wal::Header,
    last: &Option<crate::wal::Commit>,
    db: &Option<(Generation, Slot, Box<[u8; page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
) -> bool {
    let db_generation = db.as_ref().map_or(Generation::ZERO, |(g, _, _)| *g);

    match (last, db) {
        (None, _) => {
            header.base_generation == db_generation
                && header.base_digest == file_fingerprint(page_file)
        }
        (Some(c), Some((g, slot, image))) if c.generation == *g => {
            commit_matches_file(c, *slot, image, page_file)
        }
        _ => false,
    }
}

/// The undo journal to act on when opening the store at `path` for writing.
fn find_journal(path: &Path, page_file: &mut PageFile) -> Result<Option<UndoJournal>, MqdbError> {
    let store = journal_identity(page_file.file());
    let note =
        journal_note_page(page_file).and_then(|p| JournalNote::decode(&p[PAGE_HEADER_SIZE..]));
    let journal = UndoJournal::find(path, store.as_deref(), note.as_ref())?;

    if let Some(journal) = &journal
        && let Some((sb, ..)) = newest_commit(page_file)
    {
        journal.check_log(path, CommitId::new(sb.generation, sb.catalog_root))?;
    }

    Ok(journal)
}

/// The committed state a store file is in right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitState {
    pub generation: Generation,
    pub committed_pages: u32,
    pub catalog_root: PageId,
    /// Pages physically in the file (committed ones plus any unreachable tail).
    pub physical_pages: u32,
    pub file_version: FormatVersion,
}

impl Storage {
    /// Makes every later catalog publish fail.
    #[cfg(test)]
    pub(crate) fn force_publish_failure_for_test(&mut self) {
        self.page_file.version = FormatVersion::V8;
    }

    #[cfg(test)]
    pub(crate) fn restore_publish_for_test(&mut self) {
        self.page_file.version = FormatVersion::CURRENT;
    }

    pub(crate) fn check_commit_certain(&self) -> Result<(), MqdbError> {
        if self.must_reopen() {
            return Err(MqdbError::ReopenRequired);
        }

        Ok(())
    }

    pub(crate) fn must_reopen(&self) -> bool {
        self.must_reopen.load(Ordering::SeqCst)
    }

    pub(crate) fn reopen_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.must_reopen)
    }

    /// Refuses further use of this handle.
    fn close(&self) {
        self.must_reopen.store(true, Ordering::SeqCst);
    }

    /// Gives up the writer lock so the file can be opened again. Only for a
    /// handle that can no longer write.
    pub(crate) fn release_lock(&mut self) {
        debug_assert!(self.must_reopen());
        self._lock = None;
    }

    #[cfg(test)]
    pub(crate) fn fail_superblock_write_for_test(&mut self) {
        self.fail_superblock_write = true;
    }

    /// Fails the next commit between its superblock write and sync.
    #[cfg(test)]
    pub(crate) fn fail_superblock_sync_for_test(&mut self) {
        self.fail_superblock_sync = true;
    }

    /// Fails the next commit while its pages are synced, before it is published.
    #[cfg(test)]
    pub(crate) fn fail_page_sync_for_test(&mut self) {
        self.fail_page_sync = true;
    }

    /// Fails the shared-page allocation or write that follows `ok` successful ones.
    #[cfg(test)]
    pub(crate) fn fail_record_io_for_test(&mut self, ok: u32) {
        self.fail_record_io_after = Some(ok);
    }

    /// Rewrites and syncs the log and the commit this handle opened at. After a
    /// failed sync they may exist only in the page cache, marked clean, so a
    /// sync alone would not write them.
    pub(crate) fn settle_commit(&mut self) -> Result<(), MqdbError> {
        let wal_path = crate::wal::path_for(&self.path);

        if wal_path.exists() {
            crate::wal::rewrite(&wal_path)?;
        }

        let (_, slot, image) = newest_superblock(&mut self.page_file)
            .filter(|(generation, ..)| *generation == self.generation)
            .ok_or_else(|| invalid_data("the commit record changed during recovery"))?;
        self.page_file.write_page_unlogged(slot.page(), &image)?;
        // Lets server tests stall recovery while the named file exists.
        #[cfg(debug_assertions)]
        if let Some(f) = std::env::var_os("MQ_DB_TEST_HANG_RECOVERY")
            && Path::new(&f).exists()
        {
            std::fs::write(Path::new(&f).with_extension("entered"), "")?;

            while Path::new(&f).exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // Lets server tests fail recovery while the named file exists.
        #[cfg(debug_assertions)]
        if std::env::var_os("MQ_DB_TEST_FAIL_RECOVERY").is_some_and(|f| Path::new(&f).exists()) {
            return Err(std::io::Error::other("injected recovery failure").into());
        }

        #[cfg(test)]
        if FAIL_SETTLE.get() {
            return Err(std::io::Error::other("injected recovery failure").into());
        }

        self.page_file.sync_all()
    }

    /// Reads which commit a store file is at without taking the write lock,
    /// so it can be used on a file another process is writing.
    pub fn peek_commit(path: &Path) -> Result<CommitState, MqdbError> {
        let mut page_file = PageFile::open_read_only(path)?;
        let (sb, ..) = newest_commit(&mut page_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;

        Ok(CommitState {
            generation: sb.generation,
            committed_pages: sb.committed_pages,
            catalog_root: sb.catalog_root,
            physical_pages: page_file.num_pages,
            file_version: page_file.version,
        })
    }
}

impl Storage {
    /// Starts logging every commit to `<db>.wal` from the current generation
    /// on. Fails if a log already exists.
    pub fn enable_wal(&mut self) -> Result<crate::wal::Header, MqdbError> {
        if self._lock.is_none() {
            return Err(invalid_data("the write-ahead log needs a writable store"));
        }

        if self.page_file.branch_record().is_some() {
            return Err(invalid_data(
                "a branch has no write-ahead log; vacuum it into a standalone store first",
            ));
        }

        if self.generation == Generation::ZERO
            || !(self.page_file.version.is_current() || self.writes_v9)
        {
            return Err(invalid_data(
                "the write-ahead log needs the current file format; run any command on it with `--yes` to migrate it first",
            ));
        }

        let wal_path = crate::wal::path_for(&self.path);
        let header = self.new_wal_header();
        crate::wal::create(&wal_path, header)?;
        self.page_file
            .attach_wal(crate::wal::Writer::open(&wal_path)?);
        Ok(header)
    }

    fn new_wal_header(&mut self) -> crate::wal::Header {
        crate::wal::Header {
            timeline: crate::wal::new_timeline_id(),
            base_generation: self.generation,
            base_digest: file_fingerprint(&mut self.page_file),
        }
    }

    /// Sets the store's log aside and starts a new timeline at this file.
    fn rotate_wal(&mut self) -> Result<(), MqdbError> {
        let wal_path = crate::wal::path_for(&self.path);
        let header = self.new_wal_header();
        crate::wal::rotate(&wal_path, header)?;
        self.page_file
            .attach_wal(crate::wal::Writer::open(&wal_path)?);
        Ok(())
    }

    pub fn wal_header(&self) -> Option<crate::wal::Header> {
        self.page_file.wal_header()
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub(crate) fn acquire_write_lock(path: &Path) -> Result<DatabaseLock, MqdbError> {
        DatabaseLock::acquire(path)
    }

    fn open_with_lock(path: &Path, lock: Option<DatabaseLock>) -> Result<Self, MqdbError> {
        let mut page_file = if lock.is_some() {
            PageFile::open(path)?
        } else {
            PageFile::open_read_only(path)?
        };
        if lock
            .as_ref()
            .is_some_and(|l| !l.covers_file(page_file.file()))
        {
            return Err(MqdbError::Storage(REPLACED_WHILE_OPENING.into()));
        }
        // Before the log is recovered, which could already lose the commit.
        let journal = match &lock {
            Some(_) => find_journal(path, &mut page_file)?,
            None => None,
        };
        if lock.is_some()
            && page_file.version.is_current()
            && let Some(w) = recover_wal(path, &mut page_file)?
        {
            page_file.attach_wal(w);
        }
        let (newest, ..) = newest_commit(&mut page_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        let Superblock {
            catalog_root,
            generation,
            ..
        } = newest;
        let mut storage = Self {
            page_file,
            _lock: lock,
            path: path.to_path_buf(),
            catalog_root,
            generation,
            catalog_segments: Vec::new(),
            must_reopen: Arc::default(),
            open_page: None,
            writes_v9: false,
            #[cfg(test)]
            fail_superblock_write: false,
            #[cfg(test)]
            fail_superblock_sync: false,
            #[cfg(test)]
            fail_page_sync: false,
            #[cfg(test)]
            fail_record_io_after: None,
        };

        if let Some(journal) = journal {
            storage.finish_interrupted_commit(journal)?;
        }

        if storage._lock.is_some() {
            remove_journal_note(&mut storage.page_file);
        }

        Ok(storage)
    }
    /// Create a new empty database file. Writes file header + empty catalog.
    pub fn create(path: &Path) -> Result<Self, MqdbError> {
        let mut lock = DatabaseLock::acquire(path)?;
        let mut page_file = PageFile::create(path)?;
        lock.acquire_inode_lock(path, None)?;
        // Reserve both superblock pages; zero-magic pages are never selected.
        for slot in Slot::BOTH {
            let page = make_page(PageType::Superblock, slot.page(), None, &[]);

            if page_file.append_page(&page)? != slot.page() {
                return Err(invalid_data("superblock page allocation failed"));
            }
        }

        let (catalog_root, _) = append_catalog(&mut page_file, &[], &CatalogRef::default())?;
        page_file.sync_all()?;
        let committed_pages = page_file.num_pages;
        let commit = Superblock {
            generation: Generation::FIRST,
            catalog_root,
            committed_pages,
        }
        .encode(Slot::A);
        page_file.write_page(Slot::A.page(), &commit)?;
        page_file.sync_all()?;
        Ok(Self {
            page_file,
            _lock: Some(lock),
            path: path.to_path_buf(),
            catalog_root,
            generation: Generation::FIRST,
            catalog_segments: Vec::new(),
            must_reopen: Arc::default(),
            open_page: None,
            writes_v9: false,
            #[cfg(test)]
            fail_superblock_write: false,
            #[cfg(test)]
            fail_superblock_sync: false,
            #[cfg(test)]
            fail_page_sync: false,
            #[cfg(test)]
            fail_record_io_after: None,
        })
    }

    /// Creates `path` as a branch of the store at `base`: it starts at the
    /// base's newest commit and reads that commit's pages from the base file
    /// instead of copying them. Only its own later commits take space. The base
    /// must stay in place and unchanged below that commit, which commits to it
    /// keep true. Rewriting the base (`vacuum`, `save`, migration) does not, so
    /// it is refused while a branch listed in `<base>.branches` still reads it;
    /// a branch moved elsewhere is no longer known to the base.
    pub fn create_branch(base: &Path, path: &Path) -> Result<Self, MqdbError> {
        Self::create_branch_of(base, path, FormatVersion::CURRENT)
    }

    /// [`Self::enable_wal`] as a v9 build did, for tests of merging into one.
    #[doc(hidden)]
    pub fn enable_wal_as_v9(&mut self) -> Result<(), MqdbError> {
        self.write_as_v9()?;
        self.enable_wal().map(drop)
    }

    /// [`Self::create_branch`] off a v9 base, for tests of reading and migrating it.
    #[doc(hidden)]
    pub fn create_branch_as_v9(base: &Path, path: &Path) -> Result<(), MqdbError> {
        Self::create_branch_of(base, path, FormatVersion::V9).map(drop)
    }

    fn create_branch_of(
        base: &Path,
        path: &Path,
        version: FormatVersion,
    ) -> Result<Self, MqdbError> {
        if path.exists() {
            return Err(invalid_data(format!("{} already exists", path.display())));
        }
        let _registry = BranchRegistryLock::acquire(base)?;
        let storage = Self::build_branch(base, path, version)?;
        if let Err(e) = register_branch(base, path).and_then(|()| Self::forget_merges(base, path)) {
            drop(storage);
            let _ = crate::fsio::remove_file(path);
            return Err(e);
        }
        Ok(storage)
    }

    /// Writes the branch file at `path` from the base's newest commit. The
    /// caller holds the base's registry lock and registers the branch.
    fn build_branch(base: &Path, path: &Path, version: FormatVersion) -> Result<Self, MqdbError> {
        let mut base_file = PageFile::open_as_branch_base(base, path)?;

        if base_file.version != version {
            return Err(invalid_data(
                "a branch needs the current file format; run any command on the base with `--yes` to migrate it first",
            ));
        }

        if base_file.layout().is_none() {
            return Err(invalid_data(
                "the base predates branch support; vacuum it first to make it branchable",
            ));
        }

        let (generation, slot, image) = newest_superblock(&mut base_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        let Superblock {
            catalog_root: root,
            committed_pages: pages,
            ..
        } = Superblock::decode(slot, &image, u32::MAX)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        let record = BranchRecord {
            base: base.canonicalize()?,
            pages,
            root,
            digest: catalog_fingerprint(&mut base_file, root)?,
            layout: base_file.layout(),
        };
        // The captured commit goes in its own slot, as the base may have
        // published newer ones since. The other slot keeps an older commit.
        let superblocks = Slot::BOTH.map(|other| {
            if other == slot {
                return *image;
            }

            match base_file.read_page(other.page()) {
                Ok(page)
                    if Superblock::decode(other, &page, pages)
                        .is_some_and(|sb| sb.generation < generation) =>
                {
                    page
                }
                _ => make_page(PageType::Superblock, other.page(), None, &[]),
            }
        });
        let mut lock = DatabaseLock::acquire(path)?;
        let mut page_file = PageFile::create_branch(path, record, base_file)?;
        let init = (|| {
            lock.acquire_inode_lock(path, None)?;

            for slot in Slot::BOTH {
                let page = superblocks[slot.index()];

                if page_file.append_page(&page)? != slot.page() {
                    return Err(invalid_data("superblock page allocation failed"));
                }
            }

            page_file.share_base_pages()?;
            page_file.sync_all()?;
            // The new name is durable only once its directory is synced.
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            crate::fsio::sync_dir(dir)?;
            Ok::<(), MqdbError>(())
        })();
        if let Err(e) = init {
            drop(page_file);
            let _ = crate::fsio::remove_file(path);
            return Err(e);
        }
        Ok(Self {
            page_file,
            _lock: Some(lock),
            path: path.to_path_buf(),
            catalog_root: root,
            generation,
            catalog_segments: Vec::new(),
            must_reopen: Arc::default(),
            open_page: None,
            writes_v9: false,
            #[cfg(test)]
            fail_superblock_write: false,
            #[cfg(test)]
            fail_superblock_sync: false,
            #[cfg(test)]
            fail_page_sync: false,
            #[cfg(test)]
            fail_record_io_after: None,
        })
    }

    /// Rolls the branch at `path` back to its fork point, dropping its commits.
    pub fn reset_branch_to_fork(path: &Path) -> Result<Self, MqdbError> {
        let mut storage = Self::open(path)?;
        let record = storage
            .page_file
            .branch_record()
            .cloned()
            .ok_or_else(|| invalid_data(format!("{} is not a branch", path.display())))?;
        // Branches cut from this one read pages the reset would drop.
        let _registry = BranchRegistryLock::acquire(path)?;
        Self::refuse_if_branched(path)?;
        let generation = storage
            .generation
            .next()
            .ok_or_else(|| invalid_data("catalog generation overflow"))?;
        let slot = Slot::for_generation(generation);
        let commit = Superblock {
            generation,
            catalog_root: record.root,
            committed_pages: record.pages,
        }
        .encode(slot);
        if let Err(e) = storage.write_commit(None, slot, &commit) {
            storage.close();
            return Err(MqdbError::CommitUncertain(e.to_string()));
        }
        // Only now that the fork point is the newest commit may its successors
        // go, and the older superblock, which points at them, with them.
        let other = Slot::BOTH
            .into_iter()
            .find(|s| *s != slot)
            .expect("two slots");
        let blank = make_page(PageType::Superblock, other.page(), None, &[]);
        storage
            .page_file
            .write_page_unlogged(other.page(), &blank)?;
        storage.page_file.sync_all()?;
        storage.page_file.truncate_own_pages()?;
        storage.catalog_root = record.root;
        storage.generation = generation;
        storage.catalog_segments = Vec::new();
        Ok(storage)
    }

    /// Recreates the branch at `path` from its base's newest commit. The new
    /// file is built beside the old and renamed over it, so an interruption
    /// leaves the old branch in place.
    pub fn reset_branch_to_base(path: &Path) -> Result<Self, MqdbError> {
        // Lock, stage, register and publish against one path; a symlink
        // stays in place and its target is replaced.
        let path = &path.canonicalize()?;
        let old = Self::open(path)?;
        let base = old
            .page_file
            .branch_record()
            .map(|r| r.base.clone())
            .ok_or_else(|| invalid_data(format!("{} is not a branch", path.display())))?;
        let _own = BranchRegistryLock::acquire(path)?;
        Self::refuse_if_branched(path)?;
        let _base = BranchRegistryLock::acquire(&base)?;

        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // A private staging directory beside the branch, so the build's lock
        // files go with it. Created exclusively; removed on every exit. Both
        // names are short and fixed so deep paths stay within OS limits.
        let stage_name = format!(
            ".mqdb-reset-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let stage = parent.join(stage_name);
        std::fs::create_dir(&stage)?;
        let result = (|| -> Result<Self, MqdbError> {
            let tmp = stage.join("b");
            let fresh = Self::build_branch(&base, &tmp, old.page_file.version)?;
            let publish = || -> Result<(), MqdbError> {
                register_branch(&base, path)?;
                crate::fsio::rename(&tmp, path)?;
                crate::fsio::sync_dir(parent)?;
                Ok(())
            };
            publish()?;
            Ok(Self::adopt_replacement(old, fresh).0)
        })();
        // Every staging handle is closed by now.
        let _ = std::fs::remove_dir_all(&stage);
        result
    }

    /// Opens the base of a branch to merge into it. A v9 base cannot be
    /// migrated while the branch reads it, so it is written as v9.
    pub(crate) fn open_merge_base(path: &Path) -> Result<Self, MqdbError> {
        let mut storage = Self::open(path)?;
        if storage.page_file.version == FormatVersion::V9 {
            storage.write_as_v9()?;
            storage.continue_v9_wal()?;
        }
        Ok(storage)
    }

    /// Attaches the log of a v9 store, which [`Self::open`] leaves alone. Fails
    /// rather than rotating it if it cannot be shown to continue this file.
    fn continue_v9_wal(&mut self) -> Result<(), MqdbError> {
        let wal_path = crate::wal::path_for(&self.path);
        if !wal_path.exists() {
            return Ok(());
        }

        let header = crate::wal::read_header(&wal_path)?;
        let last = crate::wal::last_commit(&wal_path)?;
        let db = newest_superblock(&mut self.page_file);
        let redo = redo_pending_commit(&wal_path, header, &last, &db, &mut self.page_file, false)?;
        let db = newest_superblock(&mut self.page_file);

        if redo == Redo::Ambiguous || !log_in_step(header, &last, &db, &mut self.page_file) {
            return Err(invalid_data(format!(
                "the write-ahead log {} does not provably continue {}, so the merge could not be \
                 logged. Nothing was merged; move the log aside to merge without it",
                wal_path.display(),
                self.path.display()
            )));
        }

        // Only now that the log is known to be this file's may its tail be cut.
        crate::wal::repair(&wal_path)?;
        let (newest, ..) = newest_commit(&mut self.page_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        self.catalog_root = newest.catalog_root;
        self.generation = newest.generation;
        self.page_file
            .attach_wal(crate::wal::Writer::open(&wal_path)?);
        Ok(())
    }

    /// Writes the branch at `branch`, along with the pages it reads from its
    /// base, to the new file `out` as a standalone store of the same format.
    pub fn export_branch(branch: &Path, out: &Path) -> Result<(), MqdbError> {
        let mut from = Self::open(branch)?;
        if from.page_file.branch_record().is_none() {
            return Err(invalid_data(format!(
                "{} is not a branch",
                branch.display()
            )));
        }

        let (newest, slot, image) = newest_commit(&mut from.page_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        // Fails if `out` exists, and keeps the branch's permissions.
        crate::fsio::create_like(out, branch)?;
        let written = from
            .page_file
            .write_standalone(out, newest.committed_pages, slot, &image);
        if written.is_err() {
            let _ = crate::fsio::remove_file(out);
        }
        written
    }

    /// Publishes the branch at `branch`'s commits on its base when the base
    /// has not committed since the fork: the branch's pages are copied onto
    /// the end of the base unchanged, then one superblock makes them live.
    /// Returns the base's new generation and the number of pages copied.
    pub fn fast_forward_branch(branch: &Path) -> Result<(Generation, u32), MqdbError> {
        let mut from = Self::open(branch)?;
        let record = from
            .page_file
            .branch_record()
            .cloned()
            .ok_or_else(|| invalid_data(format!("{} is not a branch", branch.display())))?;
        let (own_end, own_root) = {
            let (_, slot, image) = newest_superblock(&mut from.page_file)
                .ok_or_else(|| invalid_data("no valid superblock found"))?;
            let sb = Superblock::decode(slot, &image, u32::MAX)
                .ok_or_else(|| invalid_data("no valid superblock found"))?;
            (sb.committed_pages, sb.catalog_root)
        };
        if own_end == record.pages {
            return Err(invalid_data("the branch has no commits to merge"));
        }
        let mut into = Self::open_merge_base(&record.base)?;
        let (_, slot, image) = newest_superblock(&mut into.page_file)
            .ok_or_else(|| invalid_data("no valid superblock found"))?;
        let base_end = Superblock::decode(slot, &image, u32::MAX)
            .ok_or_else(|| invalid_data("no valid superblock found"))?
            .committed_pages;
        if base_end != record.pages || into.page_file.num_pages != record.pages {
            return Err(invalid_data(
                "the base has changed since the branch was created; it cannot be fast-forwarded",
            ));
        }
        for id in record.pages..own_end {
            let page = from.page_file.read_page(PageId::new(id))?;
            if into.page_file.append_page(&page)?.get() != id {
                return Err(invalid_data("page allocation failed while merging"));
            }
        }
        into.page_file.sync_all()?;
        let generation = into
            .generation
            .next()
            .ok_or_else(|| invalid_data("catalog generation overflow"))?;
        let slot = Slot::for_generation(generation);
        let commit = Superblock {
            generation,
            catalog_root: own_root,
            committed_pages: own_end,
        }
        .encode(slot);
        let wal = into
            .page_file
            .wal_record(generation, own_root, slot, &commit)?;
        if let Err(e) = into.write_commit(wal, slot, &commit) {
            into.close();
            return Err(MqdbError::CommitUncertain(e.to_string()));
        }
        Ok((generation, own_end - record.pages))
    }

    /// Remembers that `branch` was merged onto `base`, whose catalog was at
    /// `before` and is now at `after`, so the merge can be reverted.
    pub(crate) fn record_merge(
        base: &Path,
        branch: &Path,
        before: PageId,
        after: PageId,
    ) -> Result<(), MqdbError> {
        let _registry = BranchRegistryLock::acquire(base)?;
        let mut records = merge_records(base)?;
        records.push((merge_key(branch)?, before.get(), after.get()));
        write_merge_records(base, &records)
    }

    /// The catalog roots of the newest recorded merge of `branch` onto `base`.
    pub(crate) fn last_merge(
        base: &Path,
        branch: &Path,
    ) -> Result<Option<(PageId, PageId)>, MqdbError> {
        let key = merge_key(branch)?;
        Ok(merge_records(base)?
            .into_iter()
            .rev()
            .find(|(b, _, _)| *b == key)
            .map(|(_, before, after)| (PageId::new(before), PageId::new(after))))
    }

    /// Drops the newest recorded merge of `branch`, once it is reverted.
    pub(crate) fn forget_last_merge(base: &Path, branch: &Path) -> Result<(), MqdbError> {
        let _registry = BranchRegistryLock::acquire(base)?;
        let key = merge_key(branch)?;
        let mut records = merge_records(base)?;
        if let Some(i) = records.iter().rposition(|(b, _, _)| *b == key) {
            records.remove(i);
        }
        write_merge_records(base, &records)
    }

    /// Drops every recorded merge of `branch`: a new branch at its path is a
    /// different branch.
    fn forget_merges(base: &Path, branch: &Path) -> Result<(), MqdbError> {
        let key = merge_key(branch)?;
        let mut records = merge_records(base)?;
        let before = records.len();
        records.retain(|(b, _, _)| *b != key);
        if records.len() == before {
            return Ok(());
        }
        write_merge_records(base, &records)
    }

    /// Root of the newest committed catalog.
    pub(crate) fn catalog_root(&self) -> PageId {
        self.catalog_root
    }

    /// The base of the branch at `path` and whether it still stands at the
    /// commit the branch was cut from, so the branch can be fast-forwarded.
    pub fn branch_fork_state(path: &Path) -> Result<(PathBuf, bool), MqdbError> {
        let record = page::read_branch_record(path)?
            .ok_or_else(|| invalid_data(format!("{} is not a branch", path.display())))?;
        let unmoved = Self::peek_commit(&record.base)
            .is_ok_and(|c| c.committed_pages == record.pages && c.physical_pages == record.pages);
        Ok((record.base, unmoved))
    }

    /// For a branch: its base and the base's catalog root at the fork point.
    pub(crate) fn fork_point(&self) -> Option<(PathBuf, PageId)> {
        let r = self.page_file.branch_record()?;
        Some((r.base.clone(), r.root))
    }

    /// The catalog as committed at `root`.
    pub(crate) fn catalog_at(&mut self, root: PageId) -> Result<CatalogData, MqdbError> {
        read_catalog_segments(&mut self.page_file, root).map(|(data, _)| data)
    }

    /// Branches that still read the pages of the store at `base`.
    pub fn live_branches(base: &Path) -> Result<Vec<PathBuf>, MqdbError> {
        let listed = match std::fs::read_to_string(branch_registry(base)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut live = Vec::new();
        for line in listed.lines().filter(|l| !l.is_empty()) {
            let branch = PathBuf::from(line);
            match page::read_branch_record(&branch) {
                Ok(Some(r)) if same_file(&r.base, base) => live.push(branch),
                Ok(_) => {}
                Err(MqdbError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                // A branch that cannot be inspected may still depend on the base.
                Err(e) => {
                    return Err(invalid_data(format!(
                        "cannot tell whether the branch {} still reads {} ({e})",
                        branch.display(),
                        base.display()
                    )));
                }
            }
        }
        Ok(live)
    }

    /// Fails while a branch still reads `base`, which a rewrite would break.
    pub(crate) fn refuse_if_branched(base: &Path) -> Result<(), MqdbError> {
        let live = Self::live_branches(base)?;
        if live.is_empty() {
            return Ok(());
        }
        let names: Vec<_> = live.iter().map(|p| p.display().to_string()).collect();
        Err(invalid_data(format!(
            "{} is the base of {}; rewriting it would break them. Merge or delete \
             the branches first, or vacuum each into a standalone store",
            base.display(),
            names.join(", ")
        )))
    }

    /// The store this one was branched from, if it is a branch.
    pub fn branch_base(path: &Path) -> Result<Option<PathBuf>, MqdbError> {
        Ok(page::read_branch_record(path)?.map(|r| r.base))
    }

    /// Opens an existing file, including legacy versions (see [`Storage::file_version`]).
    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        Self::open_within(path, None)
    }

    /// [`open`](Self::open), waiting for no lock past `deadline`.
    pub(crate) fn open_within(path: &Path, deadline: Option<Instant>) -> Result<Self, MqdbError> {
        let mut attempt = 1;

        loop {
            let lock = DatabaseLock::acquire_within(path, deadline)?;

            match Self::open_with_lock(path, Some(lock)) {
                Err(MqdbError::Storage(m)) if m == REPLACED_WHILE_OPENING && attempt < 20 => {
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Opens without the writer lock; immutable roots keep reads consistent.
    pub fn open_read_only(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with_lock(path, None)
    }

    /// The file-format version that was read.
    pub fn file_version(&self) -> FormatVersion {
        self.page_file.version
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Total pages in the file, including the header and catalog pages.
    pub fn num_pages(&self) -> u32 {
        self.page_file.num_pages
    }

    pub(crate) fn same_backing_file(&self, path: &Path) -> Result<bool, MqdbError> {
        Ok(resolve_identity(&self.path)? == resolve_identity(path)?)
    }

    fn into_lock(self) -> DatabaseLock {
        self._lock.expect("a replacement handle must be writable")
    }

    /// Adopts the renamed `replacement`, keeping the sidecar lock. Infallible: a
    /// log setup error is returned beside the handle.
    pub(crate) fn adopt_replacement(
        previous: Self,
        mut replacement: Self,
    ) -> (Self, Option<MqdbError>) {
        let path = previous.path.clone();
        let old_header = previous.page_file.wal_header();
        let mut lock = previous.into_lock();
        let inode = replacement._lock.as_mut().and_then(|l| l.take_inode_lock());
        lock.adopt_inode_lock(inode);
        replacement._lock = Some(lock);
        replacement.path = path.clone();
        let mut error = None;
        // The old log cannot be continued over a new page layout.
        if old_header.is_some() {
            error = replacement.rotate_wal().err();
        }

        (replacement, error)
    }

    /// Reopens a migrated store under the same lock and starts a new log timeline.
    pub(crate) fn restart_wal_after_migrate(
        path: &Path,
        mut lock: DatabaseLock,
        mut replacement: Self,
    ) -> Result<(), MqdbError> {
        lock.adopt_inode_lock(replacement._lock.as_mut().and_then(|l| l.take_inode_lock()));
        // Not `open_with_lock`: the old log must not be recovered onto the
        // rewritten file.
        replacement._lock = Some(lock);
        replacement.path = path.to_path_buf();
        replacement.rotate_wal()
    }

    /// Writes documents the way format v9 did from here on, to merge into a v9
    /// base and to make v9 stores for tests.
    pub(crate) fn write_as_v9(&mut self) -> Result<(), MqdbError> {
        self.writes_v9 = true;
        self.page_file.set_version(FormatVersion::V9)
    }

    /// Write one document's blocks to the page file and return where they are.
    pub fn write_document(&mut self, doc: &Document) -> Result<BlobRef, MqdbError> {
        self.check_commit_certain()?;
        let mut bytes = Vec::new();

        for block in &doc.blocks {
            bytes.extend_from_slice(&encode_block(block));
        }

        if self.page_file.version.has_packed_records() {
            return self.write_packed(&bytes);
        }

        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(PAGE_BODY_SIZE).collect()
        };

        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (index, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[index];
            let next_page = page_ids.get(index + 1).copied();
            let page_type = if index == 0 {
                PageType::BlockData
            } else {
                PageType::Overflow
            };
            let page = make_page(page_type, page_id, next_page, chunk);
            self.page_file.append_page(&page)?;
        }

        page_ids
            .first()
            .copied()
            .map(BlobRef::Chain)
            .ok_or_else(|| invalid_data("document page chain is empty"))
    }

    /// Read all blocks for a document given where they are and how many there are.
    pub fn read_blocks(
        &mut self,
        at: Option<BlobRef>,
        num_blocks: u32,
    ) -> Result<Vec<Block>, MqdbError> {
        if num_blocks == 0 {
            return Ok(Vec::new());
        }

        decode_blocks(&self.read_block_bytes(at)?, num_blocks)
    }

    /// The undecoded blocks starting at `first_page`, for [`decode_blocks`].
    pub(crate) fn read_block_bytes(&mut self, at: Option<BlobRef>) -> Result<Vec<u8>, MqdbError> {
        match at.ok_or_else(|| invalid_data("a document with blocks has no block page"))? {
            BlobRef::Chain(first_page) => self.read_block_chain(first_page),
            BlobRef::Packed { page, offset, len } => self.read_packed(page, offset, len),
        }
    }

    fn read_block_chain(&mut self, first_page: PageId) -> Result<Vec<u8>, MqdbError> {
        let mut bytes = Vec::new();
        let mut page_id = first_page;
        let mut visited = HashSet::new();
        let mut first = true;

        loop {
            if !visited.insert(page_id) {
                return Err(invalid_data("block page chain contains a cycle"));
            }

            let page = self.page_file.read_page(page_id)?;
            let PageHeader {
                page_type,
                page_id: stored_page_id,
                next_page,
                ..
            } = parse_page_header(&page);
            let expected_type = if first {
                PageType::BlockData
            } else {
                PageType::Overflow
            };
            if page_type != expected_type {
                return Err(invalid_data(format!(
                    "unexpected page type {page_type} in block chain; expected {expected_type}"
                )));
            }

            if stored_page_id != page_id {
                return Err(invalid_data(format!(
                    "block page header mismatch: expected {page_id}, found {stored_page_id}"
                )));
            }

            bytes.extend_from_slice(&page[PAGE_HEADER_SIZE..]);

            let Some(next) = next_page else {
                break;
            };
            page_id = next;
            first = false;
        }

        Ok(bytes)
    }

    /// Save catalog (call after all write_document calls).
    pub fn flush_catalog(&mut self, catalog: &CatalogRef) -> Result<(), MqdbError> {
        self.flush_catalog_and_files(catalog, &SourceChanges::default())
    }

    /// [`flush_catalog`](Self::flush_catalog) that also replaces the Markdown files in
    /// `sources`. After a crash, opening the store for writing finds both or neither.
    pub(crate) fn flush_catalog_and_files(
        &mut self,
        catalog: &CatalogRef,
        sources: &SourceChanges,
    ) -> Result<(), MqdbError> {
        self.check_commit_certain()?;
        let version = self.page_file.version;

        if !version.is_current() && !self.writes_v9 {
            return Err(invalid_data(format!(
                "store file is format v{version}; migrate it before writing"
            )));
        }

        self.flush_records()?;

        let (catalog_root, segments) =
            append_catalog(&mut self.page_file, &self.catalog_segments, catalog)?;
        // A commit record must never point at unsynced catalog pages.
        self.sync_pages()?;
        let generation = self
            .generation
            .next()
            .ok_or_else(|| invalid_data("catalog generation overflow"))?;
        let slot = Slot::for_generation(generation);
        let commit = Superblock {
            generation,
            catalog_root,
            committed_pages: self.page_file.num_pages,
        }
        .encode(slot);
        let record = self
            .page_file
            .wal_record(generation, catalog_root, slot, &commit)?;

        if !sources.is_empty() {
            self.write_sources(sources, CommitId::new(generation, catalog_root))?;
        }

        // From here a failure leaves the commit possibly durable, and the undo
        // journal for the next open to act on.
        if let Err(e) = self.write_commit(record, slot, &commit) {
            self.close();
            return Err(MqdbError::CommitUncertain(e.to_string()));
        }

        self.catalog_root = catalog_root;
        self.generation = generation;
        self.catalog_segments = segments;

        if !sources.is_empty() {
            UndoJournal::remove(&self.path);
            remove_journal_note(&mut self.page_file);
        }

        Ok(())
    }

    fn commit_id(&self) -> CommitId {
        CommitId::new(self.generation, self.catalog_root)
    }

    /// Closes the store if some files could not be put back, so that no commit
    /// follows before the journal is used.
    fn write_sources(&mut self, sources: &SourceChanges, after: CommitId) -> Result<(), MqdbError> {
        // Without an identity a journal could not be told from a copied one.
        let store = journal_identity(self.page_file.file());
        let journaled = store.is_some();

        if let Some(store) = store {
            // Another name for the store would not lead to its journal.
            if link_count(&self.path).is_some_and(|n| n > 1) {
                return Err(MqdbError::Storage(format!(
                    "cannot change Markdown files through {}: it has several hard links; \
                     copy it to a file of its own first",
                    self.path.display()
                )));
            }

            let note = JournalNote::new(&self.path, store.clone()).encode()?;
            UndoJournal::write(&self.path, store, self.commit_id(), after, sources)?;
            // Durable before any file changes, for names the store is given later.
            self.append_journal_note(&note)
                .and_then(|()| self.page_file.sync_all())
                .inspect_err(|_| {
                    UndoJournal::remove(&self.path);
                    self.close();
                })?;
        }

        match sources.write() {
            Ok(()) => Ok(()),
            Err(failed) if journaled && !failed.restored => {
                self.close();
                Err(MqdbError::CommitUncertain(failed.error.to_string()))
            }
            Err(failed) => {
                UndoJournal::remove(&self.path);
                remove_journal_note(&mut self.page_file);
                Err(failed.error)
            }
        }
    }

    /// Not logged: the note is no part of the commit.
    fn append_journal_note(&mut self, note: &[u8]) -> Result<(), MqdbError> {
        let page_id = PageId::new(self.page_file.num_pages);
        let page = make_page(PageType::JournalNote, page_id, None, note);
        self.page_file.append_page_unlogged(&page)?;
        Ok(())
    }

    fn finish_interrupted_commit(&mut self, journal: UndoJournal) -> Result<(), MqdbError> {
        let store = journal_identity(self.page_file.file());

        if journal.is_committed(store.as_deref(), self.commit_id()) {
            // The journal may go only once the commit cannot be lost any more.
            self.settle_commit()?;
        } else {
            journal.undo(store.as_deref(), self.commit_id())?;
        }

        journal.discard();
        Ok(())
    }

    /// Syncs the pages a commit is about to refer to. Pages whose sync failed may
    /// be gone yet look clean, so a later sync proves nothing about them.
    fn sync_pages(&mut self) -> Result<(), MqdbError> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_page_sync) {
            self.close();
            return Err(std::io::Error::other("injected page sync failure").into());
        }

        self.page_file.sync_all().inspect_err(|_| self.close())
    }

    fn write_commit(
        &mut self,
        record: Option<crate::wal::Commit>,
        slot: Slot,
        superblock: &[u8; page::PAGE_SIZE],
    ) -> Result<(), MqdbError> {
        // Write-ahead: the log has the commit durably before the store file does.
        if let Some(record) = record {
            self.page_file.wal_commit(&record)?;
        }

        // Lets server tests fail one commit: the named file is consumed.
        #[cfg(debug_assertions)]
        if std::env::var_os("MQ_DB_TEST_FAIL_COMMIT")
            .is_some_and(|f| std::fs::remove_file(f).is_ok())
        {
            return Err(std::io::Error::other("injected commit failure").into());
        }
        #[cfg(test)]
        if self.fail_superblock_write {
            return Err(std::io::Error::other("injected superblock write failure").into());
        }

        self.page_file
            .write_page_unlogged(slot.page(), superblock)?;
        #[cfg(test)]
        if self.fail_superblock_sync {
            return Err(std::io::Error::other("injected superblock sync failure").into());
        }

        self.page_file.sync_all()
    }

    /// Read the catalog.
    pub fn load_catalog(&mut self) -> Result<CatalogData, MqdbError> {
        if self.generation != Generation::ZERO {
            let (data, segments) = read_catalog_segments(&mut self.page_file, self.catalog_root)?;
            self.catalog_segments = segments;
            Ok(data)
        } else {
            read_catalog(&mut self.page_file)
        }
    }

    /// Write raw index bytes as a chained page sequence. Returns the first page id.
    pub fn write_index(&mut self, bytes: &[u8]) -> Result<PageId, MqdbError> {
        self.check_commit_certain()?;
        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(PAGE_BODY_SIZE).collect()
        };

        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (i, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[i];
            let next_page = page_ids.get(i + 1).copied();
            let page_type = if i == 0 {
                PageType::Index
            } else {
                PageType::Overflow
            };
            let page = make_page(page_type, page_id, next_page, chunk);
            self.page_file.append_page(&page)?;
        }

        page_ids
            .first()
            .copied()
            .ok_or_else(|| invalid_data("empty index page chain"))
    }

    /// Writes a document's secondary index, packed with other records.
    pub(crate) fn write_document_index(&mut self, bytes: &[u8]) -> Result<BlobRef, MqdbError> {
        self.check_commit_certain()?;

        if self.page_file.version.has_packed_records() {
            self.write_packed(bytes)
        } else {
            self.write_index(bytes).map(BlobRef::Chain)
        }
    }

    pub(crate) fn read_document_index(&mut self, at: BlobRef) -> Result<Vec<u8>, MqdbError> {
        match at {
            BlobRef::Chain(first_page) => self.read_index_bytes(first_page),
            BlobRef::Packed { page, offset, len } => self.read_packed(page, offset, len),
        }
    }

    /// Read all bytes from an index page chain starting at `first_page`.
    pub fn read_index_bytes(&mut self, first_page: PageId) -> Result<Vec<u8>, MqdbError> {
        let mut bytes = Vec::new();
        let mut page_id = first_page;
        let mut visited = HashSet::new();
        let mut first = true;

        loop {
            if !visited.insert(page_id) {
                return Err(invalid_data("index page chain contains a cycle"));
            }

            let page = self.page_file.read_page(page_id)?;
            let PageHeader {
                page_type,
                page_id: stored_page_id,
                next_page,
                ..
            } = parse_page_header(&page);

            let expected = if first {
                PageType::Index
            } else {
                PageType::Overflow
            };
            if page_type != expected {
                return Err(invalid_data(format!(
                    "unexpected page type {page_type} in index chain; expected {expected}"
                )));
            }

            if stored_page_id != page_id {
                return Err(invalid_data(format!(
                    "index page header mismatch: expected {page_id}, found {stored_page_id}"
                )));
            }

            bytes.extend_from_slice(&page[PAGE_HEADER_SIZE..]);

            let Some(next) = next_page else {
                break;
            };
            page_id = next;
            first = false;
        }

        Ok(bytes)
    }

    /// Write a fresh chain of table-row pages, starting a brand-new table.
    /// Returns `(first_page, last_page)`, or `None` if `rows` is empty (nothing written).
    pub fn write_table_rows(
        &mut self,
        rows: &[Vec<Cell>],
    ) -> Result<Option<(PageId, PageId)>, MqdbError> {
        self.write_table_row_chunks(rows, PageType::TableData)
    }

    /// Append `rows` after an existing table-row chain by writing new pages
    /// and relinking the current tail (`tail_page`) to point at them.
    /// Returns the new tail page id (unchanged if `rows` is empty).
    pub fn append_table_rows(
        &mut self,
        tail_page: PageId,
        rows: &[Vec<Cell>],
    ) -> Result<PageId, MqdbError> {
        if rows.is_empty() {
            return Ok(tail_page);
        }

        // Appended pages are all OVERFLOW; only a table's head is TABLE_DATA.
        let (first_new, last_new) =
            self.write_len_prefixed_chain(&encode_table_rows(rows), PageType::Overflow)?;
        self.relink_next(tail_page, Some(first_new))?;
        Ok(last_new)
    }

    /// Each table-data/overflow page reserves its first 2 bytes for the real
    /// length of the chunk it holds, so a short chunk never needs padding.
    fn write_table_row_chunks(
        &mut self,
        rows: &[Vec<Cell>],
        head_page_type: PageType,
    ) -> Result<Option<(PageId, PageId)>, MqdbError> {
        if rows.is_empty() {
            return Ok(None);
        }

        self.write_len_prefixed_chain(&encode_table_rows(rows), head_page_type)
            .map(Some)
    }

    fn write_len_prefixed_chain(
        &mut self,
        bytes: &[u8],
        head_page_type: PageType,
    ) -> Result<(PageId, PageId), MqdbError> {
        self.check_commit_certain()?;
        let chunks: Vec<&[u8]> = bytes.chunks(TABLE_ROW_PAGE_CAPACITY).collect();
        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (index, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[index];
            let next_page = page_ids.get(index + 1).copied();
            let page_type = if index == 0 {
                head_page_type
            } else {
                PageType::Overflow
            };
            let mut body = Vec::with_capacity(TABLE_CHUNK_SIZE_LEN + chunk.len());
            body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            body.extend_from_slice(chunk);
            let page = make_page(page_type, page_id, next_page, &body);
            self.page_file.append_page(&page)?;
        }

        let first = *page_ids.first().expect("callers pass non-empty bytes");
        let last = *page_ids.last().expect("callers pass non-empty bytes");
        Ok((first, last))
    }

    /// Persists rows as segments plus a directory. Segments of `old` with
    /// `first_page.is_some()` are reused; dirty and new rows are re-cut. Returns the
    /// directory page (`None` if empty) and the segments.
    pub(crate) fn write_table_segments(
        &mut self,
        rows: &Rows,
        old: &[RowSegment],
    ) -> Result<(Option<PageId>, Vec<RowSegment>), MqdbError> {
        if rows.is_empty() {
            return Ok((None, Vec::new()));
        }

        let covered: usize = old.iter().map(|s| s.len as usize).sum();
        let old = if covered > rows.len() { &[] } else { old };
        let covered = if old.is_empty() { 0 } else { covered };

        let mut out: Vec<RowSegment> = Vec::with_capacity(old.len() + 1);
        // Start of the pending run of rows that must be (re)written.
        let mut run_start: Option<usize> = None;
        let mut pos = 0usize;

        for seg in old {
            let end = pos + seg.len as usize;

            if seg.first_page.is_none() {
                run_start.get_or_insert(pos);
            } else {
                if let Some(start) = run_start.take() {
                    self.write_segment_run(rows, start..pos, &mut out)?;
                }

                out.push(*seg);
            }
            pos = end;
        }

        if covered < rows.len() {
            // Top up a short clean tail segment instead of leaving a sliver.
            if run_start.is_none()
                && let Some(last) = out.last()
                && (last.len as usize) < MAX_SEGMENT_ROWS
            {
                let last = out.pop().expect("checked above");
                run_start = Some(covered - last.len as usize);
            }
            run_start.get_or_insert(covered);
        }

        if let Some(start) = run_start {
            self.write_segment_run(rows, start..rows.len(), &mut out)?;
        }

        let mut dir = Vec::with_capacity(out.len() * 8);

        for seg in &out {
            dir.extend_from_slice(&PageId::raw_link(seg.first_page).to_le_bytes());
            dir.extend_from_slice(&seg.len.to_le_bytes());
        }

        let (dir_first, _) = self.write_len_prefixed_chain(&dir, PageType::TableDir)?;
        Ok((Some(dir_first), out))
    }

    /// Cut `range` of `rows` into segments of about `SEGMENT_TARGET_BYTES` and write each.
    fn write_segment_run(
        &mut self,
        rows: &Rows,
        range: std::ops::Range<usize>,
        out: &mut Vec<RowSegment>,
    ) -> Result<(), MqdbError> {
        let mut start = range.start;
        let mut bytes = 0usize;

        for i in range.clone() {
            bytes += rows[i]
                .iter()
                .map(|c| c.as_ref().map_or(0, |text| text.len()) + 4)
                .sum::<usize>();
            let count = i + 1 - start;

            if bytes >= SEGMENT_TARGET_BYTES || count >= MAX_SEGMENT_ROWS || i + 1 == range.end {
                let (first, _) = self.write_len_prefixed_chain(
                    &encode_table_rows((start..=i).map(|i| rows[i].as_slice())),
                    PageType::TableData,
                )?;
                out.push(RowSegment {
                    first_page: Some(first),
                    len: count as u32,
                });
                start = i + 1;
                bytes = 0;
            }
        }

        Ok(())
    }

    /// Page ids the next `count` `append_page` calls will get, so a chain can be
    /// written in one pass.
    fn reserve_page_ids(&self, count: usize) -> Result<Vec<PageId>, MqdbError> {
        let start = self.page_file.num_pages;
        (0..count as u32)
            .map(|i| {
                start
                    .checked_add(i)
                    .map(PageId::new)
                    .ok_or_else(|| invalid_data("page count overflow"))
            })
            .collect()
    }

    /// Rewrites only a page's `next_page` pointer.
    fn relink_next(&mut self, page_id: PageId, next_page: Option<PageId>) -> Result<(), MqdbError> {
        let page = self.page_file.read_page(page_id)?;
        let PageHeader {
            page_type,
            page_id: stored_page_id,
            ..
        } = parse_page_header(&page);
        let body = &page[PAGE_HEADER_SIZE..];
        let relinked = make_page(page_type, stored_page_id, next_page, body);
        self.page_file.write_page(page_id, &relinked)
    }

    /// Read all rows for a table given its chain head, row count, and column count.
    pub fn read_table_rows(
        &mut self,
        first_page: Option<PageId>,
        num_rows: u32,
        num_cols: usize,
    ) -> Result<Vec<Vec<Cell>>, MqdbError> {
        Ok(self.read_table(first_page, num_rows, num_cols)?.0)
    }

    /// Like [`read_table_rows`](Self::read_table_rows), also returning the
    /// table's segments (empty for the legacy single-chain layout).
    pub(crate) fn read_table(
        &mut self,
        first_page: Option<PageId>,
        num_rows: u32,
        num_cols: usize,
    ) -> Result<(Vec<Vec<Cell>>, Vec<RowSegment>), MqdbError> {
        let Some(first_page) = first_page.filter(|_| num_rows > 0) else {
            return Ok((Vec::new(), Vec::new()));
        };

        let PageHeader {
            page_type: head_type,
            ..
        } = parse_page_header(&self.page_file.probe_page(first_page)?);

        if head_type != PageType::TableDir {
            let bytes = self.read_len_prefixed_chain(first_page, PageType::TableData)?;
            return Ok((
                decode_table_rows(&bytes, num_rows as usize, num_cols)?,
                Vec::new(),
            ));
        }

        let dir = self.read_len_prefixed_chain(first_page, PageType::TableDir)?;

        if !dir.len().is_multiple_of(SEGMENT_ENTRY_LEN) {
            return Err(invalid_data("table segment directory length"));
        }

        // A row is at least one byte per column on disk, in some page.
        let mut rows = Vec::with_capacity(num_rows.min(1 << 16) as usize);
        let mut segments = Vec::with_capacity(dir.len() / SEGMENT_ENTRY_LEN);

        for entry in dir.as_chunks::<SEGMENT_ENTRY_LEN>().0 {
            let mut d = Decoder::new(entry);
            let first_page = d.read_page_link()?;
            let len = d.read_u32()?;
            let Some(first_page) =
                first_page.filter(|_| len != 0 && rows.len() + len as usize <= num_rows as usize)
            else {
                return Err(invalid_data("table segment directory entry"));
            };
            let bytes = self.read_len_prefixed_chain(first_page, PageType::TableData)?;
            rows.extend(decode_table_rows(&bytes, len as usize, num_cols)?);
            segments.push(RowSegment {
                first_page: Some(first_page),
                len,
            });
        }

        if rows.len() != num_rows as usize {
            return Err(invalid_data("table segment row count mismatch"));
        }

        Ok((rows, segments))
    }

    fn read_len_prefixed_chain(
        &mut self,
        first_page: PageId,
        head_type: PageType,
    ) -> Result<Vec<u8>, MqdbError> {
        let mut bytes = Vec::new();
        let mut page_id = first_page;
        let mut visited = HashSet::new();
        let mut first = true;

        loop {
            if !visited.insert(page_id) {
                return Err(invalid_data("table row page chain contains a cycle"));
            }

            let page = self.page_file.read_page(page_id)?;
            let PageHeader {
                page_type,
                page_id: stored_page_id,
                next_page,
                ..
            } = parse_page_header(&page);
            let expected_type = if first { head_type } else { PageType::Overflow };

            if page_type != expected_type {
                return Err(invalid_data(format!(
                    "unexpected page type {page_type} in table row chain; expected {expected_type}"
                )));
            }

            if stored_page_id != page_id {
                return Err(invalid_data(format!(
                    "table row page header mismatch: expected {page_id}, found {stored_page_id}"
                )));
            }

            let body = &page[PAGE_HEADER_SIZE..];
            let chunk_len = usize::from(Decoder::new(body).read_u16()?);
            let chunk_end = chunk_len
                .checked_add(TABLE_CHUNK_SIZE_LEN)
                .ok_or_else(|| invalid_data("table row page chunk length overflow"))?;
            if chunk_end > body.len() {
                return Err(invalid_data("table row page chunk length out of bounds"));
            }

            bytes.extend_from_slice(&body[TABLE_CHUNK_SIZE_LEN..chunk_end]);

            let Some(next) = next_page else {
                break;
            };
            page_id = next;
            first = false;
        }

        Ok(bytes)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SETTLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) mod tests;
