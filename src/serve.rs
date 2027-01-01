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
use mq_db::{DocumentStore, QueryLimits};

use crate::{cli::*, open::*};

mod deadline;
mod group;
mod handlers;
mod hosts;
pub(crate) mod keys;
mod limits;
#[cfg(feature = "watch")]
mod live;
mod preconditions;
mod security;
mod shared;
mod tls;

use self::{
    deadline::before, handlers::*, hosts::AllowedHosts, limits::*, security::*, shared::SharedStore,
};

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

/// Resolves on SIGTERM or SIGINT. The handler is installed on call, not on poll.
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
    *store.exclusive().await = loaded;
    ready.store(true, Ordering::SeqCst);
    announce(addr, tls);
    std::future::pending().await
}

fn check_credentials(
    api_key: Option<&str>,
    read_api_key: Option<&str>,
    basic_auth: Option<&str>,
) -> anyhow::Result<()> {
    if read_api_key.is_some() && read_api_key == api_key {
        anyhow::bail!("--read-api-key must differ from --api-key, or it would not be read-only");
    }

    if basic_auth.is_some_and(|c| {
        c.split_once(':')
            .is_none_or(|(_, password)| password.is_empty())
    }) {
        anyhow::bail!("--basic-auth must be user:password with a password");
    }

    for (flag, key) in [("--api-key", api_key), ("--read-api-key", read_api_key)] {
        // An unset variable often arrives as an empty one.
        if key.is_some_and(str::is_empty) {
            anyhow::bail!("{flag} must not be empty");
        }

        if key.is_some_and(|k| k.len() < keys::MIN_KEY_LEN) {
            eprintln!(
                "mq-db: warning: {flag} is shorter than {} characters and easy to guess; \
                 generate one with `mq-db key new`",
                keys::MIN_KEY_LEN
            );
        }
    }

    Ok(())
}

/// Keys given on the command line, which a reload of the keys file leaves alone.
fn command_line_keys(api_key: Option<&str>, read_api_key: Option<&str>) -> keys::KeySet {
    let mut set = keys::KeySet::default();

    if let Some(k) = api_key {
        set = set.with_key("api-key", k, keys::Scopes::all());
    }

    if let Some(k) = read_api_key {
        set = set.with_key(
            "read-api-key",
            k,
            keys::Scopes::of(&[keys::Scope::Read, keys::Scope::Metrics]),
        );
    }

    set
}

