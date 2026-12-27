//! Backups, point-in-time restore and integrity checks for store files.
//!
//! A backup directory holds base copies of the store (`base-*.mq-db` with a
//! `.json` description each) and mirrors of the write-ahead logs
//! (`wal/<timeline>.wal`). A base copy plus the log that continues it can be
//! replayed to any commit made after the base was taken.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::accesslog::format_timestamp;
use crate::error::MqdbError;
use crate::fsio;
use crate::storage::Storage;
use crate::storage::integrity;
use crate::storage::page::{FILE_VERSION, FormatVersion, Generation, PAGE_SIZE};
use crate::wal;

fn err(msg: impl Into<String>) -> MqdbError {
    MqdbError::Storage(msg.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn at(millis: u64) -> String {
    format_timestamp(std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis))
}

fn sync_dir(dir: &Path) -> Result<(), MqdbError> {
    fsio::sync_dir(dir)?;
    Ok(())
}

/// Parses `2026-12-06T09:05:03Z`, optionally with fractional seconds and a
/// `±hh:mm` offset, into Unix milliseconds.
pub fn parse_timestamp(s: &str) -> Option<u64> {
    let (date, rest) = s.trim().split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let (y, m, day): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );

    if d.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }

    let (clock, offset_secs) = if let Some(c) = rest.strip_suffix(['Z', 'z']) {
        (c, 0i64)
    } else {
        let i = rest.rfind(['+', '-'])?;
        let (c, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let (oh, om) = off[1..].split_once(':')?;
        (
            c,
            sign * (oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60),
        )
    };
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut t = hms.split(':');
    let (h, mi, sec): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );

    if t.next().is_some() || h > 23 || mi > 59 || sec > 60 {
        return None;
    }

    let ms: i64 = if frac.is_empty() {
        0
    } else if frac.bytes().all(|b| b.is_ascii_digit()) {
        format!("{:0<3}", &frac[..frac.len().min(3)]).parse().ok()?
    } else {
        return None;
    };
    // Days since 1970-01-01 (Howard Hinnant's algorithm).
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_secs;
    u64::try_from(secs * 1000 + ms).ok()
}

/// Description of one base copy, stored next to it as JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupInfo {
    pub file: String,
    pub taken_at: String,
    pub taken_unix_millis: u64,
    pub generation: Generation,
    pub committed_pages: u32,
    pub bytes: u64,
    pub sha256: String,
    pub store_format: u32,
    /// Log timeline that continues this base, if the store had a log.
    pub timeline: Option<String>,
}

fn base_name(millis: u64, generation: Generation) -> String {
    format!("base-{millis:013}-g{generation}.mq-db")
}

/// Takes a consistent base backup of one generation without the write lock,
/// retrying if a commit lands meanwhile.
pub fn take_backup(db: &Path, dir: &Path) -> Result<BackupInfo, MqdbError> {
    if Storage::branch_base(db)?.is_some() {
        return Err(err(
            "a branch shares pages with its base and cannot be backed up as a file; vacuum it into a standalone store first",
        ));
    }

    fs::create_dir_all(dir)?;

    for attempt in 0..30 {
        let before = Storage::peek_commit(db)?;

        if !before.file_version.is_current() {
            return Err(err(
                "backup needs the current file format; run any command on it with `--yes` to migrate it first",
            ));
        }

        let millis = now_millis();
        let name = base_name(millis, before.generation);
        let tmp = dir.join(format!(".{name}.tmp"));
        let (bytes, sha) = {
            let mut src = File::open(db)?;
            let out = fsio::open(
                crate::wal::private_options()
                    .write(true)
                    .create(true)
                    .truncate(true),
                &tmp,
            )?;
            let mut left = u64::from(before.committed_pages) * PAGE_SIZE as u64;
            let total = left;
            let mut h = Sha256::new();
            let mut buf = vec![0u8; 1 << 20];

            while left > 0 {
                let n = buf.len().min(left as usize);
                src.read_exact(&mut buf[..n])?;
                h.update(&buf[..n]);
                fsio::write_all(&out, &buf[..n])?;
                left -= n as u64;
            }

            fsio::sync_all(&out)?;
            (total, hex(&h.finalize()))
        };
        let after = Storage::peek_commit(db)?;
        let copy = Storage::peek_commit(&tmp);
        if after.generation != before.generation
            || copy.map(|c| c.generation).ok() != Some(before.generation)
        {
            let _ = fsio::remove_file(&tmp);
            std::thread::sleep(std::time::Duration::from_millis(10 * (attempt + 1)));
            continue;
        }
        // Only attach a log that provably builds on the copy.
        let live = wal::path_for(db);
        let timeline = wal::read_header(&live)
            .ok()
            .filter(|h| h.base_generation <= before.generation)
            .filter(|_| crate::storage::log_continues_store(&live, &tmp))
            .map(|h| h.timeline.to_string());
        let info = BackupInfo {
            file: name.clone(),
            taken_at: at(millis),
            taken_unix_millis: millis,
            generation: before.generation,
            committed_pages: before.committed_pages,
            bytes,
            sha256: sha,
            store_format: before.file_version.get(),
            timeline,
        };

        fsio::rename(&tmp, &dir.join(&name))?;

        let json_tmp = dir.join(format!(".{name}.json.tmp"));
        let j = fsio::open(
            crate::wal::private_options()
                .write(true)
                .create(true)
                .truncate(true),
            &json_tmp,
        )?;
        fsio::write_all(
            &j,
            serde_json::to_string_pretty(&info)
                .map_err(|e| err(e.to_string()))?
                .as_bytes(),
        )?;
        fsio::sync_all(&j)?;
        fsio::rename(&json_tmp, &dir.join(format!("{name}.json")))?;

        sync_dir(dir)?;
        return Ok(info);
    }

    Err(err(
        "the store kept changing while it was being copied; try again",
    ))
}

