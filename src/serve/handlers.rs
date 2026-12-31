//! The HTTP handlers of `mq-db serve`.

use mq_db::metrics::AuthFailure;
use mq_db::{QueryLimits, sql::TransactionError};
use std::{
    convert::Infallible,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use axum::{
    Extension,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Json, Response},
};
use futures_util::stream;
use mq_db::{
    DocumentStore, MqdbError, QueryOutput, SqlEngine,
    sql::{GroupedChange, ParsedStatement, StatementClass, integrity_check},
};
use serde::{Deserialize, Serialize};

use super::group::ChangeQueue;
use super::keys::{Access, Scope};
use super::preconditions::{Preconditions, Version};
use super::security::{KeyId, RequestTimeout};
use super::shared::{ChangeGuard, SharedStore};

#[derive(Clone)]
pub(crate) struct ServeState {
    pub(crate) store: SharedStore,
    /// Changes that can share a commit.
    pub(crate) changes: ChangeQueue,
    pub(crate) writable: bool,
    /// Bounds how many `/sql` statements run at once; the rest wait.
    pub(crate) sql_slots: Arc<Semaphore>,
    pub(crate) max_intermediate_rows: Option<usize>,
    pub(crate) metrics: Arc<mq_db::metrics::Metrics>,
    /// The store is being reopened, or could not be.
    pub(crate) recovering: Arc<AtomicBool>,
    /// The served store's file; branches are created beside it.
    pub(crate) db: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SqlRequest {
    pub(crate) query: String,
    /// Values for `$1`, `$2`, ... in `query`.
    #[serde(default)]
    pub(crate) params: Vec<serde_json::Value>,
}

/// Cancels the running statement once the request is gone.
#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Retries a failed reopen, as an unready server may get no more requests.
pub(crate) async fn retry_recovery(store: SharedStore, recovering: Arc<AtomicBool>) {
    const FIRST: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(10);
    let mut delay = FIRST;

    loop {
        tokio::time::sleep(delay).await;

        if !recovering.load(Ordering::SeqCst) {
            delay = FIRST;
            continue;
        }

        let guard = store.exclusive().await;
        let nothing = |_: &mut DocumentStore| Ok::<_, MqdbError>(());
        let _ = guard.change(Arc::clone(&recovering), nothing).await;

        delay = (delay * 2).min(MAX);
    }
}

/// `None` if `deadline` passes before `future` finishes.
pub(crate) async fn before<F: Future>(deadline: Option<Instant>, future: F) -> Option<F::Output> {
    match deadline {
        Some(d) => tokio::time::timeout_at(d.into(), future).await.ok(),
        None => Some(future.await),
    }
}

/// The response to a task that panicked. The message stays in the server log.
fn panicked(_: tokio::task::JoinError) -> (StatusCode, Json<serde_json::Value>) {
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

pub(crate) type ApiResult = Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)>;

const NDJSON: &str = "application/x-ndjson";
const NDJSON_ROWS_PER_CHUNK: usize = 256;

/// Whether `Accept` names NDJSON with a non-zero quality.
fn accepts_ndjson(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|item| {
            let mut parts = item.split(';').map(str::trim);
            parts.next().is_some_and(|t| t.eq_ignore_ascii_case(NDJSON))
                && !parts
                    .filter_map(|p| p.strip_prefix("q="))
                    .any(|q| q.parse() == Ok(0.0_f32))
        })
}

const FILES_REFUSED: &str =
    "reading or writing files (read_csv/read_json/read_markdown/COPY) is disabled over HTTP";

const MAX_TRANSACTION_STATEMENTS: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransactionRequest {
    pub(crate) statements: Vec<TransactionStatement>,
}

/// A statement with parameters or a row count that must hold.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoundStatement {
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) params: Vec<serde_json::Value>,
    /// Undoes the transaction unless the statement changes or returns this many rows.
    pub(crate) expect_rows: Option<usize>,
}

/// Plain SQL text, or `{query, params, expect_rows}`.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum TransactionStatement {
    Sql(String),
    Bound(BoundStatement),
}

fn require_for_statement(
    access: &Access,
    parsed: &ParsedStatement,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    require(
        access,
        match parsed.class() {
            StatementClass::Read => Scope::Read,
            StatementClass::Write => Scope::Write,
            StatementClass::Schema => Scope::Schema,
        },
    )?;
    if parsed.reads_existing_data() {
        require(access, Scope::Read)?;
    }

    Ok(())
}

