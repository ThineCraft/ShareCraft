// Denied, not forbidden: only the few modules and calls that say so allow unsafe code (Windows
// sign-in to a file server, free disk space, the settings file's access list, the service, the
// state folder's permissions, the installer's services and event source).
#![deny(unsafe_code)]
//! The ShareCraft session server: one room per open document, reached over WebSocket, and a
//! JSON API for signing in.
//!
//! Each room owns its document's ordered change log, commits changes in arrival order and
//! sends every committed change to everyone in the room. Accounts and sessions live in
//! PostgreSQL (see the `records` crate).

pub mod acme;
mod api;
mod auth;
mod blank_pdf;
mod blobs;
mod brand;
mod checkpoint;
pub mod cli;
pub mod config;
pub mod deployment;
pub mod disk;
pub mod editors;
mod entra;
mod events;
pub mod external;
pub mod fast_check;
mod file_room;
pub mod github;
mod github_commit;
mod github_queue;
mod github_switch;
pub mod graph;
pub mod graph_auth;
pub mod graph_directory;
pub mod graph_signin;
pub mod graph_source;
pub mod http_server;
pub mod icap;
pub mod install_windows;
pub mod libraries;
pub mod library_events;
pub mod limits;
mod links;
pub mod lists;
mod live_cancel;
mod live_presence;
mod live_room;
mod live_store;
mod looks;
mod members;
pub mod move_fence;
mod pace;
mod pdf_probe;
pub mod photos;
pub mod previews;
mod projection;
pub mod quickxor;
pub mod redirect;
mod room;
pub mod s3;
pub mod s3_sign;
pub mod s3_source;
pub mod s3_write;
pub mod s3_xml;
mod scan;
pub mod secret_provider;
pub mod secret_store;
pub mod secrets;
pub mod service_windows;
pub mod settings_file;
pub mod setup;
pub mod share;
pub mod share_login;
mod share_queue;
mod share_switch;
mod share_write;
pub mod sharepoint_hold;
mod sharepoint_live;
pub mod sharepoint_queue;
pub mod sharepoint_switch;
mod sharepoint_write;
pub mod sites;
pub mod source;
pub mod source_switch;
pub mod source_sync;
pub mod source_write;
pub mod standin_scanner;
mod sync;
mod sync_runs;
pub mod templates;
pub mod tls;
pub mod tree;
mod webhooks;
pub mod write_queue;
mod ws;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, LOCATION, REFERRER_POLICY,
    STRICT_TRANSPORT_SECURITY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use collab_core::ids::{DocId, NodeId};
use records::Db;
use revisions::{BlobStore, RevisionStore};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower_http::services::ServeDir;
use uuid::Uuid;

use config::TlsSetting;
use deployment::{Deployment, Front, Production, Refusal, SameOrigin};

