//! Listener, TLS setup and shared state.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use noelle_engine::Engine;
use rustls::ServerConfig as RustlsConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{error, info, warn};

use crate::session;

/// What the listener needs to accept sessions.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: IpAddr,
    pub port: u16,
    pub default_database: String,
    pub schema: Option<PathBuf>,
    pub schema_lenient: bool,
}

/// State shared by every connection.
pub(crate) struct Shared {
    pub tls: Arc<RustlsConfig>,
    pub engine: Engine,
}

/// Starts the listener. Runs until `Ctrl-C`.
pub async fn run(
    config: ServerConfig,
    certificate: (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>),
) -> anyhow::Result<()> {
    // rustls is built without a default feature-gated provider so the binary
    // keeps exactly one crypto backend.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let tls = Arc::new(tls_config(certificate)?);
    let engine = Engine::new();
    engine
        .catalog_mut()
        .ensure_database(&config.default_database);

    if let Some(path) = &config.schema {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read schema {}", path.display()))?;
        if config.schema_lenient {
            let report = engine.load_schema_lenient(&config.default_database, &source);
            for failure in report.failures.iter().take(200) {
                warn!(
                    object = failure.object.as_deref().unwrap_or("<batch>"),
                    line = failure.line,
                    number = failure.number,
                    message = %failure.message,
                    "schema object skipped"
                );
            }
            warn!(
                loaded = report.loaded,
                failed = report.failures.len(),
                "schema loaded leniently; unsupported objects were skipped"
            );
        } else {
            engine
                .load_schema(&config.default_database, &source)
                .with_context(|| format!("schema {} failed to load", path.display()))?;
        }
        let catalog = engine.catalog();
        let database = catalog.database(&config.default_database);
        info!(
            schema = %path.display(),
            tables = database.map_or(0, |database| database.tables.len()),
            views = database.map_or(0, |database| database.views.len()),
            routines = database.map_or(0, |database| database.routines.len()),
            triggers = database.map_or(0, |database| database.triggers.len()),
            "schema loaded"
        );
    }

    let shared = Arc::new(Shared { tls, engine });

    let address = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind {address}"))?;
    let local = listener.local_addr()?;
    info!(%local, database = %config.default_database, "noelle listening for TDS clients");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("shutdown signal received");
                return Ok(());
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        error!(%error, "accept failed");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    if let Err(error) = session::handle(stream, shared).await {
                        warn!(%peer, %error, "session closed with an error");
                    } else {
                        info!(%peer, "session closed");
                    }
                });
            }
        }
    }
}

fn tls_config(
    (certificates, key): (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>),
) -> anyhow::Result<RustlsConfig> {
    // TLS 1.2 only: TDS 7.x wraps the handshake in PRELOGIN packets, and TLS
    // 1.3 emits post-handshake session tickets outside that window.
    let mut config = RustlsConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .context("invalid TLS certificate or key")?;
    // TDS 8.0 strict clients start TLS before any TDS packet and offer this
    // ALPN token; 7.x clients ignore ALPN.
    config.alpn_protocols = vec![b"tds/8.0".to_vec()];
    Ok(config)
}

/// Generates the self-signed certificate used when no certificate is
/// configured. Clients in tests set `trustServerCertificate=true`, so the
/// identity does not need to chain to a public CA.
pub fn self_signed_certificate()
-> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let names = vec![
        "localhost".to_owned(),
        "noelle".to_owned(),
        "127.0.0.1".to_owned(),
    ];
    let certified = rcgen::generate_simple_self_signed(names)
        .context("failed to generate a self-signed certificate")?;
    let certificate = certified.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    Ok((vec![certificate], PrivateKeyDer::Pkcs8(key)))
}

/// Builds the acceptor once per listener.
#[must_use]
pub(crate) fn acceptor(tls: &Arc<RustlsConfig>) -> TlsAcceptor {
    TlsAcceptor::from(Arc::clone(tls))
}
