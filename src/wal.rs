//! Write-ahead log: a physical redo log of every page written to a store file,
//! grouped into commits. It makes two things possible: a commit that reached
//! the log but not the file is redone after a crash, and a base backup plus
//! the log can be replayed to any past commit (point-in-time recovery).
//!
//! File layout (all integers little-endian):
//!
//! ```text
//! header   "MQDBWAL2" | timeline u64 | base_generation u64 | base_digest u64 |
//!          page_size u32 | crc u32
//! record   kind u8 | len u32 | payload | crc u32      (crc covers kind, len, payload)
//!   page   (kind 1)    page_id u32 | page image
//!   commit (kind 2)    generation u64 | unix_millis u64 | committed_pages u32 |
//!                      catalog_root u32 | slot u32 | root_digest u64 | superblock image
//! ```
//!
//! A *group* is the page records written since the previous commit plus the
//! commit record that ends them. Anything after the last commit record, or
//! after the first record that fails its checksum, is an unfinished tail and
//! is ignored (and cut off the next time the log is opened for writing).

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::MqdbError;
use crate::fsio;
use crate::stats;
use crate::storage::{
    Slot,
    page::{CatalogDigest, Generation, PAGE_SIZE, PageId},
    wire::{Decoder, PutBytes, leading_u64},
};

const MAGIC: &[u8; 8] = b"MQDBWAL2";

// Widths of the stored fields, in bytes.
const TIMELINE_LEN: usize = 8;
const GENERATION_LEN: usize = 8;
const DIGEST_LEN: usize = 8;
const PAGE_SIZE_LEN: usize = 4;
const CRC_LEN: usize = 4;
const KIND_LEN: usize = 1;
const PAYLOAD_SIZE_LEN: usize = 4;
const PAGE_ID_LEN: usize = 4;
const UNIX_MILLIS_LEN: usize = 8;
const COMMITTED_PAGES_LEN: usize = 4;

/// magic | timeline | base_generation | base_digest | page_size | crc
const HEADER_LEN: u64 =
    (MAGIC.len() + TIMELINE_LEN + GENERATION_LEN + DIGEST_LEN + PAGE_SIZE_LEN + CRC_LEN) as u64;
/// A record is `kind | payload_size | payload | crc`; this is what precedes the payload.
const RECORD_HEAD_LEN: usize = KIND_LEN + PAYLOAD_SIZE_LEN;
/// First byte of a record.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Kind {
    Page = 1,
    Commit = 2,
}

impl Kind {
    /// The payload length every record of this kind has.
    const fn payload_len(self) -> usize {
        match self {
            Kind::Page => PAGE_FIXED + PAGE_SIZE,
            Kind::Commit => COMMIT_FIXED + PAGE_SIZE,
        }
    }
}

impl TryFrom<u8> for Kind {
    type Error = u8;

    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Page),
            2 => Ok(Self::Commit),
            other => Err(other),
        }
    }
}
/// A page record's payload, before the page image: `page_id`.
const PAGE_FIXED: usize = PAGE_ID_LEN;
/// A commit record's payload, before the superblock image:
/// generation | unix_millis | committed_pages | catalog_root | slot | root_digest
const COMMIT_FIXED: usize =
    GENERATION_LEN + UNIX_MILLIS_LEN + COMMITTED_PAGES_LEN + PAGE_ID_LEN + PAGE_ID_LEN + DIGEST_LEN;
/// Where the slot sits in a commit's fixed part: after all but the last two fields.
#[cfg(test)]
const COMMIT_SLOT_AT: usize = GENERATION_LEN + UNIX_MILLIS_LEN + COMMITTED_PAGES_LEN + PAGE_ID_LEN;

/// An owned page image.
pub type PageImage = Box<[u8; PAGE_SIZE]>;

fn wal_err(msg: impl Into<String>) -> MqdbError {
    MqdbError::Storage(format!("wal: {}", msg.into()))
}

/// `<db>.wal` next to the store file, resolving symlinks first.
pub fn path_for(db: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let mut s = resolved.into_os_string();
    s.push(".wal");
    PathBuf::from(s)
}

fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];

        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;

            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }

            *slot = c;
        }

        t
    });
    let mut c = !0u32;

    for b in data {
        c = table[((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8);
    }

    !c
}

/// Names one log: a new one starts whenever the commit chain breaks. Written as
/// 16 hex digits wherever it appears in a file name or report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timeline(u64);

impl Timeline {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for Timeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// Log identity: `timeline` changes when the commit chain breaks;
/// `base_generation` is what the first commit builds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub timeline: Timeline,
    pub base_generation: Generation,
    /// Catalog root [`digest`] of the base file, binding the log to it.
    pub base_digest: CatalogDigest,
}

/// What a commit record says about the store after the commit.
#[derive(Clone)]
pub struct Commit {
    pub generation: Generation,
    pub unix_millis: u64,
    pub committed_pages: u32,
    pub catalog_root: PageId,
    /// Superblock slot this commit's superblock occupies.
    pub slot: Slot,
    /// Catalog fingerprint; the superblock alone doesn't identify the contents.
    pub root_digest: CatalogDigest,
    pub superblock: PageImage,
}

impl Header {
    fn encode(&self) -> [u8; HEADER_LEN as usize] {
        let mut b = Vec::with_capacity(HEADER_LEN as usize);
        b.put_magic(MAGIC);
        b.put_u64(self.timeline.get());
        b.put_generation(self.base_generation);
        b.put_digest(self.base_digest);
        b.put_u32(PAGE_SIZE as u32);
        let crc = crc32(&b);
        b.put_u32(crc);
        b.try_into().expect("a header is HEADER_LEN bytes")
    }

    fn decode(b: &[u8]) -> Result<Self, MqdbError> {
        let not_a_log = || wal_err("not a write-ahead log");

        if b.len() < HEADER_LEN as usize {
            return Err(not_a_log());
        }

        let mut d = Decoder::new(&b[..HEADER_LEN as usize]);

        if !d.read_magic(MAGIC)? {
            return Err(not_a_log());
        }

        let timeline = Timeline::new(d.read_u64()?);
        let base_generation = d.read_generation()?;
        let base_digest = d.read_digest()?;
        let page_size = d.read_u32()?;
        let crc = d.read_u32()?;
        // The checksum covers everything before it.
        if crc32(&b[..HEADER_LEN as usize - CRC_LEN]) != crc {
            return Err(wal_err("header checksum mismatch"));
        }

        if page_size != PAGE_SIZE as u32 {
            return Err(wal_err("unsupported page size"));
        }

        Ok(Self {
            timeline,
            base_generation,
            base_digest,
        })
    }
}

impl Commit {
    /// The payload bytes before the superblock image; the image follows them.
    fn encode_fixed(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(COMMIT_FIXED);
        b.put_generation(self.generation);
        b.put_u64(self.unix_millis);
        b.put_u32(self.committed_pages);
        b.put_page(self.catalog_root);
        b.put_page(self.slot.page());
        b.put_digest(self.root_digest);
        b
    }

    /// `None` unless `payload` is a whole commit naming a real superblock slot.
    fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() != COMMIT_FIXED + PAGE_SIZE {
            return None;
        }

        let mut d = Decoder::new(payload);
        let generation = d.read_generation().ok()?;
        let unix_millis = d.read_u64().ok()?;
        let committed_pages = d.read_u32().ok()?;
        let catalog_root = d.read_page().ok()?;
        let slot = Slot::from_page(d.read_page().ok()?)?;
        let root_digest = d.read_digest().ok()?;
        let mut superblock = Box::new([0u8; PAGE_SIZE]);
        superblock.copy_from_slice(d.read_bytes(PAGE_SIZE).ok()?);
        Some(Self {
            generation,
            unix_millis,
            committed_pages,
            catalog_root,
            slot,
            root_digest,
            superblock,
        })
    }
}

/// One framed record of the log, decoded. On disk a record is
/// `kind u8 | len u32 | payload | crc u32`; the payload is
/// `page_id u32 | image` for a page and [`Commit::encode_fixed`] then the image for a commit.
enum Record {
    Page { id: PageId, image: PageImage },
    Commit(Commit),
}

impl Record {
    /// `None` for a payload that does not fit its kind.
    fn decode(kind: Kind, payload: &[u8]) -> Option<Self> {
        match kind {
            Kind::Page if payload.len() == kind.payload_len() => {
                let mut d = Decoder::new(payload);
                let id = d.read_page().ok()?;
                let mut image = Box::new([0u8; PAGE_SIZE]);
                image.copy_from_slice(d.read_bytes(PAGE_SIZE).ok()?);
                Some(Self::Page { id, image })
            }
            Kind::Commit => Commit::decode(payload).map(Self::Commit),
            Kind::Page => None,
        }
    }
}

/// A short content fingerprint of a page image.
pub fn digest(page: &[u8; PAGE_SIZE]) -> u64 {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(page);
    leading_u64(&d)
}

impl std::fmt::Debug for Commit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Commit")
            .field("generation", &self.generation)
            .field("unix_millis", &self.unix_millis)
            .field("committed_pages", &self.committed_pages)
            .finish()
    }
}