/// One log mirrored in a backup directory.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArchivedLog {
    pub timeline: String,
    pub base_generation: Generation,
    pub first_generation: Option<Generation>,
    pub last_generation: Option<Generation>,
    pub first_taken_at: Option<String>,
    pub last_taken_at: Option<String>,
    pub commits: u64,
    pub bytes: u64,
}

fn log_sources(db: &Path) -> Vec<PathBuf> {
    let live = wal::path_for(db);
    let mut v = vec![live.clone()];

    if let (Some(dir), Some(name)) = (live.parent(), live.file_name()) {
        let prefix = format!("{}.", name.to_string_lossy());
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();

                if n.starts_with(&prefix) && n.ends_with(".old") {
                    v.push(e.path());
                }
            }
        }
    }

    v.retain(|p| p.exists());
    v
}

/// Appends what is new in the store's logs (live and set aside) to `dir/wal/`.
pub fn archive_wal(db: &Path, dir: &Path) -> Result<Vec<ArchivedLog>, MqdbError> {
    let wal_dir = dir.join("wal");

    fs::create_dir_all(&wal_dir)?;

    let mut done = Vec::new();

    for src in log_sources(db) {
        // One handle for scan and copy, so a replaced log can't be mixed in.
        let held = File::open(&src)?;
        let timeline = wal::Groups::from_file(held.try_clone()?)?.header.timeline;
        let mirror = wal_dir.join(format!("{timeline}.wal"));
        // Scan under the lock so a waiting job can't publish an older view.
        let _lock = lock_mirror(&wal_dir, timeline)?;
        (&held).seek(SeekFrom::Start(0))?;
        let mut groups = wal::Groups::from_file(held.try_clone()?)?;
        while groups.next_group().is_some() {}
        let (header, end) = (groups.header, groups.committed_end);
        drop(groups);
        #[cfg(test)]
        tests::pause_after_scan();
        let have = if mirror.exists() {
            let h = wal::read_header(&mirror)?;

            if h != header {
                return Err(err(format!(
                    "{} is a different log than {}",
                    mirror.display(),
                    src.display()
                )));
            }

            let len = drop_unwritten_tail(&held, &src, &mirror)?;

            if len > end {
                return Err(err(format!(
                    "the archived log {} is longer than its source",
                    mirror.display()
                )));
            }

            // The overlap must be identical, or the archive is not a prefix of the log.
            let probe = len.min(4096);
            let (mut a, mut b) = (vec![0u8; probe as usize], vec![0u8; probe as usize]);
            let mut f = File::open(&mirror)?;
            f.seek(SeekFrom::Start(len - probe))?;
            f.read_exact(&mut a)?;
            let mut s = &held;
            s.seek(SeekFrom::Start(len - probe))?;
            s.read_exact(&mut b)?;

            if a != b {
                return Err(err(format!(
                    "{} does not continue {}",
                    src.display(),
                    mirror.display()
                )));
            }

            len
        } else {
            0
        };
        if end > have {
            let mut s = File::open(&src)?;
            s.seek(SeekFrom::Start(have))?;
            let mut chunk = s.take(end - have);
            // A new mirror appears whole or not at all.
            let target = if have == 0 {
                mirror.with_extension("wal.tmp")
            } else {
                mirror.clone()
            };
            let mut options = crate::wal::private_options();

            if have == 0 {
                options.write(true).create(true).truncate(true);
            } else {
                options.append(true);
            }
            let out = fsio::open(&options, &target)?;
            fsio::copy(&mut chunk, &out)?;
            fsio::sync_all(&out)?;

            if have == 0 {
                fsio::rename(&target, &mirror)?;
            }
        }

        sync_dir(&wal_dir)?;
        done.push(describe_log(&mirror)?);
    }

    Ok(done)
}

