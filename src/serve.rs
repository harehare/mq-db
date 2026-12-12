//! `mq-db serve`: the HTTP server.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::{self},
    routing::{get, post},
};
use mq_db::DocumentStore;

use crate::{cli::*, open::*};

mod handlers;
pub(crate) mod keys;
mod limits;
mod security;

use self::{handlers::*, limits::*, security::*};

/// Print the bound address as the first stdout line, machine-readable, so a
/// supervisor can start with `--port 0`.
pub(crate) fn announce(addr: SocketAddr, tls: bool) {
    println!(
        "{}",
        serde_json::json!({"event": "listening", "addr": addr.to_string(), "tls": tls})
    );
    eprintln!(
        "mq-db listening on {}://{}",
        if tls { "https" } else { "http" },
        addr
    );
}

/// Resolves on SIGTERM or SIGINT (Ctrl-C on Windows). The SIGTERM handler is
/// installed on call, not on first poll.
pub(crate) fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let mut term = {
        use tokio::signal::unix::{SignalKind, signal};
        signal(SignalKind::terminate()).expect("install SIGTERM handler")
    };
    async move {
        #[cfg(unix)]
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Fills `store` and marks the server ready. Returns only if loading fails.
async fn start_up(
    load: tokio::task::JoinHandle<anyhow::Result<DocumentStore>>,
    store: SharedStore,
    ready: Arc<AtomicBool>,
    addr: SocketAddr,
    tls: bool,
) -> anyhow::Error {
    let loaded = match load.await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return e,
        Err(e) => return e.into(),
    };
    *store.write().unwrap_or_else(|p| p.into_inner()) = loaded;
    ready.store(true, Ordering::SeqCst);
    announce(addr, tls);
    std::future::pending().await
}