/// The pages written for one commit, in write order, and the commit itself.
pub struct Group {
    pub pages: Vec<(PageId, PageImage)>,
    pub commit: Commit,
}

/// A new random-enough timeline id (time, process and a counter, hashed).
pub fn new_timeline_id() -> Timeline {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let mut h = Sha256::new();
    h.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    h.update(std::process::id().to_le_bytes());
    h.update(N.fetch_add(1, Ordering::SeqCst).to_le_bytes());
    let d = h.finalize();
    Timeline::new(leading_u64(&d).max(1))
}

fn sync_dir(path: &Path) -> Result<(), MqdbError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fsio::sync_dir(dir)?;
    Ok(())
}

/// Options for a file only the owner may read or write (`0600` on Unix).
pub(crate) fn private_options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Creates a durable new log, failing if one exists. Needs the write lock.
pub fn create(path: &Path, header: Header) -> Result<(), MqdbError> {
    if path.try_exists()? {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
    }

    start(path, header)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Atomically puts an empty log at `path`, replacing any log there, so a crash
/// leaves a whole log or the previous one.
fn start(path: &Path, header: Header) -> Result<(), MqdbError> {
    let tmp = with_suffix(path, ".tmp");

    if tmp.try_exists()? {
        fsio::remove_file(&tmp)?;
    }

    let f = fsio::open(private_options().write(true).create_new(true), &tmp)?;
    fsio::write_all(&f, &header.encode())?;
    fsio::sync_all(&f)?;
    fsio::rename(&tmp, path)?;
    sync_dir(path)
}

/// Starts a new timeline, keeping the old log as `<path>.<timeline>.old`. A log
/// stays at `path` throughout, since a gap would read as logging being off.
pub(crate) fn rotate(path: &Path, header: Header) -> Result<(), MqdbError> {
    let old = read_header(path)?;
    let kept = with_suffix(path, &format!(".{}.old", old.timeline));

    if !kept.try_exists()? && fsio::hard_link(path, &kept).is_err() {
        // No hard links on this file system.
        let tmp = with_suffix(&kept, ".tmp");
        let f = fsio::open(
            private_options().write(true).create(true).truncate(true),
            &tmp,
        )?;
        fsio::copy(&mut File::open(path)?, &f)?;
        fsio::sync_all(&f)?;
        fsio::rename(&tmp, &kept)?;
    }

    sync_dir(path)?;
    start(path, header)
}

pub fn read_header(path: &Path) -> Result<Header, MqdbError> {
    let mut b = [0u8; HEADER_LEN as usize];
    File::open(path)?
        .read_exact(&mut b)
        .map_err(|_| wal_err("truncated header"))?;
    Header::decode(&b)
}

/// Streams the complete groups of a log, stopping at the first unfinished or
/// damaged record.
pub struct Groups {
    r: BufReader<File>,
    pub header: Header,
    /// Byte offset just past the last complete group read so far.
    pub committed_end: u64,
    /// Set when reading stopped on a damaged record rather than a clean end.
    pub damaged: bool,
}

impl Groups {
    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        Self::from_file(File::open(path)?)
    }

    /// [`open`](Self::open) on a held file, so a replaced path can't change what is
    /// read.
    pub fn from_file(file: File) -> Result<Self, MqdbError> {
        let mut r = BufReader::new(file);
        let mut b = [0u8; HEADER_LEN as usize];
        r.read_exact(&mut b)
            .map_err(|_| wal_err("truncated header"))?;
        Ok(Self {
            r,
            header: Header::decode(&b)?,
            committed_end: HEADER_LEN,
            damaged: false,
        })
    }

    /// Next record, or `None` at the end or on damage (sets `damaged`).
    fn record(&mut self) -> Option<(Record, u64)> {
        let mut head = [0u8; RECORD_HEAD_LEN];

        match self.r.read(&mut head[..KIND_LEN]) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(_) => {
                self.damaged = true;
                return None;
            }
        }

        if self.r.read_exact(&mut head[KIND_LEN..]).is_err() {
            self.damaged = true;
            return None;
        }

        let len = Decoder::new(&head[KIND_LEN..])
            .read_u32()
            .expect("a record head holds its length") as usize;
        // Checked before `len` sizes a buffer, so a damaged length costs nothing.
        let Some(kind) = Kind::try_from(head[0])
            .ok()
            .filter(|kind| kind.payload_len() == len)
        else {
            self.damaged = true;
            return None;
        };
        let mut payload = vec![0u8; len + CRC_LEN];

        if self.r.read_exact(&mut payload).is_err() {
            self.damaged = true;
            return None;
        }

        let crc = Decoder::new(&payload[len..])
            .read_u32()
            .expect("a record ends with its checksum");
        payload.truncate(len);
        let mut all = head.to_vec();
        all.extend_from_slice(&payload);

        if crc32(&all) != crc {
            self.damaged = true;
            return None;
        }

        let Some(record) = Record::decode(kind, &payload) else {
            self.damaged = true;
            return None;
        };
        Some((record, (RECORD_HEAD_LEN + payload.len() + CRC_LEN) as u64))
    }

    /// The next complete group, or `None` at the end of the usable log.
    pub fn next_group(&mut self) -> Option<Group> {
        self.next_group_polled(|| Ok(())).unwrap_or_default()
    }

    /// [`next_group`](Self::next_group) calling `poll` before each record, so a
    /// large group can be abandoned.
    pub(crate) fn next_group_polled(
        &mut self,
        mut poll: impl FnMut() -> Result<(), MqdbError>,
    ) -> Result<Option<Group>, MqdbError> {
        let mut pages: Vec<(PageId, PageImage)> = Vec::new();
        let mut consumed = 0u64;

        loop {
            poll()?;
            let Some((record, framed)) = self.record() else {
                return Ok(None);
            };
            consumed += framed;

            match record {
                Record::Page { id, image } => pages.push((id, image)),
                Record::Commit(commit) => {
                    self.committed_end += consumed;
                    return Ok(Some(Group { pages, commit }));
                }
            }
        }
    }
}