/// This build's version: what `cargo xtask package` names it (`0.1.0-6a18271`, from
/// `SHARECRAFT_BUILD` at compile time), or the crate's version marked `-dev` for any other build.
pub const VERSION: &str = match option_env!("SHARECRAFT_BUILD") {
    Some(version) => version,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

pub use api::uploads::uploads_path;
pub use blobs::blobs_path;
pub use checkpoint::{Checkpointer, library_path};
pub use config::{Config, ConfigError};
pub use links::sweep_once;
pub use live_room::sweep_live_once;
pub use projection::{
    BlobReport, Report, UsageReport, rebuild, reconcile, reconcile_blobs, reconcile_usage,
};
pub use scan::scan_once;
pub use sharepoint_live::fail_live_stages_for_tests;
pub use source_sync::sync_once;
pub use source_sync::tick_once as source_tick_once;

use api::uploads::Uploads;
use auth::{MAX_ADDRESS_FAILURES, MAX_ADDRESS_STARTS, MAX_LINK_MISSES, PasswordChecks, Throttle};
use blobs::Blobs;
use checkpoint::Timing;
use editors::Editors;
use events::EventSink;
use file_room::FileLink;
use live_room::{LiveLink, LiveTiming};
use room::{RoomLink, Rooms, Storage};

/// Shared state of a running server.
#[derive(Clone)]
pub struct AppState {
    shared: Arc<Shared>,
}

struct Shared {
    config: Config,
    rooms: Arc<Rooms>,
    checkpointer: Arc<dyn Checkpointer>,
    blobs: Arc<Blobs>,
    /// The upload sessions' part files and running hashes.
    uploads: Arc<Uploads>,
    /// The malware scan worker's turns and the contents it is scanning.
    scanner: scan::Scanner,
    /// The turns for making thumbnails.
    thumbnailer: previews::Thumbnailer,
    db: Db,
    lists_cache: lists::cache::ListsCache,
    editors: Editors,
    events: EventSink,
    /// Failed sign-ins per email.
    throttle: Throttle,
    /// Failed sign-ins per client address.
    address_throttle: Throttle,
    start_throttle: Throttle,
    /// Unknown anyone-link tokens asked about per client address.
    link_throttle: Throttle,
    /// Failed webhook authentication, separately from anyone-link guesses.
    webhook_throttle: Throttle,
    /// The pacing of the sync interface, per device key.
    pacing: sync::Pacing,
    /// Webhook bodies being read or handled.
    webhook_turns: Arc<tokio::sync::Semaphore>,
    /// The password checks that may run at once.
    password_checks: PasswordChecks,
    next_conn: AtomicU64,
    /// Held for the whole of each tree change, so changes are judged and written one at a time.
    tree_lock: tokio::sync::Mutex<()>,
    /// Set when PostgreSQL's tree could not be brought back in step with Git after a change;
    /// tree changes are refused until a reconcile of the whole tree succeeds.
    tree_out_of_step: AtomicBool,
    /// Take-backs of refused tree changes that could not be written to Git yet; written before
    /// the reconcile that brings the tree back in step.
    tree_undos: std::sync::Mutex<Vec<tree::PendingUndo>>,
    /// Where the secrets connected libraries use are put, read and forgotten.
    secret_store: Arc<secret_store::SecretStore>,
    /// The client for the configured GitHub API address.
    github: Arc<github::GithubClient>,
    /// File-share reads and their operating-system seam.
    shares: Arc<share::Shares>,
    /// The connections made with stored file-server logins.
    share_logins: Arc<share_login::ShareLogins>,
    /// The S3 client: clients per endpoint and the usage meter.
    s3: Arc<s3::S3>,
    /// One Microsoft Graph client per recorded Microsoft 365 tenant.
    graphs: graph::Graphs,
    /// The administrator sign-ins waiting for Microsoft to send the browser back.
    pending_signins: graph_signin::PendingSignins,
    /// Microsoft's signing keys, for checking ID tokens.
    entra_keys: entra::EntraKeys,
    /// The sync worker's wakes, turns and back-off.
    sources: source_sync::Sources,
    /// The per-library event hub that live library pages watch.
    library_events: library_events::LibraryEvents,
    /// The write worker's wake and the blocked libraries it probes again.
    writes: source_write::SourceWrites,
    /// The wake of the holder that fetches every file of read-and-write SharePoint libraries.
    holder: sharepoint_hold::HolderWake,
    /// Held while a live room's Git history and a SharePoint file's held bytes are compared and
    /// brought in step (see [`sharepoint_live`]).
    live_aligns: tokio::sync::Mutex<()>,
    /// Per read-and-write SharePoint library, held shared while a live room on a file of it is
    /// being opened (from reading where the file saves to until the room is registered), and
    /// exclusively while the library is switched to read-only, so no room opens in between.
    library_gates:
        std::sync::Mutex<std::collections::HashMap<NodeId, Arc<tokio::sync::RwLock<()>>>>,
    /// What the free-disk check is told the data folder's disk has, instead of asking it. For
    /// tests.
    free_bytes_for_tests: std::sync::Mutex<Option<u64>>,
    /// The progress of getting a certificate with `SHARECRAFT_TLS=acme`, which the ACME task
    /// writes.
    acme_status: Arc<std::sync::RwLock<acme::HttpsStatus>>,
    /// The certificate served with ShareCraft's own HTTPS, once the listener is up.
    https_cert: std::sync::OnceLock<tls::CertSlot>,
}

impl AppState {
    /// State for a server with no rooms open yet, loading and saving documents through
    /// `checkpointer`, their bytes in the content store `blobs`, and keeping accounts and
    /// sessions in `db`. The secret key is opened (or made) in `config.data_dir`, and the
    /// GitHub client is set up for `config.github_api`.
    ///
    /// # Errors
    /// If the secret key file cannot be read or made, or the GitHub client cannot be set up.
    pub fn new(
        config: Config,
        checkpointer: Arc<dyn Checkpointer>,
        blobs: BlobStore,
        db: Db,
    ) -> std::io::Result<Self> {
        let editors_dir = config.editors_dir.clone();
        let uploads_dir = uploads_path(&config.data_dir);
        let secrets = secrets::SecretBox::open_or_create(&config.data_dir)
            .map_err(|e| std::io::Error::other(format!("cannot open the secret key: {e}")))?;
        let github = github::GithubClient::new(&config.github_api)
            .map_err(|e| std::io::Error::other(format!("cannot set up the GitHub client: {e}")))?;
        let s3 = s3::S3::new(config.s3_plain_loopback);
        let graphs = graph::Graphs::new().map_err(|e| {
            std::io::Error::other(format!("cannot set up the Microsoft Graph client: {e}"))
        })?;
        let mut secret_store = secret_store::SecretStore::local(secrets);
        if let Some(settings) = &config.secret_provider {
            let provider =
                secret_provider::SecretProvider::new(settings).map_err(std::io::Error::other)?;
            secret_store = secret_store.with_provider(provider);
        }
        let library_events = library_events::LibraryEvents::default();
        let acme_status = Arc::new(std::sync::RwLock::new(acme::HttpsStatus::new(https_mode(
            &config.tls,
        ))));
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                rooms: Arc::new(Rooms::default()),
                checkpointer,
                blobs: Arc::new(Blobs::new(blobs)),
                uploads: Arc::new(Uploads::new(uploads_dir)),
                scanner: scan::Scanner::default(),
                thumbnailer: previews::Thumbnailer::default(),
                events: EventSink::start(db.clone(), library_events.clone()),
                editors: Editors::load(&editors_dir),
                db,
                lists_cache: lists::cache::ListsCache::default(),
                throttle: Throttle::default(),
                address_throttle: Throttle::new(MAX_ADDRESS_FAILURES),
                start_throttle: Throttle::new(MAX_ADDRESS_STARTS),
                link_throttle: Throttle::new(MAX_LINK_MISSES),
                webhook_throttle: Throttle::new(MAX_LINK_MISSES),
                pacing: sync::Pacing::default(),
                webhook_turns: Arc::new(tokio::sync::Semaphore::new(webhooks::MAX_IN_FLIGHT)),
                password_checks: PasswordChecks::default(),
                next_conn: AtomicU64::new(1),
                tree_lock: tokio::sync::Mutex::new(()),
                tree_out_of_step: AtomicBool::new(false),
                tree_undos: std::sync::Mutex::new(Vec::new()),
                secret_store: Arc::new(secret_store),
                github: Arc::new(github),
                shares: Arc::new(share::Shares::default()),
                share_logins: Arc::new(share_login::ShareLogins::default()),
                s3: Arc::new(s3),
                graphs,
                pending_signins: graph_signin::PendingSignins::default(),
                entra_keys: entra::EntraKeys::default(),
                sources: source_sync::Sources::default(),
                library_events,
                writes: source_write::SourceWrites::default(),
                holder: sharepoint_hold::HolderWake::default(),
                live_aligns: tokio::sync::Mutex::new(()),
                library_gates: std::sync::Mutex::new(std::collections::HashMap::new()),
                free_bytes_for_tests: std::sync::Mutex::new(None),
                acme_status,
                https_cert: std::sync::OnceLock::new(),
            }),
        })
    }

    /// What the Admin centre shows about ShareCraft's own HTTPS: the mode, and with a certificate
    /// served its expiry; with `SHARECRAFT_TLS=acme` also the last attempt to get one and why it
    /// failed.
    #[must_use]
    pub fn https_status(&self) -> acme::HttpsStatus {
        let acme = self
            .shared
            .acme_status
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        https_status_of(&self.shared.config.tls, &acme, self.shared.https_cert.get())
    }

    /// The sync worker of connected libraries: [`source_sync::Sources::wake`] asks it to sync a
    /// library at once.
    #[must_use]
    pub fn sources(&self) -> &source_sync::Sources {
        &self.shared.sources
    }

    /// The hub of library events: [`library_events::LibraryEvents::watch`] listens to a library.
    #[must_use]
    pub fn library_events(&self) -> &library_events::LibraryEvents {
        &self.shared.library_events
    }

    /// The write worker of read-and-write libraries: [`source_write::SourceWrites::wake`] asks it
    /// to look for due writes at once.
    #[must_use]
    pub fn writes(&self) -> &source_write::SourceWrites {
        &self.shared.writes
    }

    /// The holder of read-and-write SharePoint libraries:
    /// [`sharepoint_hold::HolderWake::wake`] asks it to fetch their unheld files at once.
    #[must_use]
    pub fn holder(&self) -> &sharepoint_hold::HolderWake {
        &self.shared.holder
    }

    /// Where the secrets of connected libraries are put, read and forgotten.
    #[must_use]
    pub fn secret_store(&self) -> &secret_store::SecretStore {
        &self.shared.secret_store
    }

    /// The client for the configured GitHub API address.
    #[must_use]
    pub fn github(&self) -> &github::GithubClient {
        &self.shared.github
    }

    /// File-share reads and their operating-system seam.
    #[must_use]
    pub fn shares(&self) -> &share::Shares {
        &self.shared.shares
    }

    /// The connections made with stored file-server logins.
    #[must_use]
    pub fn share_logins(&self) -> &share_login::ShareLogins {
        &self.shared.share_logins
    }

    /// The S3 client: clients per endpoint and the usage meter.
    #[must_use]
    pub fn s3(&self) -> &s3::S3 {
        &self.shared.s3
    }

    /// One Microsoft Graph client per recorded Microsoft 365 tenant.
    #[must_use]
    pub fn graphs(&self) -> &graph::Graphs {
        &self.shared.graphs
    }

    /// The administrator sign-ins waiting for Microsoft to send the browser back (D118).
    pub(crate) fn pending_signins(&self) -> &graph_signin::PendingSignins {
        &self.shared.pending_signins
    }

    /// Microsoft's signing keys, for checking ID tokens.
    pub(crate) fn entra_keys(&self) -> &entra::EntraKeys {
        &self.shared.entra_keys
    }

    /// The settings the server runs with.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.shared.config
    }

    /// How the server is reached: development or production mode.
    #[must_use]
    pub fn deployment(&self) -> &Deployment {
        &self.shared.config.deployment
    }

    /// The database of accounts, sessions and access grants.
    #[must_use]
    pub fn db(&self) -> &Db {
        &self.shared.db
    }

    pub(crate) fn lists_cache(&self) -> &lists::cache::ListsCache {
        &self.shared.lists_cache
    }

    /// Cache-fill counters used by list integration tests.
    #[doc(hidden)]
    #[must_use]
    pub fn list_cache_stats_for_tests(&self) -> lists::cache::ListsCacheStats {
        self.shared.lists_cache.stats()
    }

    /// Reads one generated map through the production cache, for integration tests.
    #[doc(hidden)]
    pub async fn list_map_for_tests(
        &self,
        list: Uuid,
    ) -> Result<Arc<records::ListMap>, lists::ListError> {
        self.shared.lists_cache.map(&self.shared.db, list).await
    }

    /// Reports whether one list has map and view cache entries, for integration tests.
    #[doc(hidden)]
    pub async fn list_cache_entries_for_tests(&self, list: Uuid) -> (bool, bool) {
        self.shared.lists_cache.entries_for_tests(list).await
    }

    /// The editors installed when the server started.
    #[must_use]
    pub fn editors(&self) -> &Editors {
        &self.shared.editors
    }

    fn checkpointer(&self) -> &Arc<dyn Checkpointer> {
        &self.shared.checkpointer
    }

    fn blobs(&self) -> &Arc<Blobs> {
        &self.shared.blobs
    }

    /// The lock a SharePoint file's live history is brought in step with its held bytes under.
    fn live_aligns(&self) -> &tokio::sync::Mutex<()> {
        &self.shared.live_aligns
    }

    /// The gate a live room's opening and a switch to read-only of `library` take (see
    /// [`Shared::library_gates`]).
    fn library_gate(&self, library: NodeId) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(
            self.shared
                .library_gates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(library)
                .or_default(),
        )
    }

    /// Holds `library`'s gate as a live room being opened does, until the answer is dropped
    /// (tests only).
    #[doc(hidden)]
    pub async fn open_room_gate_for_tests(
        &self,
        library: NodeId,
    ) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.library_gate(library).read_owned().await
    }

    fn uploads(&self) -> &Arc<Uploads> {
        &self.shared.uploads
    }

    fn scanner(&self) -> &scan::Scanner {
        &self.shared.scanner
    }

    fn thumbnailer(&self) -> &previews::Thumbnailer {
        &self.shared.thumbnailer
    }

    /// Takes every turn for making thumbnails until the answer is dropped, as long-running
    /// decodes would. For tests.
    #[doc(hidden)]
    pub async fn hold_thumbnail_turns(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.shared.thumbnailer.hold_turns().await
    }

    /// Sets how long a thumbnail request waits for a turn. For tests.
    #[doc(hidden)]
    pub fn set_thumbnail_wait(&self, wait: std::time::Duration) {
        self.shared.thumbnailer.set_wait(wait);
    }

    fn events(&self) -> &EventSink {
        &self.shared.events
    }

    pub(crate) fn pacing(&self) -> &sync::Pacing {
        &self.shared.pacing
    }

    fn throttle(&self) -> &Throttle {
        &self.shared.throttle
    }

    fn address_throttle(&self) -> &Throttle {
        &self.shared.address_throttle
    }

    /// Counts the Microsoft sign-ins each address starts, not its failures.
    fn start_throttle(&self) -> &Throttle {
        &self.shared.start_throttle
    }

    fn link_throttle(&self) -> &Throttle {
        &self.shared.link_throttle
    }

    fn webhook_throttle(&self) -> &Throttle {
        &self.shared.webhook_throttle
    }

    fn webhook_turn(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.shared.webhook_turns)
            .try_acquire_owned()
            .ok()
    }

    fn password_checks(&self) -> &PasswordChecks {
        &self.shared.password_checks
    }

    /// Takes every password-check turn until the answer is dropped, as a flood of sign-ins
    /// would. For tests.
    #[doc(hidden)]
    pub async fn hold_password_checks(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.shared.password_checks.hold_all().await
    }

    /// Sets how long a sign-in waits for a password-check turn. For tests.
    #[doc(hidden)]
    pub fn set_password_wait(&self, wait: std::time::Duration) {
        self.shared.password_checks.set_wait(wait);
    }

    fn rooms(&self) -> &Rooms {
        &self.shared.rooms
    }

    fn tree_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.shared.tree_lock
    }

    fn tree_out_of_step(&self) -> &AtomicBool {
        &self.shared.tree_out_of_step
    }

    fn tree_undos(&self) -> &std::sync::Mutex<Vec<tree::PendingUndo>> {
        &self.shared.tree_undos
    }

    fn next_conn(&self) -> u64 {
        self.shared.next_conn.fetch_add(1, Ordering::Relaxed)
    }

    /// The command channel of `doc`'s room, opening it if needed; `name` is the document's
    /// name, which a newly opened room stores its checkpoints under.
    fn open_room(&self, doc: DocId, name: String) -> RoomLink {
        let config = &self.shared.config;
        let timing = Timing {
            idle: config.checkpoint_idle,
            max: config.checkpoint_max,
        };
        self.shared.rooms.open(
            doc,
            name,
            Storage {
                store: Arc::clone(&self.shared.checkpointer),
                blobs: Arc::clone(&self.shared.blobs),
                db: Some(self.shared.db.clone()),
                events: self.shared.events.clone(),
            },
            timing,
            config.room_grace,
        )
    }

    /// The command channel of `doc`'s file session, opening it if needed; `name` is the
    /// document's name, which a newly opened session stores revisions under. A session opened
    /// for a file that saves to a bucket or to SharePoint (see [`source_write::saves_to`])
    /// saves through the [`source_write::ExternalCheckpointer`], with no content claims and no
    /// site usage; any other through Git.
    fn open_file_room(&self, doc: DocId, name: String, saves: source_write::SavesTo) -> FileLink {
        let git = Arc::clone(&self.shared.checkpointer);
        let (store, db): (Arc<dyn Checkpointer>, _) = if saves.external() {
            (
                Arc::new(source_write::ExternalCheckpointer::new(self.clone(), git)),
                None,
            )
        } else {
            (git, Some(self.shared.db.clone()))
        };
        self.shared.rooms.open_file(
            doc,
            name,
            Storage {
                store,
                blobs: Arc::clone(&self.shared.blobs),
                db,
                events: self.shared.events.clone(),
            },
            self.shared.config.room_grace,
        )
    }

    /// The command channel of `doc`'s live room, opening it if needed. A room of a file that
    /// saves to SharePoint or GitHub also stages each checkpoint for its library's queue (see
    /// [`sharepoint_live::LiveStager`]).
    fn open_live_room(&self, doc: DocId, saves: source_write::SavesTo) -> LiveLink {
        self.shared.rooms.open_live(
            doc,
            live_store::LiveDb {
                db: self.shared.db.clone(),
                store: Arc::clone(&self.shared.checkpointer),
                blobs: Arc::clone(&self.shared.blobs),
                stage: ws::staged_kind(saves)
                    .map(|kind| sharepoint_live::LiveStager::new(self.clone(), kind)),
            },
            self.shared.events.clone(),
            LiveTiming {
                heartbeat: self.shared.config.live_heartbeat,
                misses: protocol::live::EXPIRY_MISSES,
                checkpoint_quiet: self.shared.config.live_checkpoint_quiet,
                checkpoint_wait: self.shared.config.live_checkpoint_wait,
                ticket_lifetime: self.shared.config.live_ticket_lifetime,
                limits: self.shared.config.live_limits,
            },
        )
    }
}