/// The status of a failed statement; an I/O error or unknown commit is not the
/// client's fault.
fn failure_status(e: &MqdbError) -> StatusCode {
    match e {
        MqdbError::CommitUncertain(_) | MqdbError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        MqdbError::ReopenRequired => StatusCode::SERVICE_UNAVAILABLE,
        MqdbError::UnexpectedRows { .. } => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn statement_err(
    status: StatusCode,
    statement: Option<usize>,
    e: impl std::fmt::Display,
) -> (StatusCode, Json<serde_json::Value>) {
    let (status, Json(mut body)) = err(status, e);

    if let Some(i) = statement {
        body["statement"] = (i + 1).into();
    }

    (status, Json(body))
}

pub(crate) async fn serve_transaction(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(RequestTimeout(timeout)): Extension<RequestTimeout>,
    Json(req): Json<TransactionRequest>,
) -> Result<Response, Refusal> {
    let count = req.statements.len();

    if !(1..=MAX_TRANSACTION_STATEMENTS).contains(&count) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "a transaction takes 1 to {MAX_TRANSACTION_STATEMENTS} statements, not {count}"
            ),
        ));
    }

    let mut statements = Vec::new();

    for (i, statement) in req.statements.iter().enumerate() {
        let (sql, params, rows): (&str, &[serde_json::Value], _) = match statement {
            TransactionStatement::Sql(sql) => (sql, &[], None),
            TransactionStatement::Bound(r) => (&r.query, &r.params, r.expect_rows),
        };
        let parsed = ParsedStatement::parse_single(sql)
            .and_then(|p| p.bind(params))
            .and_then(|p| match rows {
                Some(n) => p.expect_rows(n),
                None => Ok(p),
            })
            .map_err(|e| statement_err(StatusCode::BAD_REQUEST, Some(i), e))?;

        require_for_statement(&access, &parsed)?;

        if parsed.touches_files() {
            return Err(statement_err(StatusCode::FORBIDDEN, Some(i), FILES_REFUSED));
        }

        statements.push(parsed);
    }

    let reads_only = statements.iter().all(|s| s.class() == StatementClass::Read);

    if !reads_only {
        require_writable(&state)?;
    }

    let deadline = timeout.map(|d| Instant::now() + d);
    let timed_out = || err(StatusCode::REQUEST_TIMEOUT, "Request timed out");
    let limits = QueryLimits {
        deadline,
        max_intermediate_rows: state.max_intermediate_rows,
    };
    let cancel = CancelOnDrop::default();
    let flag = Arc::clone(&cancel.0);
    let metrics = Arc::clone(&state.metrics);
    let run = move |store: &DocumentStore, permit: OwnedSemaphorePermit| {
        let _permit = permit;
        let started = Instant::now();
        let out = SqlEngine::new(store)
            .map_err(TransactionError::from)
            .and_then(|e| {
                e.deny_files()
                    .with_limits(limits)
                    .cancel_on(Arc::clone(&flag))
                    .execute_transaction(&statements)
            });

        metrics.observe_query("transaction", started.elapsed());
        out
    };

    if reads_only {
        let lost = |e: &TransactionError| matches!(e.error, MqdbError::ReopenRequired);
        let out = read_shared(&state, deadline, run, lost).await?;
        return transaction_response(out).await;
    }

    // Before the slot, so changes waiting for each other leave slots to reads.
    let turn = before(deadline, state.store.turn())
        .await
        .ok_or_else(timed_out)?;
    let permit = before(deadline, state.sql_slots.acquire_owned())
        .await
        .ok_or_else(timed_out)?
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let guard = before(deadline, state.store.for_tables(turn))
        .await
        .ok_or_else(timed_out)?;
    let out = state
        .store
        .change_tables(guard, state.recovering, move |store| run(store, permit))
        .await
        .map_err(panicked)?;

    transaction_response(out).await
}

/// Runs `run` on the current version of the store, beside other reads and changes.
/// Runs it again if it fails with an error `lost` says a reopen will settle.
async fn read_shared<T: Send + 'static, E: Send + 'static>(
    state: &ServeState,
    deadline: Option<Instant>,
    run: impl Fn(&DocumentStore, OwnedSemaphorePermit) -> Result<T, E> + Send + Sync + 'static,
    lost: impl Fn(&E) -> bool,
) -> Result<Result<T, E>, Refusal> {
    let timed_out = || err(StatusCode::REQUEST_TIMEOUT, "Request timed out");
    let run = Arc::new(run);
    let read = || async {
        let permit = before(deadline, Arc::clone(&state.sql_slots).acquire_owned())
            .await
            .ok_or_else(timed_out)?
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let guard = before(deadline, state.store.read())
            .await
            .ok_or_else(timed_out)?;
        let run = Arc::clone(&run);
        let task = tokio::task::spawn_blocking(move || run(&guard, permit));

        before(deadline, task)
            .await
            .ok_or_else(timed_out)?
            .map_err(panicked)
    };
    let out = read().await?;

    // A commit has just failed: read again once the store is reopened.
    if out.as_ref().is_err_and(lost) {
        before(deadline, state.store.turn())
            .await
            .ok_or_else(timed_out)?;
        return read().await;
    }

    Ok(out)
}

async fn transaction_response(
    out: Result<Vec<QueryOutput>, TransactionError>,
) -> Result<Response, Refusal> {
    let results = out.map_err(|e| {
        if e.error.is_timeout() {
            statement_err(
                StatusCode::REQUEST_TIMEOUT,
                e.statement,
                "Request timed out",
            )
        } else {
            statement_err(failure_status(&e.error), e.statement, e.error)
        }
    })?;
    let rows = results.iter().map(|o| o.rows.len()).sum();

    json_response(rows, move || {
        #[derive(Serialize)]
        struct Results<T> {
            results: Vec<T>,
        }

        serde_json::to_vec(&Results {
            results: results.iter().map(QueryOutput::json_rows).collect(),
        })
    })
    .await
}

const ROWS_TO_SERIALIZE_ASIDE: usize = 512;