/// Cuts any unfinished tail; returns the last commit.
pub fn repair(path: &Path) -> Result<Option<Commit>, MqdbError> {
    let mut g = Groups::open(path)?;
    let mut last = None;

    while let Some(group) = g.next_group() {
        last = Some(group.commit);
    }

    let end = g.committed_end;
    drop(g);
    let f = OpenOptions::new().write(true).open(path)?;

    if f.metadata()?.len() != end {
        fsio::set_len(&f, end)?;
        fsio::sync_all(&f)?;
    }

    Ok(last)
}

/// The last commit of a log, without modifying it.
pub fn last_commit(path: &Path) -> Result<Option<Commit>, MqdbError> {
    let mut g = Groups::open(path)?;
    let mut last = None;

    while let Some(group) = g.next_group() {
        last = Some(group.commit);
    }

    Ok(last)
}

/// Appends records. `commit` syncs, making the group durable.
/// Writes the log's own bytes back and syncs, so that data left only in the
/// page cache by a failed sync reaches the disk.
pub(crate) fn rewrite(path: &Path) -> Result<(), MqdbError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut offset = 0u64;

    loop {
        file.seek(SeekFrom::Start(offset))?;
        let n = file.read(&mut buf)?;

        if n == 0 {
            break;
        }

        file.seek(SeekFrom::Start(offset))?;
        fsio::write_all(&file, &buf[..n])?;
        offset += n as u64;
    }

    fsio::sync_all(&file)?;
    Ok(())
}

pub struct Writer {
    file: File,
    buf: Vec<u8>,
    /// Where the next record goes. The file may be longer, by what a failed
    /// write left behind.
    end: u64,
    pub header: Header,
}

