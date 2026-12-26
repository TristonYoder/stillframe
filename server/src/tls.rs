//! Self-signed TLS for the TCP listener, speaking TLS and plain HTTP on one port.
//! Clients pin the SHA-256 of the certificate's `SubjectPublicKeyInfo`, so the key must outlive certificates.

use std::{
    future::Future,
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use axum::{serve::ListenerExt, Router};
use chrono::Datelike;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, PublicKeyData};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::TlsAcceptor;
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::{config::Config, util::sha256_hex, BRAND_NAME};

/// First byte of a TLS handshake record; no HTTP method starts with it.
const HANDSHAKE_RECORD: u8 = 0x16;
/// Time a new connection has to send its first byte and finish a handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Apple platforms refuse server certificates valid for longer than 825 days.
const VALID_DAYS: i64 = 824;
const RENEW_WITHIN_DAYS: i64 = 30;

pub struct Tls {
    /// Lowercase hex SHA-256 of the certificate's `SubjectPublicKeyInfo` DER.
    pub pin: String,
    pub config: Arc<ServerConfig>,
}

/// `None` when TLS is off or the server listens on a unix socket.
pub fn load(cfg: &Config) -> anyhow::Result<Option<Tls>> {
    if !cfg.tls || cfg.listen.is_some() {
        return Ok(None);
    }
    let (certs, key) = match (&cfg.tls_cert_file, &cfg.tls_key_file) {
        (Some(cert), Some(key)) => (read_certs(cert)?, read_key(key)?),
        (None, None) => generated(&cfg.data_dir.join("tls"))?,
        _ => anyhow::bail!("set both the TLS certificate file and the TLS key file, or neither"),
    };
    let leaf = certs.first().context("the TLS certificate file is empty")?;
    let (_, parsed) = X509Certificate::from_der(leaf).context("reading the TLS certificate")?;
    if !parsed.validity().is_valid() {
        tracing::warn!("the TLS certificate is not valid at the current time");
    }
    let pin = sha256_hex(parsed.public_key().raw);
    // ring keeps the build free of C toolchains; newer rustls deprecates it only for lacking
    // post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the TLS certificate and key do not work together")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    tracing::info!("TLS is on; server key pin (SHA-256): {pin}");
    Ok(Some(Tls {
        pin,
        config: Arc::new(config),
    }))
}

fn read_certs(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect)
        .with_context(|| format!("reading {}", path.display()))
}

fn read_key(path: &Path) -> anyhow::Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path).with_context(|| format!("reading {}", path.display()))
}

/// The server's own pair in `dir`. A damaged key is an error, never replaced: that would change the pin.
fn generated(dir: &Path) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let key_path = dir.join("key.pem");
    let cert_path = dir.join("cert.pem");

    match std::fs::metadata(&key_path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            anyhow::ensure!(
                mode & !0o600 == 0,
                "{} has mode {mode:o}, so others may be able to read it; run chmod 600 on it",
                key_path.display()
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_atomic(&key_path, &KeyPair::generate()?.serialize_pem(), 0o600)?;
            tracing::info!("generated a TLS key at {}", key_path.display());
        }
        Err(e) => return Err(e.into()),
    }
    let pem = std::fs::read_to_string(&key_path)
        .with_context(|| format!("reading {}", key_path.display()))?;
    let key = KeyPair::from_pem(&pem)
        .with_context(|| format!("{} is not a usable key", key_path.display()))?;

    let spki = key.subject_public_key_info();
    let renew_after = chrono::Utc::now().timestamp() + RENEW_WITHIN_DAYS * 86_400;
    let usable = read_certs(&cert_path).is_ok_and(|certs| {
        certs.first().is_some_and(|der| {
            X509Certificate::from_der(der).is_ok_and(|(_, c)| {
                c.public_key().raw == spki && c.validity().not_after.timestamp() > renew_after
            })
        })
    });
    if !usable {
        write_atomic(&cert_path, &issue(&key)?, 0o644)?;
        tracing::info!("issued a TLS certificate at {}", cert_path.display());
    }
    Ok((read_certs(&cert_path)?, read_key(&key_path)?))
}

/// A self-signed server certificate, as PEM.
fn issue(key: &KeyPair) -> anyhow::Result<String> {
    let mut params = CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])?;
    params
        .distinguished_name
        .push(DnType::CommonName, BRAND_NAME);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let day = |offset: i64| {
        let d = chrono::Utc::now() + chrono::Duration::days(offset);
        // Month and day are at most 31.
        rcgen::date_time_ymd(d.year(), d.month() as u8, d.day() as u8)
    };
    // Backdated a day for devices whose clocks run behind.
    params.not_before = day(-1);
    params.not_after = day(VALID_DAYS - 1);
    Ok(params.self_signed(key)?.pem())
}

/// Never leaves a partial file under `path`.
fn write_atomic(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    // The umask may have narrowed the mode.
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Serves the TCP listener: plain HTTP, plus TLS on the same port when `tls` is given.
pub async fn serve_tcp(
    listener: TcpListener,
    tls: Option<&Tls>,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    match tls {
        None => {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
        }
        Some(tls) => {
            // `tap_io` is what gives a custom listener `ConnectInfo<SocketAddr>`.
            let listener = DualListener::new(listener, tls.config.clone())?.tap_io(|_| {});
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// Accepts in the background so a slow handshake never holds up other connections.
struct DualListener {
    ready: mpsc::Receiver<(Box<dyn Stream>, SocketAddr)>,
    local: SocketAddr,
    accept: tokio::task::AbortHandle,
}

impl DualListener {
    fn new(listener: TcpListener, config: Arc<ServerConfig>) -> io::Result<Self> {
        let local = listener.local_addr()?;
        let acceptor = TlsAcceptor::from(config);
        let (send, ready) = mpsc::channel(64);
        let accept = tokio::spawn(async move {
            loop {
                let (stream, peer) = match listener.accept().await {
                    Ok(c) => c,
                    Err(e) => {
                        // Usually out of file descriptors: wait for some to close.
                        tracing::error!("accept failed: {e}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                let (acceptor, send) = (acceptor.clone(), send.clone());
                tokio::spawn(async move {
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, sniff(stream, acceptor)).await {
                        Ok(Ok(io)) => {
                            let _ = send.send((io, peer)).await;
                        }
                        Ok(Err(e)) => tracing::debug!("connection from {peer} dropped: {e}"),
                        Err(_) => tracing::debug!("connection from {peer} sent nothing in time"),
                    }
                });
            }
        })
        .abort_handle();
        Ok(Self {
            ready,
            local,
            accept,
        })
    }
}

async fn sniff(stream: TcpStream, tls: TlsAcceptor) -> io::Result<Box<dyn Stream>> {
    let mut first = [0u8];
    if stream.peek(&mut first).await? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(if first[0] == HANDSHAKE_RECORD {
        Box::new(tls.accept(stream).await?)
    } else {
        Box::new(stream)
    })
}

impl axum::serve::Listener for DualListener {
    type Io = Box<dyn Stream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(c) => c,
            // The accept task only ends when aborted.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}

impl Drop for DualListener {
    /// Closes the port as soon as graceful shutdown begins.
    fn drop(&mut self) {
        self.accept.abort();
    }
}
