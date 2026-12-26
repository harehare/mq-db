//! `--watch`: keeps the writable store in step with Markdown files on disk.

use super::shared::SharedStore;
use mq_db::watch::{Batch, Poll, WatchConfig, Watcher, apply};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

/// Starts watching. Fails at once if a path cannot be watched. Changes are
/// applied once the store has loaded, after a full comparison that catches up
/// with whatever changed while the server was down.
pub(crate) fn start(
    cfg: WatchConfig,
    store: SharedStore,
    recovering: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let watcher = Watcher::start(cfg.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Batch>();
    std::thread::spawn(move || {
        loop {
            match watcher.poll(Duration::from_secs(1)) {
                Poll::Batch(batch) => {
                    if tx.send(batch).is_err() {
                        break;
                    }
                }
                Poll::Idle if tx.is_closed() => break,
                Poll::Idle => {}
            }
        }
    });
    tokio::spawn(async move {
        while !ready.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let rescan = || Batch {
            paths: Vec::new(),
            rescan: true,
        };
        let mut pending = Some(rescan());

        loop {
            let mut batch = match pending.take() {
                Some(b) => b,
                None => match rx.recv().await {
                    Some(b) => b,
                    None => return,
                },
            };
            while let Ok(more) = rx.try_recv() {
                batch.merge(more);
            }

            let (c, b) = (cfg.clone(), batch);
            let guard = store.for_documents(store.turn().await).await;
            let result = store
                .change(guard, recovering.clone(), move |s| apply(s, &c, &b))
                .await;
            match result {
                Ok(Ok(report)) => {
                    for p in &report.added {
                        eprintln!("mq-db: watch: + {}", p.display());
                    }

                    for p in &report.updated {
                        eprintln!("mq-db: watch: ~ {}", p.display());
                    }

                    for p in &report.removed {
                        eprintln!("mq-db: watch: - {}", p.display());
                    }

                    for (p, e) in &report.failed {
                        eprintln!("mq-db: watch: cannot index {}: {e}", p.display());
                    }
                }
                // The store has been restored (or is being reopened), so what
                // this batch held is compared again once it is usable.
                Ok(Err(e)) => {
                    eprintln!("mq-db: watch: update failed, will retry: {e}");
                    pending = Some(rescan());
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => eprintln!("mq-db: watch: update task failed: {e}"),
            }
        }
    });
    Ok(())
}
