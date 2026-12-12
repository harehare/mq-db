//! The HTTP handlers of `mq-db serve`.

use mq_db::QueryLimits;
use std::{
    convert::Infallible,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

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
    DocumentStore, SqlEngine,
    sql::{ParsedStatement, StatementClass},
};
use serde::Deserialize;

use super::keys::{Access, Scope};
use super::security::{KeyId, RequestTimeout};

pub(crate) type SharedStore = Arc<std::sync::RwLock<DocumentStore>>;

#[derive(Clone)]
pub(crate) struct ServeState {
    pub(crate) store: SharedStore,
    pub(crate) writable: bool,
    /// Bounds how many `/sql` statements run at once; the rest wait.
    pub(crate) sql_slots: Arc<Semaphore>,
    pub(crate) max_intermediate_rows: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct SqlRequest {
    pub(crate) query: String,
}

/// Cancels the running read once the request is gone.
#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Ends the process if a change panics: the store may be half updated, and
/// restarting recovers it from disk. A panicking read only fails its request.
struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("mq-db: panic while changing the store; aborting");
            std::process::abort();
        }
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

pub(crate) async fn serve_sql(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Extension(RequestTimeout(timeout)): Extension<RequestTimeout>,
    headers: HeaderMap,
    Json(req): Json<SqlRequest>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let parsed = ParsedStatement::parse(&req.query).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let class = parsed.class();
    require(
        &access,
        match class {
            StatementClass::Read => Scope::Read,
            StatementClass::Write => Scope::Write,
            StatementClass::Schema => Scope::Schema,
        },
    )?;
    if parsed.reads_existing_data() {
        require(&access, Scope::Read)?;
    }
    if class != StatementClass::Read {
        require_writable(&state)?;
    }
    if parsed.is_transaction_control() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "transactions are not supported over HTTP: each request is its own transaction",
        ));
    }
    let store = state.store;
    if parsed.touches_files() {
        return Err(err(
            StatusCode::FORBIDDEN,
            "reading or writing files (read_csv/read_json/read_markdown/COPY) is disabled over HTTP",
        ));
    }
    let deadline = timeout.map(|d| Instant::now() + d);
    let timed_out = || err(StatusCode::REQUEST_TIMEOUT, "Request timed out");
    // Nothing has started while waiting, so a change may give up here too.
    let slot = state.sql_slots.acquire_owned();
    let permit = match deadline {
        Some(d) => tokio::time::timeout_at(d.into(), slot)
            .await
            .map_err(|_| timed_out())?,
        None => slot.await,
    }
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    // Only a read may be abandoned at the deadline; a change is awaited.
    let deadline = deadline.filter(|_| class == StatementClass::Read);
    let limits = QueryLimits {
        deadline,
        max_intermediate_rows: state.max_intermediate_rows,
    };
    // Dropped with this future: on client disconnect or at the deadline.
    let cancel = CancelOnDrop::default();
    let flag = Arc::clone(&cancel.0);
    let task = tokio::task::spawn_blocking(move || {
        // Held until the work ends, not just until the client is answered.
        let _permit = permit;
        // A change takes the exclusive guard so it cannot interleave with
        // another change (a stale column offset, a replaced table).
        if class == StatementClass::Read {
            let guard = store.read().unwrap_or_else(|p| p.into_inner());
            SqlEngine::new(&guard).and_then(|e| {
                e.deny_files()
                    .with_limits(limits)
                    .cancel_on(flag)
                    .execute_parsed(&parsed)
            })
        } else {
            let mut guard = store.write().unwrap_or_else(|p| p.into_inner());
            let _abort = AbortOnPanic;
            let out = SqlEngine::new(&guard)
                .and_then(|e| e.deny_files().with_limits(limits).execute_parsed(&parsed));
            if out.is_ok() {
                let _ = guard.auto_vacuum();
            }
            out
        }
    });
    let joined = match deadline {
        Some(d) => tokio::time::timeout_at(d.into(), task)
            .await
            .map_err(|_| timed_out())?,
        None => task.await,
    };
    let out = joined.map_err(panicked)?.map_err(|e| match deadline {
        // The engine may notice the deadline before the timer does.
        Some(d) if Instant::now() >= d => timed_out(),
        _ => err(StatusCode::BAD_REQUEST, e),
    })?;
    if !accepts_ndjson(&headers) {
        return Ok(Json(out.to_json_value()).into_response());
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
    Json(
        serde_json::json!({ "status": "ok", "documents": store.read().unwrap_or_else(|p| p.into_inner()).len() }),
    )
}