async fn json_response(
    rows: usize,
    write: impl FnOnce() -> serde_json::Result<Vec<u8>> + Send + 'static,
) -> Result<Response, Refusal> {
    let body = if rows < ROWS_TO_SERIALIZE_ASIDE {
        write()
    } else {
        tokio::task::spawn_blocking(write).await.map_err(panicked)?
    };
    let body = body.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

pub(crate) async fn serve_sql(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(RequestTimeout(timeout)): Extension<RequestTimeout>,
    headers: HeaderMap,
    Json(req): Json<SqlRequest>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let parsed = ParsedStatement::parse(&req.query)
        .and_then(|p| p.bind(&req.params))
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let class = parsed.class();
    // `DETACH` affects running reads.
    let can_share = parsed.can_roll_back();

    require_for_statement(&access, &parsed)?;

    if class != StatementClass::Read {
        require_writable(&state)?;
    }

    if parsed.is_transaction_control() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "BEGIN, COMMIT and the like are not supported over HTTP; send the statements together to POST /sql/transaction",
        ));
    }

    if parsed.touches_files() {
        return Err(err(StatusCode::FORBIDDEN, FILES_REFUSED));
    }

    let deadline = timeout.map(|d| Instant::now() + d);
    let timed_out = || err(StatusCode::REQUEST_TIMEOUT, "Request timed out");
    let limits = QueryLimits {
        deadline,
        max_intermediate_rows: state.max_intermediate_rows,
    };
    // Dropped with this future: on client disconnect, or at a read's deadline.
    let cancel = CancelOnDrop::default();
    let flag = Arc::clone(&cancel.0);
    let metrics = Arc::clone(&state.metrics);
    let slot = || async {
        before(deadline, Arc::clone(&state.sql_slots).acquire_owned())
            .await
            .ok_or_else(timed_out)?
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))
    };

    if parsed.is_integrity_check() {
        require(&access, Scope::Metrics)?;
        static SLOT: Semaphore = Semaphore::const_new(1);

        let permit = before(deadline, SLOT.acquire())
            .await
            .ok_or_else(timed_out)?;

        let check_permit = permit.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let permit = slot().await?;
        let db = before(deadline, state.store.read())
            .await
            .ok_or_else(timed_out)?
            .backing_path()
            .map(std::path::Path::to_path_buf)
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "the server has no store file"))?;
        let task = tokio::task::spawn_blocking(move || {
            let _permits = (permit, check_permit);
            let started = Instant::now();
            let out = integrity_check(&db, limits, flag);

            metrics.observe_query(parsed.type_label(), started.elapsed());
            out
        });
        let joined = before(deadline, task).await.ok_or_else(timed_out)?;

        return respond(joined.map_err(panicked)?, &headers).await;
    }

    if parsed.is_short_change() {
        let change = GroupedChange {
            statement: parsed,
            limits,
            cancel: flag,
        };
        return respond(change_in_group(state, deadline, change).await?, &headers).await;
    }

    // Held by the work until it ends, not just until the client is answered.
    let run = move |store: &DocumentStore, permit: OwnedSemaphorePermit| {
        let _permit = permit;
        let started = Instant::now();
        let out = SqlEngine::new(store).and_then(|e| {
            e.deny_files()
                .with_limits(limits)
                .cancel_on(Arc::clone(&flag))
                .execute_parsed(&parsed)
        });

        metrics.observe_query(parsed.type_label(), started.elapsed());
        out
    };

    if class == StatementClass::Read {
        let lost = |e: &MqdbError| matches!(e, MqdbError::ReopenRequired);
        let out = read_shared(&state, deadline, run, lost).await?;
        return respond(out, &headers).await;
    }

    // Before the slot, so changes waiting for each other leave slots to reads.
    // Nothing has started while waiting, so a change may give up here too.
    let store = state.store;
    let turn = before(deadline, store.turn()).await.ok_or_else(timed_out)?;
    let permit = slot().await?;
    let guard = before(deadline, async {
        if can_share {
            store.for_tables(turn).await
        } else {
            ChangeGuard::Exclusive(store.exclusive_in(turn).await)
        }
    })
    .await
    .ok_or_else(timed_out)?;
    // Awaited past the deadline, as only the engine knows whether it committed.
    let out = store
        .change_tables(guard, state.recovering, move |s| run(s, permit))
        .await
        .map_err(panicked)?;

    respond(out, &headers).await
}

/// Applies the change when its turn comes, together with those waiting behind it, or
/// before that as part of such a group.
async fn change_in_group(
    state: ServeState,
    deadline: Option<Instant>,
    change: GroupedChange,
) -> Result<Result<QueryOutput, MqdbError>, Refusal> {
    let timed_out = || err(StatusCode::REQUEST_TIMEOUT, "Request timed out");
    let lost = |_| err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    let store = state.store;
    let mut ticket = state.changes.join(change);
    let turn = tokio::select! {
        biased;
        outcome = &mut ticket.outcome => return outcome.map_err(lost),
        turn = before(deadline, store.turn()) => turn,
    };
    // Awaited past the deadline once it runs, as only the engine knows whether it
    // committed.
    let Some(mine) = ticket.take() else {
        drop(turn);
        return (&mut ticket.outcome).await.map_err(lost);
    };
    let turn = turn.ok_or_else(timed_out)?;
    let permit = before(deadline, state.sql_slots.acquire_owned())
        .await
        .ok_or_else(timed_out)?
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let guard = before(deadline, store.for_tables(turn))
        .await
        .ok_or_else(timed_out)?;

    state
        .changes
        .run(mine, store, guard, permit, state.recovering, state.metrics);
    (&mut ticket.outcome).await.map_err(lost)
}

async fn respond(
    out: Result<mq_db::QueryOutput, mq_db::MqdbError>,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let out = out.map_err(|e| {
        if e.is_timeout() {
            err(StatusCode::REQUEST_TIMEOUT, "Request timed out")
        } else {
            err(failure_status(&e), e)
        }
    })?;

    if !accepts_ndjson(headers) {
        let rows = out.rows.len();
        return json_response(rows, move || serde_json::to_vec(&out.json_rows())).await;
    }

    // The query is done and the lock released, so a slow client blocks nobody.
    let chunks = out
        .into_ndjson_chunks(NDJSON_ROWS_PER_CHUNK)
        .map(Ok::<_, Infallible>);

    Ok((
        [(header::CONTENT_TYPE, NDJSON)],
        Body::from_stream(stream::iter(chunks)),
    )
        .into_response())
}

