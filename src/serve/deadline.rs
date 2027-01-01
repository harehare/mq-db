//! The time a request has left.

use axum::http::StatusCode;
use mq_db::QueryLimits;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::handlers::{Refusal, err};

/// When a request has to be answered; never, for a server without a timeout.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline(Option<Instant>);

impl Deadline {
    pub(crate) fn after(timeout: Option<Duration>) -> Self {
        Self(timeout.and_then(|d| Instant::now().checked_add(d)))
    }

    /// What `future` resolves to, unless the deadline passes first.
    pub(crate) async fn wait<F: Future>(self, future: F) -> Result<F::Output, Refusal> {
        before(self.0, future).await.ok_or_else(timed_out)
    }

    /// A slot of `slots`, once one is free.
    pub(crate) async fn slot(
        self,
        slots: &Arc<Semaphore>,
    ) -> Result<OwnedSemaphorePermit, Refusal> {
        self.wait(Arc::clone(slots).acquire_owned())
            .await?
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))
    }

    pub(crate) fn limits(self, max_intermediate_rows: Option<usize>) -> QueryLimits {
        QueryLimits {
            deadline: self.0,
            max_intermediate_rows,
        }
    }
}

/// `None` if `deadline` passes before `future` finishes.
pub(crate) async fn before<F: Future>(deadline: Option<Instant>, future: F) -> Option<F::Output> {
    match deadline {
        Some(d) => tokio::time::timeout_at(d.into(), future).await.ok(),
        None => Some(future.await),
    }
}

pub(crate) fn timed_out() -> Refusal {
    err(StatusCode::REQUEST_TIMEOUT, "Request timed out")
}