#[derive(Clone)]
pub(crate) struct HealthState {
    pub(crate) metrics: Arc<mq_db::metrics::Metrics>,
    pub(crate) writable: bool,
    pub(crate) store: SharedStore,
    pub(crate) db: PathBuf,
    pub(crate) draining: Arc<AtomicBool>,
    pub(crate) ready: Arc<AtomicBool>,
}

/// Liveness: the process answers. No authentication.
pub(crate) async fn serve_live() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "live" }))
}

/// Readiness: the store is loaded and we are not shutting down. No
/// authentication.
pub(crate) async fn serve_ready(
    State(h): State<HealthState>,
) -> (StatusCode, Json<serde_json::Value>) {
    let (code, status) = if h.draining.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "draining")
    } else if !h.ready.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "starting")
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
    let slow = route == "sql" && obs.slow.is_some_and(|t| took >= t);
    if obs.log_requests || slow {
        let entry = mq_db::accesslog::Entry {
            route,
            status,
            took,
            trace: trace.as_ref(),
            key_id: key_id.as_deref(),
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
        store_format: mq_db::storage::page::FILE_VERSION,
        documents: h.store.read().unwrap_or_else(|p| p.into_inner()).len(),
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
        "store_format": mq_db::storage::page::FILE_VERSION,
        "store_bytes": store_bytes,
        "documents": h.store.read().unwrap_or_else(|p| p.into_inner()).len(),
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

/// A document name is a relative path inside the store, never a file-system
/// location: no `..`, no root, no empty parts, no control characters.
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
        Err(err(
            StatusCode::FORBIDDEN,
            format!("this key lacks the \"{}\" scope", scope.name()),
        ))
    }
}

pub(crate) async fn serve_put_document(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    Json(req): Json<PutDocument>,
) -> ApiResult {
    require(&access, Scope::Documents)?;
    require_writable(&state)?;
    let path = valid_document_path(&req.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let store = state.store;
    let (id, created) = tokio::task::spawn_blocking(move || {
        let mut guard = store.write().unwrap_or_else(|p| p.into_inner());
        let _abort = AbortOnPanic;
        let out = guard.upsert_document(&path, &req.content);
        if out.is_ok() {
            let _ = guard.auto_vacuum();
        }
        out
    })
    .await
    .map_err(panicked)?
    .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(
        serde_json::json!({ "path": req.path, "document_id": id, "created": created }),
    ))
}

pub(crate) async fn serve_delete_document(
    State(state): State<ServeState>,
    Extension(access): Extension<Access>,
    axum::extract::Query(q): axum::extract::Query<DocumentPath>,
) -> ApiResult {
    require(&access, Scope::Documents)?;
    require_writable(&state)?;
    let path = valid_document_path(&q.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let store = state.store;
    let removed = tokio::task::spawn_blocking(move || {
        let mut guard = store.write().unwrap_or_else(|p| p.into_inner());
        let _abort = AbortOnPanic;
        let out = guard.remove_document(&path);
        if out.is_ok() {
            let _ = guard.auto_vacuum();
        }
        out
    })
    .await
    .map_err(panicked)?
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if removed {
        Ok(Json(serde_json::json!({ "path": q.path, "deleted": true })))
    } else {
        Err(err(StatusCode::NOT_FOUND, "no document with that path"))
    }
}

pub(crate) fn err(
    status: StatusCode,
    e: impl std::fmt::Display,
) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": e.to_string() })))
}
