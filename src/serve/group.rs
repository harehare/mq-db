//! Changes that wait for the same turn, so that one commit can make them durable.

use super::shared::{ChangeGuard, SharedStore};
use mq_db::{MqdbError, QueryOutput, metrics::Metrics, sql::GroupedChange};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, oneshot};

/// How long a group goes on taking changes. About what a disk sync takes, so the first
/// ones do not wait much longer than they would alone.
const TAKING: Duration = if cfg!(test) {
    Duration::from_secs(10)
} else {
    Duration::from_millis(5)
};

pub(crate) type Outcome = Result<QueryOutput, MqdbError>;

struct Waiting {
    id: u64,
    change: GroupedChange,
    reply: oneshot::Sender<Outcome>,
}

/// The changes that no group has taken yet, oldest first.
#[derive(Clone, Default)]
pub(crate) struct ChangeQueue {
    waiting: Arc<Mutex<VecDeque<Waiting>>>,
    last_id: Arc<AtomicU64>,
}

/// A change in the queue. Leaves it when dropped, unless a group has taken it.
pub(crate) struct Ticket {
    queue: ChangeQueue,
    id: u64,
    pub(crate) outcome: oneshot::Receiver<Outcome>,
}

/// A change taken out of the queue, to run first in its group.
pub(crate) struct Taken(Waiting);

impl ChangeQueue {
    pub(crate) fn join(&self, change: GroupedChange) -> Ticket {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed);
        let (reply, outcome) = oneshot::channel();

        self.waiting
            .lock()
            .unwrap()
            .push_back(Waiting { id, change, reply });

        Ticket {
            queue: self.clone(),
            id,
            outcome,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.waiting.lock().unwrap().len()
    }

    /// Runs `first` and the changes that wait behind it, and answers them. Goes on even
    /// if the caller is dropped.
    pub(crate) fn run(
        &self,
        Taken(first): Taken,
        store: SharedStore,
        guard: ChangeGuard,
        permit: OwnedSemaphorePermit,
        recovering: Arc<AtomicBool>,
        metrics: Arc<Metrics>,
    ) {
        let queue = self.clone();
        let Waiting { change, reply, .. } = first;

        tokio::spawn(async move {
            let ran = store
                .change_tables(guard, recovering, move |store| {
                    let _permit = permit;
                    Ok::<_, MqdbError>(queue.run_group(change, store, &metrics))
                })
                .await;

            // Only now, as the store that later reads get has the changes. A client
            // that has gone needs no answer.
            match ran {
                Ok(Ok((outcome, others))) => {
                    let _ = reply.send(outcome);

                    for (reply, outcome) in others {
                        let _ = reply.send(outcome);
                    }
                }
                Ok(Err(e)) => {
                    let _ = reply.send(Err(e));
                }
                // Dropping `reply` tells of the panic.
                Err(_) => {}
            }
        });
    }

    #[allow(clippy::type_complexity)]
    fn run_group(
        &self,
        first: GroupedChange,
        store: &mq_db::DocumentStore,
        metrics: &Metrics,
    ) -> (Outcome, Vec<(oneshot::Sender<Outcome>, Outcome)>) {
        let begun = Instant::now();
        let mut first = Some(first);
        let mut started = Vec::new();
        let mut replies = Vec::new();
        let mut outcomes = store
            .execute_group(|| {
                let change = match first.take() {
                    Some(change) => change,
                    None if begun.elapsed() < TAKING => {
                        let next = self.waiting.lock().unwrap().pop_front()?;
                        replies.push(next.reply);
                        next.change
                    }
                    None => return None,
                };

                started.push((change.statement.type_label(), Instant::now()));
                Some(change)
            })
            .into_iter();

        for (label, at) in started {
            metrics.observe_query(label, at.elapsed());
        }

        let outcome = outcomes.next().expect("one outcome for each change");
        (outcome, replies.into_iter().zip(outcomes).collect())
    }
}

impl Ticket {
    /// Takes the change out of the queue; `None` if a group already has.
    pub(crate) fn take(&self) -> Option<Taken> {
        let mut waiting = self.queue.waiting.lock().unwrap();
        let at = waiting.iter().position(|w| w.id == self.id)?;
        waiting.remove(at).map(Taken)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.take();
    }
}
