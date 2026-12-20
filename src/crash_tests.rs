//! Crashes workloads at every file operation and checks what reopening finds.
//!
//! A workload runs once while [`crate::fsio`] records each mutation. For every
//! prefix of that record the directory is rebuilt as a crash could leave it
//! (see [`disk`]) and checked: the store holds the state from before or after
//! the interrupted step, never a mix, and never loses an acknowledged one.

mod disk;
mod random;
mod workloads;

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::fsio::trace;
use crate::{DocumentStore, backup, wal};
use disk::{Image, Initial, Recording};

/// What a user of the store can see.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum State {
    Missing,
    Unreadable(String),
    Store(String),
}

fn observe(db: &Path) -> State {
    if !db.exists() {
        return State::Missing;
    }

    match describe(db) {
        Ok(s) => State::Store(s),
        Err(e) => State::Unreadable(e.to_string()),
    }
}

/// Reads everything, without the recovery a writable open performs.
fn describe(db: &Path) -> Result<String, crate::MqdbError> {
    let mut s = DocumentStore::load(db)?;
    s.load_all_blocks()?;
    let mut out = String::new();

    for d in s.documents() {
        out += &format!("doc {} {:?} {:?}\n", d.id, d.path, d.blocks);
    }

    let tables: BTreeMap<_, _> = s
        .custom_tables
        .read()
        .unwrap()
        .iter()
        .map(|(n, t)| (n.clone(), (t.columns.clone(), t.rows.clone())))
        .collect();
    out += &format!("tables {tables:?}\n");
    let views: BTreeMap<_, _> = s.views.read().unwrap().clone().into_iter().collect();
    out += &format!("views {views:?}\n");
    let mut indexes: Vec<_> = s.vector_indexes.read().unwrap().keys().cloned().collect();
    indexes.sort();

    for name in &indexes {
        let found = s.get_vector_index(name)?.is_some();
        out += &format!("vector index {name} {found}\n");
    }

    let hashes: BTreeMap<_, _> = s.content_hashes.iter().collect();
    out += &format!("hashes {hashes:?}\n");
    Ok(out)
}

/// The state after a step returned, and so was acknowledged to the caller.
struct Mark {
    ops: usize,
    state: State,
    logged: bool,
}

/// The steps either side of a crash point.
struct Allowed<'a> {
    before: &'a Mark,
    after: Option<&'a Mark>,
}

impl Allowed<'_> {
    fn contains(&self, state: &State) -> bool {
        *state == self.before.state || self.after.is_some_and(|m| *state == m.state)
    }

    /// Logging that was on before the crash must not silently stop.
    fn must_be_logged(&self) -> bool {
        self.before.logged && self.after.is_none_or(|m| m.logged)
    }
}

/// Extra checks on a recovered directory, given every acknowledged state.
type Check = fn(&Path, &State, &[Mark]) -> Result<(), String>;

struct Workload {
    setup: fn(&Path),
    /// Runs the steps, calling `mark` after each.
    run: fn(&Path, &mut dyn FnMut()),
    /// What opening for writing does; migration replaces the plain open.
    recover: fn(&Path) -> Result<(), crate::MqdbError>,
    check: Check,
}

impl Default for Workload {
    fn default() -> Self {
        Self {
            setup: |_| {},
            run: |_, _| {},
            recover: |db| DocumentStore::open(db).map(drop),
            check: |_, _, _| Ok(()),
        }
    }
}

const DB: &str = "s.mq-db";

fn ensure(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what()) }
}

fn recover(w: &Workload, db: &Path, allowed: &Allowed) -> Result<State, String> {
    (w.recover)(db).map_err(|e| format!("reopening failed: {e}"))?;
    let state = observe(db);
    ensure(allowed.contains(&state), || {
        format!("recovered to neither the old nor the new state:\n{state:?}")
    })?;
    let report = backup::check(db);
    ensure(report.ok, || format!("check failed: {:?}", report.problems))?;

    if let Some(log) = &report.wal {
        ensure(log.state == "in_sync", || format!("log is {}", log.state))?;
    }

    ensure(!allowed.must_be_logged() || report.wal.is_some(), || {
        "logging was silently turned off".into()
    })?;
    Ok(state)
}