/// The HTTP routes:
/// - `GET /healthz` answers `ok`;
/// - `POST /api/session` signs in, `DELETE /api/session` signs out, `GET /api/me` names the
///   signed-in account;
/// - `GET /ws/docs/{doc_id}` opens a document session for a signed-in person with a role on
///   the document;
/// - `GET /api/docs/{id}/events` lists a document's latest events, for its owners;
/// - `/api/sites` and `/api/nodes/{id}…` list and change the content tree and who may access
///   each node (see the `api` module);
/// - `GET /api/editors` lists the installed editors, and `GET /editors/{id}/*` serves an
///   installed editor's files, for a signed-in caller;
/// - `GET /l/{token}` is a sharing link's landing page, and `/api/l/{token}…` what it reaches
///   (see the `links` module);
/// - `POST /hooks/github/{library}` takes GitHub's webhook deliveries for a connected library
///   (see the `webhooks` module); it is outside `/api`, as GitHub sends no `Origin`;
/// - anything else is a static file from `web_dir`.
///
/// Every request first passes [`source`], which works out where it came from and, in production
/// mode, refuses what did not come through a trusted proxy over HTTPS. Every response it lets
/// through carries the security headers (see [`security_headers`]); `/api` answers are never
/// cached, and nothing under `/l/` or `/api/l/` is cached or sent as a referrer.
pub fn router(state: AppState) -> Router {
    // A `<file>.gz` copy beside a file, which `cargo xtask web` writes for the WebAssembly, goes
    // to browsers that accept gzip; the answer keeps the file's own type.
    let files = Router::new()
        .fallback_service(ServeDir::new(&state.config().web_dir).precompressed_gzip())
        .layer(middleware::from_fn(no_cache));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .nest(
            "/api",
            api::router().layer(middleware::from_fn_with_state(
                state.clone(),
                library_events::announce_changes,
            )),
        )
        .route("/ws/docs/{doc_id}", get(ws::upgrade))
        .route("/l/{token}", get(links::page))
        .route("/connect-device", get(connect_device_page))
        .route(
            "/hooks/github/{library}",
            post(webhooks::github).layer(DefaultBodyLimit::max(webhooks::MAX_BODY)),
        )
        .merge(editors::router(state.clone()))
        .fallback_service(files)
        .layer(middleware::from_fn(links::link_headers))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), source))
        .with_state(state)
}

