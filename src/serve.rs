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
    middleware::{self},
    routing::{get, post},
};

use crate::{cli::*, open::*};

mod handlers;
pub(crate) mod keys;
mod security;

use self::{handlers::*, security::*};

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

/// Resolves on SIGTERM or SIGINT (Ctrl-C on Windows).
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub(crate) async fn run(args: ServeArgs) -> anyhow::Result<()> {
    let ServeArgs {
        db,
        host,
        port,
        timeout,
        max_concurrent_queries,
        max_intermediate_rows,
        rate_limit,
        shutdown_timeout,
        writable,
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
    // A writable server keeps the file open (and locked) so that every
    // change is flushed to it; a read-only one reads it once.
    let mut store = if writable {
        open_store(&db, true)?
    } else {
        load_store_for_queries(&db)?
    };
    if auto_vacuum {
        store.set_auto_vacuum(mq_db::AutoVacuum::enabled());
    }
    attach_all(&store, &attach)?;
    let store: SharedStore = Arc::new(std::sync::RwLock::new(store));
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
    });

    let metrics = Arc::new(mq_db::metrics::Metrics::new());
    let health = HealthState {
        metrics: metrics.clone(),
        writable,
        store: store.clone(),
        db: db.clone(),
        draining: Arc::new(AtomicBool::new(false)),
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
                .route("/version", get(serve_version))
                .route("/metrics", get(serve_metrics))
                .with_state(health),
        )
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
    let outcome = if let (Some(cert), Some(key)) = (tls_cert, tls_key) {
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to load TLS certificate/key: {}", e))?;
        let listener = std::net::TcpListener::bind(addr)
            .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
        listener.set_nonblocking(true)?;
        announce(listener.local_addr()?, true);
        let handle = axum_server::Handle::new();
        let h = handle.clone();
        // When shutdown began, so that "did the grace period run out"
        // is measured from the signal, not from server start.
        let signalled_at = Arc::new(Mutex::new(None::<Instant>));
        let marker = signalled_at.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            *marker.lock().unwrap() = Some(Instant::now());
            draining.store(true, Ordering::SeqCst);
            h.graceful_shutdown(Some(grace));
        });
        let r = axum_server::from_tcp_rustls(listener, tls_config)?
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .map_err(|e| anyhow::anyhow!("{}", e));
        let at = *signalled_at.lock().unwrap();
        r.map(|_| at.is_some_and(|t| t.elapsed() >= grace))
    } else {
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
        announce(listener.local_addr()?, tls);
        let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            draining.store(true, Ordering::SeqCst);
            let _ = signalled_tx.send(());
        });
        let serve = std::future::IntoFuture::into_future(serve);
        tokio::pin!(serve);
        tokio::select! {
            r = &mut serve => r.map(|_| false).map_err(|e| anyhow::anyhow!("{}", e)),
            _ = async {
                let _ = signalled_rx.await;
                tokio::time::sleep(grace).await;
            } => Ok(true),
        }
    };
    if outcome? {
        eprintln!(
            "mq-db: running requests did not finish within {}s; exiting",
            shutdown_timeout
        );
        std::process::exit(1);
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
