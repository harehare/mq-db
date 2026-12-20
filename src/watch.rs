//! Keeps a store in step with Markdown files as they change on disk.
//!
//! [`Watcher`] turns file system events into debounced [`Batch`]es, and
//! [`apply`] brings a store up to date with one.

use crate::{DocumentStore, MqdbError, store::ReindexReport};
use notify::{EventKind, RecursiveMode, Watcher as _, event::ModifyKind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// What to watch.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// Files and directories, as given to `index`: stored document paths are
    /// matched against them in that form.
    pub roots: Vec<PathBuf>,
    pub recursive: bool,
    /// Quiet time after the last event before a batch is handed out.
    pub debounce: Duration,
    /// Longest a batch is held back while events keep arriving.
    pub max_wait: Duration,
}

impl WatchConfig {
    pub fn new(roots: Vec<PathBuf>, recursive: bool) -> Self {
        Self {
            roots,
            recursive,
            debounce: Duration::from_millis(300),
            max_wait: Duration::from_secs(3),
        }
    }
}

/// Changes seen since the last batch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Changed paths, in the form stored documents use. May name directories.
    pub paths: Vec<PathBuf>,
    /// Events were lost or the watch broke: compare everything again.
    pub rescan: bool,
}

impl Batch {
    /// Folds `other`'s changes into this batch.
    pub fn merge(&mut self, other: Batch) {
        for p in other.paths {
            if !self.paths.contains(&p) {
                self.paths.push(p);
            }
        }

        self.rescan |= other.rescan;
    }
}

/// What [`Watcher::poll`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    Idle,
    Batch(Batch),
}

enum Raw {
    Paths(Vec<PathBuf>),
    Rescan,
}

pub struct Watcher {
    cfg: WatchConfig,
    // Held to keep the watch alive.
    _watcher: notify::RecommendedWatcher,
    rx: Receiver<Raw>,
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `event_path` in the form of the root it lies under (`root` as given, joined
/// with the rest), or `None` if no root contains it.
fn to_root_form(roots: &[PathBuf], event_path: &Path) -> Option<PathBuf> {
    let event = absolute(event_path);
    // The longest root wins when roots nest.
    roots
        .iter()
        .filter_map(|root| {
            let abs = absolute(root);
            let canon = std::fs::canonicalize(&abs).ok();
            let rel = event
                .strip_prefix(&abs)
                .ok()
                .map(Path::to_path_buf)
                .or_else(|| {
                    // Some back ends report symlink-resolved paths.
                    canon
                        .as_ref()
                        .and_then(|c| event.strip_prefix(c).ok().map(Path::to_path_buf))
                })?;
            let path = if rel.as_os_str().is_empty() {
                root.clone()
            } else {
                root.join(rel)
            };
            Some((abs.components().count(), path))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, p)| p)
}

fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md" | "markdown")
    )
}

impl Watcher {
    pub fn start(cfg: WatchConfig) -> Result<Self, MqdbError> {
        let (tx, rx): (Sender<Raw>, Receiver<Raw>) = channel();
        let roots = cfg.roots.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let raw = match res {
                Err(_) => Raw::Rescan,
                Ok(event) if event.need_rescan() => Raw::Rescan,
                Ok(event) => {
                    if !matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(
                                ModifyKind::Data(_) | ModifyKind::Name(_) | ModifyKind::Any
                            )
                            | EventKind::Any
                    ) {
                        return;
                    }
                    let paths: Vec<PathBuf> = event
                        .paths
                        .iter()
                        .filter_map(|p| to_root_form(&roots, p))
                        .collect();
                    if paths.is_empty() {
                        return;
                    }

                    Raw::Paths(paths)
                }
            };
            let _ = tx.send(raw);
        })
        .map_err(|e| MqdbError::Storage(format!("cannot watch: {e}")))?;
        let mode = if cfg.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        for root in &cfg.roots {
            watcher
                .watch(root, mode)
                .map_err(|e| MqdbError::Storage(format!("cannot watch {}: {e}", root.display())))?;
        }

        Ok(Self {
            cfg,
            _watcher: watcher,
            rx,
        })
    }

    /// Waits up to `idle` for a change, then gathers further ones until the
    /// events go quiet for `debounce` (or `max_wait` passes).
    pub fn poll(&self, idle: Duration) -> Poll {
        match self.rx.recv_timeout(idle) {
            Ok(first) => Poll::Batch(collect(
                &self.rx,
                first,
                self.cfg.debounce,
                self.cfg.max_wait,
            )),
            Err(RecvTimeoutError::Timeout) => Poll::Idle,
            // The back end is gone: nothing more will arrive, so look again.
            Err(RecvTimeoutError::Disconnected) => Poll::Batch(Batch {
                paths: Vec::new(),
                rescan: true,
            }),
        }
    }
}