/// `GET /connect-device`: the page where a signed-in person allows DriveCraft on a PC
/// (`connect-device.html` from the web folder). It is the address `GET /api/sync/v1/server`
/// names. Its address holds DriveCraft's challenge and state, so it is never cached or sent on
/// as a referrer. Changes nothing: only the Allow button there makes a code.
async fn connect_device_page(State(state): State<AppState>) -> Response {
    let path = state.config().web_dir.join("connect-device.html");
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => (
            [
                (CONTENT_TYPE, "text/html; charset=utf-8"),
                (CACHE_CONTROL, "no-store"),
                (REFERRER_POLICY, "no-referrer"),
            ],
            bytes,
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Works out where a request came from ([`deployment::Source`]) and whether it passes the origin
/// check ([`SameOrigin`]), and stores both in the request for the routes and guards.
///
/// In production mode it answers itself, before any route, for a request that did not come
/// from a trusted proxy (`403`, except `GET /healthz` from loopback) and for one the proxy
/// received over plain HTTP: a page `GET` or `HEAD` is redirected (`308`) to the public
/// address, anything else is `403 https_required`. With ShareCraft's own HTTPS there is no
/// proxy: every connection is accepted and counts as HTTPS, from the connecting address.
async fn source(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let deployment = state.deployment();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let health = request.method() == Method::GET && request.uri().path() == "/healthz";
    let source = match deployment.source_of(peer, request.headers(), health) {
        Ok(source) => source,
        Err(Refusal::Untrusted) => return untrusted_answer(),
    };
    if let Some(production) = deployment.production()
        && !source.https
        && !health
    {
        return plain_http_answer(production, &request);
    }
    let same_origin = deployment.same_origin(request.headers(), &source);
    let link_lookup = request.uri().path().starts_with("/api/l/");
    let hook = request.uri().path().starts_with("/hooks/");
    let address = auth::Throttle::address_key(source.client_ip);
    request.extensions_mut().insert(SameOrigin(same_origin));
    request.extensions_mut().insert(source);
    if !link_lookup && !hook {
        return next.run(request).await;
    }
    if link_lookup {
        // Anyone-link throttling remains address-only and independent of webhooks.
        let throttle = state.link_throttle();
        if throttle.blocked(&address, std::time::Instant::now()) {
            return throttled(deployment.production().map(|p| p.hsts_seconds));
        }
        let response = next.run(request).await;
        if response.status() == StatusCode::NOT_FOUND {
            throttle.note_failure(&address, std::time::Instant::now());
        }
        return response;
    }

    // Existing libraries have a bucket per address and library. Malformed and unknown library
    // addresses share a separate address-only webhook bucket. A database failure is left for
    // the handler to answer and is not counted as an authentication failure.
    let id = request
        .uri()
        .path()
        .strip_prefix("/hooks/github/")
        .and_then(|id| Uuid::parse_str(id).ok())
        .map(NodeId);
    let key = match id {
        Some(library) => match state.db().source_of(library).await {
            Ok(Some(_)) => Some(format!("library:{address}:{}", library.0)),
            Ok(None) => Some(format!("unknown:{address}")),
            Err(_) => None,
        },
        None => Some(format!("unknown:{address}")),
    };
    let throttle = state.webhook_throttle();
    if key
        .as_deref()
        .is_some_and(|key| throttle.blocked(key, std::time::Instant::now()))
    {
        return throttled(deployment.production().map(|p| p.hsts_seconds));
    }
    let response = next.run(request).await;
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
    ) && let Some(key) = key
    {
        throttle.note_failure(&key, std::time::Instant::now());
    }
    response
}

/// A throttled answer with the same security and privacy headers as other early answers.
fn throttled(hsts_seconds: Option<u64>) -> Response {
    let mut refused = api::ApiError::TooManyAttempts.into_response();
    let headers = refused.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    add_headers(headers, hsts_seconds);
    refused
}

/// The answer to a request that did not come from a trusted proxy, in production mode. It
/// carries no HSTS: it never came over HTTPS.
fn untrusted_answer() -> Response {
    (
        StatusCode::FORBIDDEN,
        [
            (CONTENT_TYPE, "text/plain; charset=utf-8"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        "This ShareCraft server answers only through its reverse proxy, at its public address.\n",
    )
        .into_response()
}

/// The answer to a request the proxy received over plain HTTP: pages are redirected to the same
/// path at the public address, everything else is refused.
fn plain_http_answer(production: &Production, request: &Request) -> Response {
    let path = request.uri().path();
    let page = matches!(*request.method(), Method::GET | Method::HEAD)
        && !path.starts_with("/api/")
        && !path.starts_with("/ws/");
    let mut response = if page {
        let target = request.uri().path_and_query().map_or("/", |pq| pq.as_str());
        let location = format!("{}{target}", production.public.origin());
        match HeaderValue::from_str(&location) {
            Ok(location) => {
                (StatusCode::PERMANENT_REDIRECT, [(LOCATION, location)]).into_response()
            }
            Err(_) => api::ApiError::HttpsRequired.into_response(),
        }
    } else {
        api::ApiError::HttpsRequired.into_response()
    };
    add_security_headers(response.headers_mut(), production.hsts_seconds);
    response
}

/// What a page may load: its own files only, no inline script or style, and WebAssembly. It may
/// frame its own pages (the frame page embeds an editor) and is framed by none.
const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; frame-src 'self'; frame-ancestors 'none'";

/// Makes browsers ask again before using a static file, so an upgrade never runs a stale script.
async fn no_cache(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Adds the security headers to every response: pages, API, WebSocket handshake and errors.
/// Each is added only where the answer does not carry its own: an editor's
/// Content-Security-Policy, a download's sandbox and a link page's `no-referrer` stay.
/// In production mode it also adds `Strict-Transport-Security`.
async fn security_headers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let hsts = state.deployment().production().map(|p| p.hsts_seconds);
    add_headers(response.headers_mut(), hsts);
    response
}

/// The security headers of a production answer made before the routes.
fn add_security_headers(headers: &mut HeaderMap, hsts_seconds: u64) {
    add_headers(headers, Some(hsts_seconds));
}

/// Adds the security headers `headers` lacks, and HSTS with `hsts_seconds` when given.
fn add_headers(headers: &mut HeaderMap, hsts_seconds: Option<u64>) {
    if let Some(seconds) = hsts_seconds
        && let Ok(value) = HeaderValue::from_str(&format!("max-age={seconds}"))
    {
        headers.insert(STRICT_TRANSPORT_SECURITY, value);
    }
    for (name, value) in [
        (CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY_VALUE),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (REFERRER_POLICY, "same-origin"),
    ] {
        if !headers.contains_key(&name) {
            headers.insert(name, HeaderValue::from_static(value));
        }
    }
}

/// How long requests in progress have to finish once a shutdown is asked for; serving ends after
/// this whether or not they have.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Serves `config` on `listener` until the process ends: in development mode checks that the
/// listener is on a loopback address, makes the server's state with [`prepare`], prints the
/// address it listens on and its mode, then accepts connections.
///
/// With ShareCraft's own HTTPS (`SHARECRAFT_TLS`) the certificate files are read before the
/// database is touched, so a bad file stops start-up at once; the listener then speaks only
/// TLS, and the redirect listener is started beside it (see [`serve_state`]).
///
/// # Errors
/// Returns an error if, in development mode, the listener is not on a loopback address, if the
/// HTTPS settings cannot be used (see [`serve_state`]), if [`prepare`] fails, or if accepting
/// connections fails.
pub async fn serve(config: Config, listener: TcpListener) -> std::io::Result<()> {
    serve_until(config, listener, std::future::pending()).await
}

/// [`serve`] until `shutdown` resolves: no more connections are then accepted, on the listener
/// or the HTTPS redirect, requests in progress get [`SHUTDOWN_GRACE`] to finish, and the
/// background workers stop as serving ends.
///
/// `shutdown` is watched once the server accepts connections; if it has resolved by then,
/// serving ends at once.
///
/// # Errors
/// As [`serve`].
pub async fn serve_until(
    config: Config,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_announced(config, listener, || {}, shutdown).await
}

/// [`serve_until`], calling `ready` once the server is prepared and about to accept connections.
pub(crate) async fn serve_announced(
    config: Config,
    listener: TcpListener,
    ready: impl FnOnce(),
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let addr = listener.local_addr()?;
    require_loopback(&config.deployment, addr)?;
    let https = own_https_checked(&config)?;
    let https_by = match config.tls {
        TlsSetting::Off => "",
        TlsSetting::Acme(_) => " (acme)",
        TlsSetting::Files { .. } => " (files)",
    };
    let state = prepare(config).await?;
    match state.deployment().production() {
        None => {
            println!("ShareCraft {VERSION} listening on http://{addr}");
            println!("WARNING: development mode, local connections only");
        }
        Some(production) => {
            println!("ShareCraft {VERSION} listening on {addr}");
            match &production.front {
                Front::Proxies(proxies) => println!(
                    "Production mode: public address {}, trusted proxies {proxies}",
                    production.public
                ),
                Front::OwnTls => println!(
                    "Production mode: public address {}, HTTPS by ShareCraft{https_by}",
                    production.public
                ),
            }
        }
    }
    ready();
    serve_with(state, listener, https, shutdown).await
}

/// The state of a server about to accept connections, storing documents in the library
/// repository under `config.data_dir` (see [`library_path`]), their bytes in the content store
/// there (see [`blobs_path`]), and records in the database at `config.database_url`, whose
/// schema it brings up to date first. It moves tree records written before the sub-folders
/// into them (see [`tree::move_records`]), reconciles the content tree in the database with Git
/// (see [`tree::reconcile`]), adopts documents recorded before the tree (see
/// [`tree::adopt_flat_documents`]), reconciles the revisions recorded in the database with Git
/// (see [`reconcile`]), repairs list definitions, structures and item rows from Git (see
/// [`lists::reconcile::reconcile`]), rebuilds the content rows from Git when a flag asks for it (see
/// [`reconcile_blobs`]), drops interrupted quota reservations and rebuilds the sites' usage
/// when a flag asks for it (see [`reconcile_usage`]), and prints one line with the counts of
/// each.
///
/// # Errors
/// Returns an error if the database cannot be reached or migrated, if the library repository
/// or the content store cannot be opened, created or listed, or if the tree cannot be moved or
/// read or the adoption fails (a missing administrator is only reported: the documents wait for
/// a start with one).
pub async fn prepare(config: Config) -> std::io::Result<AppState> {
    let db = Db::connect(config.database_url.expose())
        .await
        .map_err(|e| std::io::Error::other(format!("cannot connect to the database: {e}")))?;
    db.migrate()
        .await
        .map_err(|e| std::io::Error::other(format!("cannot migrate the database: {e}")))?;
    let path = library_path(&config.data_dir);
    let blobs_dir = blobs_path(&config.data_dir);
    let (opened, blobs) = tokio::task::spawn_blocking(move || {
        let store = RevisionStore::open(&path)
            .map_err(|e| std::io::Error::other(format!("cannot open {}: {e}", path.display())))?;
        let blobs = BlobStore::open(&blobs_dir).map_err(|e| {
            std::io::Error::other(format!("cannot open {}: {e}", blobs_dir.display()))
        })?;
        Ok::<_, std::io::Error>((store, blobs))
    })
    .await
    .map_err(std::io::Error::other)??;
    let store: Arc<dyn Checkpointer> = Arc::new(opened);
    let moved = tree::move_records(Arc::clone(&store)).await.map_err(|e| {
        std::io::Error::other(format!(
            "cannot move the tree records into sub-folders: {e}"
        ))
    })?;
    let tree_report = tree::reconcile(Arc::clone(&store), &db)
        .await
        .map_err(|e| std::io::Error::other(format!("cannot reconcile the content tree: {e}")))?;
    match tree::adopt_flat_documents(Arc::clone(&store), &db).await {
        Ok(Some(adopted)) => {
            println!("Reconciled the tree with Git: {moved}; {tree_report}; {adopted}");
        }
        Ok(None) => {
            println!("Reconciled the tree with Git: {moved}; {tree_report}; nothing to adopt");
        }
        // Nothing was written; the documents wait, unseen, for a start with an administrator.
        Err(e @ tree::TreeError::NoAdministrator) => {
            println!("Reconciled the tree with Git: {moved}; {tree_report}; nothing adopted");
            eprintln!("sharecraft-server: existing documents not adopted: {e}");
        }
        Err(e) => {
            return Err(std::io::Error::other(format!(
                "cannot adopt the existing documents: {e}"
            )));
        }
    }
    for (node, error) in &tree_report.failed {
        eprintln!("sharecraft-server: node {node} of the content tree not reconciled: {error}");
    }
    let sites_report = sites::reconcile(Arc::clone(&store), &db)
        .await
        .map_err(|e| std::io::Error::other(format!("cannot reconcile the site records: {e}")))?;
    println!("Reconciled the site and library records with Git: {sites_report}");
    for (id, error) in &sites_report.failed {
        eprintln!("sharecraft-server: site or library record {id} not reconciled: {error}");
    }
    let report = reconcile(Arc::clone(&store), &db)
        .await
        .map_err(|e| std::io::Error::other(format!("cannot list the documents in Git: {e}")))?;
    println!("Reconciled revisions with Git: {report}");
    if !report.failed.is_empty() {
        // A version that could not be listed may name content that has no row yet: nothing is
        // erased until the content rows are rebuilt from Git without a failure.
        blobs::flag_dirty(&db).await;
    }
    for (doc, error) in &report.failed {
        eprintln!(
            "sharecraft-server: revisions of document {} not reconciled: {error}",
            doc.0
        );
    }
    let state = AppState::new(config, store, blobs, db)?;
    let lists_report = lists::reconcile::reconcile(&state)
        .await
        .map_err(|e| std::io::Error::other(format!("cannot reconcile lists from Git: {e}")))?;
    println!("Reconciled lists with Git: {lists_report}");
    for (list, error) in &lists_report.failed {
        eprintln!("sharecraft-server: list {list} not reconciled: {error}");
    }
    // No sync runs before the server starts: one left `syncing` was cut short.
    let stale = source_sync::recover_stale_syncs(&state, time::OffsetDateTime::now_utc()).await;
    if stale > 0 {
        println!("Connected libraries whose sync was cut short, to sync again: {stale}");
    }
    let blob_report = reconcile_blobs(&state, time::OffsetDateTime::now_utc())
        .await
        .map_err(|e| std::io::Error::other(format!("cannot list the documents in Git: {e}")))?;
    println!("Reconciled stored content with Git: {blob_report}");
    for (doc, error) in &blob_report.failed {
        eprintln!(
            "sharecraft-server: content of document {} not reconciled: {error}",
            doc.0
        );
    }
    let usage_report = reconcile_usage(&state).await;
    println!("Reconciled the sites' usage: {usage_report}");
    for (doc, error) in &usage_report.failed {
        eprintln!(
            "sharecraft-server: sizes of the versions of document {} not read: {error}",
            doc.0
        );
    }
    Ok(state)
}

/// Serves `state` on `listener` until the process ends, with the expiry sweeper (see
/// [`sweep_once`]) running every minute, live-log retention every hour, the malware scan worker
/// (see [`scan_once`]), and the sync worker of connected libraries (see [`source_tick_once`])
/// meanwhile; they stop when serving does.
///
/// With `SHARECRAFT_TLS=files` the listener speaks only TLS with the configured certificate
/// (see [`tls::TlsListener`]), and when a redirect address is set a plain-HTTP listener there
/// redirects to the public address (see [`redirect::serve_redirect`]); if that address cannot be
/// bound, that is printed and serving carries on without it. With `SHARECRAFT_TLS=acme` the
/// listener starts with the cached certificate, or none, and the certificate is got and renewed
/// from the ACME authority meanwhile (see [`acme::spawn_acme`]); without one, only the
/// authority's challenge is answered.
///
/// # Errors
/// Returns an error if the HTTPS settings cannot be used (a certificate or key file that cannot
/// be read or used, named in the message;
/// HTTPS without production mode's own-HTTPS front, or that front without HTTPS), if, in
/// development mode, the listener is not on a loopback address, or if accepting connections
/// fails.
pub async fn serve_state(state: AppState, listener: TcpListener) -> std::io::Result<()> {
    let https = own_https_checked(state.config())?;
    serve_with(state, listener, https, std::future::pending()).await
}

/// ShareCraft's own HTTPS, ready to wrap the listener.
struct OwnHttps {
    /// The TLS settings, choosing certificates with `resolver`.
    tls: Arc<rustls::ServerConfig>,
    /// The certificate served, and the ACME challenge certificate while an order is open. With
    /// files it holds their certificate; with ACME it starts empty.
    resolver: Arc<tls::Resolver>,
    /// Where the plain-HTTP redirect listens, and the public address it sends people to.
    redirect: Option<(SocketAddr, deployment::PublicUrl)>,
    /// With `SHARECRAFT_TLS=acme`: the authority, and the host to get a certificate for.
    acme: Option<(config::AcmeSettings, String)>,
}

/// `SHARECRAFT_TLS`'s mode as the Admin centre names it.
fn https_mode(tls: &TlsSetting) -> &'static str {
    match tls {
        TlsSetting::Off => "off",
        TlsSetting::Acme(_) => "acme",
        TlsSetting::Files { .. } => "files",
    }
}

/// The HTTPS status for `tls`: the mode only when off; the mode and the served certificate's
/// expiry for files; and for ACME also `acme`'s last attempt and error.
fn https_status_of(
    tls: &TlsSetting,
    acme: &acme::HttpsStatus,
    cert: Option<&tls::CertSlot>,
) -> acme::HttpsStatus {
    let mode = https_mode(tls);
    let mut status = match tls {
        TlsSetting::Off => return acme::HttpsStatus::new(mode),
        TlsSetting::Files { .. } => acme::HttpsStatus::new(mode),
        TlsSetting::Acme(_) => acme.clone(),
    };
    status.mode = mode;
    status.expires = cert.and_then(tls::CertSlot::expiry);
    status
}

/// [`own_https`], and with `SHARECRAFT_TLS=acme` the check that no one else can read
/// `<data>/tls` or the files in it (see [`acme::check_tls_dir`]): start-up stops if they can.
fn own_https_checked(config: &Config) -> std::io::Result<Option<OwnHttps>> {
    let https = own_https(config)?;
    if https.as_ref().is_some_and(|https| https.acme.is_some()) {
        acme::check_tls_dir(&config.data_dir).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("cannot use SHARECRAFT_TLS=acme: {e}"),
            )
        })?;
    }
    Ok(https)
}