/// Waits for exclusive use of one archived log, across processes.
fn lock_mirror(dir: &Path, timeline: wal::Timeline) -> Result<File, MqdbError> {
    // Not through `fsio`: a lock file holds no data to recover.
    let file = crate::wal::private_options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!(".{timeline}.lock")))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// Cuts an unwritten (zeroed) tail left by power loss so it is recopied. Any
/// other mismatch is damage.
fn drop_unwritten_tail(source: &File, src: &Path, mirror: &Path) -> Result<u64, MqdbError> {
    let len = fs::metadata(mirror)?.len();
    let mut groups = wal::Groups::open(mirror)?;
    while groups.next_group().is_some() {}
    let good = groups.committed_end;

    if good >= len || source.metadata()?.len() < len {
        return Ok(len);
    }

    let read_tail = |mut f: &File| -> std::io::Result<Vec<u8>> {
        let mut tail = vec![0u8; (len - good) as usize];
        f.seek(SeekFrom::Start(good))?;
        f.read_exact(&mut tail)?;
        Ok(tail)
    };
    let (ours, theirs) = (read_tail(&File::open(mirror)?)?, read_tail(source)?);

    if ours.iter().zip(&theirs).any(|(a, b)| a != b && *a != 0) {
        return Err(err(format!(
            "{} does not continue {}",
            src.display(),
            mirror.display()
        )));
    }

    let f = fsio::open(fs::OpenOptions::new().write(true), mirror)?;
    fsio::set_len(&f, good)?;
    fsio::sync_all(&f)?;
    Ok(good)
}

fn next_generation(g: Generation) -> Result<Generation, MqdbError> {
    g.next()
        .ok_or_else(|| MqdbError::Storage("generation overflow".into()))
}

fn describe_log(path: &Path) -> Result<ArchivedLog, MqdbError> {
    let mut g = wal::Groups::open(path)?;
    let header = g.header;
    let (mut first, mut last, mut commits) = (None, None::<(Generation, u64)>, 0u64);
    let mut expect = next_generation(header.base_generation)?;

    while let Some(group) = g.next_group() {
        if group.commit.generation != expect {
            break; // a gap ends the usable chain
        }

        expect = next_generation(expect)?;
        commits += 1;
        first.get_or_insert((group.commit.generation, group.commit.unix_millis));
        last = Some((group.commit.generation, group.commit.unix_millis));
    }

    Ok(ArchivedLog {
        timeline: header.timeline.to_string(),
        base_generation: header.base_generation,
        first_generation: first.map(|f| f.0),
        last_generation: last.map(|l| l.0),
        first_taken_at: first.map(|f| at(f.1)),
        last_taken_at: last.map(|l| at(l.1)),
        commits,
        bytes: g.committed_end,
    })
}

/// What a backup directory contains.
#[derive(Debug, Serialize)]
pub struct Listing {
    pub bases: Vec<BackupInfo>,
    pub logs: Vec<ArchivedLog>,
}

pub fn list_backups(dir: &Path) -> Result<Listing, MqdbError> {
    let mut bases = Vec::new();

    for e in fs::read_dir(dir)? {
        let p = e?.path();
        let n = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if n.starts_with("base-") && n.ends_with(".mq-db.json") {
            let info: BackupInfo = serde_json::from_slice(&fs::read(&p)?)
                .map_err(|e| err(format!("{}: {e}", p.display())))?;
            bases.push(info);
        }
    }

    bases.sort_by_key(|b| (b.taken_unix_millis, b.generation));
    let mut logs = Vec::new();

    if let Ok(rd) = fs::read_dir(dir.join("wal")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "wal") {
                logs.push(describe_log(&e.path())?);
            }
        }
    }

    logs.sort_by(|a, b| {
        (a.first_taken_at.clone(), &a.timeline).cmp(&(b.first_taken_at.clone(), &b.timeline))
    });
    Ok(Listing { bases, logs })
}

/// How far to restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Everything that was archived.
    Latest,
    /// The last commit made at or before this Unix time (milliseconds).
    Time(u64),
    /// The commit with this generation.
    Generation(Generation),
}

