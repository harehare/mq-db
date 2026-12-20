//! TLS server config, built from PEM files and rebuilt on SIGHUP.

use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use anyhow::Context as _;
use axum_server::accept::Accept;
use rustls::{RootCertStore, ServerConfig, crypto::aws_lc_rs, server::WebPkiClientVerifier};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, TrustAnchor, pem::PemObject};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
};

#[derive(Clone)]
pub(crate) struct TlsFiles {
    pub(crate) cert: PathBuf,
    pub(crate) key: PathBuf,
    /// When set, clients must present a certificate signed by one of these CAs.
    pub(crate) client_ca: Option<PathBuf>,
}

fn certs(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("invalid certificate in {}", path.display()))?;
    anyhow::ensure!(!certs.is_empty(), "no certificate in {}", path.display());
    Ok(certs)
}

/// The only private key in `path`; a second one makes the file ambiguous.
fn private_key(path: &Path) -> anyhow::Result<PrivateKeyDer<'static>> {
    let mut keys = PrivateKeyDer::pem_file_iter(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("invalid private key in {}", path.display()))?;
    anyhow::ensure!(
        keys.len() == 1,
        "expected one private key in {}, found {}",
        path.display(),
        keys.len()
    );
    Ok(keys.remove(0))
}

pub(crate) struct Loaded {
    pub(crate) config: Arc<ServerConfig>,
    /// Empty without `--tls-client-ca`.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) client_anchors: Vec<TrustAnchor<'static>>,
}

pub(crate) fn load(files: &TlsFiles) -> anyhow::Result<Loaded> {
    let chain = certs(&files.cert)?;
    // rustls only parses the leaf; a broken intermediate would fail clients later.
    // Parsed as trust anchors because a bundled root may be X.509 v1.
    for c in chain.iter().skip(1) {
        RootCertStore::empty()
            .add(c.clone())
            .with_context(|| format!("invalid certificate in {}", files.cert.display()))?;
    }

    let key = private_key(&files.key)?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let mut client_anchors = Vec::new();
    let builder = match &files.client_ca {
        Some(ca) => {
            let mut roots = RootCertStore::empty();

            for c in certs(ca)? {
                roots.add(c).context("invalid client CA certificate")?;
            }

            client_anchors = roots.roots.clone();
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .context("invalid client CA")?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let mut config = builder
        .with_single_cert(chain, key)
        .context("certificate and key do not match")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Loaded {
        config: Arc::new(config),
        client_anchors,
    })
}

/// Closes the connections accepted before a client CA was removed, so that
/// clients it signed lose access at once.
#[derive(Clone)]
pub(crate) struct RevocableAcceptor<A> {
    inner: A,
    revoke: Arc<watch::Sender<()>>,
}

impl<A> RevocableAcceptor<A> {
    pub(crate) fn new(inner: A, revoke: Arc<watch::Sender<()>>) -> Self {
        Self { inner, revoke }
    }
}

impl<I, S, A> Accept<I, S> for RevocableAcceptor<A>
where
    A: Accept<I, S>,
    A::Future: Send + 'static,
    A::Stream: Send + 'static,
    A::Service: Send + 'static,
{
    type Stream = Revocable<A::Stream>;
    type Service = A::Service;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        // Subscribed before the handshake reads the config, so none is missed.
        let mut revoked = self.revoke.subscribe();
        let accept = self.inner.accept(stream, service);
        Box::pin(async move {
            let (inner, service) = accept.await?;
            let revoked = Box::pin(async move {
                if revoked.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            });
            let stream = Revocable {
                inner,
                revoked,
                closed: false,
            };
            Ok((stream, service))
        })
    }
}

/// A connection that fails all I/O once revoked.
pub(crate) struct Revocable<S> {
    inner: S,
    revoked: Pin<Box<dyn Future<Output = ()> + Send>>,
    closed: bool,
}

impl<S> Revocable<S> {
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        self.closed = self.closed || self.revoked.as_mut().poll(cx).is_ready();

        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "client CA removed",
            ));
        }

        Ok(())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Revocable<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Revocable<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// On SIGHUP, reads the certificate, key and client CA again. Files that do not
/// pass the checks leave the working config in place.
#[cfg(unix)]
pub(crate) fn spawn_reload(
    files: TlsFiles,
    config: axum_server::tls_rustls::RustlsConfig,
    mut client_anchors: Vec<TrustAnchor<'static>>,
    revoke: Arc<watch::Sender<()>>,
) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut hup) = signal(SignalKind::hangup()) else {
        eprintln!("mq-db: cannot listen for SIGHUP; the TLS certificate will not be reloaded");
        return;
    };
    tokio::spawn(async move {
        while hup.recv().await.is_some() {
            let f = files.clone();

            match tokio::task::spawn_blocking(move || load(&f)).await {
                Ok(Ok(new)) => {
                    // New handshakes must see the new CAs before old connections close.
                    config.reload_from_config(new.config);
                    // Anchors, not bytes: renewing a CA with the same key removes nothing.
                    if client_anchors
                        .iter()
                        .any(|a| !new.client_anchors.contains(a))
                    {
                        revoke.send_replace(());
                        eprintln!("mq-db: a client CA was removed; closing open connections");
                    }
                    client_anchors = new.client_anchors;
                    eprintln!("mq-db: reloaded the TLS certificate");
                }
                Ok(Err(e)) => eprintln!("mq-db: keeping the previous TLS certificate: {e:#}"),
                Err(e) => eprintln!("mq-db: keeping the previous TLS certificate: {e}"),
            }
        }
    });
}
