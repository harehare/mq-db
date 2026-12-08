pub mod catalog;
pub mod codec;
pub mod page;

use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};

use fs2::FileExt;

use crate::{
    block::Block,
    document::Document,
    error::MqdbError,
    indexes::TokenizerKind,
    storage::{
        catalog::{
            CatalogData, CatalogEntry, CatalogSegment, CustomTableEntry, VectorIndexEntry,
            ViewEntry, append_catalog, read_catalog, read_catalog_segments, write_catalog,
        },
        codec::{decode_block, decode_table_rows, encode_block, encode_table_rows},
        page::{
            FILE_VERSION, PAGE_BODY_SIZE, PAGE_HEADER_SIZE, PAGE_TYPE_BLOCK_DATA, PAGE_TYPE_INDEX,
            PAGE_TYPE_OVERFLOW, PAGE_TYPE_TABLE_DATA, PAGE_TYPE_TABLE_DIR, PageFile, make_page,
            parse_page_header,
        },
    },
};

/// Usable bytes per table-row page, reserving 2 bytes for the page's real
/// (unpadded) chunk length. See [`Storage::write_table_row_chunks`].
const TABLE_ROW_PAGE_CAPACITY: usize = PAGE_BODY_SIZE - 2;

/// One independently stored slice of a custom table's rows.
/// `first_page == 0` marks a slice whose rows changed since it was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowSegment {
    pub first_page: u32,
    pub len: u32,
}

impl RowSegment {
    /// Drop segments past `rows`; a cut one becomes dirty.
    pub(crate) fn truncate(segments: &mut Vec<RowSegment>, rows: usize) {
        let mut covered = 0usize;
        let mut keep = 0usize;
        for seg in segments.iter_mut() {
            if covered >= rows {
                break;
            }
            let end = covered + seg.len as usize;
            if end > rows {
                *seg = RowSegment {
                    first_page: 0,
                    len: (rows - covered) as u32,
                };
            }
            covered = end.min(rows);
            keep += 1;
        }
        segments.truncate(keep);
    }
}

/// Encoded size at which a new row segment is closed.
const SEGMENT_TARGET_BYTES: usize = 32 * 1024;
const MAX_SEGMENT_ROWS: usize = 256;

pub struct Storage {
    page_file: PageFile,
    /// Held for the complete lifetime of a writable storage handle.  The
    /// sidecar is stable across `save()`'s rename, unlike an inode lock on
    /// the database file itself.
    _lock: Option<DatabaseLock>,
    path: PathBuf,
    catalog_root: u32,
    generation: u64,
    /// Document segments of the committed catalog, reused by the next commit.
    catalog_segments: Vec<CatalogSegment>,
}

const PAGE_TYPE_SUPERBLOCK: u32 = 7;
const SUPERBLOCK_MAGIC: u32 = 0x4D51_5342; // "MQSB"
const SUPERBLOCK_A: u32 = 1;
const SUPERBLOCK_B: u32 = 2;

pub(crate) struct DatabaseLock {
    _file: File,
    /// Second lock keyed by inode, held in addition to `_file` whenever the
    /// database file exists yet, so hard-link aliases (different paths,
    /// same inode) still contend for one lock. `create` runs its acquire
    /// before the file exists, so it can only take the path-keyed lock;
    /// this field stays `None` in that case.
    _inode_file: Option<File>,
}

/// Filesystem identity of a database path; hard-link aliases share `Inode`.
#[derive(Clone, PartialEq, Eq)]
enum FileIdentity {
    /// Device + inode (Unix) / volume + file index (Windows) of an existing file.
    Inode(String),
    /// Normalized path, used only when the file doesn't exist yet.
    Path(PathBuf),
}

#[cfg(unix)]
fn inode_key(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(format!("u{:x}.{:x}", meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn inode_key(path: &Path) -> Option<String> {
    // MetadataExt::volume_serial_number/file_index need unstable windows_by_handle.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = std::fs::File::open(path).ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let file_index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some(format!("w{:x}.{:x}", info.dwVolumeSerialNumber, file_index))
}

#[cfg(not(any(unix, windows)))]
fn inode_key(_path: &Path) -> Option<String> {
    None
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

fn open_and_lock(lock_path: &Path) -> Result<File, MqdbError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // The lock file is a stable coordination inode; never erase it
        // when another process is merely attempting to acquire its lock.
        .truncate(false)
        .open(lock_path)?;
    file.try_lock_exclusive().map_err(|err| {
        MqdbError::Storage(format!(
            "database is already open for writing (lock: {}): {err}",
            lock_path.display()
        ))
    })?;
    Ok(file)
}

/// Directory for inode-keyed lock sidecars. Deliberately independent of any
/// alias's parent directory: two hard links to the same inode can live under
/// different directories, but the inode lock must still resolve to one
/// shared sidecar so they contend for it.
fn inode_lock_dir() -> PathBuf {
    std::env::temp_dir()
}

fn inode_lock_path(key: &str) -> PathBuf {
    inode_lock_dir().join(format!(".{key}.mq-db.lock"))
}

impl DatabaseLock {
    fn acquire(path: &Path) -> Result<Self, MqdbError> {
        let path_identity = normalized_path_identity(path)?;
        let file = open_and_lock(&PathBuf::from(format!(
            "{}.lock",
            path_identity.to_string_lossy()
        )))?;
        let mut lock = Self {
            _file: file,
            _inode_file: None,
        };
        lock.acquire_inode_lock(path)?;
        Ok(lock)
    }

    /// Take the inode-keyed lock too, once the database file exists. A
    /// no-op if already held, or if `path` still doesn't exist (e.g. called
    /// from `acquire` by `Storage::create`, before the file is made); the
    /// caller retries this after creating the file.
    fn acquire_inode_lock(&mut self, path: &Path) -> Result<(), MqdbError> {
        if self._inode_file.is_some() {
            return Ok(());
        }
        let Some(key) = inode_key(path) else {
            return Ok(());
        };
        self._inode_file = Some(open_and_lock(&inode_lock_path(&key))?);
        Ok(())
    }

    /// Take the inode-keyed lock file, leaving `self` without one.
    fn take_inode_lock(&mut self) -> Option<File> {
        self._inode_file.take()
    }

    /// Adopt an already-held inode lock in place of whatever `self` has.
    /// Avoids a re-acquire gap: see [`Storage::reopen_after_replace`].
    fn adopt_inode_lock(&mut self, inode_file: Option<File>) {
        self._inode_file = inode_file;
    }
}

fn superblock_page(
    page_id: u32,
    generation: u64,
    catalog_root: u32,
    committed_pages: u32,
) -> [u8; crate::storage::page::PAGE_SIZE] {
    let mut body = [0u8; PAGE_BODY_SIZE];
    body[0..4].copy_from_slice(&SUPERBLOCK_MAGIC.to_le_bytes());
    body[4..12].copy_from_slice(&generation.to_le_bytes());
    body[12..16].copy_from_slice(&catalog_root.to_le_bytes());
    body[16..20].copy_from_slice(&committed_pages.to_le_bytes());
    make_page(PAGE_TYPE_SUPERBLOCK, page_id, 0, &body)
}

fn decode_superblock(
    page_id: u32,
    page: &[u8; crate::storage::page::PAGE_SIZE],
    physical_pages: u32,
) -> Option<(u64, u32)> {
    let (page_type, _, stored_page_id, next_page) = parse_page_header(page);
    if page_type != PAGE_TYPE_SUPERBLOCK || stored_page_id != page_id || next_page != 0 {
        return None;
    }
    let body = &page[PAGE_HEADER_SIZE..];
    if u32::from_le_bytes(body[0..4].try_into().ok()?) != SUPERBLOCK_MAGIC {
        return None;
    }
    let generation = u64::from_le_bytes(body[4..12].try_into().ok()?);
    let catalog_root = u32::from_le_bytes(body[12..16].try_into().ok()?);
    let committed_pages = u32::from_le_bytes(body[16..20].try_into().ok()?);
    if generation == 0
        || catalog_root < 3
        || catalog_root >= committed_pages
        || committed_pages > physical_pages
    {
        return None;
    }
    Some((generation, catalog_root))
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

/// The newest valid superblock: `(generation, slot, page image)`.
fn newest_superblock(
    page_file: &mut PageFile,
) -> Option<(u64, u32, Box<[u8; crate::storage::page::PAGE_SIZE]>)> {
    let mut best = None;
    for slot in [SUPERBLOCK_A, SUPERBLOCK_B] {
        if let Ok(page) = page_file.read_page(slot)
            && let Some((generation, _)) = decode_superblock(slot, &page, page_file.num_pages)
            && best.as_ref().is_none_or(|(g, _, _)| generation > *g)
        {
            best = Some((generation, slot, Box::new(page)));
        }
    }
    best
}

/// Fingerprint of the file's current catalog (0 if it has none): what
/// a log header records to say which file its first commit builds on.
fn file_fingerprint(page_file: &mut PageFile) -> u64 {
    let Some((_, _, image)) = newest_superblock(page_file) else {
        return 0;
    };
    let root = u32::from_le_bytes(
        image[PAGE_HEADER_SIZE + 12..PAGE_HEADER_SIZE + 16]
            .try_into()
            .expect("4 bytes"),
    );
    crate::storage::catalog::catalog_fingerprint(page_file, root).unwrap_or(0)
}

/// Whether log commit `c` is the commit `page_file` is at: same superblock
/// image and slot, and the same catalog root content (the superblock alone
/// repeats across files of the same shape).
fn commit_matches_file(
    c: &crate::wal::Commit,
    slot: u32,
    image: &crate::wal::PageImage,
    page_file: &mut PageFile,
) -> bool {
    let root = u32::from_le_bytes(
        image[PAGE_HEADER_SIZE + 12..PAGE_HEADER_SIZE + 16]
            .try_into()
            .expect("4 bytes"),
    );
    c.slot == slot
        && c.superblock[..] == image[..]
        && crate::storage::catalog::catalog_fingerprint(page_file, root)
            .is_ok_and(|d| d == c.root_digest)
}

/// Whether the log at `wal_path` provably continues the store file at
/// `store`: its header fingerprints this file at the file's generation, or it
/// holds the commit the file is at and that commit matches the file.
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
    /// Only the header's base fingerprint ties the log to the file. For a v8
    /// log that digest ignores table rows, so a same-shaped replacement file
    /// is indistinguishable from an interrupted commit; nothing was applied.
    Ambiguous,
}

/// Redoes the log's last commit in `page_file` when the file is exactly one
/// commit behind and the log provably continues it. With `allow_weak`, a log
/// vouched for only by its header fingerprint is replayed too; without it
/// that case is reported as [`Redo::Ambiguous`] and left untouched.
fn redo_pending_commit(
    wal_path: &Path,
    header: crate::wal::Header,
    last: &Option<crate::wal::Commit>,
    db: &Option<(u64, u32, Box<[u8; crate::storage::page::PAGE_SIZE]>)>,
    page_file: &mut PageFile,
    allow_weak: bool,
) -> Result<Redo, MqdbError> {
    use crate::wal;
    let db_generation = db.as_ref().map_or(0, |(g, _, _)| *g);
    let Some(c) = last else { return Ok(Redo::No) };
    if c.generation != db_generation + 1 || db_generation == 0 {
        return Ok(Redo::No);
    }
    // The log header records no fingerprint of the file the first commit
    // builds on, so redo only when the log holds the commit this file is
    // at and that commit matches the file. A foreign log is set aside.
    let mut groups = wal::Groups::open(wal_path)?;
    let mut redo = None;
    // The first commit has no predecessor in the log: the header's
    // fingerprint of its base file vouches for it.
    let mut proven = header.base_generation == db_generation
        && header.base_digest == file_fingerprint(page_file);
    let mut weak = proven;
    while let Some(g) = groups.next_group() {
        if g.commit.generation == db_generation
            && let Some((_, slot, image)) = db
        {
            proven = commit_matches_file(&g.commit, *slot, image, page_file);
            weak = false;
        }
        redo = Some(g);
    }
    let (true, Some(g)) = (proven, redo) else {
        return Ok(Redo::No);
    };
    if weak && !allow_weak {
        return Ok(Redo::Ambiguous);
    }
    for (id, image) in &g.pages {
        page_file.redo_page(*id, image)?;
    }
    page_file.redo_page(g.commit.slot, &g.commit.superblock)?;
    page_file.sync_all()?;
    Ok(Redo::Done)
}

/// For migration: redoes a commit a crash left only in the log of an older
/// (read-only) format store, so the snapshot being rewritten includes it.
/// The caller holds the write lock.
///
/// A v8 log's header digest does not cover table rows, so a log tied to the
/// file by that digest alone may belong to a replaced file. Unless
/// `replay_unproven` is set, such a log is left untouched and the migration
/// is refused.
pub(crate) fn recover_legacy_commit(path: &Path, replay_unproven: bool) -> Result<(), MqdbError> {
    use crate::wal;
    let wal_path = wal::path_for(path);
    if !wal_path.exists() {
        return Ok(());
    }
    let mut page_file = PageFile::open(path)?;
    if page_file.version < crate::storage::page::SUPERBLOCK_VERSION {
        return Ok(());
    }
    let header = wal::read_header(&wal_path)?;
    let last = wal::repair(&wal_path)?;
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
            "the write-ahead log {} cannot be matched to this v8 store: it may hold a commit a crash left unapplied, or belong to a file that replaced the store. The log was left untouched; migrate with log replay confirmed to apply it, or move the log aside to discard it",
            wal_path.display()
        )));
    }
    Ok(())
}