fn collect(rx: &Receiver<Raw>, first: Raw, debounce: Duration, max_wait: Duration) -> Batch {
    let mut batch = Batch::default();
    let start = Instant::now();
    let mut next = Some(first);

    while let Some(raw) = next.take() {
        match raw {
            Raw::Paths(paths) => {
                for p in paths {
                    if !batch.paths.contains(&p) {
                        batch.paths.push(p);
                    }
                }
            }
            Raw::Rescan => batch.rescan = true,
        }

        let left = max_wait.saturating_sub(start.elapsed());

        if left.is_zero() {
            break;
        }

        next = rx.recv_timeout(debounce.min(left)).ok();
    }

    batch
}

/// Brings `store` up to date with `batch`. Only documents under `cfg.roots` are
/// ever removed. Directories in the batch stand for the files inside them.
pub fn apply(
    store: &mut DocumentStore,
    cfg: &WatchConfig,
    batch: &Batch,
) -> Result<ReindexReport, MqdbError> {
    let under_roots = |p: &Path| cfg.roots.iter().any(|r| p.starts_with(r));
    let mut paths: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, paths: &mut Vec<PathBuf>| {
        if !paths.contains(&p) {
            paths.push(p);
        }
    };
    for p in &batch.paths {
        if p.is_dir() {
            for f in crate::discover::collect_markdown_files(std::slice::from_ref(p), cfg.recursive)
            {
                push(f, &mut paths);
            }
        } else if is_markdown(p) {
            push(p.clone(), &mut paths);
        } else if !p.exists() {
            // A removed directory takes its documents along.
            for d in store.documents() {
                if let Some(dp) = &d.path
                    && dp.starts_with(p)
                    && dp != p
                {
                    push(dp.clone(), &mut paths);
                }
            }
        }
    }

    if !batch.rescan {
        return store.reindex_changed(&paths);
    }

    // Lost events: compare every file under the roots. Stored documents that
    // are gone are removed; ones that merely fall outside discovery are left.
    let files = crate::discover::collect_markdown_files(&cfg.roots, cfg.recursive);
    let mut report = store.reindex_paths(&files, false)?;
    let present: std::collections::HashSet<&PathBuf> = files.iter().collect();
    let gone: Vec<PathBuf> = store
        .documents()
        .iter()
        .filter_map(|d| d.path.clone())
        .filter(|p| under_roots(p) && !present.contains(p) && !p.exists())
        .collect();
    let removed = store.reindex_changed(&gone)?;
    report.removed.extend(removed.removed);
    report.failed.extend(removed.failed);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
        let p = dir.path().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    fn cfg(roots: Vec<PathBuf>) -> WatchConfig {
        WatchConfig::new(roots, true)
    }

    fn doc_paths(store: &DocumentStore) -> Vec<PathBuf> {
        let mut v: Vec<_> = store
            .documents()
            .iter()
            .filter_map(|d| d.path.clone())
            .collect();
        v.sort();
        v
    }

    fn paths(p: &[&PathBuf]) -> Batch {
        Batch {
            paths: p.iter().map(|p| (*p).clone()).collect(),
            rescan: false,
        }
    }

    #[test]
    fn event_paths_take_the_form_of_their_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let abs = root.join("sub/a.md");
        assert_eq!(
            to_root_form(std::slice::from_ref(&root), &abs),
            Some(abs.clone())
        );
        // A relative root is reported back in its relative form.
        let rel_root = PathBuf::from("rel-notes");
        let in_cwd = std::path::absolute(&rel_root).unwrap().join("x.md");
        assert_eq!(
            to_root_form(std::slice::from_ref(&rel_root), &in_cwd),
            Some(rel_root.join("x.md"))
        );
        assert_eq!(to_root_form(&[root], &dir.path().join("other/b.md")), None);
    }

    #[test]
    fn the_longest_root_wins_when_roots_nest() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().to_path_buf();
        let inner = dir.path().join("in");
        let f = inner.join("a.md");
        assert_eq!(to_root_form(&[outer, inner.clone()], &f), Some(f));
    }

    #[test]
    fn events_are_merged_until_they_go_quiet() {
        let (tx, rx) = channel();
        let a = PathBuf::from("a.md");
        let b = PathBuf::from("b.md");
        tx.send(Raw::Paths(vec![b.clone(), a.clone()])).unwrap();
        tx.send(Raw::Paths(vec![a.clone()])).unwrap();
        tx.send(Raw::Rescan).unwrap();
        let first = rx.recv().unwrap();
        let batch = collect(
            &rx,
            first,
            Duration::from_millis(30),
            Duration::from_secs(1),
        );
        assert_eq!(batch.paths, vec![b, a]);
        assert!(batch.rescan);
    }

    #[test]
    fn merging_batches_keeps_each_path_once_and_any_rescan() {
        let a = PathBuf::from("a.md");
        let b = PathBuf::from("b.md");
        let mut one = Batch {
            paths: vec![a.clone()],
            rescan: false,
        };
        one.merge(Batch {
            paths: vec![b.clone(), a.clone()],
            rescan: true,
        });
        assert_eq!(
            one,
            Batch {
                paths: vec![a, b],
                rescan: true
            }
        );
    }

    #[test]
    fn a_steady_stream_is_cut_at_max_wait() {
        let (tx, rx) = channel();
        let feeder = std::thread::spawn(move || {
            for i in 0..100 {
                if tx
                    .send(Raw::Paths(vec![PathBuf::from(format!("{i}.md"))]))
                    .is_err()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let first = rx.recv().unwrap();
        let started = Instant::now();
        let batch = collect(
            &rx,
            first,
            Duration::from_millis(200),
            Duration::from_millis(150),
        );
        assert!(started.elapsed() < Duration::from_millis(600));
        assert!(!batch.paths.is_empty() && batch.paths.len() < 100);
        drop(rx);
        feeder.join().unwrap();
    }

    #[test]
    fn apply_adds_updates_and_removes_named_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = md(&dir, "a.md", "# A\n");
        let b = md(&dir, "b.md", "# B\n");
        let c = cfg(vec![dir.path().to_path_buf()]);
        let mut store = DocumentStore::new();
        apply(
            &mut store,
            &c,
            &Batch {
                paths: vec![a.clone(), b.clone()],
                rescan: false,
            },
        )
        .unwrap();
        assert_eq!(doc_paths(&store), vec![a.clone(), b.clone()]);

        std::fs::write(&a, "# A2\n").unwrap();
        std::fs::remove_file(&b).unwrap();
        let report = apply(&mut store, &c, &paths(&[&a, &b])).unwrap();
        assert_eq!((report.updated.len(), report.removed.len()), (1, 1));
        assert_eq!(doc_paths(&store), vec![a]);
    }

    #[test]
    fn apply_ignores_files_that_are_not_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let txt = md(&dir, "n.txt", "# Not markdown\n");
        let c = cfg(vec![dir.path().to_path_buf()]);
        let mut store = DocumentStore::new();
        let report = apply(&mut store, &c, &paths(&[&txt])).unwrap();
        assert_eq!(report, ReindexReport::default());
        assert!(store.documents().is_empty());
    }

    #[test]
    fn a_new_directory_brings_its_files_and_a_removed_one_takes_them_away() {
        let dir = tempfile::tempdir().unwrap();
        let keep = md(&dir, "keep.md", "# K\n");
        let sub = dir.path().join("sub");
        let x = md(&dir, "sub/x.md", "# X\n");
        let y = md(&dir, "sub/deep/y.md", "# Y\n");
        let c = cfg(vec![dir.path().to_path_buf()]);
        let mut store = DocumentStore::new();
        apply(&mut store, &c, &paths(&[&keep])).unwrap();
        let report = apply(&mut store, &c, &paths(&[&sub])).unwrap();
        assert_eq!(report.added.len(), 2);

        std::fs::remove_dir_all(&sub).unwrap();
        let report = apply(&mut store, &c, &paths(&[&sub])).unwrap();
        assert_eq!(report.removed.len(), 2, "{report:?}");
        assert_eq!(doc_paths(&store), vec![keep]);
        let _ = (x, y);
    }

    #[test]
    fn a_rescan_catches_up_and_spares_documents_outside_the_roots() {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched");
        let a = md(&dir, "watched/a.md", "# A\n");
        let gone = md(&dir, "watched/gone.md", "# G\n");
        let outside = md(&dir, "other/o.md", "# O\n");
        let mut store = DocumentStore::new();
        store
            .reindex_paths(&[a.clone(), gone.clone(), outside.clone()], false)
            .unwrap();

        std::fs::write(&a, "# A edited\n").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let fresh = md(&dir, "watched/fresh.md", "# F\n");
        let c = cfg(vec![watched]);
        let report = apply(
            &mut store,
            &c,
            &Batch {
                paths: vec![],
                rescan: true,
            },
        )
        .unwrap();
        assert_eq!(report.updated, vec![a.clone()]);
        assert_eq!(report.added, vec![fresh.clone()]);
        assert_eq!(report.removed, vec![gone]);
        let mut want = vec![a, fresh, outside];
        want.sort();
        assert_eq!(doc_paths(&store), want);
    }

    #[test]
    fn a_rescan_never_imports_stored_non_markdown_paths() {
        let dir = tempfile::tempdir().unwrap();
        let secret = md(&dir, "secret.txt", "top secret\n");
        let mut store = DocumentStore::new();
        store
            .add_str_with_path("# Planted\n", Some(secret.clone()))
            .unwrap();
        let c = cfg(vec![dir.path().to_path_buf()]);
        let batch = Batch {
            paths: vec![],
            rescan: true,
        };
        apply(&mut store, &c, &batch).unwrap();
        let text = format!("{:?}", store.documents());
        assert!(!text.contains("top secret"), "{text}");
    }

    #[test]
    fn a_watched_file_root_maps_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let f = md(&dir, "one.md", "# One\n");
        assert_eq!(to_root_form(std::slice::from_ref(&f), &f), Some(f));
    }

    /// Polls until `done`, or panics after a few seconds.
    fn wait_for(w: &Watcher, mut done: impl FnMut(&Batch) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Poll::Batch(b) = w.poll(Duration::from_millis(200))
                && done(&b)
            {
                return;
            }
        }
        panic!("no matching change was reported");
    }

    #[test]
    fn a_real_watch_reports_creates_edits_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut c = WatchConfig::new(vec![root.clone()], true);
        c.debounce = Duration::from_millis(50);
        let w = Watcher::start(c.clone()).unwrap();
        let mut store = DocumentStore::new();

        let a = root.join("a.md");
        std::fs::write(&a, "# A\n").unwrap();
        wait_for(&w, |b| b.paths.contains(&a) || b.rescan);
        apply(
            &mut store,
            &c,
            &Batch {
                paths: vec![a.clone()],
                rescan: false,
            },
        )
        .unwrap();
        assert_eq!(doc_paths(&store), vec![a.clone()]);

        std::fs::write(&a, "# A edited\n").unwrap();
        wait_for(&w, |b| b.paths.contains(&a) || b.rescan);
        let report = apply(&mut store, &c, &paths(&[&a])).unwrap();
        assert_eq!(report.updated, vec![a.clone()]);

        std::fs::remove_file(&a).unwrap();
        wait_for(&w, |b| b.paths.contains(&a) || b.rescan);
        apply(&mut store, &c, &paths(&[&a])).unwrap();
        assert!(store.documents().is_empty());
    }

    #[test]
    fn a_watch_of_a_missing_root_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let err = Watcher::start(cfg(vec![dir.path().join("nope")]))
            .err()
            .expect("a missing root is an error");
        assert!(err.to_string().contains("cannot watch"), "{err}");
    }

    #[test]
    fn polling_an_idle_directory_returns_idle() {
        let dir = tempfile::tempdir().unwrap();
        let w = Watcher::start(cfg(vec![dir.path().to_path_buf()])).unwrap();
        // Some back ends replay the directory's own creation just after the
        // watch starts; once that has drained, nothing more arrives.
        let end = Instant::now() + Duration::from_secs(10);
        let mut idle = 0;
        while idle < 3 && Instant::now() < end {
            idle = if w.poll(Duration::from_millis(150)) == Poll::Idle {
                idle + 1
            } else {
                0
            };
        }
        assert_eq!(idle, 3, "events never stopped");
    }
}