pub(crate) async fn run(args: ServeArgs) -> anyhow::Result<()> {
    let ServeArgs {
        db,
        host,
        port,
        timeout,
        header_read_timeout,
        body_read_timeout,
        max_body_bytes,
        max_connections,
        max_concurrent_queries,
        max_intermediate_rows,
        rate_limit,
        shutdown_timeout,
        writable,
        doc_cache,
        log_format,
        slow_query_ms,
        api_key,
        read_api_key,
        keys_file,
        basic_auth,
        tls_cert,
        tls_key,
        attach,
        auto_vacuum,
    } = args;
    // Empty until `start_up` fills it; requests are refused until then.
    let store: SharedStore = Arc::new(std::sync::RwLock::new(DocumentStore::new()));
    let ready = Arc::new(AtomicBool::new(false));
    let state = ServeState {
        store: store.clone(),
        writable,
        sql_slots: Arc::new(Semaphore::new(
            max_concurrent_queries.map_or(Semaphore::MAX_PERMITS, |n| n.get().into()),
        )),
        max_intermediate_rows: max_intermediate_rows.map(Into::into),
    };
    let addr: SocketAddr = format!("{}:{}", host, port)
        .parse()
        .map_err(|e| anyhow::anyhow!("Invalid address {}:{}: {}", host, port, e))?;

    if read_api_key.is_some() && read_api_key == api_key {
        anyhow::bail!("--read-api-key must differ from --api-key, or it would not be read-only");
    }
    for (flag, key) in [("--api-key", &api_key), ("--read-api-key", &read_api_key)] {
        if key.as_ref().is_some_and(|k| k.len() < keys::MIN_KEY_LEN) {
            eprintln!(
                "mq-db: warning: {flag} is shorter than {} characters and easy to guess; \
                 generate one with `mq-db key new`",
                keys::MIN_KEY_LEN
            );
        }
    }
    // Keys given on the command line, which a reload of the keys file leaves alone.
    let mut fixed = keys::KeySet::default();
    if let Some(k) = &api_key {
        fixed = fixed.with_secret("api-key", k, keys::Scopes::all());
    }
    if let Some(k) = &read_api_key {
        fixed = fixed.with_secret(
            "read-api-key",
            k,
            keys::Scopes::of(&[keys::Scope::Read, keys::Scope::Metrics]),
        );
    }
    let initial = match &keys_file {
        Some(path) => fixed.clone().with_file_at(path)?,
        None => fixed.clone(),
    };
    let security = Arc::new(ServeSecurity {
        keys: std::sync::RwLock::new(Arc::new(initial)),
        basic_auth,
        rate_limiter: rate_limit.map(RateLimiter::new),
        timeout: timeout.map(Duration::from_secs),
        body_read_timeout: Duration::from_secs(body_read_timeout.get()),
        max_body_bytes: max_body_bytes.get(),
        ready: ready.clone(),
    });

    let metrics = Arc::new(mq_db::metrics::Metrics::new());
    let health = HealthState {
        metrics: metrics.clone(),
        writable,
        store: store.clone(),
        db: db.clone(),
        draining: Arc::new(AtomicBool::new(false)),
        ready: ready.clone(),
    };
    let draining = health.draining.clone();
    let app = Router::new()
        .route("/sql", post(serve_sql))
        .route("/health", get(serve_health))
        .route(
            "/documents",
            axum::routing::put(serve_put_document).delete(serve_delete_document),
        )
        .with_state(state)
        .merge(
            Router::new()
                .route("/health/live", get(serve_live))
                .route("/health/ready", get(serve_ready))
                .route("/healthz", get(serve_live))
                .route("/readyz", get(serve_ready))
                .route("/version", get(serve_version))
                .route("/metrics", get(serve_metrics))
                .with_state(health),
        )
        .layer(DefaultBodyLimit::max(max_body_bytes.get()))
        .layer(middleware::from_fn_with_state(
            security.clone(),
            serve_security,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::new(Observe {
                metrics,
                log_requests: matches!(log_format, LogFormat::Json),
                slow: slow_query_ms.map(Duration::from_millis),
            }),
            serve_metrics_layer,
        ));

    #[cfg(unix)]
    if let Some(path) = keys_file {
        spawn_key_reload(path, fixed, security.clone());
    }

    let grace = Duration::from_secs(shutdown_timeout);
    let tls = tls_cert.is_some();
    let signal = shutdown_signal();
    // A writable server keeps the file open (and locked) so that every
    // change is flushed to it; a read-only one reads documents from it on
    // demand, so it must not be overwritten in place while serving.
    let load = move || -> anyhow::Result<DocumentStore> {
        #[cfg(debug_assertions)]
        if let Ok(ms) = std::env::var("MQ_DB_TEST_LOAD_DELAY_MS") {
            std::thread::sleep(Duration::from_millis(ms.parse()?));
        }
        let mut store = if writable {
            open_store(&db, true)?
        } else {
            let store = open_store_lazy(&db)?;
            store.set_doc_cache_capacity(doc_cache.get());
            store
        };
        if auto_vacuum {
            store.set_auto_vacuum(mq_db::AutoVacuum::enabled());
        }
        attach_all(&store, &attach)?;
        Ok(store)
    };
    let tls_config = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some(
            axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to load TLS certificate/key: {}", e))?,
        ),
        _ => None,
    };
    let listener = std::net::TcpListener::bind(addr)
        .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
    listener.set_nonblocking(true)?;
    let local = listener.local_addr()?;
    let startup = start_up(
        tokio::task::spawn_blocking(load),
        store,
        ready.clone(),
        local,
        tls,
    );
    let handle = axum_server::Handle::new();
    let h = handle.clone();
    // When shutdown began, so that "did the grace period run out"
    // is measured from the signal, not from server start.
    let signalled_at = Arc::new(Mutex::new(None::<Instant>));
    let marker = signalled_at.clone();
    tokio::spawn(async move {
        signal.await;
        *marker.lock().unwrap() = Some(Instant::now());
        draining.store(true, Ordering::SeqCst);
        h.graceful_shutdown(Some(grace));
    });
    let head = Duration::from_secs(header_read_timeout.get());
    let mut server = axum_server::from_tcp(listener)?
        .handle(handle)
        // Covers a connection that sends nothing, before hyper's own timer runs.
        .first_request_timeout(head);
    // Covers the later requests of a kept-alive HTTP/1 connection.
    server.http_builder().http1().header_read_timeout(head);
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    let max = max_connections.get().into();
    let serve = async {
        match tls_config {
            Some(config) => {
                let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config);
                server
                    .acceptor(LimitAcceptor::new(acceptor, max))
                    .serve(app)
                    .await
            }
            None => {
                let acceptor = axum_server::accept::DefaultAcceptor::new();
                server
                    .http1_only()
                    .acceptor(LimitAcceptor::new(acceptor, max))
                    .serve(app)
                    .await
            }
        }
    };
    let r = tokio::select! {
        r = serve => r.map_err(|e| anyhow::anyhow!("{}", e)),
        e = startup => Err(e),
    };
    let at = *signalled_at.lock().unwrap();
    let outcome = r.map(|_| at.is_some_and(|t| t.elapsed() >= grace));
    if outcome? {
        eprintln!(
            "mq-db: running requests did not finish within {}s; exiting",
            shutdown_timeout
        );
        std::process::exit(1);
    }
    // Stopped while still loading: do not wait for the load. An interrupted
    // recovery is redone on the next start.
    if !ready.load(Ordering::SeqCst) {
        std::process::exit(0);
    }

    Ok(())
}

/// On SIGHUP, reads the keys file again. A file that does not pass the checks
/// leaves the keys that were working in place.
#[cfg(unix)]
fn spawn_key_reload(path: std::path::PathBuf, fixed: keys::KeySet, security: Arc<ServeSecurity>) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut hup) = signal(SignalKind::hangup()) else {
        eprintln!("mq-db: cannot listen for SIGHUP; the keys file will not be reloaded");
        return;
    };
    tokio::spawn(async move {
        while hup.recv().await.is_some() {
            match fixed.clone().with_file_at(&path) {
                Ok(new) => {
                    *security.keys.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(new);
                    eprintln!("mq-db: reloaded the keys from {}", path.display());
                }
                Err(e) => eprintln!("mq-db: keeping the previous keys: {e}"),
            }
        }
    });
}