impl Target {
    fn admits_commit(self, c: &wal::Commit) -> bool {
        match self {
            Target::Latest => true,
            Target::Time(t) => c.unix_millis <= t,
            Target::Generation(g) => c.generation <= g,
        }
    }

    fn admits_base(self, b: &BackupInfo) -> bool {
        match self {
            Target::Latest => true,
            Target::Time(t) => b.taken_unix_millis <= t,
            Target::Generation(g) => b.generation <= g,
        }
    }
}

/// What a restore did.
#[derive(Debug, Serialize)]
pub struct RestoreReport {
    pub output: String,
    pub base: String,
    pub base_generation: Generation,
    pub generation: Generation,
    pub applied_commits: u64,
    /// When the last applied commit was made (or the base was taken).
    pub restored_to: String,
    pub bytes: u64,
    pub sha256: String,
    /// Things the restore could not reach, such as commits of a log no base
    /// backup continues. Empty when everything archived was applied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn unreachable_logs(listing: &Listing, target: Target) -> Vec<String> {
    let cutoff = match target {
        Target::Latest => u64::MAX,
        Target::Time(t) => t,
        Target::Generation(_) => return Vec::new(),
    };
    let bases: Vec<&BackupInfo> = listing
        .bases
        .iter()
        .filter(|b| b.taken_unix_millis <= cutoff)
        .collect();
    let covered: HashSet<&str> = bases.iter().filter_map(|b| b.timeline.as_deref()).collect();

    let newest_base = bases.iter().map(|b| b.taken_unix_millis).max().unwrap_or(0);

    let generation = |g: Option<Generation>| g.map_or_else(|| "?".into(), |g| g.to_string());

    listing
        .logs
        .iter()
        .filter(|l| l.commits > 0 && !covered.contains(l.timeline.as_str()))
        .filter(|l| {
            let first = l.first_taken_at.as_deref().and_then(parse_timestamp);
            first.is_none_or(|t| t <= cutoff)
        })
        .filter(|l| {
            let last = l.last_taken_at.as_deref().and_then(parse_timestamp);
            last.is_none_or(|t| t.min(cutoff) > newest_base)
        })
        .map(|l| match target {
            // The summary spans the whole log, so a time target cannot state
            // a count or range without counting commits past the cutoff.
            Target::Time(t) => format!(
                "log {} holds commits made up to {} that no base backup continues, so they are \
                 not in the restored store; a vacuum or migration starts a new log, and a base \
                 backup taken afterwards would cover it",
                l.timeline,
                at(t),
            ),
            _ => format!(
                "log {} holds {} commit(s) (generations {} to {}, up to {}) that no base backup \
                 continues, so they are not in the restored store; a vacuum or migration starts \
                 a new log, and a base backup taken afterwards would cover it",
                l.timeline,
                l.commits,
                generation(l.first_generation),
                generation(l.last_generation),
                l.last_taken_at.as_deref().unwrap_or("?"),
            ),
        })
        .collect()
}

struct Plan {
    base: BackupInfo,
    log: Option<PathBuf>,
    commits: u64,
    generation: Generation,
    /// When the state this plan reaches was committed (or the base was taken).
    reached_millis: u64,
}

fn plan(dir: &Path, target: Target) -> Result<Plan, MqdbError> {
    let listing = list_backups(dir)?;
    let mut best: Option<Plan> = None;

    for base in listing.bases.iter().filter(|b| target.admits_base(b)) {
        let mut p = Plan {
            base: base.clone(),
            log: None,
            commits: 0,
            generation: base.generation,
            reached_millis: base.taken_unix_millis,
        };
        if let Some(tl) = &base.timeline {
            let path = dir.join("wal").join(format!("{tl}.wal"));
            // Only replay a log that provably continues this base.
            if path.exists() && crate::storage::log_continues_store(&path, &dir.join(&base.file)) {
                let mut g = wal::Groups::open(&path)?;
                let mut expect = next_generation(base.generation)?;

                while let Some(group) = g.next_group() {
                    if group.commit.generation < expect {
                        continue; // already in the base
                    }

                    if group.commit.generation != expect || !target.admits_commit(&group.commit) {
                        break;
                    }

                    expect = next_generation(expect)?;
                    p.commits += 1;
                    p.generation = group.commit.generation;
                    p.reached_millis = group.commit.unix_millis;
                }

                p.log = Some(path);
            }
        }

        // Generations restart per timeline, so only compare them for a generation
        // target; otherwise latest time wins, then newer base.
        let score = |p: &Plan| match target {
            Target::Generation(_) => (p.generation.get(), p.base.taken_unix_millis),
            _ => (p.reached_millis, p.base.taken_unix_millis),
        };
        if best.as_ref().is_none_or(|b| score(&p) >= score(b)) {
            best = Some(p);
        }
    }

    best.ok_or_else(|| match target {
        Target::Latest => err("the backup directory has no base backup"),
        _ => err("no base backup was taken before that point; the oldest one is newer"),
    })
}

