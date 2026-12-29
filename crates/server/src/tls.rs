//! ShareCraft's own HTTPS (`SHARECRAFT_TLS`): the certificate it presents, chosen per connection
//! by [`Resolver`], and [`TlsListener`], which accepts TCP connections and hands finished TLS
//! connections to [`serve_bounded_until`](crate::http_server::serve_bounded_until).
//!
//! Each handshake runs in its own task under [`HANDSHAKE_TIMEOUT`], so a client that connects and
//! says nothing, or sends garbage, never holds up anyone else (ruling P2). Only HTTP/1.1 is
//! offered: the origin check reads the host from `Host`, which HTTP/2 does not send. The
//! `acme-tls/1` protocol is offered for Let's Encrypt's TLS-ALPN-01 challenge; such a connection
//! gets the challenge certificate and is closed after the handshake, never served.

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::limits::{Gate, HandshakePermit};
pub use crate::limits::{Limited, Limits};

/// How long a client has to finish the TLS handshake before its connection is closed.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The ALPN name of HTTP/1.1, the one application protocol served.
pub const HTTP_1_1: &[u8] = b"http/1.1";
/// The ALPN name of the TLS-ALPN-01 challenge (RFC 8737).
pub const ACME_TLS_1: &[u8] = b"acme-tls/1";
/// How many finished handshakes may wait for `serve_bounded` to take them.
const QUEUE: usize = 64;
/// Handshakes that did not complete are reported at most this often, as one count.
const FAILURE_REPORT_EVERY: Duration = Duration::from_secs(60);

/// Why a certificate could not be loaded or TLS set up. Messages name files, never their
/// contents.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read {}: {kind}", path.display())]
    Read {
        path: PathBuf,
        kind: std::io::ErrorKind,
    },
    #[error("{} holds no PEM certificate", .0.display())]
    NoCertificate(PathBuf),
    #[error("{} is not a readable PEM certificate file", .0.display())]
    BadCertificate(PathBuf),
    #[error("{} holds no PEM private key", .0.display())]
    NoKey(PathBuf),
    #[error("the private key in {} is not one ShareCraft can use", .0.display())]
    BadKey(PathBuf),
    #[error(
        "the private key in {} does not belong to the certificate in {}",
        key.display(),
        cert.display()
    )]
    KeyMismatch { cert: PathBuf, key: PathBuf },
    #[error("cannot set up TLS: {0}")]
    Setup(String),
}

/// The crypto provider of all of ShareCraft's TLS: ring (ruling P4).
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A certificate and key in use, with the certificate's expiry.
struct Installed {
    key: Arc<CertifiedKey>,
    expiry: Option<OffsetDateTime>,
}

/// The certificate served to everyone, replaceable while serving (a renewal swaps it in). Clones
/// share the slot.
#[derive(Clone, Default)]
pub struct CertSlot(Arc<RwLock<Option<Installed>>>);

impl CertSlot {
    /// An empty slot: handshakes are refused until a certificate is set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Serves `key` from the next handshake on.
    pub fn set(&self, key: Arc<CertifiedKey>) {
        let expiry = key
            .end_entity_cert()
            .ok()
            .and_then(|der| expiry_of(der.as_ref()));
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(Installed { key, expiry });
    }

    /// The certificate served now, if any.
    #[must_use]
    pub fn get(&self) -> Option<Arc<CertifiedKey>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|installed| Arc::clone(&installed.key))
    }

    /// When the certificate served now expires; `None` with none, or if its date is unreadable.
    #[must_use]
    pub fn expiry(&self) -> Option<OffsetDateTime> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|installed| installed.expiry)
    }
}

impl fmt::Debug for CertSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CertSlot")
            .field("expiry", &self.expiry())
            .finish_non_exhaustive()
    }
}

/// The `notAfter` date of the DER certificate `der`.
fn expiry_of(der: &[u8]) -> Option<OffsetDateTime> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    Some(cert.validity().not_after.to_datetime())
}

/// The `acme-tls/1` certificate while an ACME order is open. Clones share the slot.
#[derive(Clone, Default)]
pub struct ChallengeSlot(Arc<RwLock<Option<Arc<CertifiedKey>>>>);