pub(crate) async fn serve_health(
    State(ServeState { store, .. }): State<ServeState>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "documents": store.read().await.len() }))
}

#[derive(Clone)]
pub(crate) struct HealthState {
    pub(crate) metrics: Arc<mq_db::metrics::Metrics>,
    pub(crate) writable: bool,
    pub(crate) store: SharedStore,
    pub(crate) db: PathBuf,
    pub(crate) draining: Arc<AtomicBool>,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) recovering: Arc<AtomicBool>,
}

/// Liveness: the process answers. No authentication.
pub(crate) async fn serve_live() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "live" }))
}

/// Readiness: the store is loaded and usable, and we are not shutting down. No
/// authentication.
pub(crate) async fn serve_ready(
    State(h): State<HealthState>,
) -> (StatusCode, Json<serde_json::Value>) {
    let (code, status) = if h.draining.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "draining")
    } else if !h.ready.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "starting")
    } else if h.recovering.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "recovering")
    } else {
        (StatusCode::OK, "ready")
    };

    (code, Json(serde_json::json!({ "status": status })))
}

/// Outermost layer: counts every request, including those refused by auth or
/// the rate limiter.
pub(crate) async fn serve_metrics_layer(
    State(obs): State<Arc<Observe>>,
    request: Request,
    next: Next,
) -> Response {
    let route = mq_db::metrics::route_label(request.uri().path());
    let trace = request
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(mq_db::accesslog::parse_traceparent);
    let started = Instant::now();

    obs.metrics.start();

    let response = next.run(request).await;
    let took = started.elapsed();
    let status = response.status().as_u16();

    obs.metrics.finish(route, status, took);

    let key_id = response
        .extensions()
        .get::<KeyId>()
        .map(|k| k.0.to_string());
    let auth_failure = response.extensions().get::<AuthFailure>().copied();

    if let Some(failure) = auth_failure {
        obs.metrics.auth_failure(failure);
    }

    let slow = route.starts_with("sql") && obs.slow.is_some_and(|t| took >= t);

    if obs.log_requests || slow {
        let entry = mq_db::accesslog::Entry {
            route,
            status,
            took,
            trace: trace.as_ref(),
            key_id: key_id.as_deref(),
            auth_failure,
        };
        eprintln!(
            "{}",
            mq_db::accesslog::render(std::time::SystemTime::now(), &entry, slow)
        );
    }

    response
}

/// What the outermost layer needs to count and log a request.
pub(crate) struct Observe {
    pub(crate) metrics: Arc<mq_db::metrics::Metrics>,
    pub(crate) log_requests: bool,
    pub(crate) slow: Option<Duration>,
}

pub(crate) async fn serve_metrics(
    State(h): State<HealthState>,
    Extension(access): Extension<Access>,
) -> Response {
    if let Err((status, body)) = require(&access, Scope::Metrics) {
        return (status, body).into_response();
    }

    let facts = mq_db::metrics::StoreFacts {
        version: env!("CARGO_PKG_VERSION"),
        store_format: mq_db::internal::page::FILE_VERSION,
        documents: h.store.read().await.len(),
        store_bytes: std::fs::metadata(&h.db).map(|m| m.len()).unwrap_or(0),
        writable: h.writable,
    };
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        h.metrics.render(&facts),
    )
        .into_response()
}

pub(crate) async fn serve_version(
    State(h): State<HealthState>,
    Extension(access): Extension<Access>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    require(&access, Scope::Metrics)?;

    let store_bytes = std::fs::metadata(&h.db).map(|m| m.len()).unwrap_or(0);

    Ok(Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "store_format": mq_db::internal::page::FILE_VERSION,
        "store_bytes": store_bytes,
        "documents": h.store.read().await.len(),
    })))
}

#[derive(Deserialize)]
pub(crate) struct PutDocument {
    pub(crate) path: String,
    pub(crate) content: String,
}

#[derive(Deserialize)]
pub(crate) struct DocumentPath {
    pub(crate) path: String,
}

/// A document name is a relative path inside the store: no `..`, root, empty
/// parts or control characters.
pub(crate) fn valid_document_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() || path.len() > 1024 {
        return Err("path must be 1 to 1024 bytes".into());
    }

    if path.chars().any(char::is_control) || path.contains('\\') {
        return Err("path must not contain control characters or backslashes".into());
    }

    if path.starts_with('/')
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err("path must be relative, without '.', '..' or empty parts".into());
    }

    Ok(PathBuf::from(path))
}

pub(crate) fn require_writable(
    state: &ServeState,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if state.writable {
        Ok(())
    } else {
        Err(err(
            StatusCode::FORBIDDEN,
            "this server is read-only; start it with --writable to change data",
        ))
    }
}

/// Refuses a request whose key does not grant `scope`.
pub(crate) fn require(
    access: &Access,
    scope: Scope,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if access.has(scope) {
        Ok(())
    } else {
        let _ = access.denied.set(scope);
        Err(err(
            StatusCode::FORBIDDEN,
            format!("this key lacks the \"{}\" scope", scope.name()),
        ))
    }
}