fn file_sha256(path: &Path) -> Result<String, MqdbError> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];

    loop {
        let n = f.read(&mut buf)?;

        if n == 0 {
            break;
        }

        h.update(&buf[..n]);
    }

    Ok(hex(&h.finalize()))
}

/// Rebuilds a store at `output` from the backups in `dir`, as of `target`.
/// Never modifies `dir` and refuses to overwrite `output`.
pub fn restore(dir: &Path, target: Target, output: &Path) -> Result<RestoreReport, MqdbError> {
    if output.exists() {
        return Err(err(format!(
            "{} already exists; restore writes a new file",
            output.display()
        )));
    }

    let plan = plan(dir, target)?;
    let warnings = unreachable_logs(&list_backups(dir)?, target);
    let base_path = dir.join(&plan.base.file);

    if file_sha256(&base_path)? != plan.base.sha256 {
        return Err(err(format!(
            "{} does not match its recorded checksum",
            plan.base.file
        )));
    }

    let mut tmp_name = output.as_os_str().to_owned();
    tmp_name.push(".restoring");
    let tmp = PathBuf::from(tmp_name);
    let result = (|| -> Result<(u64, u64), MqdbError> {
        // Not `fs::copy`, which would carry over read-only permissions. Owner-only,
        // never reusing a stale staging file.
        let _ = fsio::remove_file(&tmp);
        let mut f = fsio::open(
            wal::private_options()
                .read(true)
                .write(true)
                .create_new(true),
            &tmp,
        )?;
        fsio::copy(&mut File::open(&base_path)?, &f)?;
        let mut last_millis = plan.base.taken_unix_millis;
        let mut final_pages = plan.base.committed_pages;

        if let Some(log) = &plan.log {
            let mut g = wal::Groups::open(log)?;
            let mut applied = 0;

            while applied < plan.commits {
                let group = g
                    .next_group()
                    .ok_or_else(|| err("the archived log ended early"))?;
                if group.commit.generation <= plan.base.generation {
                    continue;
                }

                for (id, image) in &group.pages {
                    f.seek(SeekFrom::Start(u64::from(id.get()) * PAGE_SIZE as u64))?;
                    fsio::write_all(&f, &image[..])?;
                }

                f.seek(SeekFrom::Start(
                    u64::from(group.commit.slot.page().get()) * PAGE_SIZE as u64,
                ))?;
                fsio::write_all(&f, &group.commit.superblock[..])?;
                last_millis = group.commit.unix_millis;
                final_pages = group.commit.committed_pages;
                applied += 1;
            }
        }

        fsio::set_len(&f, u64::from(final_pages) * PAGE_SIZE as u64)?;
        fsio::sync_all(&f)?;
        drop(f);
        let state = Storage::peek_commit(&tmp)?;

        if state.generation != plan.generation {
            return Err(err(format!(
                "restored store is at generation {}, expected {}",
                state.generation, plan.generation
            )));
        }

        let report = check_with(&tmp, false);

        if !report.ok {
            return Err(err(format!(
                "restored store failed its check: {}",
                report.problems.join("; ")
            )));
        }

        Ok((last_millis, u64::from(final_pages) * PAGE_SIZE as u64))
    })();
    let (last_millis, bytes) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = fsio::remove_file(&tmp);
            return Err(e);
        }
    };
    let sha = file_sha256(&tmp)?;
    fsio::rename(&tmp, output)?;

    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(parent)?;
    }

    Ok(RestoreReport {
        output: output.display().to_string(),
        base: plan.base.file,
        base_generation: plan.base.generation,
        generation: plan.generation,
        applied_commits: plan.commits,
        restored_to: at(last_millis),
        bytes,
        sha256: sha,
        warnings,
    })
}

/// How the store file and its log relate.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct WalStatus {
    pub timeline: String,
    pub base_generation: Generation,
    pub last_generation: Option<Generation>,
    /// `in_sync`, `redo_pending` or `out_of_step`.
    pub state: &'static str,
}