/// Moves the log aside as `<db>.wal.<timeline>.old` so it stays available
/// for historical restore.
pub(crate) fn rotate_wal(path: &Path) -> Result<(), MqdbError> {
    use crate::wal;
    let wal_path = wal::path_for(path);
    if !wal_path.exists() {
        return Ok(());
    }
    let header = wal::read_header(&wal_path)?;
    let mut old = wal_path.clone().into_os_string();
    old.push(format!(".{:016x}.old", header.timeline));
    std::fs::rename(&wal_path, &old)?;
    Ok(())
}

/// Brings the store file and its redo log (`<db>.wal`) into agreement and
/// returns a writer for the log; `None` if the store has no log.
///
/// - the log ends at the file's generation: nothing to do;
/// - the log is exactly one commit ahead (a crash between the log sync and
///   the superblock write): that commit is redone in the file;
/// - anything else means the file is not the one the log was written for
///   (replaced by `save`/`vacuum`, restored, written by an older build): the
///   old log is set aside as `<db>.wal.<timeline>.old` and a new timeline
///   starts at the file's generation.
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
    let db_generation = db.as_ref().map_or(0, |(g, _, _)| *g);

    let in_step = match (&last, &db) {
        (None, _) => {
            header.base_generation == db_generation
                && header.base_digest == file_fingerprint(page_file)
        }
        (Some(c), Some((g, slot, image))) if c.generation == *g => {
            commit_matches_file(c, *slot, image, page_file)
        }
        _ => false,
    };
    if in_step {
        return Ok(Some(wal::Writer::open(&wal_path)?));
    }

    if redo_pending_commit(&wal_path, header, &last, &db, page_file, true)? == Redo::Done {
        return Ok(Some(wal::Writer::open(&wal_path)?));
    }

    let mut old = wal_path.clone().into_os_string();
    old.push(format!(".{:016x}.old", header.timeline));
    std::fs::rename(&wal_path, &old)?;
    wal::create(
        &wal_path,
        wal::Header {
            timeline: wal::new_timeline_id(),
            base_generation: db_generation,
            base_digest: file_fingerprint(page_file),
        },
    )?;
    Ok(Some(wal::Writer::open(&wal_path)?))
}

/// The committed state a store file is in right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitState {
    pub generation: u64,
    pub committed_pages: u32,
    pub catalog_root: u32,
    /// Pages physically in the file (committed ones plus any unreachable tail).
    pub physical_pages: u32,
    pub file_version: u32,
}

impl Storage {
    /// Makes every later catalog publish fail.
    #[cfg(test)]
    pub(crate) fn force_publish_failure_for_test(&mut self) {
        self.page_file.version = page::SUPERBLOCK_VERSION;
    }

    #[cfg(test)]
    pub(crate) fn restore_publish_for_test(&mut self) {
        self.page_file.version = FILE_VERSION;
    }

    /// Reads which commit a store file is at without taking the write lock,
    /// so it can be used on a file another process is writing.
    pub fn peek_commit(path: &Path) -> Result<CommitState, MqdbError> {
        let mut page_file = PageFile::open(path)?;
        let physical_pages = page_file.num_pages;
        let mut best: Option<CommitState> = None;
        for slot in [SUPERBLOCK_A, SUPERBLOCK_B] {
            if let Ok(page) = page_file.read_page(slot)
                && let Some((generation, catalog_root)) =
                    decode_superblock(slot, &page, physical_pages)
                && best.is_none_or(|b| generation > b.generation)
            {
                let committed_pages = u32::from_le_bytes(
                    page[PAGE_HEADER_SIZE + 16..PAGE_HEADER_SIZE + 20]
                        .try_into()
                        .expect("4 bytes"),
                );
                best = Some(CommitState {
                    generation,
                    committed_pages,
                    catalog_root,
                    physical_pages,
                    file_version: page_file.version,
                });
            }
        }
        best.ok_or_else(|| invalid_data("no valid v8 superblock found"))
    }
}

impl Storage {
    /// Starts logging every commit to `<db>.wal` from the current generation
    /// on. Fails if a log already exists.
    pub fn enable_wal(&mut self) -> Result<crate::wal::Header, MqdbError> {
        if self._lock.is_none() {
            return Err(invalid_data("the write-ahead log needs a writable store"));
        }
        if self.generation == 0 || self.page_file.version != FILE_VERSION {
            return Err(invalid_data(
                "the write-ahead log needs the current file format; run any command on it with `--yes` to migrate it first",
            ));
        }
        let wal_path = crate::wal::path_for(&self.path);
        let header = crate::wal::Header {
            timeline: crate::wal::new_timeline_id(),
            base_generation: self.generation,
            base_digest: file_fingerprint(&mut self.page_file),
        };
        crate::wal::create(&wal_path, header)?;
        self.page_file
            .attach_wal(crate::wal::Writer::open(&wal_path)?);
        Ok(header)
    }

    pub fn wal_header(&self) -> Option<crate::wal::Header> {
        self.page_file.wal_header()
    }