impl Writer {
    /// Opens an existing, already repaired log for appending.
    pub fn open(path: &Path) -> Result<Self, MqdbError> {
        let header = read_header(path)?;
        let mut file = OpenOptions::new().write(true).open(path)?;
        let end = file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            buf: Vec::new(),
            end,
            header,
        })
    }

    fn push(&mut self, kind: Kind, parts: &[&[u8]]) {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let start = self.buf.len();
        self.buf.push(kind as u8);
        self.buf.extend_from_slice(&(len as u32).to_le_bytes());

        for p in parts {
            self.buf.extend_from_slice(p);
        }

        let crc = crc32(&self.buf[start..]);
        self.buf.extend_from_slice(&crc.to_le_bytes());
    }

    fn drain(&mut self) -> Result<(), MqdbError> {
        if !self.buf.is_empty() {
            // The buffer survives a failed write, so writing it again from the same
            // place covers whatever part got through.
            (&self.file).seek(SeekFrom::Start(self.end))?;
            fsio::write_all(&self.file, &self.buf)?;
            self.end += self.buf.len() as u64;
            self.buf.clear();
        }

        Ok(())
    }

    pub fn log_page(&mut self, page_id: PageId, image: &[u8; PAGE_SIZE]) -> Result<(), MqdbError> {
        let mut id = Vec::with_capacity(4);
        id.put_page(page_id);
        self.push(Kind::Page, &[&id, image]);

        if self.buf.len() >= 4 << 20 {
            self.drain()?;
        }

        Ok(())
    }

    /// Ends the group and makes it durable.
    pub fn commit(&mut self, c: &Commit) -> Result<(), MqdbError> {
        self.push(Kind::Commit, &[&c.encode_fixed(), &c.superblock[..]]);
        stats::WAL_COMMIT.time(|| {
            self.drain()?;
            fsio::sync_data(&self.file)?;
            Ok(())
        })
    }

    /// Drops buffered page records that were never committed.
    pub fn discard_pending(&mut self) {
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(fill: u8) -> PageImage {
        Box::new([fill; PAGE_SIZE])
    }

    fn commit(gen_: u64, pages: u32) -> Commit {
        Commit {
            generation: Generation::new(gen_),
            unix_millis: 1_000 * gen_,
            committed_pages: pages,
            catalog_root: PageId::new(3),
            slot: Slot::BOTH[(gen_ % 2) as usize],
            root_digest: CatalogDigest::new(gen_ * 7),
            superblock: page(gen_ as u8),
        }
    }

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.wal");
        (d, p)
    }

    fn write_groups(path: &Path, groups: &[(Vec<(u32, u8)>, Commit)]) {
        let mut w = Writer::open(path).unwrap();
        for (pages, c) in groups {
            for (id, fill) in pages {
                w.log_page(PageId::new(*id), &page(*fill)).unwrap();
            }
            w.commit(c).unwrap();
        }
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn polling_can_abandon_a_group() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(7),
                base_generation: Generation::new(4),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        write_groups(&p, &[(vec![(10, 1), (11, 2)], commit(5, 12))]);
        let mut g = Groups::open(&p).unwrap();
        let mut left = 2;
        let out = g.next_group_polled(|| {
            left -= 1;
            if left == 0 {
                Err(wal_err("stop"))
            } else {
                Ok(())
            }
        });
        assert!(out.is_err());
    }

    #[test]
    fn groups_round_trip_in_order() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(7),
                base_generation: Generation::new(4),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        write_groups(
            &p,
            &[
                (vec![(10, 1), (11, 2)], commit(5, 12)),
                (vec![(3, 9)], commit(6, 12)),
            ],
        );
        let mut g = Groups::open(&p).unwrap();
        assert_eq!(
            g.header,
            Header {
                timeline: Timeline::new(7),
                base_generation: Generation::new(4),
                base_digest: CatalogDigest::new(0),
            }
        );
        let a = g.next_group().unwrap();
        assert_eq!(
            a.pages
                .iter()
                .map(|(i, im)| (i.get(), im[0]))
                .collect::<Vec<_>>(),
            [(10, 1), (11, 2)]
        );
        assert_eq!(
            (
                a.commit.generation,
                a.commit.committed_pages,
                a.commit.unix_millis
            ),
            (Generation::new(5), 12, 5000)
        );
        assert_eq!(a.commit.superblock[7], 5);
        assert_eq!(a.commit.root_digest, CatalogDigest::new(35));
        let b = g.next_group().unwrap();
        assert_eq!(
            (b.pages.len(), b.commit.generation),
            (1, Generation::new(6))
        );
        assert!(g.next_group().is_none());
        assert!(!g.damaged);
        assert_eq!(g.committed_end, std::fs::metadata(&p).unwrap().len());
    }

    #[test]
    fn an_unfinished_tail_is_ignored_and_repair_cuts_it() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        write_groups(&p, &[(vec![(5, 1)], commit(2, 6))]);
        let good = std::fs::metadata(&p).unwrap().len();
        // Page records with no commit after them: a crash mid-commit.
        let mut w = Writer::open(&p).unwrap();
        w.log_page(PageId::new(6), &page(7)).unwrap();
        w.drain().unwrap();
        drop(w);
        assert!(std::fs::metadata(&p).unwrap().len() > good);
        let mut g = Groups::open(&p).unwrap();
        assert!(g.next_group().is_some());
        assert!(g.next_group().is_none());
        assert_eq!(g.committed_end, good);
        assert_eq!(repair(&p).unwrap().unwrap().generation, Generation::new(2));
        assert_eq!(std::fs::metadata(&p).unwrap().len(), good);
    }

    #[test]
    fn a_commit_after_a_write_that_stopped_halfway_is_readable() {
        use std::io::Write;
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        let mut w = Writer::open(&p).unwrap();
        w.log_page(PageId::new(5), &page(1)).unwrap();
        // As a full disk leaves it: part of the buffer written, the rest kept.
        let half = w.buf[..w.buf.len() / 2].to_vec();
        (&w.file).write_all(&half).unwrap();
        w.commit(&commit(2, 6)).unwrap();
        drop(w);

        let mut g = Groups::open(&p).unwrap();
        assert_eq!(
            g.next_group().unwrap().commit.generation,
            Generation::new(2)
        );
        assert!(g.next_group().is_none() && !g.damaged);
    }

    #[test]
    fn a_flipped_byte_stops_reading_at_the_damaged_group() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        write_groups(
            &p,
            &[(vec![(5, 1)], commit(2, 6)), (vec![(6, 2)], commit(3, 7))],
        );
        let mut bytes = std::fs::read(&p).unwrap();
        let n = bytes.len();
        bytes[n - 100] ^= 0xff; // inside the last commit's superblock image
        std::fs::write(&p, &bytes).unwrap();
        let mut g = Groups::open(&p).unwrap();
        assert_eq!(
            g.next_group().unwrap().commit.generation,
            Generation::new(2)
        );
        assert!(g.next_group().is_none());
        assert!(g.damaged);
        assert_eq!(
            last_commit(&p).unwrap().unwrap().generation,
            Generation::new(2)
        );
    }

    /// Flipping a byte anywhere in the header is caught: the magic by its own
    /// check, every other field by the checksum.
    #[rstest::rstest]
    #[case::magic(0)]
    #[case::timeline(MAGIC.len())]
    #[case::base_generation(MAGIC.len() + TIMELINE_LEN)]
    #[case::base_digest(MAGIC.len() + TIMELINE_LEN + GENERATION_LEN)]
    #[case::page_size(MAGIC.len() + TIMELINE_LEN + GENERATION_LEN + DIGEST_LEN)]
    #[case::checksum(HEADER_LEN as usize - CRC_LEN)]
    fn a_damaged_header_field_is_rejected(#[case] offset: usize) {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        let mut b = std::fs::read(&p).unwrap();
        b[offset] ^= 1;
        std::fs::write(&p, &b).unwrap();
        assert!(read_header(&p).is_err());
    }

    #[test]
    fn foreign_files_are_rejected_and_never_overwritten() {
        let (_d, p) = tmp();
        std::fs::write(
            &p,
            b"definitely not a log, but long enough to read a header from",
        )
        .unwrap();
        assert!(read_header(&p).is_err());
        assert!(
            create(
                &p,
                Header {
                    timeline: Timeline::new(1),
                    base_generation: Generation::new(1),
                    base_digest: CatalogDigest::new(0),
                }
            )
            .is_err(),
            "must not overwrite"
        );
    }

    #[test]
    fn discarded_pending_pages_never_reach_the_log() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        let mut w = Writer::open(&p).unwrap();
        w.log_page(PageId::new(9), &page(1)).unwrap();
        w.discard_pending();
        w.log_page(PageId::new(10), &page(2)).unwrap();
        w.commit(&commit(2, 11)).unwrap();
        let g = Groups::open(&p).unwrap().next_group().unwrap();
        assert_eq!(g.pages.len(), 1);
        assert_eq!(g.pages[0].0.get(), 10);
    }

    /// File names and reports rely on this exact form.
    #[test]
    fn a_timeline_is_written_as_sixteen_hex_digits() {
        assert_eq!(Timeline::new(0xab).to_string(), "00000000000000ab");
        assert_eq!(Timeline::new(u64::MAX).to_string().len(), 16);
    }

    fn fresh_log() -> (tempfile::TempDir, PathBuf) {
        let (d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        (d, p)
    }

    /// Appends one record after a good group and checks that reading keeps the
    /// group and then stops, flagging damage.
    fn assert_bad_record_is_damage(append: impl FnOnce(&mut Writer)) {
        let (_d, p) = fresh_log();
        write_groups(&p, &[(vec![(5, 1)], commit(2, 6))]);
        let mut w = Writer::open(&p).unwrap();
        append(&mut w);
        w.drain().unwrap();
        let mut g = Groups::open(&p).unwrap();
        assert_eq!(
            g.next_group().unwrap().commit.generation,
            Generation::new(2)
        );
        assert!(g.next_group().is_none());
        assert!(g.damaged);
    }

    #[test]
    fn a_record_longer_than_any_valid_one_is_damage() {
        assert_bad_record_is_damage(|w| {
            w.push(Kind::Page, &[&vec![0u8; PAGE_SIZE + 65][..]]);
        });
    }

    #[test]
    fn a_page_record_of_the_wrong_size_is_damage() {
        assert_bad_record_is_damage(|w| {
            w.push(Kind::Page, &[&[0u8; 10][..]]);
        });
    }

    #[test]
    fn a_commit_record_of_the_wrong_size_is_damage() {
        assert_bad_record_is_damage(|w| {
            w.push(Kind::Commit, &[&[0u8; 10][..]]);
        });
    }

    /// A record with a valid checksum but a kind byte no writer produces.
    #[test]
    fn an_unknown_record_kind_is_damage() {
        assert_bad_record_is_damage(|w| {
            let start = w.buf.len();
            w.buf.push(9);
            w.buf.extend_from_slice(&0u32.to_le_bytes());
            let crc = crc32(&w.buf[start..]);
            w.buf.extend_from_slice(&crc.to_le_bytes());
        });
    }

    /// What the writer frames is what the reader expects of each kind.
    #[test]
    fn the_writer_emits_each_kind_at_its_payload_len() {
        let (_d, p) = fresh_log();
        write_groups(&p, &[(vec![(5, 1)], commit(2, 6))]);
        let bytes = std::fs::read(&p).unwrap();
        let mut at = HEADER_LEN as usize;
        for kind in [Kind::Page, Kind::Commit] {
            assert_eq!(bytes[at], kind as u8);
            let len = u32::from_le_bytes(
                bytes[at + KIND_LEN..at + RECORD_HEAD_LEN]
                    .try_into()
                    .unwrap(),
            ) as usize;
            assert_eq!(len, kind.payload_len());
            at += RECORD_HEAD_LEN + len + CRC_LEN;
        }
        assert_eq!(at, bytes.len());
    }

    #[test]
    fn a_commit_encodes_to_exactly_its_fixed_length() {
        assert_eq!(commit(2, 6).encode_fixed().len(), COMMIT_FIXED);
    }

    #[test]
    fn kinds_round_trip_through_their_byte() {
        for kind in [Kind::Page, Kind::Commit] {
            assert_eq!(Kind::try_from(kind as u8).map(|k| k as u8), Ok(kind as u8));
        }
        assert_eq!(Kind::try_from(0).map(|k| k as u8), Err(0));
        assert_eq!(Kind::try_from(3).map(|k| k as u8), Err(3));
    }

    /// A header whose checksum is right but whose page size is not this build's.
    #[test]
    fn a_header_for_another_page_size_is_rejected() {
        let mut b = Vec::new();
        b.put_magic(MAGIC);
        b.put_u64(1);
        b.put_generation(Generation::new(1));
        b.put_digest(CatalogDigest::new(0));
        b.put_u32(PAGE_SIZE as u32 * 2);
        let crc = crc32(&b);
        b.put_u32(crc);
        let err = Header::decode(&b).unwrap_err().to_string();
        assert!(err.contains("unsupported page size"), "{err}");
    }

    #[test]
    fn timeline_ids_differ() {
        assert_ne!(new_timeline_id(), new_timeline_id());
    }

    /// A commit that names a page other than a superblock slot is damage, not
    /// something to redo: replaying it would write a superblock over a data page.
    #[test]
    fn a_commit_naming_no_superblock_slot_is_damage() {
        let (_d, p) = tmp();
        create(
            &p,
            Header {
                timeline: Timeline::new(1),
                base_generation: Generation::new(1),
                base_digest: CatalogDigest::new(0),
            },
        )
        .unwrap();
        let good = commit(2, 6);
        let mut w = Writer::open(&p).unwrap();
        w.commit(&good).unwrap();
        for bad_slot in [0u32, 3, 77] {
            let mut fixed = commit(3, 7).encode_fixed();
            fixed[COMMIT_SLOT_AT..COMMIT_SLOT_AT + PAGE_ID_LEN]
                .copy_from_slice(&bad_slot.to_le_bytes());
            w.push(Kind::Commit, &[&fixed, &page(3)[..]]);
            w.drain().unwrap();
        }
        let mut g = Groups::open(&p).unwrap();
        assert_eq!(
            g.next_group().unwrap().commit.generation,
            Generation::new(2)
        );
        assert!(g.next_group().is_none());
        assert!(g.damaged);
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// Page writes for each group; group `i` ends with the commit of generation `10 + i`.
        type Written = Vec<Vec<(u32, u8)>>;

        fn arb_written() -> impl Strategy<Value = Written> {
            prop::collection::vec(prop::collection::vec((1u32..64, any::<u8>()), 0..4), 1..5)
        }

        fn write_log(path: &Path, written: &Written) {
            create(
                path,
                Header {
                    timeline: Timeline::new(9),
                    base_generation: Generation::new(9),
                    base_digest: CatalogDigest::new(0),
                },
            )
            .unwrap();
            let groups: Vec<_> = written
                .iter()
                .enumerate()
                .map(|(i, pages)| (pages.clone(), commit(10 + i as u64, 50)))
                .collect();
            write_groups(path, &groups);
        }

        /// What `Groups` reads, in the shape of [`Written`], plus the generations.
        fn read_log(path: &Path) -> (Written, Vec<u64>) {
            let mut groups = Groups::open(path).unwrap();
            let (mut pages, mut generations) = (Vec::new(), Vec::new());
            while let Some(group) = groups.next_group() {
                pages.push(
                    group
                        .pages
                        .iter()
                        .map(|(id, im)| (id.get(), im[0]))
                        .collect(),
                );
                generations.push(group.commit.generation.get());
            }
            (pages, generations)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            #[test]
            fn every_group_reads_back_in_order(written in arb_written()) {
                let (_dir, path) = tmp();
                write_log(&path, &written);
                let (pages, generations) = read_log(&path);
                prop_assert_eq!(&pages, &written);
                let expected: Vec<u64> = (0..written.len() as u64).map(|i| 10 + i).collect();
                prop_assert_eq!(generations, expected);
            }

            /// A log cut anywhere after its header (a crash mid-write) yields the groups
            /// that were complete, and nothing after them.
            #[test]
            fn a_truncated_log_reads_a_prefix(
                written in arb_written(),
                cut in any::<prop::sample::Index>(),
            ) {
                let (_dir, path) = tmp();
                write_log(&path, &written);
                let len = std::fs::metadata(&path).unwrap().len();
                let at = HEADER_LEN + cut.index((len - HEADER_LEN + 1) as usize) as u64;
                std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(at).unwrap();

                let (pages, _) = read_log(&path);
                prop_assert!(pages.len() <= written.len());
                prop_assert_eq!(&pages[..], &written[..pages.len()]);
                if at == len {
                    prop_assert_eq!(pages.len(), written.len());
                }
            }

            /// One damaged byte anywhere after the header stops reading at that group:
            /// what was read before it is intact and nothing after it is trusted.
            #[test]
            fn a_damaged_byte_reads_a_prefix(
                written in arb_written(),
                at in any::<prop::sample::Index>(),
                flip in 1u8..=255,
            ) {
                let (_dir, path) = tmp();
                write_log(&path, &written);
                let mut bytes = std::fs::read(&path).unwrap();
                let body = bytes.len() - HEADER_LEN as usize;
                let i = HEADER_LEN as usize + at.index(body);
                bytes[i] ^= flip;
                std::fs::write(&path, &bytes).unwrap();

                let (pages, _) = read_log(&path);
                prop_assert!(pages.len() < written.len());
                prop_assert_eq!(&pages[..], &written[..pages.len()]);
            }
        }
    }

    /// The log's bytes, pinned for fixed input. A change here is a change to the log
    /// format; bump `MAGIC` instead of editing an expected value.
    mod golden {
        use super::*;

        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }

        #[test]
        fn header() {
            let (_d, p) = tmp();
            create(
                &p,
                Header {
                    timeline: Timeline::new(1),
                    base_generation: Generation::new(2),
                    base_digest: CatalogDigest::new(3),
                },
            )
            .unwrap();
            let bytes = std::fs::read(&p).unwrap();
            assert_eq!(bytes.len() as u64, HEADER_LEN);
            assert_eq!(
                hex(&bytes),
                "4d51444257414c320100000000000000020000000000000003000000000000000020000039003a4a"
            );
        }

        /// `kind u8 | len u32 | generation .. root_digest`; the superblock image after
        /// the fixed fields is a page, pinned by `storage::tests::golden`.
        #[test]
        fn commit_record() {
            let (_d, p) = tmp();
            create(
                &p,
                Header {
                    timeline: Timeline::new(1),
                    base_generation: Generation::new(2),
                    base_digest: CatalogDigest::new(3),
                },
            )
            .unwrap();
            write_groups(&p, &[(vec![], commit(5, 12))]);
            let bytes = std::fs::read(&p).unwrap();
            let at = HEADER_LEN as usize;
            assert_eq!(
                hex(&bytes[at..at + RECORD_HEAD_LEN + COMMIT_FIXED]),
                "0224200000050000000000000088130000000000000c00000003000000020000002300000000000000"
            );
        }

        #[test]
        fn page_record() {
            let (_d, p) = tmp();
            create(
                &p,
                Header {
                    timeline: Timeline::new(1),
                    base_generation: Generation::new(2),
                    base_digest: CatalogDigest::new(3),
                },
            )
            .unwrap();
            let mut w = Writer::open(&p).unwrap();
            w.log_page(PageId::new(6), &page(0xAB)).unwrap();
            w.commit(&commit(5, 12)).unwrap();
            let bytes = std::fs::read(&p).unwrap();
            let at = HEADER_LEN as usize;
            assert_eq!(
                hex(&bytes[at..at + RECORD_HEAD_LEN + PAGE_FIXED]),
                "010420000006000000"
            );
        }
    }
}