/// Result of [`check`].
#[derive(Debug, Serialize)]
pub struct CheckReport {
    pub path: String,
    pub ok: bool,
    pub store_format: Option<u32>,
    pub readable_formats: Vec<u32>,
    pub generation: Option<Generation>,
    pub committed_pages: Option<u32>,
    pub physical_pages: Option<u32>,
    /// Pages after the committed end (left by an interrupted commit).
    pub unreachable_tail_pages: Option<u32>,
    pub documents: Option<usize>,
    pub blocks: Option<usize>,
    /// State of the two superblocks: `current`, `previous`, `unused` or `damaged`.
    pub superblocks: Option<[&'static str; 2]>,
    /// Pages the newest commit reaches, header and superblocks included.
    pub reachable_pages: Option<u32>,
    /// Pages nothing refers to; `vacuum` reclaims them.
    pub unreachable_pages: Option<u32>,
    pub wal: Option<WalStatus>,
    pub problems: Vec<String>,
    /// Oddities a crash can leave behind; they do not make the check fail.
    pub warnings: Vec<String>,
}

/// Verifies header, commit, reachable pages, indexes and log without modifying.
/// Problems are collected in the report.
pub fn check(path: &Path) -> CheckReport {
    check_with(path, true)
}

/// `require_current: false` accepts older readable superblock formats (v8 and later),
/// as in a restored snapshot.
fn check_with(path: &Path, require_current: bool) -> CheckReport {
    let mut r = CheckReport {
        path: path.display().to_string(),
        ok: false,
        store_format: crate::DocumentStore::file_version(path).ok(),
        readable_formats: crate::storage::page::readable_versions(),
        generation: None,
        committed_pages: None,
        physical_pages: None,
        unreachable_tail_pages: None,
        documents: None,
        blocks: None,
        superblocks: None,
        reachable_pages: None,
        unreachable_pages: None,
        wal: None,
        problems: Vec::new(),
        warnings: Vec::new(),
    };
    match r.store_format {
        None => r.problems.push("not a readable mq-db store file".into()),
        Some(v) if FormatVersion::from_raw(v).is_none() => {
            r.problems.push(format!("store format {v} is not readable by this build"))
        }
        Some(v) if require_current && v != FILE_VERSION => r.problems.push(format!(
            "store format {v} is older than the current {FILE_VERSION}; it can be read but not backed up or logged until migrated"
        )),
        Some(_) => {}
    }

    let commit = if r
        .store_format
        .and_then(FormatVersion::from_raw)
        .is_some_and(|v| v.is_current() || (!require_current && v.has_superblocks()))
    {
        match Storage::peek_commit(path) {
            Ok(c) => {
                r.generation = Some(c.generation);
                r.committed_pages = Some(c.committed_pages);
                r.physical_pages = Some(c.physical_pages);
                r.unreachable_tail_pages = Some(c.physical_pages.saturating_sub(c.committed_pages));
                Some(c)
            }
            Err(e) => {
                r.problems.push(format!("no usable commit record: {e}"));
                None
            }
        }
    } else {
        None
    };
    if r.problems.is_empty() || commit.is_some() {
        match integrity::inspect(path) {
            Ok(found) => {
                if found.problems.is_empty() {
                    r.documents = Some(found.documents);
                    r.blocks = Some(found.blocks);
                }

                r.superblocks = found.superblocks;
                r.reachable_pages = Some(found.reachable_pages);
                r.unreachable_pages = Some(found.unreachable_pages);
                r.problems.extend(found.problems);
                r.warnings.extend(found.warnings);
            }
            Err(e) => r.problems.push(format!("cannot read the contents: {e}")),
        }
    }

    check_wal(path, &mut r);
    r.ok = r.problems.is_empty();
    r
}

fn check_wal(path: &Path, r: &mut CheckReport) {
    let wal_path = wal::path_for(path);

    if !wal_path.exists() {
        return;
    }

    match integrity::inspect_wal(path, &wal_path) {
        Ok(found) => {
            if found.state == "out_of_step" {
                r.problems.push(
                    "the write-ahead log does not continue this store; a writable open would set it aside"
                        .into(),
                );
            }

            r.problems.extend(found.problems);
            r.warnings.extend(found.warnings);
            r.wal = Some(WalStatus {
                timeline: found.header.timeline.to_string(),
                base_generation: found.header.base_generation,
                last_generation: found.last_generation,
                state: found.state,
            });
        }
        Err(e) => r
            .problems
            .push(format!("the write-ahead log is unreadable: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc;
    use std::time::Duration;

    fn log(timeline: &str, commits: u64, last: &str) -> ArchivedLog {
        ArchivedLog {
            timeline: timeline.into(),
            base_generation: Generation::new(2),
            first_generation: Some(Generation::new(3)),
            last_generation: Some(Generation::new(2 + commits)),
            first_taken_at: Some(last.into()),
            last_taken_at: Some(last.into()),
            commits,
            bytes: 0,
        }
    }

    fn base(timeline: &str, taken: &str) -> BackupInfo {
        BackupInfo {
            file: "b".into(),
            taken_at: taken.into(),
            taken_unix_millis: parse_timestamp(taken).unwrap(),
            generation: Generation::new(2),
            committed_pages: 1,
            bytes: 0,
            sha256: String::new(),
            store_format: 11,
            timeline: Some(timeline.into()),
        }
    }

    #[test]
    fn a_log_without_a_base_is_unreachable_unless_a_later_base_holds_it() {
        let listing = |bases, logs| Listing { bases, logs };
        let early = "2026-12-01T00:00:00Z";
        let mid = "2026-12-02T00:00:00Z";
        let late = "2026-12-03T00:00:00Z";

        // Its own base: reachable.
        let l = listing(vec![base("a", early)], vec![log("a", 2, mid)]);
        assert!(unreachable_logs(&l, Target::Latest).is_empty());

        // Commits after the only base, on a timeline it does not continue.
        let l = listing(vec![base("a", early)], vec![log("b", 2, mid)]);
        assert_eq!(unreachable_logs(&l, Target::Latest).len(), 1);

        // A base taken afterwards already contains them.
        let l = listing(
            vec![base("a", early), base("c", late)],
            vec![log("b", 2, mid)],
        );
        assert!(unreachable_logs(&l, Target::Latest).is_empty());

        // A time target inside the log reports no whole-log count or range.
        let mut spanning = log("b", 2, late);
        spanning.first_taken_at = Some(mid.into());
        let l = listing(vec![base("a", early)], vec![spanning]);
        let cutoff = parse_timestamp(mid).unwrap();
        let w = unreachable_logs(&l, Target::Time(cutoff));
        assert_eq!(w.len(), 1);
        assert!(!w[0].contains("commit(s)") && !w[0].contains("generations"));
        assert!(w[0].contains(&at(cutoff)));

        // No commits: nothing to lose.
        let l = listing(vec![base("a", early)], vec![log("b", 0, mid)]);
        assert!(unreachable_logs(&l, Target::Latest).is_empty());
    }

    thread_local! {
        static AFTER_SCAN: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub(super) fn pause_after_scan() {
        if let Some(pause) = AFTER_SCAN.take() {
            pause();
        }
    }

    #[test]
    fn a_paused_archive_cannot_move_the_mirror_backward() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.mq-db");
        let to = dir.path().join("bk");
        let mut store = crate::DocumentStore::new();
        store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        store.save(&db).unwrap();
        let mut live = crate::DocumentStore::open(&db).unwrap();
        live.enable_wal().unwrap();
        live.upsert_document(Path::new("b.md"), "# B\n").unwrap();

        let (scanned_tx, scanned_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let (db, to) = (&db, &to);
            let older = scope.spawn(move || {
                AFTER_SCAN.set(Some(Box::new(move || {
                    scanned_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                })));
                archive_wal(db, to)
            });
            scanned_rx.recv().unwrap();
            live.upsert_document(Path::new("c.md"), "# C\n").unwrap();
            scope.spawn(move || done_tx.send(archive_wal(db, to)).unwrap());
            let early = done_rx.recv_timeout(Duration::from_millis(300));
            resume_tx.send(()).unwrap();
            assert!(early.is_err(), "the newer archive did not wait");
            older.join().unwrap().unwrap();
            let newer = done_rx.recv().unwrap().unwrap();
            let mirrored = list_backups(to).unwrap().logs;
            assert_eq!(mirrored, newer);
            assert_eq!(mirrored[0].last_generation, live.generation());
        });
    }

    #[cfg(unix)]
    #[test]
    fn archiving_needs_write_access_only_to_the_wal_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.mq-db");
        let to = dir.path().join("bk");
        let mut store = crate::DocumentStore::new();
        store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        store.save(&db).unwrap();
        let mut live = crate::DocumentStore::open(&db).unwrap();
        live.enable_wal().unwrap();
        live.upsert_document(Path::new("b.md"), "# B\n").unwrap();
        fs::create_dir_all(to.join("wal")).unwrap();

        let mode = |m| fs::set_permissions(&to, fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let done = archive_wal(&db, &to);
        mode(0o700);
        assert_eq!(done.unwrap()[0].last_generation, live.generation());
    }

    #[test]
    fn timestamps_parse_with_zones_and_fractions() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp("2000-02-29T00:00:00.005Z"),
            Some(951_782_400_005)
        );
        assert_eq!(
            parse_timestamp("2027-01-01T01:05:03.042Z"),
            Some(1_798_765_503_042)
        );
        assert_eq!(
            parse_timestamp("2027-01-01T10:05:03+09:00"),
            Some(1_798_765_503_000)
        );
        assert_eq!(
            parse_timestamp("2026-12-31T20:05:03-05:00"),
            Some(1_798_765_503_000)
        );
        assert_eq!(
            parse_timestamp("2027-01-01 01:05:03Z"),
            Some(1_798_765_503_000)
        );
        assert_eq!(
            parse_timestamp("2027-01-01T01:05:03.5Z"),
            Some(1_798_765_503_500)
        );
    }

    #[test]
    fn bad_timestamps_are_rejected() {
        for bad in [
            "",
            "now",
            "2027-13-01T00:00:00Z",
            "2027-01-01",
            "2027-01-01T25:00:00Z",
            "2027-01-01T00:00:00",
            "2027-01-01T00:00:00.xZ",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn formatting_and_parsing_agree() {
        for ms in [
            0u64,
            1,
            951_782_400_005,
            1_798_765_503_042,
            4_102_444_799_999,
        ] {
            assert_eq!(parse_timestamp(&at(ms)), Some(ms));
        }
    }

    use crate::DocumentStore;
    use crate::storage::tests::patch_version;

    /// Rewrites a base backup as a v8 store and fixes its sidecar to match.
    fn demote_base_to_v8(dir: &Path, info: &BackupInfo) {
        let base = dir.join(&info.file);
        patch_version(&base, 8);
        let mut j = info.clone();
        j.sha256 = file_sha256(&base).unwrap();
        j.store_format = 8;
        fs::write(
            dir.join(format!("{}.json", info.file)),
            serde_json::to_string(&j).unwrap(),
        )
        .unwrap();
    }

    fn texts(path: &Path) -> Vec<String> {
        let mut v: Vec<_> = DocumentStore::load(path)
            .unwrap()
            .documents()
            .iter()
            .filter_map(|d| d.path.as_ref().map(|p| p.display().to_string()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn restore_accepts_a_v8_base_without_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let bk = dir.path().join("bk");
        let mut s = DocumentStore::new();
        s.upsert_document(Path::new("a.md"), "# A\n").unwrap();
        s.save(&db).unwrap();
        let info = take_backup(&db, &bk).unwrap();
        // As a v8 release would have laid it out, which takes more pages.
        let base = bk.join(&info.file);
        s.save_as_v9(&base).unwrap();
        let written = Storage::peek_commit(&base).unwrap();
        let info = BackupInfo {
            committed_pages: written.committed_pages,
            bytes: fs::metadata(&base).unwrap().len(),
            ..info
        };
        demote_base_to_v8(&bk, &info);

        let out = dir.path().join("r.mq-db");
        let rep = restore(&bk, Target::Latest, &out).unwrap();
        assert_eq!(rep.applied_commits, 0);
        assert_eq!(DocumentStore::file_version(&out).unwrap(), 8);
        assert_eq!(texts(&out), ["a.md"]);
        assert!(check_with(&out, false).ok);
        assert!(!check(&out).ok, "plain check still flags the old format");
    }

    #[test]
    fn restore_replays_the_log_onto_a_v8_base() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let bk = dir.path().join("bk");
        // Without documents, v8 and the current format lay a store out alike.
        let mut s = DocumentStore::new();
        s.register_table("a", vec!["v".into()], vec![]).unwrap();
        s.save(&db).unwrap();
        let mut live = DocumentStore::open(&db).unwrap();
        live.enable_wal().unwrap();
        let info = take_backup(&db, &bk).unwrap();
        assert!(info.timeline.is_some());
        live.execute_sql_mut("CREATE TABLE b (v TEXT)").unwrap();
        archive_wal(&db, &bk).unwrap();
        demote_base_to_v8(&bk, &info);

        let out = dir.path().join("r.mq-db");
        let rep = restore(&bk, Target::Latest, &out).unwrap();
        assert_eq!(rep.applied_commits, 1);
        assert_eq!(DocumentStore::file_version(&out).unwrap(), 8);
        let restored = DocumentStore::load(&out).unwrap();
        let engine = crate::SqlEngine::new(&restored).unwrap();
        assert!(engine.execute("SELECT * FROM a").is_ok());
        assert!(engine.execute("SELECT * FROM b").is_ok());
    }
}