    pub fn generation(&self) -> u64 {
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
        if lock.is_some()
            && page_file.version == FILE_VERSION
            && let Some(w) = recover_wal(path, &mut page_file)?
        {
            page_file.attach_wal(w);
        }
        let (catalog_root, generation) = {
            let mut candidates = Vec::new();
            for page_id in [SUPERBLOCK_A, SUPERBLOCK_B] {
                if let Ok(page) = page_file.read_page(page_id)
                    && let Some(candidate) = decode_superblock(page_id, &page, page_file.num_pages)
                {
                    candidates.push(candidate);
                }
            }
            if let Some((generation, root)) = candidates
                .into_iter()
                .max_by_key(|(generation, _)| *generation)
            {
                (root, generation)
            } else if page_file.version >= page::SUPERBLOCK_VERSION {
                return Err(invalid_data("no valid v8 superblock found"));
            } else {
                (1, 0)
            }
        };
        Ok(Self {
            page_file,
            _lock: lock,
            path: path.to_path_buf(),
            catalog_root,
            generation,
            catalog_segments: Vec::new(),
        })
    }
    /// Create a new empty database file. Writes file header + empty catalog.
    pub fn create(path: &Path) -> Result<Self, MqdbError> {
        let mut lock = DatabaseLock::acquire(path)?;
        let mut page_file = PageFile::create(path)?;
        lock.acquire_inode_lock(path)?;
        // Reserve two fixed commit records before appending the first root.
        // A zero-magic page is invalid and therefore never selected during
        // recovery.
        for page_id in [SUPERBLOCK_A, SUPERBLOCK_B] {
            let page = make_page(PAGE_TYPE_SUPERBLOCK, page_id, 0, &[]);
            if page_file.append_page(&page)? != page_id {
                return Err(invalid_data("superblock page allocation failed"));
            }
        }
        let (catalog_root, _) = append_catalog(
            &mut page_file,
            &[],
            &[],
            &[],
            &[],
            &[],
            TokenizerKind::Word,
            &[],
        )?;
        page_file.sync_all()?;
        let committed_pages = page_file.num_pages;
        let commit = superblock_page(SUPERBLOCK_A, 1, catalog_root, committed_pages);
        page_file.write_page(SUPERBLOCK_A, &commit)?;
        page_file.sync_all()?;
        Ok(Self {
            page_file,
            _lock: Some(lock),
            path: path.to_path_buf(),
            catalog_root,
            generation: 1,
            catalog_segments: Vec::new(),
        })
    }