fn routes(state: ServeState, health: HealthState) -> Router {
    Router::new()
        .route("/sql", post(serve_sql))
        .route("/sql/transaction", post(serve_transaction))
        .route("/health", get(serve_health))
        .route("/branches", post(serve_create_branch))
        .route("/branches/{name}/reset", post(serve_reset_branch))
        .route("/branches/{name}/merge", post(serve_merge_branch))
        .route(
            "/documents",
            get(serve_get_document)
                .put(serve_put_document)
                .delete(serve_delete_document),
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
}

struct StoreSource {
    db: std::path::PathBuf,
    writable: bool,
    doc_cache: usize,
    auto_vacuum: bool,
    attach: Vec<String>,
}

impl StoreSource {
    /// Writable: keeps the file open and locked. Read-only: reads on demand.
    fn load(self) -> anyhow::Result<DocumentStore> {
        #[cfg(debug_assertions)]
        if let Ok(ms) = std::env::var("MQ_DB_TEST_LOAD_DELAY_MS") {
            std::thread::sleep(Duration::from_millis(ms.parse()?));
        }

        let mut store = if self.writable {
            open_store_deferred(&self.db)?
        } else {
            let store = open_store_lazy(&self.db)?;
            store.set_doc_cache_capacity(self.doc_cache);
            store
        };
        if self.auto_vacuum {
            store.set_auto_vacuum(mq_db::AutoVacuum::enabled());
        }

        attach_all(&store, &self.attach)?;
        Ok(store)
    }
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
        max_result_bytes,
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
        tls_client_ca,
        attach,
        auto_vacuum,
        allow_host,
        #[cfg(feature = "watch")]
        watch,
        #[cfg(feature = "watch")]
        watch_recursive,
        #[cfg(feature = "watch")]
        watch_debounce_ms,
    } = args;
    // Empty until `start_up` fills it; requests are refused until then.
    let store = SharedStore::default();
    let ready = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(mq_db::metrics::Metrics::new());
    let recovering = Arc::new(AtomicBool::new(false));
    let state = ServeState {
        metrics: metrics.clone(),
        store: store.clone(),
        changes: Default::default(),
        writable,
        sql_slots: Arc::new(Semaphore::new(
            max_concurrent_queries.map_or(Semaphore::MAX_PERMITS, |n| n.get().into()),
        )),
        bounds: QueryLimits {
            max_intermediate_rows: max_intermediate_rows.map(Into::into),
            max_result_bytes: Some(max_result_bytes.into()),
            ..Default::default()
        },
        recovering: recovering.clone(),
        db: db.clone(),
    };
    let addr: SocketAddr = format!("{}:{}", host, port)
        .parse()
        .map_err(|e| anyhow::anyhow!("Invalid address {}:{}: {}", host, port, e))?;

    check_credentials(
        api_key.as_deref(),
        read_api_key.as_deref(),
        basic_auth.as_deref(),
    )?;
    let fixed = command_line_keys(api_key.as_deref(), read_api_key.as_deref());

    let initial = match &keys_file {
        Some(path) => fixed.clone().with_file_at(path)?,
        None => fixed.clone(),
    };
    let open = initial.is_empty() && basic_auth.is_none() && tls_client_ca.is_none();

    if open && !addr.ip().is_loopback() {
        eprintln!(
            "mq-db: warning: listening on {addr} without authentication; anyone who can reach it can use the store. \
             Use --api-key, --keys-file, --basic-auth or --tls-client-ca"
        );
    }

    // Beyond loopback without a list, any name may be a legitimate one.
    let check_hosts = !allow_host.is_empty() || (open && addr.ip().is_loopback());
    let security = Arc::new(ServeSecurity {
        hosts: check_hosts.then(|| AllowedHosts::new(&allow_host)),
        keys: std::sync::RwLock::new(Arc::new(initial)),
        basic_auth,
        rate_limiter: rate_limit.map(RateLimiter::new),
        timeout: timeout.map(Duration::from_secs),
        body_read_timeout: Duration::from_secs(body_read_timeout.get()),
        max_body_bytes: max_body_bytes.get(),
        ready: ready.clone(),
    });

    let health = HealthState {
        metrics: metrics.clone(),
        writable,
        store: store.clone(),
        db: db.clone(),
        draining: Arc::new(AtomicBool::new(false)),
        ready: ready.clone(),
        recovering: recovering.clone(),
    };
    #[cfg(feature = "watch")]
    if !watch.is_empty() {
        let mut cfg = mq_db::watch::WatchConfig::new(watch, watch_recursive);
        cfg.debounce = Duration::from_millis(watch_debounce_ms);
        live::start(cfg, store.clone(), recovering.clone(), ready.clone())?;
    }

    let retries = tokio::spawn(retry_recovery(store.clone(), recovering)).abort_handle();
    let draining = health.draining.clone();
    let app = routes(state, health)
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

    if !tls && !addr.ip().is_loopback() {
        eprintln!(
            "mq-db: warning: listening on {addr} without TLS; traffic and credentials are sent in the clear. \
             Use --tls-cert/--tls-key or a TLS-terminating proxy"
        );
    }

    let signal = shutdown_signal();
    let source = StoreSource {
        db,
        writable,
        doc_cache: doc_cache.get(),
        auto_vacuum,
        attach,
    };
    let tls_files = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some(tls::TlsFiles {
            cert,
            key,
            client_ca: tls_client_ca,
        }),
        _ => None,
    };
    let revoke = Arc::new(tokio::sync::watch::Sender::new(()));
    let loaded_tls = match &tls_files {
        Some(files) => {
            let f = files.clone();
            let loaded = tokio::task::spawn_blocking(move || tls::load(&f))
                .await?
                .map_err(|e| anyhow::anyhow!("Failed to load TLS certificate/key: {e:#}"))?;
            let config = axum_server::tls_rustls::RustlsConfig::from_config(loaded.config.clone());
            Some((config, loaded))
        }
        None => None,
    };
    #[cfg(unix)]
    if let (Some(files), Some((config, loaded))) = (&tls_files, &loaded_tls) {
        tls::spawn_reload(
            files.clone(),
            config.clone(),
            loaded.client_anchors.clone(),
            revoke.clone(),
        );
    }

    let tls_config = loaded_tls.map(|(config, _)| config);
    let listener = std::net::TcpListener::bind(addr)
        .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
    listener.set_nonblocking(true)?;
    let local = listener.local_addr()?;
    let idle = store.clone();
    let startup = start_up(
        tokio::task::spawn_blocking(move || source.load()),
        store,
        ready.clone(),
        local,
        tls,
    );
    let handle = axum_server::Handle::new();
    let h = handle.clone();
    // The grace period is measured from the signal.
    let signalled_at = Arc::new(Mutex::new(None::<Instant>));
    let marker = signalled_at.clone();
    tokio::spawn(async move {
        signal.await;
        *marker.lock().unwrap() = Some(Instant::now());
        draining.store(true, Ordering::SeqCst);
        // A started attempt keeps running, holding the store lock.
        retries.abort();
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
                let acceptor = tls::RevocableAcceptor::new(acceptor, revoke);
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
    r?;

    if let Some(at) = at {
        // Blocking work can outlive its request; it holds the store lock until done,
        // and the runtime would wait for it without a limit.
        if at.elapsed() >= grace || before(Some(at + grace), idle.exclusive()).await.is_none() {
            eprintln!(
                "mq-db: running work did not finish within {}s; exiting",
                shutdown_timeout
            );
            std::process::exit(1);
        }
    }

    // Don't wait for the load; recovery is redone next start.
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