/// The HTTPS `config` asks for: `None` without `SHARECRAFT_TLS`. Never lets a listener serve
/// plain HTTP while requests count as HTTPS, nor TLS without the own-HTTPS front.
fn own_https(config: &Config) -> std::io::Result<Option<OwnHttps>> {
    let invalid = |message: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, message);
    let front = config
        .deployment
        .production()
        .filter(|p| p.front == Front::OwnTls);
    let resolver = Arc::new(tls::Resolver::new());
    let (production, acme) = match (&config.tls, front) {
        (TlsSetting::Off, None) => return Ok(None),
        (TlsSetting::Off, Some(_)) => {
            return Err(invalid(
                "production mode with ShareCraft's own HTTPS needs SHARECRAFT_TLS".to_owned(),
            ));
        }
        (_, None) => {
            return Err(invalid(
                "SHARECRAFT_TLS needs SHARECRAFT_PUBLIC_URL and no SHARECRAFT_TRUSTED_PROXIES"
                    .to_owned(),
            ));
        }
        // The listener starts with no certificate: until the first one arrives it answers only
        // the authority's challenge, and never plain HTTP.
        (TlsSetting::Acme(settings), Some(production)) => (
            production,
            Some((
                settings.clone(),
                acme::certificate_host(production.public.host()),
            )),
        ),
        (TlsSetting::Files { cert, key }, Some(production)) => {
            resolver.cert.set(
                tls::load_files(cert, key)
                    .map_err(|e| invalid(format!("cannot use the HTTPS certificate: {e}")))?,
            );
            (production, None)
        }
    };
    let tls = tls::server_config(Arc::clone(&resolver)).map_err(|e| invalid(e.to_string()))?;
    let redirect = config
        .redirect_addr
        .map(|addr| (addr, production.public.clone()));
    Ok(Some(OwnHttps {
        tls,
        resolver,
        redirect,
        acme,
    }))
}