impl ChallengeSlot {
    /// An empty slot: challenge handshakes are refused.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers challenge handshakes with `key`.
    pub fn set(&self, key: Arc<CertifiedKey>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(key);
    }

    /// Refuses challenge handshakes again.
    pub fn clear(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The challenge certificate, while one is set.
    #[must_use]
    pub fn get(&self) -> Option<Arc<CertifiedKey>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl fmt::Debug for ChallengeSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChallengeSlot")
            .field("open", &self.get().is_some())
            .finish()
    }
}

/// Chooses the certificate of each handshake: the challenge certificate for a client that offers
/// `acme-tls/1` as its only protocol (as RFC 8737 has the validator do), the current certificate
/// for everyone else; with none, the handshake is refused.
#[derive(Clone, Debug, Default)]
pub struct Resolver {
    pub cert: CertSlot,
    pub challenge: ChallengeSlot,
}

impl Resolver {
    /// A resolver with no certificate and no challenge yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if wants_challenge(hello.alpn()) {
            self.challenge.get()
        } else {
            self.cert.get()
        }
    }
}

/// Whether a client offering the ALPN list `alpn` is an ACME validator: it offers exactly
/// `acme-tls/1`.
fn wants_challenge<'a>(alpn: Option<impl Iterator<Item = &'a [u8]>>) -> bool {
    let Some(mut alpn) = alpn else {
        return false;
    };
    alpn.next() == Some(ACME_TLS_1) && alpn.next().is_none()
}

/// The TLS settings of the HTTPS listener: TLS 1.2 and 1.3 with ring's safe defaults, no client
/// certificates, certificates from `resolver`, ALPN `http/1.1` and `acme-tls/1` only.
///
/// # Errors
/// `Setup` if the provider supports no protocol version (it always does).
pub fn server_config(resolver: Arc<Resolver>) -> Result<Arc<ServerConfig>, TlsError> {
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::Setup(e.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    config.alpn_protocols = vec![HTTP_1_1.to_vec(), ACME_TLS_1.to_vec()];
    Ok(Arc::new(config))
}

/// The certificate chain in the PEM file `cert` (the server's certificate first) and the private
/// key in the PEM file `key`, checked to belong together.
///
/// # Errors
/// A [`TlsError`] naming the file that cannot be read or used; never its contents.
pub fn load_files(cert: &Path, key: &Path) -> Result<Arc<CertifiedKey>, TlsError> {
    let cert_pem = read(cert)?;
    let key_pem = read(key)?;
    from_pem(&cert_pem, &key_pem, cert, key)
}

/// The certificate chain in `cert_pem` and the private key in `key_pem`, checked to belong
/// together; errors name `cert` and `key` as the files they come from, never their contents.
///
/// # Errors
/// As [`load_files`], except for reading.
pub fn from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
    cert: &Path,
    key: &Path,
) -> Result<Arc<CertifiedKey>, TlsError> {
    let chain = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| TlsError::BadCertificate(cert.to_owned()))?;
    if chain.is_empty() {
        return Err(TlsError::NoCertificate(cert.to_owned()));
    }
    // The PEM parser's errors can quote a line of the file: only the file is named.
    let private = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| match e {
        rustls_pki_types::pem::Error::NoItemsFound => TlsError::NoKey(key.to_owned()),
        _ => TlsError::BadKey(key.to_owned()),
    })?;
    CertifiedKey::from_der(chain, private, &provider())
        .map(Arc::new)
        .map_err(|e| match e {
            rustls::Error::InconsistentKeys(_) => TlsError::KeyMismatch {
                cert: cert.to_owned(),
                key: key.to_owned(),
            },
            rustls::Error::InvalidCertificate(_) => TlsError::BadCertificate(cert.to_owned()),
            _ => TlsError::BadKey(key.to_owned()),
        })
}

/// The bytes of `path`.
fn read(path: &Path) -> Result<Vec<u8>, TlsError> {
    std::fs::read(path).map_err(|e| TlsError::Read {
        path: path.to_owned(),
        kind: e.kind(),
    })
}

/// The count of handshakes that did not complete (failed, timed out or closed), reported at most once every [`FAILURE_REPORT_EVERY`].
#[derive(Default)]
struct HandshakeFailures(Mutex<FailureCount>);