/// Checks one rebuilt directory. `nested` receives the file operations that
/// recovery itself made, so they can be crashed too.
fn verify(
    w: &Workload,
    root: &Path,
    allowed: &Allowed,
    marks: &[Mark],
    nested: Option<&mut Option<Recording>>,
) -> Result<(), String> {
    let db = root.join(DB);
    let seen = observe(&db);
    ensure(allowed.contains(&seen), || {
        format!("a reader sees neither the old nor the new state:\n{seen:?}")
    })?;
    if seen == State::Missing {
        return (w.check)(root, &seen, marks);
    }

    let initial = Initial::read(root);
    trace::start();
    let state = recover(w, &db, allowed);
    let ops = trace::stop();
    if let Some(out) = nested
        && !ops.is_empty()
    {
        *out = Some(Recording::new(root, initial, ops));
    }
    let state = state?;

    // Skips real syncs while checking.
    trace::start();
    let result = (|| {
        let again = recover(w, &db, allowed)?;
        ensure(again == state, || "a second open changed the state".into())?;
        (w.check)(root, &state, marks)?;
        let probe = Path::new("probe.md");
        DocumentStore::open(&db)
            .and_then(|mut s| s.upsert_document(probe, "# probe\n").map(drop))
            .map_err(|e| format!("cannot write after recovery: {e}"))?;
        let s = DocumentStore::load(&db).map_err(|e| e.to_string())?;
        ensure(
            s.documents()
                .iter()
                .any(|d| d.path.as_deref() == Some(probe)),
            || "a write after recovery was lost".into(),
        )
    })();
    trace::stop();
    result
}

fn explore(w: Workload) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let live = root.join("live");
    let crash = root.join("crash");
    let again = root.join("again");

    for dir in [&live, &crash, &again] {
        std::fs::create_dir(dir).unwrap();
    }

    (w.setup)(&live);

    let initial = Initial::read(&live);
    let db = live.join(DB);
    let mut marks = Vec::new();
    trace::start();
    let mut mark = || {
        marks.push(Mark {
            ops: trace::len(),
            state: observe(&db),
            logged: wal::path_for(&db).exists(),
        })
    };
    mark();
    (w.run)(&live, &mut mark);
    let ops = trace::stop();
    assert!(!ops.is_empty(), "the workload wrote nothing");
    assert!(
        marks
            .iter()
            .all(|m| !matches!(m.state, State::Unreadable(_))),
        "the workload itself produced an unreadable store"
    );
    let record = Recording::new(&live, initial, ops);
    // Catches a write that bypasses `fsio`.
    assert_eq!(
        record.everything(),
        Image::read(&live),
        "the recorded operations do not reproduce the directory"
    );

    let mut seen = std::collections::HashSet::new();
    let mut failures: Vec<String> = Vec::new();
    let mut checked = 0usize;

    for point in record.crash_points() {
        let before = marks
            .iter()
            .rposition(|m| m.ops <= point.at)
            .expect("the first mark is at 0");
        let allowed = Allowed {
            before: &marks[before],
            after: marks.get(before + 1),
        };
        let image = record.image(&point);
        let mut key = std::collections::hash_map::DefaultHasher::new();
        (&image, before).hash(&mut key);

        if !seen.insert(key.finish()) {
            continue;
        }

        image.write(&crash);
        checked += 1;
        let mut recovery = None;

        if let Err(e) = verify(&w, &crash, &allowed, &marks, Some(&mut recovery)) {
            failures.push(format!("{}: {e}", record.name(&point)));
            continue;
        }

        let Some(recovery) = recovery else { continue };

        for inner in recovery.crash_points() {
            let image = recovery.image(&inner);
            let mut key = std::collections::hash_map::DefaultHasher::new();
            (&image, before).hash(&mut key);

            if !seen.insert(key.finish()) {
                continue;
            }

            image.write(&again);
            checked += 1;

            if let Err(e) = verify(&w, &again, &allowed, &marks, None) {
                failures.push(format!(
                    "{}, then during recovery {}: {e}",
                    record.name(&point),
                    recovery.name(&inner)
                ));
            }
        }
    }

    eprintln!("checked {checked} crash images, {} failed", failures.len());

    if !failures.is_empty() {
        let mut distinct: BTreeMap<String, (usize, &String)> = BTreeMap::new();

        for f in &failures {
            let kind = f.split_once(": ").map_or(f.as_str(), |(_, e)| e);
            let kind: String = kind.chars().take(90).collect();
            distinct.entry(kind).or_insert((0, f)).0 += 1;
        }

        let report: Vec<String> = distinct
            .values()
            .map(|(n, f)| format!("[{n}x] {}", f.chars().take(400).collect::<String>()))
            .collect();
        panic!(
            "{} of {checked} crash images failed:\n{}",
            failures.len(),
            report.join("\n")
        );
    }
}