/// Binds the redirect listener at `addr` and serves it until `shutdown` resolves or the returned
/// guard is dropped; if the address cannot be bound, or would share the HTTPS listener's port at
/// `https_addr`, says so and returns `None`.
async fn start_redirect(
    addr: SocketAddr,
    https_addr: SocketAddr,
    public: deployment::PublicUrl,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Option<lists::worker::AbortOnDrop> {
    let bound = if clashes(addr, https_addr) {
        // Windows lets a specific address bind a port a wildcard listener holds: never rely on
        // the bind failing.
        Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("the HTTPS listener uses {https_addr}"),
        ))
    } else {
        TcpListener::bind(addr).await
    };
    match bound {
        Ok(listener) => {
            println!("Redirecting plain HTTP on {addr} to {public}");
            Some(lists::worker::AbortOnDrop::new(tokio::spawn(
                redirect::serve_redirect_until(listener, public, limits::Limits::SERVING, shutdown),
            )))
        }
        Err(e) => {
            eprintln!(
                "sharecraft-server: cannot listen on {addr} for the HTTPS redirect: {e}; \
                 carrying on without it"
            );
            None
        }
    }
}

/// Whether listening at `a` and `b` would share a port: the same port, on the same address or
/// with either on every address.
fn clashes(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
}

/// Resolves once `stop` holds `true`, or nothing can set it any more.
async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// [`serve_state`] once the HTTPS settings are checked, ending when `shutdown` resolves.
async fn serve_with(
    state: AppState,
    listener: TcpListener,
    https: Option<OwnHttps>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listening = listener.local_addr()?;
    require_loopback(state.deployment(), listening)?;
    let _sweeper = links::start_sweeper(state.clone());
    let _live_sweeper = live_room::start_sweeper(state.clone());
    let _lists_worker = lists::worker::AbortOnDrop::new(lists::worker::spawn(state.clone()));
    let _scanner = scan::start_worker(state.clone());
    // `prepare` has put syncs cut short by an earlier process back to `connecting` already.
    let _syncer = source_sync::start_worker(state.clone());
    // Pending writes left by an earlier process are written from the first step.
    let _writer = source_write::start_writer(state.clone());
    // Read-and-write SharePoint libraries hold every file, from the first step.
    let _holder = sharepoint_hold::start_holder(state.clone());
    // Watched SharePoint libraries are peeked at every few seconds.
    let _fast_checks = fast_check::spawn_fast_checks(state.clone());
    // With ACME the certificate is got (or read from the cache) and renewed meanwhile.
    let _acme = https.as_ref().and_then(|https| {
        // Set once: a second serve of the same state shows the first listener's certificate.
        let _ = state.shared.https_cert.set(https.resolver.cert.clone());
        let (settings, host) = https.acme.clone()?;
        if let Some(production) = state.deployment().production() {
            let host_shown = production.public.host();
            for warning in acme::start_warnings(host_shown, &settings.directory, listening.port()) {
                eprintln!("sharecraft-server: {warning}");
            }
        }
        Some(lists::worker::AbortOnDrop::new(acme::spawn_acme(
            settings,
            host,
            state.config().data_dir.clone(),
            Arc::clone(&https.resolver),
            Arc::clone(&state.shared.acme_status),
            state.config().acme_ca.clone(),
        )))
    });
    let app = router(state);
    // One signal for both listeners.
    let (stop, stopping) = watch::channel(false);
    let _signal = lists::worker::AbortOnDrop::new(tokio::spawn(async move {
        shutdown.await;
        stop.send_replace(true);
    }));
    let Some(https) = https else {
        let serving = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(stopped(stopping.clone()));
        // axum waits for every request in progress, however long it takes: this is the limit.
        return tokio::select! {
            served = std::future::IntoFuture::into_future(serving) => served,
            () = async {
                stopped(stopping).await;
                tokio::time::sleep(SHUTDOWN_GRACE).await;
            } => Ok(()),
        };
    };
    let https_addr = listener.local_addr()?;
    let redirect = match https.redirect {
        Some((addr, public)) => {
            start_redirect(addr, https_addr, public, stopped(stopping.clone())).await
        }
        None => None,
    };
    // Nothing stands in front: every request head is time-limited (see `http_server`).
    let listener = tls::TlsListener::new(listener, https.tls, limits::Limits::SERVING);
    let served = http_server::serve_bounded_until(listener, app, stopped(stopping)).await;
    // The redirect saw the same signal: once it has ended, its port is free too.
    if let Some(mut redirect) = redirect
        && served.is_ok()
    {
        let _ = redirect.join().await;
    }
    served
}