#[derive(Default)]
struct FailureCount {
    since_report: u64,
    last_report: Option<Instant>,
}

impl HandshakeFailures {
    /// Counts one failure at `now`; returns the count to report when a report is due.
    fn note(&self, now: Instant) -> Option<u64> {
        let mut count = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        count.since_report += 1;
        let due = count
            .last_report
            .is_none_or(|last| now.saturating_duration_since(last) >= FAILURE_REPORT_EVERY);
        if !due {
            return None;
        }
        count.last_report = Some(now);
        Some(std::mem::take(&mut count.since_report))
    }
}

/// The HTTPS listener: implements `axum::serve::Listener`, the trait
/// [`serve_bounded`](crate::http_server::serve_bounded) takes, yielding connections whose TLS
/// handshake has finished, with the client's address.
///
/// A background task accepts TCP connections and starts each handshake in a task of its own,
/// limited to [`HANDSHAKE_TIMEOUT`]; finished connections wait in a queue of 64 for `accept`.
/// The tasks stop when the listener is dropped.
///
/// Connections are taken under [`Limits`]: one over the handshakes in progress (everyone's or
/// its address's) or over its address's open connections is closed as soon as it is accepted,
/// and every connection is closed once it has moved no byte for the idle limit (see
/// [`crate::limits`]).
pub struct TlsListener {
    incoming: mpsc::Receiver<(Served, SocketAddr)>,
    local: Result<SocketAddr, std::io::ErrorKind>,
    acceptor: JoinHandle<()>,
}

/// A connection the HTTPS listener hands on: TLS over TCP, under its idle limit.
pub type Served = TlsStream<Limited<TcpStream>>;

impl TlsListener {
    /// Serves TLS with `config` on `tcp` under `limits`. Must be called within a Tokio runtime.
    #[must_use]
    pub fn new(tcp: TcpListener, config: Arc<ServerConfig>, limits: Limits) -> Self {
        let local = tcp.local_addr().map_err(|e| e.kind());
        let (queue, incoming) = mpsc::channel(QUEUE);
        let acceptor = tokio::spawn(accept_loop(
            tcp,
            TlsAcceptor::from(config),
            queue,
            Arc::new(HandshakeFailures::default()),
            Gate::new(limits),
        ));
        TlsListener {
            incoming,
            local,
            acceptor,
        }
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.acceptor.abort();
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = Served;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(connection) => connection,
            // The accepting task only stops when this listener is dropped.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.local.map_err(std::io::Error::from)
    }
}