/// Applies a change unless the request times out before the store is free. Once
/// begun it runs to the end, as only its result says whether it was committed.
async fn change_within<T: Send + 'static>(
    state: ServeState,
    RequestTimeout(timeout): RequestTimeout,
    change: impl FnOnce(&mut DocumentStore) -> Result<T, MqdbError> + Send + 'static,
) -> Result<Result<T, MqdbError>, (StatusCode, Json<serde_json::Value>)> {
    let deadline = timeout.map(|d| Instant::now() + d);
    let store = state.store;
    let guard = before(deadline, async {
        store.for_documents(store.turn().await).await
    })
    .await
    .ok_or_else(|| err(StatusCode::REQUEST_TIMEOUT, "Request timed out"))?;

    store
        .change(guard, state.recovering, change)
        .await
        .map_err(panicked)
}

type Refusal = (StatusCode, Json<serde_json::Value>);

fn precondition_failed() -> Refusal {
    err(
        StatusCode::PRECONDITION_FAILED,
        "the document is not in the state that If-Match or If-None-Match asks for",
    )
}

fn tagged(version: Option<Version>) -> HeaderMap {
    version
        .map(|v| (header::ETAG, v.etag()))
        .into_iter()
        .collect()
}

fn version_at(store: &DocumentStore, path: &std::path::Path) -> Option<Option<Version>> {
    let (id, hash) = store.find_document(path)?;
    Some(hash.map(|hash| Version { id, hash }))
}

fn preconditions(access: &Access, headers: &HeaderMap) -> Result<Preconditions, Refusal> {
    let wanted = Preconditions::of(headers).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;

    if wanted.name_a_version() {
        require(access, Scope::Read)?;
    }

    Ok(wanted)
}