/// In development mode the server only ever listens on a loopback address. In production mode
/// any address is allowed: behind proxies [`source`] refuses every peer that is not a trusted
/// proxy, and ShareCraft's own HTTPS is meant to be reached from anywhere.
fn require_loopback(deployment: &Deployment, addr: SocketAddr) -> std::io::Result<()> {
    if deployment.is_production() || addr.ip().is_loopback() {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("refusing to serve on {addr}: only loopback addresses are allowed"),
    ))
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

    /// Settings for a server with ShareCraft's own HTTPS by `tls`, at `public`. Its database is
    /// never reached in these tests.
    fn own_https_config(tls: TlsSetting, public: &str) -> Config {
        let mut config =
            Config::from_values(None, None, None, Some("postgres://local"), None, None).unwrap();
        config.deployment = Deployment::from_values(Some(public), None, None, true).unwrap();
        config.tls = tls;
        config
    }

    // A files setting gives a listener that speaks only TLS, with the certificate from the files,
    // over which the router's answers arrive; the peer still reaches `ConnectInfo`.
    #[tokio::test]
    async fn files_setting_is_served_over_tls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let pki = tls::test_pki::make("localhost");
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut config = own_https_config(
            TlsSetting::Files {
                cert: pki.cert.clone(),
                key: pki.key.clone(),
            },
            &format!("https://localhost:{}", addr.port()),
        );
        config.redirect_addr = None;
        let https = own_https(&config).unwrap().unwrap();
        assert!(https.redirect.is_none());
        let app = Router::new().route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        );
        let listener = tls::TlsListener::new(tcp, https.tls, limits::Limits::SERVING);
        let serving = tokio::spawn(http_server::serve_bounded(listener, app));

        // In clear, nothing is answered.
        let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
        plain
            .write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut seen = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            plain.read_to_end(&mut seen),
        )
        .await
        .unwrap();
        assert!(!seen.starts_with(b"HTTP/"));

        // Over TLS, the answer names the client's own address.
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let me = tcp.local_addr().unwrap();
        let mut stream = tls::test_pki::client(Some(&pki.ca), &[tls::HTTP_1_1])
            .connect(
                rustls_pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            )
            .await
            .unwrap();
        stream
            .write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with(&me.to_string()), "{answer}");
        serving.abort();
    }

    // With a redirect address, the public address goes with it.
    #[test]
    fn files_setting_carries_the_redirect() {
        let pki = tls::test_pki::make("localhost");
        let mut config = own_https_config(
            TlsSetting::Files {
                cert: pki.cert.clone(),
                key: pki.key.clone(),
            },
            "https://share.example.com",
        );
        config.redirect_addr = Some("0.0.0.0:80".parse().unwrap());
        let (addr, public) = own_https(&config).unwrap().unwrap().redirect.unwrap();
        assert_eq!(addr, "0.0.0.0:80".parse::<SocketAddr>().unwrap());
        assert_eq!(public.origin(), "https://share.example.com");
    }

    // Let's Encrypt is no longer refused: the listener starts with no certificate, for the host
    // of the public address, and with the redirect. Before a certificate arrives it refuses
    // ordinary handshakes and never answers plain HTTP. No authority is asked here.
    #[tokio::test]
    async fn acme_setting_starts_tls_with_no_certificate_and_never_plain_http() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let settings = config::AcmeSettings {
            email: None,
            directory: config::LETS_ENCRYPT_DIRECTORY.to_owned(),
        };
        let mut config = own_https_config(
            TlsSetting::Acme(settings.clone()),
            "https://share.example.com:8443",
        );
        config.redirect_addr = Some("0.0.0.0:80".parse().unwrap());
        let https = own_https(&config).unwrap().unwrap();
        assert_eq!(https.acme, Some((settings, "share.example.com".to_owned())));
        assert!(https.resolver.cert.get().is_none());
        assert_eq!(
            https.redirect.as_ref().map(|(_, public)| public.origin()),
            Some("https://share.example.com:8443")
        );

        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = tls::TlsListener::new(tcp, https.tls, limits::Limits::SERVING);
        let serving = tokio::spawn(http_server::serve_bounded(listener, Router::new()));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let refused = tls::test_pki::client(None, &[tls::HTTP_1_1])
            .connect(
                rustls_pki_types::ServerName::try_from("share.example.com").unwrap(),
                tcp,
            )
            .await;
        assert!(refused.is_err());
        let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
        plain
            .write_all(b"GET / HTTP/1.1\r\nHost: share.example.com\r\n\r\n")
            .await
            .unwrap();
        let mut seen = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            plain.read_to_end(&mut seen),
        )
        .await;
        assert!(!seen.starts_with(b"HTTP/"));
        serving.abort();
    }

    // A key file in <data>/tls that others can read stops start-up before the database is
    // touched, naming the file and never its contents.
    #[tokio::test]
    async fn acme_refuses_a_tls_folder_others_can_read() {
        let data = tempfile::tempdir().unwrap();
        let tls_dir = acme::tls_dir(data.path());
        std::fs::create_dir_all(&tls_dir).unwrap();
        let key = tls_dir.join("key.pem");
        std::fs::write(&key, "secret-line").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        #[cfg(windows)]
        {
            let done = std::process::Command::new("icacls")
                .arg(&key)
                .args(["/grant", "*S-1-1-0:R"])
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
        }
        let mut config = own_https_config(
            TlsSetting::Acme(config::AcmeSettings {
                email: None,
                directory: config::LETS_ENCRYPT_DIRECTORY.to_owned(),
            }),
            "https://share.example.com",
        );
        config.data_dir = data.path().to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = serve(config, listener).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let message = err.to_string();
        // The file, or the folder if a temporary folder lets others in already.
        assert!(
            message.contains(&tls_dir.display().to_string()),
            "{message}"
        );
        assert!(!message.contains("secret-line"), "{message}");
    }

    // Off shows the mode only; files the mode and expiry; ACME also its attempts and error.
    #[test]
    fn https_status_per_mode() {
        let pki = tls::test_pki::make("localhost");
        let slot = tls::CertSlot::new();
        slot.set(tls::load_files(&pki.cert, &pki.key).unwrap());
        let now = time::OffsetDateTime::now_utc();
        let acme = acme::HttpsStatus {
            mode: "acme",
            expires: None,
            last_error: Some("connection refused".to_owned()),
            last_attempt: Some(now),
        };
        let off = https_status_of(&TlsSetting::Off, &acme, Some(&slot));
        assert_eq!(off, acme::HttpsStatus::new("off"));
        let files = TlsSetting::Files {
            cert: pki.cert.clone(),
            key: pki.key.clone(),
        };
        let shown = https_status_of(&files, &acme, Some(&slot));
        assert_eq!(shown.mode, "files");
        assert_eq!(shown.expires, slot.expiry());
        assert!(shown.expires.is_some());
        assert_eq!((shown.last_error, shown.last_attempt), (None, None));
        let acme_setting = TlsSetting::Acme(config::AcmeSettings {
            email: None,
            directory: config::LETS_ENCRYPT_DIRECTORY.to_owned(),
        });
        let shown = https_status_of(&acme_setting, &acme, None);
        assert_eq!(
            shown,
            acme::HttpsStatus {
                mode: "acme",
                ..acme.clone()
            }
        );
        let shown = https_status_of(&acme_setting, &acme, Some(&slot));
        assert_eq!(shown.expires, slot.expiry());
        assert_eq!(shown.last_error.as_deref(), Some("connection refused"));
    }

    // The own-HTTPS front without TLS would answer in clear while marking every request as
    // HTTPS; TLS without that front would not be production mode's own HTTPS. Both are refused.
    #[tokio::test]
    async fn https_front_and_tls_setting_must_agree() {
        let mut config = own_https_config(TlsSetting::Off, "https://share.example.com");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = serve(config.clone(), listener).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        config.deployment =
            Deployment::production_for_tests("https://share.example.com", "10.0.0.1").unwrap();
        config.tls = TlsSetting::Files {
            cert: "cert.pem".into(),
            key: "key.pem".into(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = serve(config.clone(), listener).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("SHARECRAFT_TRUSTED_PROXIES"));

        config.deployment = Deployment::Development;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = serve(config, listener).await.unwrap_err();
        assert!(err.to_string().contains("SHARECRAFT_PUBLIC_URL"));
    }

    // Windows would let 127.0.0.1:443 bind beside 0.0.0.0:443, so the clash is worked out
    // before binding.
    #[test]
    fn a_redirect_on_the_https_port_clashes() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(clashes(at("0.0.0.0:443"), at("0.0.0.0:443")));
        assert!(clashes(at("127.0.0.1:443"), at("0.0.0.0:443")));
        assert!(clashes(at("0.0.0.0:443"), at("10.0.0.2:443")));
        assert!(clashes(at("[::]:443"), at("127.0.0.1:443")));
        assert!(clashes(at("10.0.0.2:80"), at("10.0.0.2:80")));
        assert!(!clashes(at("0.0.0.0:80"), at("0.0.0.0:443")));
        assert!(!clashes(at("127.0.0.1:443"), at("10.0.0.2:443")));
    }

    // A clash is reported and skipped without binding; serving goes on.
    #[tokio::test]
    async fn a_clashing_redirect_is_skipped_before_binding() {
        // Free a moment ago; with no clash check this specific address could be bound.
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let wildcard = SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), free.port());
        let public = deployment::PublicUrl::parse("https://share.example.com").unwrap();
        let never = std::future::pending();
        assert!(
            start_redirect(free, wildcard, public, never)
                .await
                .is_none()
        );
        // Nothing was bound: the port is still free.
        assert!(std::net::TcpListener::bind(free).is_ok());
    }

    // `serve` applies this to the listener's address. A real non-loopback listener is not
    // bound in tests: on Windows that raises a firewall prompt.
    #[test]
    fn non_loopback_listener_is_refused() {
        let dev = Deployment::Development;
        let err = require_loopback(&dev, "0.0.0.0:8787".parse().unwrap()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(require_loopback(&dev, "192.168.1.5:80".parse().unwrap()).is_err());
        assert!(require_loopback(&dev, "127.0.0.1:0".parse().unwrap()).is_ok());
        assert!(require_loopback(&dev, "[::1]:0".parse().unwrap()).is_ok());
        // Production mode may listen anywhere: only trusted proxies are answered.
        let prod =
            Deployment::production_for_tests("https://share.example.com", "10.0.0.1").unwrap();
        assert!(require_loopback(&prod, "0.0.0.0:8787".parse().unwrap()).is_ok());
    }
}