/// Accepts TCP connections on `tcp` until `queue` closes, starting a handshake task for each
/// that `gate` admits; the others are closed at once.
async fn accept_loop(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    queue: mpsc::Sender<(Served, SocketAddr)>,
    failures: Arc<HandshakeFailures>,
    gate: Arc<Gate>,
) {
    loop {
        let (stream, peer) = match tcp.accept().await {
            Ok(connection) => connection,
            Err(e) if is_connection_error(&e) => continue,
            Err(e) => {
                // Out of file handles or similar: wait instead of spinning, as axum does.
                eprintln!("sharecraft-server: cannot accept an HTTPS connection: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if queue.is_closed() {
            return;
        }
        // Over a limit: the connection is closed as it is dropped.
        let Some(admitted) = gate.admit(peer.ip(), true) else {
            continue;
        };
        // The handshake is several small writes; don't let Nagle's algorithm delay them.
        let _ = stream.set_nodelay(true);
        let stream = Limited::new(stream, gate.limits().idle, admitted.connection);
        tokio::spawn(handshake(
            stream,
            admitted.handshake,
            peer,
            acceptor.clone(),
            queue.clone(),
            Arc::clone(&failures),
        ));
    }
}

/// An error about one connection only, after which accepting goes straight on.
pub(crate) fn is_connection_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// Runs the handshake of `stream` from `peer` under [`HANDSHAKE_TIMEOUT`] and queues the
/// connection for the HTTP server. A failed, closed or slow handshake closes the connection and is
/// counted; an `acme-tls/1` connection is closed once the handshake is done. `permit` holds the
/// handshake's place until it ends.
async fn handshake(
    stream: Limited<TcpStream>,
    permit: Option<HandshakePermit>,
    peer: SocketAddr,
    acceptor: TlsAcceptor,
    queue: mpsc::Sender<(Served, SocketAddr)>,
    failures: Arc<HandshakeFailures>,
) {
    let done = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await;
    drop(permit);
    match done {
        Ok(Ok(tls)) => {
            if tls.get_ref().1.alpn_protocol() == Some(ACME_TLS_1) {
                // The validator only needs the certificate: never HTTP on this connection.
                return;
            }
            // Fails only when the listener is gone; the connection is then dropped.
            let _ = queue.send((tls, peer)).await;
        }
        Ok(Err(_)) | Err(_) => {
            if let Some(count) = failures.note(Instant::now()) {
                eprintln!(
                    "sharecraft-server: {count} HTTPS connection(s) did not complete the TLS \
                     handshake since the last report (reported at most once a minute)"
                );
            }
        }
    }
}

/// Certificates made with `rcgen` for tests.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod test_pki {
    use std::path::PathBuf;

    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };
    use rustls_pki_types::CertificateDer;

    /// A test authority and a certificate for `name` it signed, written as PEM files.
    pub(crate) struct Pki {
        pub ca: CertificateDer<'static>,
        pub cert: PathBuf,
        pub key: PathBuf,
        pub dir: tempfile::TempDir,
    }

    pub(crate) fn make(name: &str) -> Pki {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "ShareCraft test authority");
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, leaf.pem()).unwrap();
        std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
        Pki {
            ca: ca.der().clone(),
            cert,
            key,
            dir,
        }
    }

    /// A self-signed certificate for `name`, as a challenge certificate stands in.
    pub(crate) fn self_signed(name: &str) -> std::sync::Arc<rustls::sign::CertifiedKey> {
        let made = rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
        let key = rustls_pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
        std::sync::Arc::new(
            rustls::sign::CertifiedKey::from_der(
                vec![made.cert.der().clone()],
                key,
                &super::provider(),
            )
            .unwrap(),
        )
    }

    /// A TLS client trusting `ca`, offering `alpn`.
    pub(crate) fn client(
        ca: Option<&CertificateDer<'static>>,
        alpn: &[&[u8]],
    ) -> tokio_rustls::TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        if let Some(ca) = ca {
            roots.add(ca.clone()).unwrap();
        }
        let mut config = rustls::ClientConfig::builder_with_provider(super::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        tokio_rustls::TlsConnector::from(std::sync::Arc::new(config))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use axum::serve::Listener as _;
    use rustls_pki_types::ServerName;

    #[test]
    fn load_files_reads_the_chain_and_its_expiry() {
        let pki = test_pki::make("localhost");
        let key = load_files(&pki.cert, &pki.key).unwrap();
        assert_eq!(key.cert.len(), 1);
        let slot = CertSlot::new();
        assert_eq!(slot.expiry(), None);
        slot.set(key);
        // rcgen's certificates run to 4096-01-01.
        let expiry = slot.expiry().unwrap();
        assert!(expiry > OffsetDateTime::now_utc());
    }

    #[test]
    fn load_files_names_the_file_never_its_contents() {
        let pki = test_pki::make("localhost");
        let other = test_pki::make("localhost");
        let garbled = pki.dir.path().join("garbled.pem");
        std::fs::write(
            &garbled,
            "-----BEGIN PRIVATE KEY-----\nsecret-line\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        let missing = pki.dir.path().join("missing.pem");
        let cases = [
            (&pki.cert, &missing, &missing),
            (&missing, &pki.key, &missing),
            (&pki.key, &pki.key, &pki.key),
            (&pki.cert, &pki.cert, &pki.cert),
            (&pki.cert, &garbled, &garbled),
            (&pki.cert, &other.key, &other.key),
        ];
        for (cert, key, named) in cases {
            let message = load_files(cert, key).unwrap_err().to_string();
            assert!(
                message.contains(&named.display().to_string()),
                "{message} does not name {}",
                named.display()
            );
            assert!(!message.contains("secret-line"), "{message}");
            assert!(!message.contains("BEGIN"), "{message}");
        }
        assert!(matches!(
            load_files(&pki.cert, &other.key),
            Err(TlsError::KeyMismatch { .. })
        ));
    }

    #[test]
    fn only_a_lone_acme_tls_1_asks_for_the_challenge() {
        let offer = |list: &[&'static [u8]]| wants_challenge(Some(list.iter().copied()));
        assert!(offer(&[ACME_TLS_1]));
        assert!(!offer(&[HTTP_1_1]));
        assert!(!offer(&[HTTP_1_1, ACME_TLS_1]));
        assert!(!offer(&[ACME_TLS_1, HTTP_1_1]));
        assert!(!offer(&[]));
        assert!(!wants_challenge(None::<std::iter::Empty<&[u8]>>));
    }

    #[test]
    fn failures_are_reported_at_most_once_a_minute() {
        let failures = HandshakeFailures::default();
        let start = Instant::now();
        assert_eq!(failures.note(start), Some(1));
        for _ in 0..5 {
            assert_eq!(failures.note(start + Duration::from_secs(10)), None);
        }
        assert_eq!(failures.note(start + Duration::from_secs(59)), None);
        assert_eq!(failures.note(start + Duration::from_secs(60)), Some(7));
        assert_eq!(failures.note(start + Duration::from_secs(61)), None);
    }

    /// A listener serving `resolver` on loopback, and its address.
    async fn listener(resolver: Resolver) -> (TlsListener, SocketAddr) {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let config = server_config(Arc::new(resolver)).unwrap();
        (TlsListener::new(tcp, config, Limits::SERVING), addr)
    }

    async fn connect(
        addr: SocketAddr,
        ca: Option<&CertificateDer<'static>>,
        alpn: &[&[u8]],
    ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(addr).await?;
        test_pki::client(ca, alpn)
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
    }

    #[tokio::test]
    async fn accepts_finished_handshakes_with_the_peer_address() {
        let pki = test_pki::make("localhost");
        let resolver = Resolver::new();
        resolver.cert.set(load_files(&pki.cert, &pki.key).unwrap());
        let (mut listener, addr) = listener(resolver).await;
        assert_eq!(listener.local_addr().unwrap(), addr);
        let client = connect(addr, Some(&pki.ca), &[b"h2", HTTP_1_1])
            .await
            .unwrap();
        assert_eq!(client.get_ref().1.alpn_protocol(), Some(HTTP_1_1));
        let (_stream, peer) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap();
        assert_eq!(peer, client.get_ref().0.local_addr().unwrap());
    }

    #[tokio::test]
    async fn no_certificate_refuses_the_handshake() {
        let (_listener, addr) = listener(Resolver::new()).await;
        assert!(connect(addr, None, &[HTTP_1_1]).await.is_err());
    }

    #[tokio::test]
    async fn the_challenge_certificate_goes_only_to_the_validator_and_is_never_served() {
        let pki = test_pki::make("localhost");
        let resolver = Resolver::new();
        resolver.cert.set(load_files(&pki.cert, &pki.key).unwrap());
        let challenge = test_pki::self_signed("localhost");
        let (mut listener, addr) = listener(resolver.clone()).await;

        // No order open: the validator's handshake is refused.
        let tcp = TcpStream::connect(addr).await.unwrap();
        let validator = acme_client(&challenge);
        assert!(
            validator
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .is_err()
        );

        resolver.challenge.set(Arc::clone(&challenge));
        let tcp = TcpStream::connect(addr).await.unwrap();
        let done = validator
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        assert_eq!(done.get_ref().1.alpn_protocol(), Some(ACME_TLS_1));
        let presented = done.get_ref().1.peer_certificates().unwrap();
        assert_eq!(presented[0], challenge.cert[0]);
        // Everyone else still gets the real certificate.
        connect(addr, Some(&pki.ca), &[HTTP_1_1]).await.unwrap();
        // ... and only that connection reaches axum.
        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap();
        assert_eq!(stream.get_ref().1.alpn_protocol(), Some(HTTP_1_1));
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
        resolver.challenge.clear();
        assert!(resolver.challenge.get().is_none());
    }

    /// A client offering only `acme-tls/1` and trusting exactly `challenge`.
    fn acme_client(challenge: &CertifiedKey) -> tokio_rustls::TlsConnector {
        test_pki::client(challenge.cert.first(), &[ACME_TLS_1])
    }
}