pub(crate) async fn serve_get_document(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    axum::extract::Query(q): axum::extract::Query<DocumentPath>,
) -> Result<(HeaderMap, Json<serde_json::Value>), Refusal> {
    require(&access, Scope::Read)?;

    let path = valid_document_path(&q.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let (id, hash) = state
        .store
        .read()
        .await
        .find_document(&path)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no document with that path"))?;

    Ok((
        tagged(hash.map(|hash| Version { id, hash })),
        Json(serde_json::json!({ "path": q.path, "document_id": id.get() })),
    ))
}

pub(crate) async fn serve_put_document(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(timeout): Extension<RequestTimeout>,
    headers: HeaderMap,
    Json(req): Json<PutDocument>,
) -> Result<(HeaderMap, Json<serde_json::Value>), Refusal> {
    require(&access, Scope::Documents)?;
    require_writable(&state)?;

    let path = valid_document_path(&req.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let wanted = preconditions(&access, &headers)?;
    let content = req.content;
    let (id, created, version) = change_within(state, timeout, move |s| {
        if !wanted.hold(version_at(s, &path)) {
            return Ok(None);
        }

        let (id, created) = s.upsert_document(&path, &content)?;
        Ok(Some((id, created, version_at(s, &path).flatten())))
    })
    .await?
    .map_err(|e| err(failure_status(&e), e))?
    .ok_or_else(precondition_failed)?;

    Ok((
        tagged(version),
        Json(serde_json::json!({ "path": req.path, "document_id": id.get(), "created": created })),
    ))
}

pub(crate) async fn serve_delete_document(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(timeout): Extension<RequestTimeout>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<DocumentPath>,
) -> ApiResult {
    require(&access, Scope::Documents)?;
    require_writable(&state)?;

    let path = valid_document_path(&q.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let wanted = preconditions(&access, &headers)?;
    let removed = change_within(state, timeout, move |s| {
        if !wanted.hold(version_at(s, &path)) {
            return Ok(None);
        }

        s.remove_document(&path).map(Some)
    })
    .await?
    .map_err(|e| match e {
        MqdbError::ReopenRequired => err(StatusCode::SERVICE_UNAVAILABLE, e),
        e => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    })?
    .ok_or_else(precondition_failed)?;

    if removed {
        Ok(Json(serde_json::json!({ "path": q.path, "deleted": true })))
    } else {
        Err(err(StatusCode::NOT_FOUND, "no document with that path"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBranch {
    pub(crate) name: String,
}

const MAX_BRANCH_NAME: usize = 64;

/// The branch file for `name`, beside `db`: `main.mq-db` and `exp` give `main.exp.mq-db`.
fn branch_file(db: &std::path::Path, name: &str) -> Result<PathBuf, String> {
    let valid = !name.is_empty()
        && name.len() <= MAX_BRANCH_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

    if !valid {
        return Err(format!(
            "a branch name is 1 to {MAX_BRANCH_NAME} letters, digits, '-' or '_'"
        ));
    }

    let stem = db
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("the served store has no usable file name")?;

    Ok(db.with_file_name(format!("{stem}.{name}.mq-db")))
}

pub(crate) async fn serve_create_branch(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Json(req): Json<CreateBranch>,
) -> ApiResult {
    require(&access, Scope::Schema)?;
    require_writable(&state)?;

    let to = branch_file(&state.db, &req.name).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;

    if to.exists() {
        return Err(err(
            StatusCode::CONFLICT,
            format!("a branch named {} already exists", req.name),
        ));
    }

    let base = state.db.clone();
    let target = to.clone();
    let generation = tokio::task::spawn_blocking(move || {
        mq_db::internal::Storage::create_branch(&base, &target).map(|s| s.generation())
    })
    .await
    .map_err(panicked)?
    .map_err(|e| err(failure_status(&e), e))?;

    let file = to.file_name().map(|f| f.to_string_lossy().into_owned());

    Ok(Json(
        serde_json::json!({ "name": req.name, "file": file, "generation": generation }),
    ))
}

/// An existing branch of the served store, by name.
fn served_branch(
    state: &ServeState,
    name: &str,
) -> Result<PathBuf, (StatusCode, Json<serde_json::Value>)> {
    let file = branch_file(&state.db, name).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let base = mq_db::internal::Storage::branch_base(&file).map_err(|e| match e {
        MqdbError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound => {
            err(StatusCode::NOT_FOUND, format!("no branch named {name}"))
        }
        e => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    })?;
    match base {
        Some(b) if mq_db::internal::same_file(&b, &state.db) => Ok(file),
        _ => Err(err(
            StatusCode::NOT_FOUND,
            format!("no branch of this store named {name}"),
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetBranch {
    /// Back to the commit the branch was cut from, not the base's newest.
    #[serde(default)]
    pub(crate) to_fork: bool,
}

pub(crate) async fn serve_reset_branch(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(req): axum::extract::Query<ResetBranch>,
) -> ApiResult {
    require(&access, Scope::Schema)?;
    require_writable(&state)?;
    let file = served_branch(&state, &name)?;
    let generation = tokio::task::spawn_blocking(move || {
        if req.to_fork {
            mq_db::internal::Storage::reset_branch_to_fork(&file)
        } else {
            mq_db::internal::Storage::reset_branch_to_base(&file)
        }
        .map(|s| s.generation())
    })
    .await
    .map_err(panicked)?
    .map_err(|e| err(failure_status(&e), e))?;
    Ok(Json(
        serde_json::json!({ "name": name, "to_fork": req.to_fork, "generation": generation }),
    ))
}

/// Merges the branch into the served store by document path. A conflict is
/// a `409` that lists the paths and merges nothing.
pub(crate) async fn serve_merge_branch(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(timeout): Extension<RequestTimeout>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> ApiResult {
    require(&access, Scope::Schema)?;
    require(&access, Scope::Documents)?;
    require_writable(&state)?;
    let file = served_branch(&state, &name)?;
    let report = change_within(state, timeout, move |s| s.merge_from(&file))
        .await?
        .map_err(|e| err(failure_status(&e), e))?;
    let paths =
        |v: &[PathBuf]| -> Vec<String> { v.iter().map(|p| p.display().to_string()).collect() };
    if !report.conflicts.is_empty() {
        let conflicts: Vec<_> = report
            .conflicts
            .iter()
            .map(|(p, why)| serde_json::json!({ "path": p.display().to_string(), "reason": why }))
            .collect();
        let mut body = err(StatusCode::CONFLICT, "merge conflict, nothing was merged").1;
        body.0["conflicts"] = conflicts.into();
        return Err((StatusCode::CONFLICT, body));
    }
    Ok(Json(serde_json::json!({
        "name": name,
        "added": paths(&report.added),
        "changed": paths(&report.changed),
        "deleted": paths(&report.deleted),
        "already_applied": report.already_applied,
    })))
}

pub(crate) fn err(
    status: StatusCode,
    e: impl std::fmt::Display,
) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": e.to_string() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serving(store: &SharedStore) -> ServeState {
        ServeState {
            store: store.clone(),
            changes: Default::default(),
            writable: true,
            sql_slots: Arc::new(Semaphore::new(1)),
            max_intermediate_rows: None,
            metrics: Default::default(),
            recovering: Default::default(),
            db: PathBuf::from("test.mq-db"),
        }
    }

    /// Bounded, so that waiting for a lock regardless fails the test.
    async fn bounded<T>(request: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the request outlived its deadline")
    }

    async fn sql(state: &ServeState, sql: &str, timeout: Option<u64>) -> Result<Response, Refusal> {
        bounded(serve_sql(
            State(state.clone()),
            Extension(Access::full("test")),
            Extension(RequestTimeout(timeout.map(Duration::from_millis))),
            HeaderMap::new(),
            Json(SqlRequest {
                query: sql.into(),
                params: Vec::new(),
            }),
        ))
        .await
    }

    async fn put(
        state: &ServeState,
        timeout: Option<u64>,
    ) -> Result<(HeaderMap, Json<serde_json::Value>), Refusal> {
        bounded(serve_put_document(
            State(state.clone()),
            Extension(Access::full("test")),
            Extension(RequestTimeout(timeout.map(Duration::from_millis))),
            HeaderMap::new(),
            Json(PutDocument {
                path: "a.md".into(),
                content: "# a".into(),
            }),
        ))
        .await
    }

    #[tokio::test]
    async fn a_change_waiting_for_its_turn_times_out_and_is_not_applied() {
        let store = SharedStore::default();
        let state = serving(&store);
        let held = store.turn().await;
        let (status, _) = sql(&state, "CREATE TABLE t (a TEXT)", Some(50))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        drop(held);

        // Queues behind any write the request might have left.
        let guard = store.exclusive().await;
        let engine = SqlEngine::new(&guard).unwrap();
        assert!(engine.execute("SELECT * FROM t").is_err());
    }

    #[tokio::test]
    async fn a_document_change_waiting_for_its_turn_times_out_and_is_not_applied() {
        let store = SharedStore::default();
        let state = serving(&store);
        let held = store.turn().await;
        let (status, _) = put(&state, Some(50)).await.unwrap_err();
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        drop(held);
        assert!(store.exclusive().await.is_empty());
    }

    #[tokio::test]
    async fn document_changes_and_reads_do_not_wait_for_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mq-db");
        let mut saved = DocumentStore::new();
        saved.add_str("# one").unwrap();
        saved.save(&path).unwrap();
        let store = SharedStore::default();
        // The first change loads the documents, beside the reads as well.
        *store.exclusive().await = DocumentStore::open_deferred(&path).unwrap();
        let state = serving(&store);
        let before = store.read().await;

        let _ = put(&state, None).await.unwrap();
        let after = store.read().await;
        assert_eq!((before.len(), after.len()), (1, 2));

        for version in [&before, &after] {
            let engine = SqlEngine::new(version).unwrap();
            let out = engine
                .execute("SELECT count(DISTINCT document_id) FROM blocks")
                .unwrap();
            assert_eq!(out.text_rows()[0][0], version.len().to_string());
        }

        // A change that is still running holds up no reads either.
        let (started, running) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let guard = store.for_documents(store.turn().await).await;
        let change = tokio::spawn({
            let store = store.clone();
            async move {
                store
                    .change(guard, Default::default(), move |s| {
                        started.send(()).unwrap();
                        finished.recv().unwrap();
                        s.upsert_document(std::path::Path::new("late.md"), "# late")
                    })
                    .await
            }
        });
        tokio::task::spawn_blocking(move || running.recv().unwrap())
            .await
            .unwrap();
        sql(&state, "SELECT count(*) FROM blocks", Some(5000))
            .await
            .unwrap();
        assert_eq!(store.read().await.len(), 2);
        finish.send(()).unwrap();
        change.await.unwrap().unwrap().unwrap();
        assert_eq!(store.read().await.len(), 3);
    }

    #[tokio::test]
    async fn the_file_is_vacuumed_after_document_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mq-db");
        DocumentStore::new().save(&path).unwrap();
        let mut opened = DocumentStore::open(&path).unwrap();
        opened.set_auto_vacuum(mq_db::AutoVacuum::new(1, 100));
        let store = SharedStore::default();
        *store.exclusive().await = opened;

        for i in 0..100 {
            let guard = store.for_documents(store.turn().await).await;
            let text = format!("# {i}");
            store
                .change(guard, Default::default(), move |s| {
                    s.upsert_document(std::path::Path::new("a.md"), &text)
                })
                .await
                .unwrap()
                .unwrap();
        }

        // Waits for the cleanup after the last change.
        let guard = store.exclusive().await;
        assert!(!guard.auto_vacuum_due());
        assert_eq!(guard.len(), 1);
        let pages =
            std::fs::metadata(&path).unwrap().len() / mq_db::internal::page::PAGE_SIZE as u64;
        assert!(pages < 100, "{pages} pages");
    }

    #[tokio::test]
    async fn table_changes_do_not_wait_for_reads() {
        let store = SharedStore::default();
        let state = serving(&store);
        let _reading = store.read().await;

        sql(&state, "CREATE TABLE t (a TEXT)", None).await.unwrap();
        let _ = bounded(serve_transaction(
            State(state.clone()),
            Extension(Access::full("test")),
            Extension(RequestTimeout(None)),
            Json(TransactionRequest {
                statements: vec![TransactionStatement::Sql(
                    "INSERT INTO t VALUES ('x')".into(),
                )],
            }),
        ))
        .await
        .unwrap();
        sql(&state, "SELECT * FROM t", None).await.unwrap();
    }

    #[tokio::test]
    async fn reads_do_not_wait_for_a_table_change_or_those_behind_it() {
        let store = SharedStore::default();
        let state = serving(&store);
        let running = store.for_tables(store.turn().await).await;
        assert!(matches!(running, ChangeGuard::InPlace(..)));

        let queued = |sql_text: &'static str| {
            let state = state.clone();
            tokio::spawn(async move { sql(&state, sql_text, None).await.is_ok() })
        };
        // More than there are slots, which must stay free for reads.
        let changes = [
            queued("CREATE TABLE a (n INT)"),
            queued("CREATE TABLE b (n INT)"),
        ];
        let document = tokio::spawn({
            let state = state.clone();
            async move { put(&state, None).await.is_ok() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        sql(&state, "SELECT count(*) FROM documents", Some(5000))
            .await
            .unwrap();
        assert!(!document.is_finished());
        drop(running);

        for change in changes {
            assert!(change.await.unwrap());
        }

        assert!(document.await.unwrap());
    }

    /// Has `statements` wait for the turn that `held` keeps, then lets them run.
    async fn run_together(
        state: &ServeState,
        held: super::super::shared::Turn,
        statements: &[String],
    ) -> Vec<StatusCode> {
        let mut tasks = Vec::new();

        for (i, statement) in statements.iter().enumerate() {
            let (state, statement) = (state.clone(), statement.clone());
            let queue = state.changes.clone();

            tasks.push(tokio::spawn(async move {
                match sql(&state, &statement, None).await {
                    Ok(response) => response.status(),
                    Err((status, _)) => status,
                }
            }));

            bounded(async {
                while queue.len() <= i {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        }

        drop(held);
        let mut out = Vec::new();

        for task in tasks {
            out.push(task.await.unwrap());
        }

        out
    }

    #[tokio::test]
    async fn changes_that_wait_together_share_a_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mq-db");
        DocumentStore::new().save(&path).unwrap();
        let store = SharedStore::default();
        *store.exclusive().await = DocumentStore::open(&path).unwrap();
        let state = serving(&store);
        sql(&state, "CREATE TABLE t (n INTEGER PRIMARY KEY)", None)
            .await
            .unwrap();
        let before = store.read().await.generation().unwrap().get();

        let mut statements: Vec<String> = (0..20)
            .map(|i| format!("INSERT INTO t VALUES ({i})"))
            .collect();
        statements.push("INSERT INTO t VALUES (3)".into());
        statements.push("UPDATE t SET n = 100 WHERE n = 4".into());
        statements.push("DELETE FROM t WHERE n = 5".into());
        let held = store.turn().await;
        let out = run_together(&state, held, &statements).await;

        for (i, status) in out.iter().enumerate() {
            let expected = if i == 20 {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            };
            assert_eq!(*status, expected, "{}", statements[i]);
        }

        let guard = store.exclusive().await;
        assert_eq!(guard.generation().unwrap().get(), before + 1);
        drop(guard);
        *store.exclusive().await = DocumentStore::new();
        let reopened = DocumentStore::open(&path).unwrap();
        let rows = SqlEngine::new(&reopened)
            .unwrap()
            .execute("SELECT count(*), max(n), sum(n) FROM t")
            .unwrap()
            .text_rows();
        assert_eq!(rows, [["19", "100", "281"]]);
    }

    #[tokio::test]
    async fn a_change_whose_client_left_or_timed_out_waiting_is_in_no_group() {
        let store = SharedStore::default();
        let state = serving(&store);
        sql(&state, "CREATE TABLE t (n INT)", None).await.unwrap();
        let held = store.turn().await;

        let (status, _) = sql(&state, "INSERT INTO t VALUES (1)", Some(50))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);

        let gone = tokio::spawn({
            let state = state.clone();
            async move { sql(&state, "INSERT INTO t VALUES (2)", None).await.is_ok() }
        });
        bounded(async {
            while state.changes.len() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        gone.abort();
        assert!(gone.await.is_err());
        assert_eq!(state.changes.len(), 0);

        let out = run_together(&state, held, &["INSERT INTO t VALUES (3)".into()]).await;
        assert_eq!(out, [StatusCode::OK]);
        let guard = store.exclusive().await;
        let engine = SqlEngine::new(&guard).unwrap();
        assert_eq!(
            engine.execute("SELECT n FROM t").unwrap().text_rows(),
            [["3"]]
        );
    }

    /// The first client has the turn; the rest must still get their changes made.
    #[tokio::test]
    async fn a_group_outlives_the_client_that_started_it() {
        let store = SharedStore::default();
        let state = serving(&store);
        sql(&state, "CREATE TABLE t (n INT)", None).await.unwrap();
        // Readers hold no group up, so stop it where it waits for its slot.
        let slot = Arc::clone(&state.sql_slots).acquire_owned().await.unwrap();
        let send = |n: u32| {
            let state = state.clone();
            tokio::spawn(async move {
                sql(&state, &format!("INSERT INTO t VALUES ({n})"), None)
                    .await
                    .is_ok()
            })
        };
        let first = send(1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let others = [send(2), send(3)];
        tokio::time::sleep(Duration::from_millis(50)).await;
        first.abort();
        assert!(first.await.is_err());
        drop(slot);

        for other in others {
            assert!(bounded(other).await.unwrap());
        }

        let guard = store.exclusive().await;
        let engine = SqlEngine::new(&guard).unwrap();
        let rows = engine.execute("SELECT n FROM t ORDER BY n").unwrap();
        assert_eq!(rows.text_rows(), [["2"], ["3"]]);
    }

    #[tokio::test]
    async fn the_file_is_vacuumed_after_table_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mq-db");
        DocumentStore::new().save(&path).unwrap();
        let mut opened = DocumentStore::open(&path).unwrap();
        opened.set_auto_vacuum(mq_db::AutoVacuum::new(1, 100));
        let store = SharedStore::default();
        *store.exclusive().await = opened;
        let state = serving(&store);
        sql(&state, "CREATE TABLE t (n INT)", None).await.unwrap();

        for _ in 0..100 {
            sql(&state, "INSERT INTO t VALUES (1)", None).await.unwrap();
        }

        // Waits for the cleanup after the last change.
        let guard = store.exclusive().await;
        assert!(!guard.auto_vacuum_due());
        let pages =
            std::fs::metadata(&path).unwrap().len() / mq_db::internal::page::PAGE_SIZE as u64;
        assert!(pages < 100, "{pages} pages");
    }

    #[test]
    fn waiting_for_the_store_occupies_no_blocking_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let finished = runtime.block_on(async {
            let store = SharedStore::default();
            let state = serving(&store);
            let held = store.exclusive().await;
            // The statement queues for its turn ahead of the document changes.
            let sql = tokio::spawn(serve_sql(
                State(state.clone()),
                Extension(Access::full("test")),
                Extension(RequestTimeout(None)),
                HeaderMap::new(),
                Json(SqlRequest {
                    query: "CREATE TABLE t (a TEXT)".into(),
                    params: Vec::new(),
                }),
            ));
            tokio::task::yield_now().await;
            let put = tokio::spawn(serve_put_document(
                State(state.clone()),
                Extension(Access::full("test")),
                Extension(RequestTimeout(None)),
                HeaderMap::new(),
                Json(PutDocument {
                    path: "a.md".into(),
                    content: "# a".into(),
                }),
            ));
            let delete = tokio::spawn(serve_delete_document(
                State(state),
                Extension(Access::full("test")),
                Extension(RequestTimeout(None)),
                HeaderMap::new(),
                axum::extract::Query(DocumentPath {
                    path: "a.md".into(),
                }),
            ));
            tokio::task::yield_now().await;
            drop(held);

            tokio::time::timeout(Duration::from_secs(10), async {
                assert!(sql.await.unwrap().is_ok());
                assert!(put.await.unwrap().is_ok());
                assert!(delete.await.unwrap().is_ok());
            })
            .await
        });
        // A deadlocked blocking thread must not hang the test.
        runtime.shutdown_timeout(Duration::from_secs(1));
        finished.expect("requests deadlocked");
    }
}