    /// Open an existing database file. Validates magic + version.
    ///
    /// Accepts both the current file format and older, still-recognised
    /// versions (see `page::LEGACY_VERSIONS`); check [`Storage::file_version`]
    /// to tell which one was actually read.
    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        let lock = DatabaseLock::acquire(path)?;
        Self::open_with_lock(path, Some(lock))
    }

    /// Open a snapshot reader.  It holds no writer lock: v8's immutable
    /// roots let it safely observe either the old or new committed catalog
    /// while another process owns the writer lock.
    pub fn open_read_only(path: &Path) -> Result<Self, MqdbError> {
        Self::open_with_lock(path, None)
    }

    /// The file-format version this store was read from. `page::FILE_VERSION`
    /// for stores created by this build; an older value for a legacy file
    /// that was opened for read/migration.
    pub fn file_version(&self) -> u32 {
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
        self._lock
            .expect("reopen_after_replace requires a writable storage handle")
    }

    /// Reopen after an atomic replacement while retaining the sidecar lock.
    /// Used by vacuum so there is no unlocked interval around `rename`: the
    /// stable path lock comes from `previous`, and the inode lock is
    /// transplanted from `replacement` (held since before the rename), so
    /// the replacement inode is never briefly unlocked.
    pub fn reopen_after_replace(
        path: &Path,
        previous: Self,
        replacement: Self,
    ) -> Result<Self, MqdbError> {
        // The replacement has a different page layout, so the old log cannot
        // be continued whatever the superblocks look like: set it aside now
        // and start a new timeline once the file is open again.
        let had_wal = previous.page_file.wal_header().is_some();
        let old_header = previous.page_file.wal_header();
        let mut lock = previous.into_lock();
        let mut replacement_lock = replacement.into_lock();
        lock.adopt_inode_lock(replacement_lock.take_inode_lock());
        if had_wal && let Some(h) = old_header {
            let wal_path = crate::wal::path_for(path);
            let mut old = wal_path.clone().into_os_string();
            old.push(format!(".{:016x}.old", h.timeline));
            std::fs::rename(&wal_path, &old)?;
        }
        let mut reopened = Self::open_with_lock(path, Some(lock))?;
        if had_wal {
            reopened.enable_wal()?;
        }
        Ok(reopened)
    }

    /// After a migration rewrote the store: reopens it under the migration's
    /// lock (the replacement's inode lock is carried over) and starts a new
    /// log timeline bound to the replacement.
    pub(crate) fn restart_wal_after_migrate(
        path: &Path,
        mut lock: DatabaseLock,
        mut replacement: Self,
    ) -> Result<(), MqdbError> {
        lock.adopt_inode_lock(replacement._lock.as_mut().and_then(|l| l.take_inode_lock()));
        let mut reopened = Self::open_with_lock(path, Some(lock))?;
        reopened.enable_wal()?;
        Ok(())
    }

    /// Write one document's blocks to the page file. Returns the first_block_page.
    pub fn write_document(&mut self, doc: &Document) -> Result<u32, MqdbError> {
        let mut bytes = Vec::new();
        for block in &doc.blocks {
            bytes.extend_from_slice(&encode_block(block));
        }

        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(PAGE_BODY_SIZE).collect()
        };

        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (index, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[index];
            let next_page = page_ids.get(index + 1).copied().unwrap_or(0);
            let page_type = if index == 0 {
                PAGE_TYPE_BLOCK_DATA
            } else {
                PAGE_TYPE_OVERFLOW
            };
            let page = make_page(page_type, page_id, next_page, chunk);
            self.page_file.append_page(&page)?;
        }

        page_ids
            .first()
            .copied()
            .ok_or_else(|| invalid_data("document page chain is empty"))
    }

    /// Read all blocks for a document given its first_block_page and num_blocks.
    pub fn read_blocks(
        &mut self,
        first_page: u32,
        num_blocks: u32,
    ) -> Result<Vec<Block>, MqdbError> {
        if num_blocks == 0 {
            return Ok(Vec::new());
        }

        let mut bytes = Vec::new();
        let mut page_id = first_page;
        let mut visited = HashSet::new();
        let mut first = true;

        loop {
            if !visited.insert(page_id) {
                return Err(invalid_data("block page chain contains a cycle"));
            }

            let page = self.page_file.read_page(page_id)?;
            let (page_type, _, stored_page_id, next_page) = parse_page_header(&page);
            let expected_type = if first {
                PAGE_TYPE_BLOCK_DATA
            } else {
                PAGE_TYPE_OVERFLOW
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

            if next_page == 0 {
                break;
            }
            page_id = next_page;
            first = false;
        }

        let mut blocks = Vec::with_capacity(num_blocks as usize);
        let mut offset = 0usize;
        for _ in 0..num_blocks {
            let (block, consumed) = decode_block(&bytes[offset..])?;
            offset = offset
                .checked_add(consumed)
                .ok_or_else(|| invalid_data("block byte offset overflow"))?;
            blocks.push(block);
        }

        Ok(blocks)
    }

    /// Save catalog (call after all write_document calls).
    pub fn flush_catalog(
        &mut self,
        entries: &[CatalogEntry],
        custom_tables: &[CustomTableEntry],
        content_hashes: &[(u32, u64)],
        views: &[ViewEntry],
        tokenizer: TokenizerKind,
        vector_indexes: &[VectorIndexEntry],
    ) -> Result<(), MqdbError> {
        if self.page_file.version == page::SUPERBLOCK_VERSION {
            return Err(invalid_data(
                "store file is format v8; migrate it before writing",
            ));
        }
        if self.page_file.version != FILE_VERSION {
            write_catalog(
                &mut self.page_file,
                entries,
                custom_tables,
                content_hashes,
                views,
                tokenizer,
                vector_indexes,
            )?;
            return self.page_file.sync_header();
        }

        let (catalog_root, segments) = append_catalog(
            &mut self.page_file,
            &self.catalog_segments,
            entries,
            custom_tables,
            content_hashes,
            views,
            tokenizer,
            vector_indexes,
        )?;
        // Ordering is the transaction protocol: an on-disk commit record
        // never points at catalog pages which have not reached stable media.
        self.page_file.sync_all()?;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid_data("catalog generation overflow"))?;
        let slot = if generation % 2 == 0 {
            SUPERBLOCK_B
        } else {
            SUPERBLOCK_A
        };
        let commit = superblock_page(slot, generation, catalog_root, self.page_file.num_pages);
        // Write-ahead: the log has the commit durably before the store file does.
        self.page_file
            .wal_commit(generation, catalog_root, slot, &commit)?;
        self.page_file.write_page_unlogged(slot, &commit)?;
        self.page_file.sync_all()?;
        self.catalog_root = catalog_root;
        self.generation = generation;
        self.catalog_segments = segments;
        Ok(())
    }

    /// Read the catalog.
    pub fn load_catalog(&mut self) -> Result<CatalogData, MqdbError> {
        if self.generation != 0 {
            let (data, segments) = read_catalog_segments(&mut self.page_file, self.catalog_root)?;
            self.catalog_segments = segments;
            Ok(data)
        } else {
            read_catalog(&mut self.page_file)
        }
    }

    /// Write raw index bytes as a chained page sequence. Returns the first page id.
    pub fn write_index(&mut self, bytes: &[u8]) -> Result<u32, MqdbError> {
        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(PAGE_BODY_SIZE).collect()
        };

        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (i, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[i];
            let next_page = page_ids.get(i + 1).copied().unwrap_or(0);
            let page_type = if i == 0 {
                PAGE_TYPE_INDEX
            } else {
                PAGE_TYPE_OVERFLOW
            };
            let page = make_page(page_type, page_id, next_page, chunk);
            self.page_file.append_page(&page)?;
        }

        page_ids
            .first()
            .copied()
            .ok_or_else(|| invalid_data("empty index page chain"))
    }

    /// Read all bytes from an index page chain starting at `first_page`.
    pub fn read_index_bytes(&mut self, first_page: u32) -> Result<Vec<u8>, MqdbError> {
        let mut bytes = Vec::new();
        let mut page_id = first_page;
        let mut visited = HashSet::new();
        let mut first = true;

        loop {
            if !visited.insert(page_id) {
                return Err(invalid_data("index page chain contains a cycle"));
            }

            let page = self.page_file.read_page(page_id)?;
            let (page_type, _, stored_page_id, next_page) = parse_page_header(&page);

            let expected = if first {
                PAGE_TYPE_INDEX
            } else {
                PAGE_TYPE_OVERFLOW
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

            if next_page == 0 {
                break;
            }
            page_id = next_page;
            first = false;
        }

        Ok(bytes)
    }

    /// Write a fresh chain of table-row pages, starting a brand-new table.
    /// Returns `(first_page, last_page)`, or `(0, 0)` if `rows` is empty
    /// (nothing written; 0 is never a valid page id).
    pub fn write_table_rows(&mut self, rows: &[Vec<String>]) -> Result<(u32, u32), MqdbError> {
        self.write_table_row_chunks(rows, PAGE_TYPE_TABLE_DATA)
    }

    /// Append `rows` after an existing table-row chain by writing new pages
    /// and relinking the current tail (`tail_page`) to point at them.
    /// Returns the new tail page id (unchanged if `rows` is empty).
    pub fn append_table_rows(
        &mut self,
        tail_page: u32,
        rows: &[Vec<String>],
    ) -> Result<u32, MqdbError> {
        if rows.is_empty() {
            return Ok(tail_page);
        }

        // The first page of an appended batch continues the existing chain,
        // so it must be tagged OVERFLOW like every other non-head page;
        // only the table's very first page is ever PAGE_TYPE_TABLE_DATA.
        let (first_new, last_new) = self.write_table_row_chunks(rows, PAGE_TYPE_OVERFLOW)?;
        self.relink_next(tail_page, first_new)?;
        Ok(last_new)
    }

    /// Each table-data/overflow page reserves its first 2 bytes for the real
    /// length of the chunk it holds, so a short chunk never needs padding.
    fn write_table_row_chunks(
        &mut self,
        rows: &[Vec<String>],
        head_page_type: u32,
    ) -> Result<(u32, u32), MqdbError> {
        if rows.is_empty() {
            return Ok((0, 0));
        }
        self.write_len_prefixed_chain(&encode_table_rows(rows), head_page_type)
    }

    fn write_len_prefixed_chain(
        &mut self,
        bytes: &[u8],
        head_page_type: u32,
    ) -> Result<(u32, u32), MqdbError> {
        let chunks: Vec<&[u8]> = bytes.chunks(TABLE_ROW_PAGE_CAPACITY).collect();
        let page_ids = self.reserve_page_ids(chunks.len())?;

        for (index, chunk) in chunks.iter().enumerate() {
            let page_id = page_ids[index];
            let next_page = page_ids.get(index + 1).copied().unwrap_or(0);
            let page_type = if index == 0 {
                head_page_type
            } else {
                PAGE_TYPE_OVERFLOW
            };
            let mut body = Vec::with_capacity(2 + chunk.len());
            body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            body.extend_from_slice(chunk);
            let page = make_page(page_type, page_id, next_page, &body);
            self.page_file.append_page(&page)?;
        }

        let first = *page_ids.first().expect("callers pass non-empty bytes");
        let last = *page_ids.last().expect("callers pass non-empty bytes");
        Ok((first, last))
    }

    /// Persist a table's rows as segments plus a directory, writing only what
    /// `old` does not already cover.
    ///
    /// `old` describes the segments of the last committed layout: a segment
    /// with `first_page != 0` is clean and reused as is; one with
    /// `first_page == 0` is dirty (its rows changed). Rows past the sum of
    /// `old`'s lengths are new. Dirty runs and new rows are re-cut into fresh
    /// segments. Returns the directory's first page (0 if `rows` is empty) and
    /// the resulting segments.
    pub(crate) fn write_table_segments(
        &mut self,
        rows: &[Vec<String>],
        old: &[RowSegment],
    ) -> Result<(u32, Vec<RowSegment>), MqdbError> {
        if rows.is_empty() {
            return Ok((0, Vec::new()));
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
            if seg.first_page == 0 {
                run_start.get_or_insert(pos);
            } else {
                if let Some(start) = run_start.take() {
                    self.write_segment_run(&rows[start..pos], &mut out)?;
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
            self.write_segment_run(&rows[start..], &mut out)?;
        }

        let mut dir = Vec::with_capacity(out.len() * 8);
        for seg in &out {
            dir.extend_from_slice(&seg.first_page.to_le_bytes());
            dir.extend_from_slice(&seg.len.to_le_bytes());
        }
        let (dir_first, _) = self.write_len_prefixed_chain(&dir, PAGE_TYPE_TABLE_DIR)?;
        Ok((dir_first, out))
    }

    /// Cut `rows` into segments of about `SEGMENT_TARGET_BYTES` and write each.
    fn write_segment_run(
        &mut self,
        rows: &[Vec<String>],
        out: &mut Vec<RowSegment>,
    ) -> Result<(), MqdbError> {
        let mut start = 0usize;
        let mut bytes = 0usize;
        for (i, row) in rows.iter().enumerate() {
            bytes += row.iter().map(|c| c.len() + 4).sum::<usize>();
            let count = i + 1 - start;
            if bytes >= SEGMENT_TARGET_BYTES || count >= MAX_SEGMENT_ROWS || i + 1 == rows.len() {
                let (first, _) =
                    self.write_table_row_chunks(&rows[start..=i], PAGE_TYPE_TABLE_DATA)?;
                out.push(RowSegment {
                    first_page: first,
                    len: count as u32,
                });
                start = i + 1;
                bytes = 0;
            }
        }
        Ok(())
    }

    /// Predict the page ids a run of `count` consecutive `append_page` calls
    /// will produce, without writing anything. `append_page` always assigns
    /// `num_pages` (then increments it), so as long as nothing else appends
    /// to the file in between, the ids are exactly this contiguous range,
    /// letting a page chain's `next_page` links be resolved and each page
    /// written once in its final form, instead of appending zeroed
    /// placeholders first and overwriting them in a second pass.
    fn reserve_page_ids(&self, count: usize) -> Result<Vec<u32>, MqdbError> {
        let start = self.page_file.num_pages;
        (0..count as u32)
            .map(|i| {
                start
                    .checked_add(i)
                    .ok_or_else(|| invalid_data("page count overflow"))
            })
            .collect()
    }

    /// Rewrite a single page's `next_page` pointer in place, preserving its
    /// type, id, and body. Used to extend a page chain without touching any
    /// other page.
    fn relink_next(&mut self, page_id: u32, next_page: u32) -> Result<(), MqdbError> {
        let page = self.page_file.read_page(page_id)?;
        let (page_type, _, stored_page_id, _) = parse_page_header(&page);
        let body = &page[PAGE_HEADER_SIZE..];
        let relinked = make_page(page_type, stored_page_id, next_page, body);
        self.page_file.write_page(page_id, &relinked)
    }

    /// Read all rows for a table given its chain head, row count, and column count.
    pub fn read_table_rows(
        &mut self,
        first_page: u32,
        num_rows: u32,
        num_cols: usize,
    ) -> Result<Vec<Vec<String>>, MqdbError> {
        Ok(self.read_table(first_page, num_rows, num_cols)?.0)
    }

    /// Like [`read_table_rows`](Self::read_table_rows), also returning the
    /// table's segments (empty for the legacy single-chain layout).
    pub(crate) fn read_table(
        &mut self,
        first_page: u32,
        num_rows: u32,
        num_cols: usize,
    ) -> Result<(Vec<Vec<String>>, Vec<RowSegment>), MqdbError> {
        if first_page == 0 || num_rows == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        let (head_type, _, _, _) = parse_page_header(&self.page_file.read_page(first_page)?);
        if head_type != PAGE_TYPE_TABLE_DIR {
            let bytes = self.read_len_prefixed_chain(first_page, PAGE_TYPE_TABLE_DATA)?;
            return Ok((
                decode_table_rows(&bytes, num_rows as usize, num_cols)?,
                Vec::new(),
            ));
        }

        let dir = self.read_len_prefixed_chain(first_page, PAGE_TYPE_TABLE_DIR)?;
        if !dir.len().is_multiple_of(8) {
            return Err(invalid_data("table segment directory length"));
        }
        let mut rows = Vec::with_capacity(num_rows as usize);
        let mut segments = Vec::with_capacity(dir.len() / 8);
        for entry in dir.as_chunks::<8>().0 {
            let first_page = u32::from_le_bytes(entry[..4].try_into().expect("4 bytes"));
            let len = u32::from_le_bytes(entry[4..].try_into().expect("4 bytes"));
            if first_page == 0 || len == 0 || rows.len() + len as usize > num_rows as usize {
                return Err(invalid_data("table segment directory entry"));
            }
            let bytes = self.read_len_prefixed_chain(first_page, PAGE_TYPE_TABLE_DATA)?;
            rows.extend(decode_table_rows(&bytes, len as usize, num_cols)?);
            segments.push(RowSegment { first_page, len });
        }
        if rows.len() != num_rows as usize {
            return Err(invalid_data("table segment row count mismatch"));
        }
        Ok((rows, segments))
    }

    fn read_len_prefixed_chain(
        &mut self,
        first_page: u32,
        head_type: u32,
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
            let (page_type, _, stored_page_id, next_page) = parse_page_header(&page);
            let expected_type = if first { head_type } else { PAGE_TYPE_OVERFLOW };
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
            let chunk_len = usize::from(u16::from_le_bytes([body[0], body[1]]));
            let chunk_end = chunk_len
                .checked_add(2)
                .ok_or_else(|| invalid_data("table row page chunk length overflow"))?;
            if chunk_end > body.len() {
                return Err(invalid_data("table row page chunk length out of bounds"));
            }
            bytes.extend_from_slice(&body[2..chunk_end]);

            if next_page == 0 {
                break;
            }
            page_id = next_page;
            first = false;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use rstest::rstest;

    use crate::{
        DocumentStore,
        block::{BlockType, Properties, PropertyValue, Span},
        document::{Document, ZoneMaps},
        storage::{
            catalog::CatalogEntry,
            codec::{decode_block, decode_zone_map, encode_block, encode_zone_map},
        },
    };

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_file_path(name: &str) -> PathBuf {
        let unique = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before UNIX_EPOCH")
            .as_nanos();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("mq-db-storage-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{name}-{timestamp}-{unique}.mq-db"))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        let tmp_path = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
        let _ = std::fs::remove_file(tmp_path);
    }

    fn sample_block(block_type: BlockType, id: u32) -> Block {
        let mut properties = Properties::new();
        properties.set("name", format!("block-{id}"));
        properties.set("count", i64::from(id));
        properties.set("score", PropertyValue::Float(1.5f64 + f64::from(id)));
        properties.set("flag", id.is_multiple_of(2));
        properties.set(
            "items",
            PropertyValue::Array(vec![
                PropertyValue::Null,
                PropertyValue::String("value".to_string()),
                PropertyValue::Int(-3),
                PropertyValue::Float(2.25),
                PropertyValue::Bool(true),
                PropertyValue::Array(vec![PropertyValue::String("nested".to_string())]),
            ]),
        );

        Block {
            id,
            document_id: 7,
            block_type,
            content: format!("content-{id}"),
            span: Some(Span {
                start_line: 1,
                start_col: 2,
                end_line: 3,
                end_col: 4,
            }),
            pre: id * 2,
            post: id * 2 + 1,
            properties,
        }
    }

    #[test]
    fn block_codec_round_trip_all_block_types() {
        let block_types = [
            BlockType::Heading,
            BlockType::Paragraph,
            BlockType::Code,
            BlockType::List,
            BlockType::TableCell,
            BlockType::TableRow,
            BlockType::TableAlign,
            BlockType::Blockquote,
            BlockType::HorizontalRule,
            BlockType::Html,
            BlockType::Yaml,
            BlockType::Toml,
            BlockType::Math,
            BlockType::Definition,
            BlockType::Footnote,
        ];

        for (index, block_type) in block_types.into_iter().enumerate() {
            let block = sample_block(block_type, index as u32 + 1);
            let encoded = encode_block(&block);
            let (decoded, consumed) = decode_block(&encoded).unwrap();
            assert_eq!(consumed, encoded.len());
            assert_eq!(decoded, block);
        }
    }

    #[test]
    fn zone_map_codec_round_trip() {
        let mut zone_maps = ZoneMaps {
            max_heading_depth: 4,
            heading_slugs: ["intro".to_string(), "usage".to_string()]
                .into_iter()
                .collect(),
            heading_contents: ["Intro".to_string(), "Usage".to_string()]
                .into_iter()
                .collect(),
            code_languages: ["rust".to_string(), "python".to_string()]
                .into_iter()
                .collect(),
            frontmatter_keys: ["title".to_string(), "tags".to_string()]
                .into_iter()
                .collect(),
            title: Some("Storage Spec".to_string()),
            tags: vec!["db".to_string(), "markdown".to_string()],
            frontmatter: vec![
                ("tags".to_string(), PropertyValue::Array(vec!["db".into()])),
                (
                    "title".to_string(),
                    PropertyValue::String("Storage Spec".into()),
                ),
            ],
        };
        let encoded = encode_zone_map(&zone_maps);
        let decoded = decode_zone_map(&encoded).unwrap();
        assert_eq!(decoded, zone_maps);

        zone_maps.title = None;
        let encoded_without_title = encode_zone_map(&zone_maps);
        let decoded_without_title = decode_zone_map(&encoded_without_title).unwrap();
        assert_eq!(decoded_without_title, zone_maps);
    }

    #[test]
    fn storage_round_trip_multi_page_document() {
        let path = test_file_path("multi-page");
        cleanup(&path);

        let blocks: Vec<Block> = (0..32)
            .map(|id| {
                let mut block = sample_block(BlockType::Paragraph, id + 1);
                block.content = "x".repeat(PAGE_BODY_SIZE / 2);
                block.pre = id * 2;
                block.post = id * 2 + 1;
                block
            })
            .collect();
        let document = Document::new(1, None, blocks.clone());

        let mut storage = Storage::create(&path).unwrap();
        let first_page = storage.write_document(&document).unwrap();
        let catalog_entry = CatalogEntry {
            document_id: document.id,
            path: None,
            first_block_page: first_page,
            num_blocks: document.blocks.len() as u32,
            zone_map_bytes: encode_zone_map(&document.zone_maps),
            index_start_page: 0,
        };
        storage
            .flush_catalog(&[catalog_entry], &[], &[], &[], TokenizerKind::Word, &[])
            .unwrap();
        drop(storage);

        let mut reopened = Storage::open(&path).unwrap();
        let (catalog, _, _, _, _, _) = reopened.load_catalog().unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(
            decode_zone_map(&catalog[0].zone_map_bytes).unwrap(),
            document.zone_maps
        );
        let decoded_blocks = reopened
            .read_blocks(first_page, document.blocks.len() as u32)
            .unwrap();
        assert_eq!(decoded_blocks, blocks);

        cleanup(&path);
    }

    #[test]
    fn document_store_save_load_round_trip() {
        let path = test_file_path("store-save-load");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str(
                "---\ntitle: Demo\ntags: [db, rust]\n---\n# Intro\n\nParagraph\n\n```rust\nfn main() {}\n```\n",
            )
            .unwrap();
        store
            .add_str("## Usage\n\n- item one\n- item two\n")
            .unwrap();

        store.save(&path).unwrap();
        let loaded = DocumentStore::load(&path).unwrap();

        assert_eq!(loaded.len(), store.len());
        // Compare blocks and zone_maps only; first_block_page / index_start_page
        // are storage-layer fields set after writing to disk.
        for (l, s) in loaded.documents().iter().zip(store.documents().iter()) {
            assert_eq!(l.id, s.id);
            assert_eq!(l.blocks, s.blocks);
            assert_eq!(l.zone_maps, s.zone_maps);
        }

        cleanup(&path);
    }

    #[test]
    fn persisted_index_round_trip() {
        use crate::{SqlEngine, indexes::DocumentIndex};

        let path = test_file_path("index-round-trip");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str("# Hello\n\n## Arch\n\nDetails\n\n```rust\ncode\n```\n")
            .unwrap();
        store.add_str("## Usage\n\n- item\n").unwrap();
        store.save(&path).unwrap();

        // Open lazily: catalog + indexes only
        let mut opened = DocumentStore::open(&path).unwrap();
        assert!(
            opened.documents()[0].blocks.is_empty(),
            "blocks not loaded yet"
        );

        // Load blocks and indexes from file
        opened.load_all_blocks().unwrap();
        opened.load_all_indexes().unwrap();

        assert!(!opened.documents()[0].blocks.is_empty(), "blocks loaded");
        assert!(opened.get_doc_index(0).is_some(), "index cached");

        // Index round-trip: verify the loaded index matches a freshly built one
        for (i, doc) in opened.documents().iter().enumerate() {
            let from_file = opened.get_doc_index(i).unwrap().clone();
            let from_blocks = DocumentIndex::build(&doc.blocks, TokenizerKind::Word);
            assert_eq!(
                from_file.to_bytes(),
                from_blocks.to_bytes(),
                "index mismatch for doc {i}"
            );
        }

        // SqlEngine should use cached indexes (no rebuild cost)
        let engine = SqlEngine::new(&opened).unwrap();
        let out = engine.execute("SELECT count(*) FROM blocks").unwrap();
        assert!(!out.text_rows().is_empty());

        cleanup(&path);
    }

    #[test]
    fn save_then_open_round_trips_term_index_for_match_and_score() {
        use crate::SqlEngine;

        let path = test_file_path("term-index-round-trip");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
            .unwrap();
        store.save(&path).unwrap();

        let mut opened = DocumentStore::open(&path).unwrap();
        opened.load_all_blocks().unwrap();
        opened.load_all_indexes().unwrap();

        let engine = SqlEngine::new(&opened).unwrap();
        let out = engine
            .execute("SELECT content FROM blocks WHERE match(content, 'fox dog')")
            .unwrap();
        assert_eq!(out.text_rows().len(), 1);

        cleanup(&path);
    }

    /// Patches a saved file's header version field down to `version` and
    /// recomputes the header checksum, so the file is otherwise well-formed,
    /// isolating the version check for the tests below.
    pub(crate) fn patch_version(path: &Path, version: u32) {
        use crate::storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE, compute_checksum};

        let mut bytes = std::fs::read(path).unwrap();
        let version_offset = PAGE_HEADER_SIZE + 4;
        bytes[version_offset..version_offset + 4].copy_from_slice(&version.to_le_bytes());

        let mut page = [0u8; PAGE_SIZE];
        page.copy_from_slice(&bytes[0..PAGE_SIZE]);
        let checksum = compute_checksum(&page);
        bytes[4..8].copy_from_slice(&checksum.to_le_bytes());

        std::fs::write(path, &bytes).unwrap();
    }

    #[test]
    fn opening_unrecognised_version_file_fails_with_clear_error() {
        let path = test_file_path("unrecognised-version-header");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store.add_str("# Hello\n\nBody\n").unwrap();
        store.save(&path).unwrap();
        // Not in `page::LEGACY_VERSIONS`: neither the strict `open` path nor
        // the tolerant `load` path should accept it.
        patch_version(&path, 2);

        let err = DocumentStore::load(&path)
            .err()
            .expect("expected version rejection");
        assert!(err.to_string().contains("unsupported file version"));

        cleanup(&path);
    }

    #[test]
    fn open_rejects_legacy_version_and_points_to_migrate() {
        let path = test_file_path("legacy-version-open");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store.add_str("# Hello\n\nBody\n").unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 4);

        let err = DocumentStore::open(&path)
            .err()
            .expect("open() must not silently mix legacy and current index bytes");
        assert!(err.to_string().contains("migrate"));

        cleanup(&path);
    }

    #[test]
    fn load_reads_legacy_version_file_and_rebuilds_term_index() {
        use crate::SqlEngine;

        let path = test_file_path("legacy-version-load");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
            .unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 4);

        assert_eq!(DocumentStore::file_version(&path).unwrap(), 4);

        // `load` never trusts persisted index bytes (see `build_or_load_index_at`),
        // so it can read a legacy file straight away, including full-text
        // search, which requires the TermIndex that v4 files don't have on disk.
        let mut opened = DocumentStore::load(&path).unwrap();
        opened.load_all_indexes().unwrap();
        let engine = SqlEngine::new(&opened).unwrap();
        let out = engine
            .execute("SELECT content FROM blocks WHERE match(content, 'fox dog')")
            .unwrap();
        assert_eq!(out.text_rows().len(), 1);

        cleanup(&path);
    }

    #[test]
    fn load_reads_v5_file_and_rebuilds_bm25_corpus_stats() {
        use crate::SqlEngine;

        let path = test_file_path("legacy-v5-load");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
            .unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 5);

        let mut opened = DocumentStore::load(&path).unwrap();
        opened.load_all_indexes().unwrap();
        let engine = SqlEngine::new(&opened).unwrap();
        let out = engine
            .execute(
                "SELECT content FROM blocks WHERE block_type = 'paragraph'
                 ORDER BY bm25(content, 'fox') DESC LIMIT 1",
            )
            .unwrap();
        assert_eq!(
            out.text_rows()[0][0],
            "The quick brown fox jumps over the lazy dog"
        );

        cleanup(&path);
    }

    #[test]
    fn inline_v8_store_reads_then_migrates_before_segmented_writes() {
        let path = test_file_path("v8-inline");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.add_str("# A\n").unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 8);

        assert_eq!(DocumentStore::file_version(&path).unwrap(), 8);
        assert_eq!(DocumentStore::load(&path).unwrap().documents().len(), 1);
        assert!(
            DocumentStore::open(&path).is_err(),
            "v8 must not be written in place"
        );

        assert_eq!(DocumentStore::migrate(&path).unwrap(), 8);
        let mut s = DocumentStore::open(&path).unwrap();
        for i in 0..100 {
            s.upsert_document(Path::new(&format!("d{i}.md")), "# D\n")
                .unwrap();
        }
        drop(s);
        assert_eq!(DocumentStore::load(&path).unwrap().documents().len(), 101);
        cleanup(&path);
    }

    #[test]
    fn migrating_v8_folds_in_a_commit_that_only_reached_the_log() {
        let path = test_file_path("v8-pending-wal");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.add_str("# A\n").unwrap();
        store.save(&path).unwrap();
        let mut live = DocumentStore::open(&path).unwrap();
        live.enable_wal().unwrap();
        live.upsert_document(Path::new("one.md"), "# One\n")
            .unwrap();
        let behind = path.with_extension("behind");
        std::fs::copy(&path, &behind).unwrap();
        live.upsert_document(Path::new("two.md"), "# Two\n")
            .unwrap();
        drop(live);
        // Crash between the log sync and the superblock write: the file is
        // one commit behind the log.
        std::fs::copy(&behind, &path).unwrap();
        std::fs::remove_file(&behind).unwrap();
        patch_version(&path, 8);

        assert_eq!(DocumentStore::migrate(&path).unwrap(), 8);
        let paths = |p: &Path| {
            let mut v: Vec<_> = DocumentStore::load(p)
                .unwrap()
                .documents()
                .iter()
                .filter_map(|d| d.path.as_ref().map(|x| x.display().to_string()))
                .collect();
            v.sort();
            v
        };
        assert_eq!(paths(&path), ["one.md", "two.md"]);
        let wal = crate::wal::path_for(&path);
        assert!(wal.exists(), "a new log timeline replaces the old one");
        let name = wal.file_name().unwrap().to_string_lossy().into_owned();
        let kept = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with(&name) && n.ends_with(".old")
            });
        assert!(kept, "old log is preserved");
        drop(DocumentStore::open(&path).unwrap());
        assert_eq!(paths(&path), ["one.md", "two.md"]);
        cleanup(&path);
    }

    fn old_logs(path: &Path) -> Vec<String> {
        let name = crate::wal::path_for(path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&name) && n.ends_with(".old"))
            .collect()
    }

    fn note_body(path: &Path) -> String {
        let mut s = DocumentStore::load(path).unwrap();
        s.load_all_blocks().unwrap();
        s.load_all_indexes().unwrap();
        let e = crate::SqlEngine::new(&s).unwrap();
        e.execute("SELECT body FROM notes").unwrap().text_rows()[0][0].clone()
    }

    #[test]
    fn migrating_a_logged_v8_store_keeps_logging_on_a_new_timeline() {
        let path = test_file_path("v8-keeps-wal");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        store.save(&path).unwrap();
        let live = DocumentStore::open(&path).unwrap();
        let old = live.enable_wal().unwrap();
        drop(live);
        patch_version(&path, 8);

        assert_eq!(DocumentStore::migrate(&path).unwrap(), 8);
        assert_eq!(old_logs(&path).len(), 1, "old timeline is archived");
        let wal = crate::wal::path_for(&path);
        let header = crate::wal::read_header(&wal).expect("migrated store keeps a log");
        assert_ne!(header.timeline, old.timeline);

        let mut s = DocumentStore::open(&path).unwrap();
        s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
        let g = s.generation().unwrap();
        drop(s);
        let mut groups = crate::wal::Groups::open(&wal).unwrap();
        assert_eq!(groups.next_group().unwrap().commit.generation, g);
        cleanup(&path);
    }

    #[test]
    fn migrating_an_unlogged_v8_store_stays_unlogged() {
        let path = test_file_path("v8-no-wal");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 8);
        DocumentStore::migrate(&path).unwrap();
        assert!(!crate::wal::path_for(&path).exists());
        cleanup(&path);
    }

    #[test]
    fn migrating_v8_refuses_a_log_that_only_matches_by_catalog_shape() {
        let path = test_file_path("v8-stale-wal");
        cleanup(&path);
        let build = |text: &str| {
            let mut s = DocumentStore::new();
            s.register_table("notes", vec!["body".into()], vec![vec![text.to_string()]]);
            s
        };
        build("red").save(&path).unwrap();
        let live = DocumentStore::open(&path).unwrap();
        live.enable_wal().unwrap();
        {
            let e = crate::SqlEngine::new(&live).unwrap();
            e.execute("UPDATE notes SET body = 'tan'").unwrap();
        }
        drop(live);
        // Replaced by a same-shaped store; the log stays behind.
        build("sky").save(&path).unwrap();
        patch_version(&path, 8);
        let wal = crate::wal::path_for(&path);
        let log_before = std::fs::read(&wal).unwrap();

        let err = DocumentStore::migrate(&path).unwrap_err().to_string();
        assert!(err.contains("write-ahead log"), "{err}");
        assert_eq!(DocumentStore::file_version(&path).unwrap(), 8);
        assert_eq!(std::fs::read(&wal).unwrap(), log_before, "log preserved");
        assert_eq!(note_body(&path), "sky");

        // Explicit confirmation replays it.
        DocumentStore::migrate_replaying_legacy_log(&path).unwrap();
        assert_eq!(note_body(&path), "tan");
        cleanup(&path);
    }

    #[test]
    fn a_newer_format_than_this_build_knows_is_rejected() {
        let path = test_file_path("v-future");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.add_str("# A\n").unwrap();
        store.save(&path).unwrap();
        patch_version(&path, crate::storage::page::FILE_VERSION + 1);
        assert!(DocumentStore::load(&path).is_err());
        cleanup(&path);
    }

    #[test]
    fn migrate_rewrites_legacy_file_to_current_version() {
        let path = test_file_path("legacy-version-migrate");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store
            .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
            .unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 4);

        let old_version = DocumentStore::migrate(&path).unwrap();
        assert_eq!(old_version, 4);
        assert_eq!(
            DocumentStore::file_version(&path).unwrap(),
            crate::storage::page::FILE_VERSION
        );

        // Now current, so the strict `open` path (used for in-place writes)
        // accepts it too.
        DocumentStore::open(&path).unwrap();

        // A second migrate() call on an already-current file is a no-op that
        // reports its own (current) version rather than erroring.
        assert_eq!(
            DocumentStore::migrate(&path).unwrap(),
            crate::storage::page::FILE_VERSION
        );

        cleanup(&path);
    }

    #[test]
    fn persisted_index_round_trip_large_block_content() {
        use crate::indexes::DocumentIndex;

        // A single block whose content exceeds 64KB must not desync the
        // index's by_content length prefix (was u16, truncating/wrapping).
        let path = test_file_path("index-round-trip-large-block");
        cleanup(&path);

        let big_code = "x".repeat(70_000);
        let content = format!("# Title\n\n```text\n{big_code}\n```\n");

        let mut store = DocumentStore::new();
        store.add_str(&content).unwrap();
        store.save(&path).unwrap();

        let mut opened = DocumentStore::open(&path).unwrap();
        opened.load_all_blocks().unwrap();
        opened.load_all_indexes().unwrap();

        let doc = &opened.documents()[0];
        let from_file = opened.get_doc_index(0).unwrap().clone();
        let from_blocks = DocumentIndex::build(&doc.blocks, TokenizerKind::Word);
        assert_eq!(from_file.to_bytes(), from_blocks.to_bytes());

        cleanup(&path);
    }

    #[rstest]
    #[case(BlockType::Heading)]
    #[case(BlockType::Paragraph)]
    #[case(BlockType::Code)]
    #[case(BlockType::List)]
    #[case(BlockType::TableCell)]
    #[case(BlockType::TableRow)]
    #[case(BlockType::TableAlign)]
    #[case(BlockType::Blockquote)]
    #[case(BlockType::HorizontalRule)]
    #[case(BlockType::Html)]
    #[case(BlockType::Yaml)]
    #[case(BlockType::Toml)]
    #[case(BlockType::Math)]
    #[case(BlockType::Definition)]
    #[case(BlockType::Footnote)]
    fn block_codec_round_trip_param(#[case] block_type: BlockType) {
        let block = sample_block(block_type, 42);
        let encoded = encode_block(&block);
        let (decoded, consumed) = decode_block(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, block);
    }

    #[test]
    fn table_row_chain_round_trip_across_multiple_appends() {
        // Regression test for the incremental INSERT path: each batch is
        // written with `append_table_rows` (mirroring multiple separate SQL
        // INSERTs), and only the very first page of the whole chain should
        // be tagged PAGE_TYPE_TABLE_DATA; every later page, including the
        // head of each appended batch, must be PAGE_TYPE_OVERFLOW or the
        // chain reader rejects it.
        let path = test_file_path("table-row-chain-append");
        cleanup(&path);

        let mut storage = Storage::create(&path).unwrap();
        storage
            .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
            .unwrap();

        let batch1 = vec![
            vec!["1".to_string(), "a".to_string()],
            vec!["2".to_string(), "b".to_string()],
        ];
        let batch2 = vec![vec!["3".to_string(), "c".to_string()]];
        let batch3 = vec![
            vec!["4".to_string(), "d".to_string()],
            vec!["5".to_string(), "e".to_string()],
        ];

        let (first_page, last_page) = storage.write_table_rows(&batch1).unwrap();
        let last_page = storage.append_table_rows(last_page, &batch2).unwrap();
        let last_page = storage.append_table_rows(last_page, &batch3).unwrap();
        assert_ne!(last_page, 0);

        let all_rows = storage.read_table_rows(first_page, 5, 2).unwrap();
        let expected: Vec<Vec<String>> = batch1.into_iter().chain(batch2).chain(batch3).collect();
        assert_eq!(all_rows, expected);

        // A batch large enough to span multiple pages, appended after the
        // small single-page batches above, must not corrupt either side.
        let big_batch: Vec<Vec<String>> = (0..10)
            .map(|i| vec![i.to_string(), "x".repeat(PAGE_BODY_SIZE)])
            .collect();
        let last_page = storage.append_table_rows(last_page, &big_batch).unwrap();
        assert_ne!(last_page, 0);

        let all_rows = storage.read_table_rows(first_page, 15, 2).unwrap();
        let expected: Vec<Vec<String>> = expected.into_iter().chain(big_batch).collect();
        assert_eq!(all_rows, expected);

        cleanup(&path);
    }

    #[test]
    fn recovery_uses_previous_superblock_when_latest_commit_is_torn() {
        let path = test_file_path("superblock-recovery");
        cleanup(&path);

        let mut storage = Storage::create(&path).unwrap();
        // Generation 2 lives in superblock B and is our known-good state.
        storage
            .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
            .unwrap();
        let entry = CatalogEntry {
            document_id: 42,
            path: None,
            first_block_page: 0,
            num_blocks: 0,
            zone_map_bytes: vec![],
            index_start_page: 0,
        };
        // Generation 3 is published through superblock A.
        storage
            .flush_catalog(
                std::slice::from_ref(&entry),
                &[],
                &[],
                &[],
                TokenizerKind::Word,
                &[],
            )
            .unwrap();
        drop(storage);

        // Model a torn final commit-page write: the new root pages remain
        // intact, but the selected superblock fails its page checksum.
        use crate::storage::page::PAGE_SIZE;
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.seek(SeekFrom::Start(
            u64::from(SUPERBLOCK_A) * PAGE_SIZE as u64 + 4,
        ))
        .unwrap();
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::Start(
            u64::from(SUPERBLOCK_A) * PAGE_SIZE as u64 + 4,
        ))
        .unwrap();
        file.write_all(&[byte[0] ^ 0xFF]).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let mut recovered = Storage::open(&path).unwrap();
        let (entries, _, _, _, _, _) = recovered.load_catalog().unwrap();
        assert!(
            entries.is_empty(),
            "must retain the previous committed root"
        );
        drop(recovered);
        cleanup(&path);
    }

    #[test]
    fn open_read_only_tolerates_a_partial_trailing_page_on_v8() {
        use crate::storage::page::PAGE_SIZE;
        use std::io::{Seek, SeekFrom, Write};

        let path = test_file_path("v8-partial-tail");
        cleanup(&path);

        let mut storage = Storage::create(&path).unwrap();
        storage
            .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
            .unwrap();
        drop(storage);

        // Simulate a concurrent writer mid-append: extra bytes past the
        // committed length, short of a full page and unreferenced by any
        // superblock.
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
        drop(file);

        Storage::open_read_only(&path).expect("v8 open must tolerate a torn tail");
        cleanup(&path);
    }

    #[test]
    fn writable_open_after_partial_tail_does_not_corrupt_next_commit() {
        use crate::storage::page::PAGE_SIZE;
        use std::io::{Seek, SeekFrom, Write};

        let path = test_file_path("v8-partial-tail-append");
        cleanup(&path);

        let mut storage = Storage::create(&path).unwrap();
        storage
            .flush_catalog(&[], &[], &[], &[], TokenizerKind::Word, &[])
            .unwrap();
        drop(storage);

        // A crash mid-append leaves extra bytes past the committed length,
        // short of a full page.
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
        drop(file);

        let mut storage = Storage::open(&path).unwrap();
        let entry = CatalogEntry {
            document_id: 7,
            path: None,
            first_block_page: 0,
            num_blocks: 0,
            zone_map_bytes: vec![],
            index_start_page: 0,
        };
        storage
            .flush_catalog(
                std::slice::from_ref(&entry),
                &[],
                &[],
                &[],
                TokenizerKind::Word,
                &[],
            )
            .unwrap();
        drop(storage);

        let mut reopened = Storage::open_read_only(&path).unwrap();
        let (entries, _, _, _, _, _) = reopened.load_catalog().unwrap();
        assert_eq!(
            entries.len(),
            1,
            "the committed catalog must survive reopen"
        );
        cleanup(&path);
    }

    #[test]
    fn open_rejects_unaligned_legacy_file() {
        use crate::storage::page::PAGE_SIZE;
        use std::io::{Seek, SeekFrom, Write};

        let path = test_file_path("legacy-unaligned-tail");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store.add_str("# Hello\n\nBody\n").unwrap();
        store.save(&path).unwrap();
        patch_version(&path, 4);

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
        drop(file);

        let err = Storage::open_read_only(&path)
            .err()
            .expect("legacy formats still require page-aligned files");
        assert!(err.to_string().contains("not aligned"));
        cleanup(&path);
    }

    #[test]
    fn writable_open_is_exclusive_across_storage_handles() {
        let path = test_file_path("exclusive-lock");
        cleanup(&path);

        let storage = Storage::create(&path).unwrap();
        let err = Storage::open(&path).err().expect("second writer must fail");
        assert!(err.to_string().contains("already open for writing"));
        drop(storage);

        Storage::open(&path).unwrap();
        cleanup(&path);
    }

    #[test]
    #[cfg(unix)]
    fn writable_open_is_exclusive_through_a_symlink_alias() {
        let path = test_file_path("symlink-lock-target");
        cleanup(&path);
        let alias = test_file_path("symlink-lock-alias");
        let _ = std::fs::remove_file(&alias);

        let storage = Storage::create(&path).unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let err = Storage::open(&alias)
            .err()
            .expect("second writer through the symlink must fail");
        assert!(err.to_string().contains("already open for writing"));

        drop(storage);
        std::fs::remove_file(&alias).unwrap();
        cleanup(&path);
    }

    #[test]
    #[cfg(unix)]
    fn writable_open_is_exclusive_through_a_hard_link_alias() {
        let path = test_file_path("hardlink-lock-target");
        cleanup(&path);
        let alias = test_file_path("hardlink-lock-alias");
        let _ = std::fs::remove_file(&alias);

        let storage = Storage::create(&path).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let err = Storage::open(&alias)
            .err()
            .expect("second writer through the hard link must fail");
        assert!(err.to_string().contains("already open for writing"));

        drop(storage);
        std::fs::remove_file(&alias).unwrap();
        cleanup(&path);
    }

    #[test]
    #[cfg(unix)]
    fn writable_open_is_exclusive_through_a_hard_link_in_another_directory() {
        let path = test_file_path("hardlink-cross-dir-target");
        cleanup(&path);
        let other_dir = path.parent().unwrap().join("hardlink-cross-dir-alias-dir");
        std::fs::create_dir_all(&other_dir).unwrap();
        let alias = other_dir.join("alias.mq-db");
        let _ = std::fs::remove_file(&alias);

        let storage = Storage::create(&path).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let err = Storage::open(&alias)
            .err()
            .expect("second writer through the cross-directory hard link must fail");
        assert!(err.to_string().contains("already open for writing"));

        drop(storage);
        std::fs::remove_file(&alias).unwrap();
        cleanup(&path);
    }

    fn sample_rows(n: usize) -> Vec<Vec<String>> {
        (0..n)
            .map(|i| vec![i.to_string(), format!("body-{i}-{}", "x".repeat(40))])
            .collect()
    }

    #[test]
    fn table_segments_rewrite_only_what_changed() {
        let path = test_file_path("table-segments");
        let mut storage = Storage::create(&path).unwrap();
        let mut rows = sample_rows(5000);
        let (_, segs) = storage.write_table_segments(&rows, &[]).unwrap();
        assert!(segs.len() > 10);
        let full = storage.num_pages();

        // Append one row: only the tail segment and the directory are written.
        rows.push(vec!["new".into(), "row".into()]);
        let before = storage.num_pages();
        let (dir2, segs2) = storage.write_table_segments(&rows, &segs).unwrap();
        assert!(storage.num_pages() - before < 10, "append wrote too much");
        assert_eq!(&segs2[..segs.len() - 1], &segs[..segs.len() - 1]);
        let (read, read_segs) = storage.read_table(dir2, rows.len() as u32, 2).unwrap();
        assert_eq!(read, rows);
        assert_eq!(read_segs, segs2);

        // Change a middle row: its segment becomes dirty, the rest are reused.
        rows[2500][1] = "changed".into();
        let mut dirty = segs2.clone();
        let mut pos = 0;
        let hit = dirty
            .iter()
            .position(|s| {
                pos += s.len as usize;
                pos > 2500
            })
            .unwrap();
        dirty[hit].first_page = 0;
        let before = storage.num_pages();
        let (dir3, segs3) = storage.write_table_segments(&rows, &dirty).unwrap();
        assert!(storage.num_pages() - before < full / 4);
        assert_eq!(segs3.len(), segs2.len());
        for (i, (a, b)) in segs3.iter().zip(&segs2).enumerate() {
            assert_eq!(a == b, i != hit);
        }
        let (read, _) = storage.read_table(dir3, rows.len() as u32, 2).unwrap();
        assert_eq!(read, rows);

        // Inconsistent segment info falls back to a full, correct rewrite.
        let bogus = [RowSegment {
            first_page: 7,
            len: 999_999,
        }];
        let (dir4, _) = storage.write_table_segments(&rows, &bogus).unwrap();
        assert_eq!(
            storage.read_table(dir4, rows.len() as u32, 2).unwrap().0,
            rows
        );

        // The legacy single-chain layout still reads.
        let (first, _) = storage.write_table_rows(&rows).unwrap();
        let (read, legacy_segs) = storage.read_table(first, rows.len() as u32, 2).unwrap();
        assert_eq!(read, rows);
        assert!(legacy_segs.is_empty());

        drop(storage);
        cleanup(&path);
    }

    #[test]
    fn segment_truncate_marks_cut_segment_dirty() {
        let mut segs = vec![
            RowSegment {
                first_page: 3,
                len: 4,
            },
            RowSegment {
                first_page: 9,
                len: 4,
            },
            RowSegment {
                first_page: 12,
                len: 4,
            },
        ];
        RowSegment::truncate(&mut segs, 6);
        assert_eq!(
            segs,
            vec![
                RowSegment {
                    first_page: 3,
                    len: 4
                },
                RowSegment {
                    first_page: 0,
                    len: 2
                },
            ]
        );
        RowSegment::truncate(&mut segs, 0);
        assert!(segs.is_empty());
    }

    #[test]
    fn sql_dml_on_segmented_table_round_trips() {
        let path = test_file_path("segmented-dml");
        cleanup(&path);
        let mut store = DocumentStore::new();
        store.add_str("# Hello\n").unwrap();
        store.save(&path).unwrap();

        let opened = DocumentStore::open(&path).unwrap();
        let engine = crate::SqlEngine::new(&opened).unwrap();
        engine.execute("CREATE TABLE t (id TEXT, v TEXT)").unwrap();
        let values: Vec<String> = (0..3000)
            .map(|i| format!("('{i}', '{}')", "p".repeat(30)))
            .collect();
        engine
            .execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        let pages_after_load = opened.storage.lock().unwrap().as_ref().unwrap().num_pages();

        engine
            .execute("UPDATE t SET v = 'u' WHERE id = '1500'")
            .unwrap();
        let pages_after_update = opened.storage.lock().unwrap().as_ref().unwrap().num_pages();
        assert!(
            pages_after_update - pages_after_load < pages_after_load / 4,
            "UPDATE rewrote the table"
        );
        engine.execute("DELETE FROM t WHERE id = '10'").unwrap();
        engine.execute("INSERT INTO t VALUES ('x', 'y')").unwrap();
        drop(engine);
        drop(opened);

        let reopened = DocumentStore::open(&path).unwrap();
        let engine = crate::SqlEngine::new(&reopened).unwrap();
        let count = engine.execute("SELECT count(*) FROM t").unwrap();
        assert_eq!(count.text_rows()[0][0], "3000");
        let v = engine.execute("SELECT v FROM t WHERE id = '1500'").unwrap();
        assert_eq!(v.text_rows()[0][0], "u");
        assert!(
            engine
                .execute("SELECT v FROM t WHERE id = '10'")
                .unwrap()
                .text_rows()
                .is_empty()
        );
        assert_eq!(
            engine
                .execute("SELECT v FROM t WHERE id = 'x'")
                .unwrap()
                .text_rows()[0][0],
            "y"
        );
        drop(engine);
        drop(reopened);
        cleanup(&path);
    }

    #[test]
    fn custom_table_round_trip() {
        let path = test_file_path("custom-table-round-trip");
        cleanup(&path);

        let mut store = DocumentStore::new();
        store.add_str("# Hello\n\nWorld\n").unwrap();
        store.save(&path).unwrap();

        // Open and CREATE TABLE + INSERT
        let mut opened = DocumentStore::open(&path).unwrap();
        opened.load_all_blocks().unwrap();
        opened.load_all_indexes().unwrap();
        let engine = crate::SqlEngine::new(&opened).unwrap();
        engine
            .execute("CREATE TABLE notes (id TEXT, body TEXT)")
            .unwrap();
        engine
            .execute("INSERT INTO notes VALUES ('1', 'hello')")
            .unwrap();
        engine
            .execute("INSERT INTO notes VALUES ('2', 'world')")
            .unwrap();
        drop(engine);
        drop(opened);

        // Re-open and verify tables persisted
        let mut reopened = DocumentStore::open(&path).unwrap();
        reopened.load_all_blocks().unwrap();
        reopened.load_all_indexes().unwrap();
        let engine2 = crate::SqlEngine::new(&reopened).unwrap();
        let out = engine2
            .execute("SELECT body FROM notes WHERE id = '1'")
            .unwrap();
        assert_eq!(out.text_rows().len(), 1);
        assert_eq!(out.text_rows()[0][0], "hello");
        let all = engine2.execute("SELECT * FROM notes").unwrap();
        assert_eq!(all.text_rows().len(), 2);

        cleanup(&path);
    }

    #[rstest]
    #[case(Some("My Title"))]
    #[case(None)]
    #[case(Some("title with spaces and unicode: こんにちは"))]
    fn zone_map_title_round_trip_param(#[case] title: Option<&str>) {
        let zone_maps = ZoneMaps {
            max_heading_depth: 3,
            heading_slugs: ["intro", "usage"].iter().map(|s| s.to_string()).collect(),
            heading_contents: ["Intro", "Usage"].iter().map(|s| s.to_string()).collect(),
            code_languages: ["rust", "python"].iter().map(|s| s.to_string()).collect(),
            frontmatter_keys: ["title", "tags"].iter().map(|s| s.to_string()).collect(),
            title: title.map(|s| s.to_string()),
            tags: vec!["db".to_string(), "markdown".to_string()],
            frontmatter: Vec::new(),
        };
        let encoded = encode_zone_map(&zone_maps);
        let decoded = decode_zone_map(&encoded).unwrap();
        assert_eq!(decoded, zone_maps);
    }

    #[test]
    fn zone_map_without_frontmatter_section_decodes_as_empty() {
        let zone_maps = ZoneMaps {
            title: Some("Old".to_string()),
            ..ZoneMaps::default()
        };
        let mut encoded = encode_zone_map(&zone_maps);
        encoded.truncate(encoded.len() - 2);
        assert_eq!(decode_zone_map(&encoded).unwrap(), zone_maps);
    }
}
