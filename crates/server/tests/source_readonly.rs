//! A library connected to a GitHub branch is read-only in ShareCraft: every route that changes
//! a node's content or place refuses inside it (`409 source_read_only`), for its owners and
//! for administrators alike, while the sync engine keeps changing it. Reading, listing,
//! previewing, sharing and access changes still work, a copy out of it works, and an editor
//! opens its files read-only.
//!
//! # The route table
//!
//! [`ROUTES`] classifies every route the server registers (see
//! [`a_route_list_guard`]). A route that touches a node's content or place is `Guarded`, and has
//! at least one row in [`ROWS`], which [`every_content_route_refuses_in_a_connected_library`]
//! and [`the_same_routes_work_in_an_ordinary_library`] drive. `Seat` is the editor websocket,
//! which opens a connected file with a viewer's seat. Every other route that changes something
//! is `Allowed`, with the reason it does not change the library's files. `Read` changes nothing.
//!
//! Accepted race (ruling of 16 November 2026): a handler checks the connection, then writes; a
//! `connect_source` committed between the two lets that one write through. Connecting needs an
//! empty library, so only a write into an empty library can slip in, and Task 6's connect route
//! abandons the library's upload sessions.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

mod common;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use collab_core::ids::{DocId, NodeId};
use common::fake_github::FakeGithub;
use common::fake_s3::FakeS3;
use common::fake_share::FakeShare;
use common::{FileClient, TestServer, TestUser, spawn_server_config, start_fake_github};
use fake_graph::FakeGraph;
use protocol::{FileServerMsg, SeatState};
use records::{
    NewGraphState, NewPendingWrite, NewSource, NodeKind, Principal, S3_ENDPOINTS, S3Place,
    SHARE_ROOTS, SourceKind, SourceMode, Tri, Versioning, s3_location,
};
use reqwest::header::CONTENT_RANGE;
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_queue::send_due;
use server::source_sync::{sync_once, token_context};
use time::OffsetDateTime;
use uuid::Uuid;

const OWNER: &str = "octo-org";
const REPO: &str = "docs";
const S3_BUCKET: &str = "readonly-bucket-5b1";
const S3_ENDPOINT: &str = "readonly-endpoint-2e8";
const S3_KEY_ID: &str = "AKIDREADONLYEXAMPLE";
const S3_SECRET: &str = "planted-readonly-secret-6a3";
#[cfg(windows)]
const SHARE_ROOT: &str = r"C:\source-readonly";
#[cfg(not(windows))]
const SHARE_ROOT: &str = "/source-readonly";
/// The refusal's message, word for word.
const MESSAGE: &str =
    "This library is kept in step with an outside source, so it cannot be changed here.";
const SEAT: &str = "x-sharecraft-seat";

/// What a route does to a library's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    /// Changes nothing.
    Read,
    /// Touches a node's content or place: refused in a connected library.
    Guarded,
    /// The editor websocket: a connected file opens with a viewer's seat.
    Seat,
    /// Changes something, but not a library's files or where they are; the reason says why.
    Allowed(&'static str),
}

use Decision::{Allowed, Guarded, Read, Seat};

/// Every route the server registers, `METHOD /path` as the router names it, with the decision
/// made for it. [`a_route_list_guard`] fails when the router registers a route that is not
/// here, or no longer registers one that is: a new route cannot be added without deciding
/// whether a connected library refuses it.
const ROUTES: &[(&str, Decision)] = &[
    (
        "POST /api/session",
        Allowed("signs in; no library is touched"),
    ),
    ("DELETE /api/session", Allowed("signs out")),
    ("GET /api/me", Read),
    ("GET /api/editors", Read),
    ("GET /api/columns", Read),
    (
        "POST /api/columns",
        Allowed("defines list data, not a library's files"),
    ),
    (
        "PATCH /api/columns/{id}",
        Allowed("changes a list-data definition, not a library's files"),
    ),
    ("GET /api/types", Read),
    (
        "POST /api/types",
        Allowed("defines list data, not a library's files"),
    ),
    ("GET /api/types/{id}", Read),
    (
        "PUT /api/types/{id}",
        Allowed("changes a list-data definition, not a library's files"),
    ),
    ("GET /api/types/{id}/progress", Read),
    ("GET /api/types/{id}/usage", Read),
    (
        "POST /api/types/{id}/progress/{list}/retry",
        Allowed("retries a list-data change, not a library's files"),
    ),
    (
        "POST /api/columns/{id}/check",
        Allowed("only checks a change to list data; changes nothing"),
    ),
    (
        "POST /api/lists/{id}/structure/check",
        Allowed("only checks a change to list data; changes nothing"),
    ),
    (
        "PUT /api/lists/{id}/structure",
        Allowed("changes a list's structure, not a library's files"),
    ),
    (
        "POST /api/test/lists/{id}/generate",
        Allowed("test-only (cargo feature list-generator): fills a list, no library files"),
    ),
    ("GET /api/sites", Read),
    (
        "POST /api/sites",
        Allowed("makes a new site, with new unconnected libraries"),
    ),
    ("GET /api/sites/{id}", Read),
    (
        "PATCH /api/sites/{id}",
        Allowed("the site's own name and details, not a library's files"),
    ),
    (
        "DELETE /api/sites/{id}",
        // Ruling: a lifecycle exception; the library keeps its connection through a restore.
        Allowed("site lifecycle: the whole site goes to the bin, its connection with it"),
    ),
    (
        "PUT /api/sites/{id}/quota",
        Allowed("a storage limit, not files"),
    ),
    (
        "POST /api/sites/{id}/archive",
        Allowed("site lifecycle; an archived site is read-only anyway"),
    ),
    ("POST /api/sites/{id}/reactivate", Allowed("site lifecycle")),
    ("GET /api/sites/{id}/groups", Read),
    ("GET /api/sites/{id}/lists", Read),
    (
        "POST /api/sites/{id}/lists",
        Allowed("makes a list, not a library file"),
    ),
    ("GET /api/lists/{id}", Read),
    ("GET /api/lists/{id}/people", Read),
    ("GET /api/lists/{id}/lookup/{column}", Read),
    ("POST /api/lists/{id}/query", Allowed("reads items")),
    ("GET /api/lists/{id}/views", Read),
    (
        "PUT /api/lists/{id}/views/shared/{view}",
        Allowed("changes list view settings, not a library's files"),
    ),
    (
        "DELETE /api/lists/{id}/views/shared/{view}",
        Allowed("changes list view settings, not a library's files"),
    ),
    (
        "PUT /api/lists/{id}/default-view",
        Allowed("changes list view settings, not a library's files"),
    ),
    (
        "PUT /api/lists/{id}/views/personal/{view}",
        Allowed("changes personal list settings, not a library's files"),
    ),
    (
        "DELETE /api/lists/{id}/views/personal/{view}",
        Allowed("changes personal list settings, not a library's files"),
    ),
    ("GET /api/lists/{id}/items", Read),
    (
        "POST /api/lists/{id}/items",
        Allowed("changes list data, not a library's files"),
    ),
    ("GET /api/lists/{id}/items/{item}", Read),
    (
        "PUT /api/lists/{id}/items/{item}",
        Allowed("changes list data, not a library's files"),
    ),
    (
        "PATCH /api/lists/{id}/items/{item}",
        Allowed("changes one list value, not a library's files"),
    ),
    (
        "DELETE /api/lists/{id}/items/{item}",
        Allowed("moves list data to its bin, not a library file"),
    ),
    ("GET /api/lists/{id}/items/{item}/history", Read),
    ("GET /api/lists/{id}/items/{item}/versions/{version}", Read),
    (
        "POST /api/lists/{id}/items/{item}/restore",
        Allowed("restores list data, not a library file"),
    ),
    ("GET /api/lists/{id}/bin", Read),
    (
        "POST /api/lists/{id}/bin/{item}/restore",
        Allowed("restores list data, not a library file"),
    ),
    (
        "POST /api/lists/{id}/bin/{item}/second-stage",
        Allowed("moves list data within its bin, not a library file"),
    ),
    (
        "POST /api/lists/{id}/bin/{item}/purge",
        Allowed("purges list data, not a library file"),
    ),
    (
        "POST /api/sites/{id}/libraries",
        Allowed("makes a new library, which is not connected"),
    ),
    (
        "POST /api/sites/{id}/libraries/github",
        Allowed("makes a new library and connects it; no existing library's files change"),
    ),
    (
        "POST /api/sites/{id}/libraries/share",
        Allowed("makes a new library and connects it; no existing library's files change"),
    ),
    (
        "POST /api/sites/{id}/libraries/s3",
        Allowed("makes a new library and connects it; no existing library's files change"),
    ),
    (
        "POST /api/sites/{id}/libraries/sharepoint",
        Allowed("makes a new library and connects it; no existing library's files change"),
    ),
    ("GET /api/libraries/{id}", Read),
    ("GET /api/libraries/{id}/events", Read),
    ("GET /api/libraries/{id}/source", Read),
    (
        "PATCH /api/libraries/{id}/source",
        Allowed("the connection's settings; only the sync changes the library's files"),
    ),
    (
        "DELETE /api/libraries/{id}/source",
        Allowed("disconnects: the files stay as they are and the library becomes editable"),
    ),
    (
        "POST /api/libraries/{id}/source/sync",
        Allowed("wakes the sync, which is what changes a connected library's files"),
    ),
    (
        "POST /api/libraries/{id}/source/writes/{node}/retry",
        Allowed(
            "retries or discards a change already accepted; the bucket is changed only by the              write worker",
        ),
    ),
    (
        "DELETE /api/libraries/{id}/source/writes/{node}",
        Allowed(
            "retries or discards a change already accepted; the bucket is changed only by the              write worker",
        ),
    ),
    (
        "POST /api/libraries/{id}/source/webhook",
        Allowed("a webhook secret for the connection, not files"),
    ),
    (
        "PATCH /api/libraries/{id}",
        Allowed("the library's kind and settings (file policies), not its items"),
    ),
    ("GET /api/libraries/{id}/templates", Read),
    ("POST /api/libraries/{id}/from-template", Guarded),
    ("GET /api/assets", Read),
    ("PUT /api/sites/{id}/hub", Allowed("site navigation")),
    ("DELETE /api/sites/{id}/hub", Allowed("site navigation")),
    ("PUT /api/sites/{id}/joined-hub", Allowed("site navigation")),
    ("GET /api/sites/{id}/navigation", Read),
    ("PUT /api/sites/{id}/navigation", Allowed("site navigation")),
    ("GET /api/navigation", Read),
    ("PUT /api/navigation", Allowed("organisation navigation")),
    ("GET /api/sites/{id}/look", Read),
    ("PUT /api/sites/{id}/look", Allowed("the site's look")),
    ("GET /api/sites/{id}/look/settings", Read),
    ("GET /api/sites/{id}/look/history", Read),
    (
        "POST /api/sites/{id}/look/rollback",
        Allowed("the site's look"),
    ),
    ("POST /api/sites/{id}/look/copy", Allowed("the site's look")),
    (
        "POST /api/sites/{id}/font-packages",
        Allowed("the site's look"),
    ),
    (
        "PATCH /api/sites/{id}/font-packages/{package}",
        Allowed("the site's look"),
    ),
    (
        "DELETE /api/sites/{id}/font-packages/{package}",
        Allowed("the site's look"),
    ),
    ("POST /api/sites/{id}/themes", Allowed("the site's look")),
    (
        "PATCH /api/sites/{id}/themes/{theme}",
        Allowed("the site's look"),
    ),
    (
        "DELETE /api/sites/{id}/themes/{theme}",
        Allowed("the site's look"),
    ),
    ("GET /api/brand", Read),
    ("POST /api/brand/themes", Allowed("the brand centre")),
    ("PATCH /api/brand/themes/{id}", Allowed("the brand centre")),
    ("DELETE /api/brand/themes/{id}", Allowed("the brand centre")),
    (
        "POST /api/brand/images",
        Allowed("copies a file's current version into the brand centre; reads the file"),
    ),
    ("GET /api/brand/images/{id}", Read),
    ("PATCH /api/brand/images/{id}", Allowed("the brand centre")),
    ("DELETE /api/brand/images/{id}", Allowed("the brand centre")),
    ("PUT /api/brand/managers", Allowed("the brand centre")),
    (
        "POST /api/brand/fonts",
        Allowed("copies a font file into the brand centre; reads the file"),
    ),
    ("GET /api/brand/fonts/{id}", Read),
    ("DELETE /api/brand/fonts/{id}", Allowed("the brand centre")),
    ("POST /api/brand/font-packages", Allowed("the brand centre")),
    (
        "PATCH /api/brand/font-packages/{id}",
        Allowed("the brand centre"),
    ),
    (
        "DELETE /api/brand/font-packages/{id}",
        Allowed("the brand centre"),
    ),
    ("PUT /api/brand/policy", Allowed("the brand centre")),
    ("PUT /api/brand/default-icon", Allowed("the brand centre")),
    ("GET /api/hubs", Read),
    ("GET /api/hubs/{id}/sites", Read),
    (
        "POST /api/sites/{id}/template",
        Allowed("reads the site's shape into a saved template; changes no library"),
    ),
    ("GET /api/templates", Read),
    (
        "POST /api/templates/import",
        Allowed("the template catalogue"),
    ),
    (
        "DELETE /api/templates/{id}",
        Allowed("the template catalogue"),
    ),
    ("GET /api/templates/{id}/package", Read),
    ("GET /api/sites/{id}/bin", Read),
    // Ruling: a security and lifecycle exception, purging is always possible.
    (
        "DELETE /api/bin/{id}",
        Allowed(
            "acts only on recycle-bin entries, which are no longer the library's live \
             content; restoring one into the library is what is refused",
        ),
    ),
    ("POST /api/bin/{id}/restore", Guarded),
    ("POST /api/bulk", Guarded),
    ("GET /api/roles", Read),
    ("POST /api/roles", Allowed("role definitions")),
    ("PATCH /api/roles/{id}", Allowed("role definitions")),
    ("DELETE /api/roles/{id}", Allowed("role definitions")),
    ("GET /api/groups", Read),
    ("POST /api/groups", Allowed("groups: who, not what")),
    ("GET /api/groups/{id}", Read),
    ("DELETE /api/groups/{id}", Allowed("groups: who, not what")),
    (
        "POST /api/groups/{id}/members",
        Allowed("groups: who, not what"),
    ),
    (
        "PUT /api/groups/{id}/members/{user_id}",
        Allowed("groups: who, not what"),
    ),
    (
        "DELETE /api/groups/{id}/members/{user_id}",
        Allowed("groups: who, not what"),
    ),
    ("GET /api/nodes/{id}", Read),
    ("PATCH /api/nodes/{id}", Guarded),
    ("DELETE /api/nodes/{id}", Guarded),
    ("GET /api/nodes/{id}/children", Read),
    ("POST /api/nodes/{id}/children", Guarded),
    ("GET /api/nodes/{id}/access", Read),
    (
        "PUT /api/nodes/{id}/access",
        Allowed("access: changes who sees the files, not the files"),
    ),
    (
        "DELETE /api/nodes/{id}/access/{kind}/{principal_id}",
        Allowed("access: changes who sees the files, not the files"),
    ),
    (
        "POST /api/nodes/{id}/inheritance",
        Allowed("access: changes who sees the files, not the files"),
    ),
    ("POST /api/nodes/{id}/copy", Guarded),
    ("GET /api/nodes/{id}/links", Read),
    (
        "POST /api/nodes/{id}/links",
        Allowed("a sharing link: who sees the files, not the files"),
    ),
    (
        "DELETE /api/links/{id}",
        Allowed("a sharing link: who sees the files, not the files"),
    ),
    (
        "POST /api/nodes/{id}/requests",
        Allowed("a request for access: who, not what"),
    ),
    ("GET /api/requests", Read),
    ("GET /api/requests/mine", Read),
    (
        "POST /api/requests/{id}/approve",
        Allowed("grants access: who, not what"),
    ),
    (
        "POST /api/requests/{id}/decline",
        Allowed("a request for access"),
    ),
    ("GET /api/settings/sharing", Read),
    (
        "PUT /api/settings/sharing",
        Allowed("organisation settings"),
    ),
    ("GET /api/desktop", Read),
    ("GET /api/settings/regional", Read),
    (
        "PUT /api/settings/regional",
        Allowed("organisation settings"),
    ),
    ("GET /api/settings/files", Read),
    (
        "PUT /api/settings/files",
        Allowed("organisation file policies"),
    ),
    ("GET /api/settings/scanner", Read),
    (
        "PUT /api/settings/scanner",
        Allowed("organisation settings"),
    ),
    ("GET /api/settings/shares", Read),
    ("PUT /api/settings/shares", Allowed("organisation settings")),
    (
        "PUT /api/settings/shares/logins/{server}",
        Allowed("organisation settings"),
    ),
    (
        "DELETE /api/settings/shares/logins/{server}",
        Allowed("organisation settings"),
    ),
    ("GET /api/settings/s3", Read),
    ("GET /api/s3/endpoints", Read),
    ("GET /api/sharepoint/libraries", Read),
    ("PUT /api/settings/s3", Allowed("organisation settings")),
    ("GET /api/auth/microsoft", Read),
    (
        "GET /api/auth/microsoft/start",
        Allowed("starts a Microsoft sign-in; no library is touched"),
    ),
    (
        "GET /api/auth/microsoft/callback",
        Allowed("finishes a Microsoft sign-in; no library is touched"),
    ),
    ("GET /api/settings/microsoft-signin", Read),
    (
        "PUT /api/settings/microsoft-signin",
        Allowed("settings: how people sign in"),
    ),
    ("GET /api/settings/microsoft365", Read),
    (
        "PUT /api/settings/microsoft365/tenants/{id}",
        Allowed("organisation settings"),
    ),
    (
        "DELETE /api/settings/microsoft365/tenants/{id}",
        Allowed("organisation settings"),
    ),
    (
        "POST /api/settings/microsoft365/libraries",
        Allowed("organisation settings"),
    ),
    (
        "DELETE /api/settings/microsoft365/libraries/{id}",
        Allowed("organisation settings"),
    ),
    (
        "POST /api/settings/microsoft365/libraries/{id}/check",
        Allowed("organisation settings"),
    ),
    (
        "POST /api/settings/microsoft365/signins",
        Allowed("organisation settings"),
    ),
    ("GET /api/settings/microsoft365/signins/{run}", Read),
    (
        "DELETE /api/settings/microsoft365/signins/{run}",
        Allowed("organisation settings"),
    ),
    (
        "POST /api/settings/microsoft365/tenants/{id}/check",
        Allowed("organisation settings"),
    ),
    (
        "POST /api/settings/microsoft365/setup-commands",
        Allowed("organisation settings"),
    ),
    (
        "GET /api/settings/microsoft365/setup-commands/current",
        Read,
    ),
    ("GET /api/microsoft365/setup-script/{code}", Read),
    (
        "POST /api/microsoft365/setup-script/{code}",
        Allowed("saves the setup client id; no library is touched"),
    ),
    (
        "GET /api/microsoft365/signin-callback",
        Allowed("finishes an administrator's Microsoft sign-in; no library is touched"),
    ),
    ("GET /api/nodes/{id}/inheritance/preview", Read),
    ("GET /api/explorer/{root}", Read),
    ("GET /api/explorer/{root}/counts", Read),
    ("GET /api/explorer/{root}/export.csv", Read),
    ("POST /api/docs", Guarded),
    ("POST /api/docs/upload", Guarded),
    ("POST /api/uploads", Guarded),
    ("GET /api/uploads/{id}", Read),
    ("PUT /api/uploads/{id}", Guarded),
    (
        "DELETE /api/uploads/{id}",
        Allowed("abandons an unfinished upload; nothing reaches the library"),
    ),
    ("POST /api/uploads/{id}/finish", Guarded),
    ("GET /api/docs/{id}", Read),
    ("GET /api/docs/{id}/content", Read),
    ("GET /api/docs/{id}/live-base", Read),
    ("GET /api/docs/{id}/live-media/{sha256}", Read),
    ("PUT /api/docs/{id}/live-media/{sha256}", Guarded),
    ("GET /api/docs/{id}/history", Read),
    ("POST /api/docs/{id}/history/restore", Guarded),
    ("PUT /api/docs/{id}/content", Guarded),
    ("PUT /api/docs/{id}/live-checkpoint", Guarded),
    ("POST /api/docs/{id}/live-checkpoint/hash", Guarded),
    ("GET /api/docs/{id}/preview", Read),
    ("GET /api/docs/{id}/thumbnail", Read),
    ("GET /api/docs/{id}/access", Read),
    (
        "PUT /api/docs/{id}/access",
        Allowed("access: changes who sees the file, not the file"),
    ),
    ("GET /api/docs/{id}/events", Read),
    (
        "DELETE /api/docs/{id}/access/{kind}/{principal_id}",
        Allowed("access: changes who sees the file, not the file"),
    ),
    ("GET /api/admin/overview", Read),
    ("GET /api/admin/events", Read),
    ("GET /api/admin/sign-in-hours", Read),
    ("GET /api/admin/sources", Read),
    ("GET /api/admin/sources/{id}/changes", Read),
    ("GET /api/admin/users", Read),
    ("POST /api/admin/users", Allowed("accounts")),
    ("POST /api/admin/users/{id}/disable", Allowed("accounts")),
    ("POST /api/admin/users/{id}/enable", Allowed("accounts")),
    ("POST /api/admin/users/{id}/admin", Allowed("accounts")),
    ("POST /api/admin/users/{id}/password", Allowed("accounts")),
    ("POST /api/admin/users/{id}/sign-out", Allowed("accounts")),
    (
        "PUT /api/admin/users/{id}/microsoft/connect-next",
        Allowed("accounts"),
    ),
    (
        "DELETE /api/admin/users/{id}/microsoft",
        Allowed("accounts"),
    ),
    ("POST /api/admin/looks/apply", Allowed("sites' looks")),
    ("GET /api/admin/sites", Read),
    // Ruling: a lifecycle exception; the purge removes the connection, its items and secrets.
    (
        "DELETE /api/admin/sites/{id}",
        Allowed("site lifecycle: purges a deleted site, its connection with it"),
    ),
    // Ruling: a lifecycle exception, as deleting the site is.
    (
        "POST /api/admin/sites/{id}/restore",
        Allowed("site lifecycle"),
    ),
    (
        "POST /api/admin/scan-existing",
        Allowed("queues content for the malware scanner; files stay as they are"),
    ),
    ("GET /api/admin/quarantine", Read),
    (
        "POST /api/admin/quarantine/{sha256}/release",
        Allowed("lets held content through: its scan state, not the files"),
    ),
    // Ruling: a security exception; the purge removes the file's item record too.
    (
        "POST /api/admin/quarantine/{sha256}/delete",
        Allowed(
            "malware response: an administrator must be able to purge infected content \
             wherever it is; the next sync records the loss",
        ),
    ),
    ("GET /api/l/{token}", Read),
    (
        "POST /api/l/{token}/redeem",
        Allowed("opens a sharing link: joins its hidden group, who not what"),
    ),
    ("GET /api/l/{token}/children/{node}", Read),
    ("GET /api/l/{token}/content/{node}", Read),
    ("GET /api/l/{token}/text/{node}", Read),
    ("GET /api/l/{token}/preview/{node}", Read),
    ("GET /healthz", Read),
    ("GET /ws/docs/{doc_id}", Seat),
    ("GET /l/{token}", Read),
    (
        "POST /hooks/github/{library}",
        Allowed("only wakes the sync worker, which keeps the library in step with its branch"),
    ),
    // The device keys of DriveCraft (sync.rs): they name a person's PCs, never a node.
    ("GET /connect-device", Read),
    (
        "POST /api/devices/codes",
        Allowed("makes a one-time code for a PC to ask for its key; no library is touched"),
    ),
    ("GET /api/me/devices", Read),
    (
        "DELETE /api/me/devices/{id}",
        Allowed("removes one of the person's own PC keys; no library is touched"),
    ),
    ("GET /api/users/{id}/devices", Read),
    (
        "DELETE /api/users/{id}/devices/{key}",
        Allowed("an administrator removes a PC key; no library is touched"),
    ),
];

/// The routers nested or merged into the server's, besides the routes above, as the source
/// writes them (whitespace removed). A new one fails [`a_route_list_guard`] until its routes are
/// parsed and classified too.
const MOUNTS: &[&str] = &[
    // lib.rs: the static files of `web/`, read only.
    "fallback_service(ServeDir::new(&state.config().web_dir).precompressed_gzip())",
    "nest(\"/api\",api::router().layer(middleware::from_fn_with_state(state.clone(),library_events::announce_changes,)),)",
    "merge(editors::router(state.clone()))",
    "fallback_service(files)",
    // api/mod.rs: the DriveCraft sync interface, `/api/sync/v1` (api/sync.rs). Not parsed here.
    // Its routes that change nodes (PATCH and DELETE item, folders, and the uploads of the
    // upload routes) go through the same tree and node functions as the browser's, and are
    // shown to refuse a read-only connected library by `read_only_library_refuses_writes` in
    // tests/sync_writes.rs (folder create, upload start, item PATCH and DELETE) and by the
    // connected-library writes of tests/sync_sources.rs (S3 write queue). Its read routes
    // change nothing; `POST /runs/{id}/end` and `POST /keys` touch no library.
    "nest(\"/sync/v1\",sync::router())",
    // api/mod.rs: the link routes, parsed from links.rs.
    "nest(\"/l\",crate::links::api_router())",
    // editors.rs: an installed editor's static files, read only.
    "nest_service(\"/editors\",files)",
    // api/mod.rs: unknown paths answer 404.
    "fallback(||async{ApiError::NotFound})",
    // links.rs: unknown link paths answer 404.
    "fallback(||async{ApiError::LinkNotFound})",
];

/// Calls on a router that register something. Any other call whose name mentions one of
/// [`REGISTERING_WORDS`] fails [`registered`]: it may register routes this parser cannot see.
const REGISTRATIONS: &[&str] = &[
    "route",
    "route_service",
    "nest",
    "nest_service",
    "merge",
    "fallback",
    "fallback_service",
];
const REGISTERING_WORDS: &[&str] = &["route", "nest", "merge", "fallback", "service"];

/// The routes and mounts registered between `start` and `end` in the source file `file` (below
/// `crates/server/src`), each route as `METHOD <prefix><path>` (`SERVICE <prefix><path>` for a
/// `route_service`). Fails on any registration it cannot read: a route without a literal path
/// or without a method it knows, a method router built otherwise (`any`, `on`, a service), or a
/// registering call it does not know.
fn registered(file: &str, start: &str, end: &str, prefix: &str) -> (Vec<String>, Vec<String>) {
    let path = format!("{}/src/{file}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap();
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("{start} in {file}"));
    let to = from
        + text[from..]
            .find(end)
            .unwrap_or_else(|| panic!("{end} in {file}"));
    let body = &text[from..to];
    let mut routes = Vec::new();
    let mut mounts = Vec::new();
    let mut at = 0;
    while let Some((name, open)) = next_call(body, at) {
        if !REGISTRATIONS.contains(&name.as_str()) {
            assert!(
                !REGISTERING_WORDS.iter().any(|w| name.contains(w)),
                "{file}: cannot classify the routes of `.{name}(`"
            );
            at = open + 1;
            continue;
        }
        let close = matching(body, open);
        let args = &body[open + 1..close];
        if name == "route" || name == "route_service" {
            let path = literal_path(args)
                .unwrap_or_else(|| panic!("{file}: a route without a literal path: {args}"));
            let rest = &args[args.find('"').unwrap_or(0) + path.len() + 2..];
            if name == "route_service" {
                routes.push(format!("SERVICE {prefix}{path}"));
            } else {
                let found = methods(rest);
                assert!(
                    !found.is_empty(),
                    "{file}: no method found for {path}: {rest}"
                );
                routes.extend(found.into_iter().map(|m| format!("{m} {prefix}{path}")));
            }
        } else {
            let squeezed: String = args.chars().filter(|c| !c.is_whitespace()).collect();
            mounts.push(format!("{name}({squeezed})"));
        }
        at = close;
    }
    (routes, mounts)
}

/// The string literal that starts `args`, after whitespace.
fn literal_path(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let inner = trimmed.strip_prefix('"')?;
    let len = inner.find('"')?;
    Some(&inner[..len])
}

/// The next method call (`.name(`) at or after `at`: its name and where its `(` is.
fn next_call(body: &str, at: usize) -> Option<(String, usize)> {
    let bytes = body.as_bytes();
    let mut i = at;
    while let Some(dot) = body[i..].find('.') {
        let start = i + dot + 1;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end > start && end < bytes.len() && bytes[end] == b'(' {
            return Some((body[start..end].to_owned(), end));
        }
        i = start;
    }
    None
}

/// Whether `text` calls `word` (`name(`) as a whole name, not as the end of a longer one.
fn called(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Where the `)` that closes the `(` at `open` is.
fn matching(body: &str, open: usize) -> usize {
    let mut depth = 0;
    for (i, c) in body[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return open + i;
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced parentheses in the router source")
}

/// The HTTP methods a route's method router names (`get(Ã¢â‚¬Â¦).post(Ã¢â‚¬Â¦)`), in order.
fn methods(text: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    for (word, method) in [
        ("get(", "GET"),
        ("post(", "POST"),
        ("put(", "PUT"),
        ("patch(", "PATCH"),
        ("delete(", "DELETE"),
    ] {
        let mut from = 0;
        while let Some(i) = text[from..].find(word) {
            let at = from + i;
            let before = text[..at].chars().next_back();
            if !before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':') {
                found.push((at, method));
            }
            from = at + word.len();
        }
    }
    // Method routers built any other way would hide their methods from this parser.
    for word in [
        "any(",
        "on(",
        "on_service(",
        "get_service(",
        "post_service(",
    ] {
        assert!(
            !called(text, word),
            "a method router this parser cannot read: {text}"
        );
    }
    assert!(
        !text.contains("MethodRouter") && !text.contains("method_routing"),
        "a method router this parser cannot read: {text}"
    );
    found.sort_unstable();
    found.into_iter().map(|(_, method)| method).collect()
}

/// Parses the routers' source (`lib.rs`, `api/mod.rs`, `links.rs`, `editors.rs`) for every
/// route registration and compares the list with [`ROUTES`], and the nested and merged routers
/// with [`MOUNTS`]. When this fails, a route was added (or removed): decide whether it touches
/// a node's content or place, guard it in its handler if it does (and add a row to [`ROWS`]),
/// and record the decision in [`ROUTES`].
#[test]
fn a_route_list_guard() {
    let mut routes = Vec::new();
    let mut mounts = Vec::new();
    for (file, start, end, prefix) in [
        ("lib.rs", "pub fn router(", "\n}", ""),
        ("api/mod.rs", "pub(crate) fn router()", "\n}", "/api"),
        ("links.rs", "pub(crate) fn api_router()", "\n}", "/api/l"),
        (
            "editors.rs",
            "pub(crate) fn router(state: AppState)",
            "\n}",
            "/editors",
        ),
    ] {
        let (r, m) = registered(file, start, end, prefix);
        routes.extend(r);
        mounts.extend(m);
    }
    let registered: BTreeSet<&str> = routes.iter().map(String::as_str).collect();
    assert_eq!(
        registered.len(),
        routes.len(),
        "a route is registered twice"
    );
    let recorded: BTreeSet<&str> = ROUTES.iter().map(|(route, _)| *route).collect();
    assert_eq!(recorded.len(), ROUTES.len(), "a route is recorded twice");
    let unclassified: Vec<&&str> = registered.difference(&recorded).collect();
    let gone: Vec<&&str> = recorded.difference(&registered).collect();
    assert!(
        unclassified.is_empty() && gone.is_empty(),
        "routes not classified in ROUTES: {unclassified:?}; recorded but not registered: {gone:?}"
    );
    assert_eq!(routes.len(), 248, "the number of registered routes changed");
    let mut mounts_sorted = mounts.clone();
    mounts_sorted.sort();
    let mut expected: Vec<String> = MOUNTS.iter().map(|m| (*m).to_owned()).collect();
    expected.sort();
    assert_eq!(mounts_sorted, expected, "a router was nested or merged");

    // Every guarded route is driven by at least one row, and every row names a guarded route.
    for (route, decision) in ROUTES {
        if *decision == Guarded {
            assert!(
                ROWS.iter().any(|row| row.route == *route),
                "{route} has no row"
            );
        }
        // A changing route is never left as a read.
        if *decision == Read {
            assert!(route.starts_with("GET "), "{route} changes something");
        }
    }
    for row in ROWS {
        assert!(
            ROUTES.contains(&(row.route, Guarded)),
            "{} is not a guarded route",
            row.route
        );
        // Every row says what a read-and-write S3 library does with it.
        assert!(
            row.s3rw.is_some(),
            "{:?} ({}) has no S3 read-and-write decision",
            row.act,
            row.route
        );
        // And what a read-and-write SharePoint library does with it.
        assert!(
            row.sprw.is_some(),
            "{:?} ({}) has no SharePoint read-and-write decision",
            row.act,
            row.route
        );
    }
}

/// One request a row makes. Each acts on its own item of the fixture (see [`Fixture`]), so the
/// rows can run one after the other in an ordinary library, where they succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    CreateFolder,
    CreateDoc,
    Upload,
    UploadReplacing,
    StartNewFile,
    StartNewVersion,
    Chunk,
    Finish,
    Rename,
    MoveWithin,
    MoveIn,
    MoveOut,
    CopyIn,
    CopyWithin,
    Delete,
    Restore,
    BulkMove,
    BulkMoveIn,
    BulkMoveOut,
    BulkCopyIn,
    BulkDelete,
    BulkRestore,
    FromTemplate,
    HistoryRestore,
    Save,
    LiveCheckpoint,
    LiveHash,
    LiveMedia,
    RenameFolder,
    RenameLibrary,
    DeleteFolder,
    DeleteLibrary,
}

/// What a read-and-write S3 library does with a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum S3rw {
    /// Let through: the change is staged for the bucket (slice 1) or made in it during the
    /// request (renames and moves, slice 2). It answers as in an ordinary library.
    Succeeds,
    /// Refused with this code (for a bulk request, its one item).
    Refused(&'static str),
}

use S3rw::{Refused, Succeeds};

/// A row: the request, the route it goes to, its status in an ordinary library, and its
/// decisions in a read-and-write S3 library and in a read-and-write SharePoint library (the
/// same two answers: `Succeeds` queues the change for SharePoint). `sp_ok` is the status a
/// `Succeeds` row answers in a read-and-write SharePoint library: `ok` for every row but one
/// that only a SharePoint file has (History's restore, `404` elsewhere).
struct Row {
    act: Act,
    route: &'static str,
    ok: u16,
    s3rw: Option<S3rw>,
    sprw: Option<S3rw>,
    sp_ok: u16,
}

const fn row(act: Act, route: &'static str, ok: u16, s3rw: S3rw, sprw: S3rw) -> Row {
    Row {
        act,
        route,
        ok,
        s3rw: Some(s3rw),
        sprw: Some(sprw),
        sp_ok: ok,
    }
}

const UNAVAILABLE: S3rw = Refused("source_action_unavailable");
const READ_ONLY: S3rw = Refused("source_read_only");
/// A SharePoint file whose bytes ShareCraft never held cannot be made again there.
const NOT_HELD: S3rw = Refused("source_item_not_held");

/// The table: one row per way a guarded route can change a library. Destructive rows (the
/// folder and the library themselves) come last.
///
/// In a read-and-write SharePoint library the content rows (uploads, upload sessions, saves) and
/// the structure rows (new folders, renames, moves and copies inside it, copies into it,
/// deletes) are made at once and queued for SharePoint, and succeed, as do moves into or out of
/// it (a copy, then a delete of the original). The fixture's binned files were put in the bin by the listing, which held
/// none of their bytes, so they cannot be made again in SharePoint (`source_item_not_held`). The
/// library itself is refused as read-only, as in S3, and so are the live checkpoints until a
/// SharePoint file opens in a live room (Task 12).
const ROWS: &[Row] = &[
    row(
        Act::CreateFolder,
        "POST /api/nodes/{id}/children",
        201,
        Succeeds,
        Succeeds,
    ),
    // A blank file is an empty file sent as an upload is.
    row(Act::CreateDoc, "POST /api/docs", 201, Succeeds, Succeeds),
    row(
        Act::Upload,
        "POST /api/docs/upload",
        201,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::UploadReplacing,
        "POST /api/docs/upload",
        200,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::StartNewFile,
        "POST /api/uploads",
        201,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::StartNewVersion,
        "POST /api/uploads",
        201,
        Succeeds,
        Succeeds,
    ),
    row(Act::Chunk, "PUT /api/uploads/{id}", 200, Succeeds, Succeeds),
    row(
        Act::Finish,
        "POST /api/uploads/{id}/finish",
        201,
        Succeeds,
        Succeeds,
    ),
    // Renames, moves and copies inside the library go through the bucket (slice 2); copies into
    // it go through ShareCraft, their files staged for the worker; moves into or out of the
    // library are a copy and then a delete of the original.
    row(
        Act::Rename,
        "PATCH /api/nodes/{id}",
        200,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::MoveWithin,
        "PATCH /api/nodes/{id}",
        200,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::MoveIn,
        "PATCH /api/nodes/{id}",
        200,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::MoveOut,
        "PATCH /api/nodes/{id}",
        200,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::CopyIn,
        "POST /api/nodes/{id}/copy",
        201,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::CopyWithin,
        "POST /api/nodes/{id}/copy",
        201,
        Succeeds,
        Succeeds,
    ),
    // Deletes move the objects into the library's holding folder (slice 2). The binned files
    // of the fixture were put in the bin by the listing, which holds nothing of them: they
    // cannot come back into the library.
    row(
        Act::Delete,
        "DELETE /api/nodes/{id}",
        204,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::Restore,
        "POST /api/bin/{id}/restore",
        200,
        UNAVAILABLE,
        NOT_HELD,
    ),
    row(Act::BulkMove, "POST /api/bulk", 200, Succeeds, Succeeds),
    row(Act::BulkMoveIn, "POST /api/bulk", 200, Succeeds, Succeeds),
    row(Act::BulkMoveOut, "POST /api/bulk", 200, Succeeds, Succeeds),
    row(Act::BulkCopyIn, "POST /api/bulk", 200, Succeeds, Succeeds),
    row(Act::BulkDelete, "POST /api/bulk", 200, Succeeds, Succeeds),
    row(
        Act::BulkRestore,
        "POST /api/bulk",
        200,
        UNAVAILABLE,
        NOT_HELD,
    ),
    row(
        Act::FromTemplate,
        "POST /api/libraries/{id}/from-template",
        201,
        UNAVAILABLE,
        UNAVAILABLE,
    ),
    row(
        Act::Save,
        "PUT /api/docs/{id}/content",
        200,
        Succeeds,
        Succeeds,
    ),
    // History is SharePoint's alone: anywhere else there is no such version (404, also in a
    // read-and-write S3 library, which answers as an ordinary one). In a read-and-write
    // SharePoint library the version of sheet.xlsx the save above replaced is restored:
    // queued as a new save (200).
    Row {
        act: Act::HistoryRestore,
        route: "POST /api/docs/{id}/history/restore",
        ok: 404,
        s3rw: Some(Succeeds),
        sprw: Some(Succeeds),
        sp_ok: 200,
    },
    // In an ordinary library, and in a read-and-write SharePoint library (whose GridCraft files
    // co-author live), these reach the live room's ticket check: the file has no live room
    // here, so no ticket can be held (403). Any other connected library refuses them first; a
    // bucket file never opens in a live room.
    row(
        Act::LiveCheckpoint,
        "PUT /api/docs/{id}/live-checkpoint",
        403,
        READ_ONLY,
        Succeeds,
    ),
    row(
        Act::LiveHash,
        "POST /api/docs/{id}/live-checkpoint/hash",
        403,
        READ_ONLY,
        Succeeds,
    ),
    // A picture for the live room of `live.docx`, whose editor (WordCraft) is the one this
    // server opens in a live room; any other connected library refuses it first.
    row(
        Act::LiveMedia,
        "PUT /api/docs/{id}/live-media/{sha256}",
        204,
        READ_ONLY,
        Succeeds,
    ),
    // Through the bucket like a file's rename, but a save below it waits to be written: the
    // test seeds a failed one of read-me.txt that waits a day, so the answer does not hang on
    // how long the rows above take.
    row(
        Act::RenameFolder,
        "PATCH /api/nodes/{id}",
        200,
        Refused("source_item_saving"),
        Succeeds,
    ),
    row(
        Act::RenameLibrary,
        "PATCH /api/nodes/{id}",
        200,
        READ_ONLY,
        READ_ONLY,
    ),
    row(
        Act::DeleteFolder,
        "DELETE /api/nodes/{id}",
        204,
        Succeeds,
        Succeeds,
    ),
    row(
        Act::DeleteLibrary,
        "DELETE /api/nodes/{id}",
        204,
        READ_ONLY,
        READ_ONLY,
    ),
];

/// What a read-and-write file-share library does with each row (owned by the file-share track;
/// it starts as the SharePoint decisions, `sprw`, and the track sets its own).
const SHARE_RW: &[(Act, S3rw)] = &[
    (Act::CreateFolder, Succeeds),
    (Act::CreateDoc, Succeeds),
    (Act::Upload, Succeeds),
    (Act::UploadReplacing, Succeeds),
    (Act::StartNewFile, Succeeds),
    (Act::StartNewVersion, Succeeds),
    (Act::Chunk, Succeeds),
    (Act::Finish, Succeeds),
    (Act::Rename, Succeeds),
    (Act::MoveWithin, Succeeds),
    (Act::MoveIn, Succeeds),
    (Act::MoveOut, Succeeds),
    (Act::CopyIn, Succeeds),
    (Act::CopyWithin, Succeeds),
    (Act::Delete, Succeeds),
    (Act::Restore, NOT_HELD),
    (Act::BulkMove, Succeeds),
    (Act::BulkMoveIn, Succeeds),
    (Act::BulkMoveOut, Succeeds),
    (Act::BulkCopyIn, Succeeds),
    (Act::BulkDelete, Succeeds),
    (Act::BulkRestore, NOT_HELD),
    (Act::FromTemplate, UNAVAILABLE),
    (Act::HistoryRestore, Succeeds),
    (Act::Save, Succeeds),
    (Act::LiveCheckpoint, Succeeds),
    (Act::LiveHash, Succeeds),
    (Act::LiveMedia, Succeeds),
    (Act::RenameFolder, Succeeds),
    (Act::RenameLibrary, READ_ONLY),
    (Act::DeleteFolder, Succeeds),
    (Act::DeleteLibrary, READ_ONLY),
];

/// The files of the fixture's `docs` folder, each for its own row.
const DOCS_FILES: &[&str] = &[
    "rename-me.txt",
    "move-me.txt",
    "move-out.txt",
    "delete-me.txt",
    "copy-me.txt",
    "version.txt",
    "replace-me.txt",
    "bulk-move.txt",
    "bulk-move-out.txt",
    "bulk-delete.txt",
    "sheet.xlsx",
    "live.docx",
    "read-me.txt",
];
/// Files of `docs` that are in the recycle bin once the fixture is made.
const BINNED: &[&str] = &["restore-me.txt", "bulk-restore.txt"];
/// The files of the fixture's `doomed` folder, which a row deletes, and of `other`.
const DOOMED_FILES: &[&str] = &["inside.txt"];
const OTHER_FILES: &[&str] = &["kept.txt"];
/// The files of the folder outside the library.
const OUTSIDE_FILES: &[&str] = &[
    "move-in.txt",
    "copy-in.txt",
    "bulk-move-in.txt",
    "bulk-copy-in.txt",
];

fn bytes_of(name: &str) -> Vec<u8> {
    format!("contents of {name}\n").into_bytes()
}

fn sha_hex(bytes: &[u8]) -> String {
    BlobRef::of(bytes).hex()
}

/// Lists WordCraft in `live_editors` and installs a stub build declaring `wordcraft/1`, so a
/// `.docx` file opens in a live room; the rows' other files open as they did.
fn enable_live_wordcraft(config: &mut server::Config) {
    config.live_editors = vec![records::Editor::WordCraft];
    let path = common::install_stub_editor(config, "wordcraft").join("editor.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["live"] = json!({
        "protocol": protocol::live::LIVE_PROTOCOL,
        "format": "wordcraft/1",
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
}

/// A server, a fake GitHub, an administrator, Olive (owner of the site), Bob (no access) and
/// a template library with a template in the site.
struct Env {
    server: TestServer,
    fake: FakeGithub,
    share: FakeShare,
    s3: FakeS3,
    graph: FakeGraph,
    /// The fake Graph's one drive, `team/Documents`.
    drive: String,
    state: AppState,
    admin: TestUser,
    olive: TestUser,
    bob: TestUser,
    site: String,
    /// The harness's own library, where the folders outside the fixtures' libraries go.
    elsewhere: String,
    template: String,
}

/// A library and its items, made by [`Env::fixture`]; ids as text.
struct Fixture {
    library: String,
    docs: String,
    other: String,
    doomed: String,
    /// Outside the library.
    outside: String,
    /// By name: the files of `docs`, `other`, `doomed` and the outside folder, and the binned
    /// ones.
    items: HashMap<String, String>,
    /// Per user: an upload session with every byte received (to finish) and an empty one (to
    /// send a chunk to), both for new files in the library.
    sessions: HashMap<String, (String, String)>,
}

impl Fixture {
    fn item(&self, name: &str) -> &str {
        self.items
            .get(name)
            .unwrap_or_else(|| panic!("{name} is not in the fixture"))
    }
}

impl Env {
    async fn new() -> Env {
        let fake = start_fake_github(OWNER, REPO).await;
        let origin = fake.origin();
        let graph = FakeGraph::start(fake_graph::Config::default()).unwrap();
        let drive = graph.add_drive("team", "Documents").unwrap();
        assert!(graph.set_grant_role("team", "write"));
        let bases = GraphBases::loopback(&graph.graph_base(), &graph.graph_base()).unwrap();
        let server = spawn_server_config(|c| {
            c.github_api = origin;
            c.graph_test_bases = Some(bases);
            // History's restore waits for a save's room to close.
            c.room_grace = common::SHORT_GRACE;
            enable_live_wordcraft(c);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let olive = server.user("Olive Owner").await;
        let bob = server.user("Bob Nobody").await;
        let elsewhere = common::Site::library(&server).await;
        let state = server.app_state().await;
        let share = FakeShare::new(SHARE_ROOT);
        state.shares().set_fs(Arc::new(share.clone()));
        let s3 = FakeS3::start().await;
        s3.bucket(S3_BUCKET);
        s3.require_keys(S3_KEY_ID, S3_SECRET);
        let db = server.records_db();
        db.set_setting(admin.id, SHARE_ROOTS, json!([SHARE_ROOT]))
            .await
            .unwrap();
        let site = db.node(elsewhere).await.unwrap().unwrap().site;
        db.set_node_access(admin.id, site, Principal::User(olive.id), Some("owner"))
            .await
            .unwrap();
        let mut env = Env {
            server,
            fake,
            share,
            s3,
            graph,
            drive,
            state,
            admin,
            olive,
            bob,
            site: site.0.to_string(),
            elsewhere: elsewhere.0.to_string(),
            template: String::new(),
        };
        let templates = env.new_library("Templates", "template").await;
        env.template = env.upload(&templates, "Budget.xlsx").await;
        env
    }

    async fn call(
        &self,
        user: &TestUser,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(Some(user))
            .request(method, self.server.url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        answer(request.send().await.unwrap()).await
    }

    async fn new_library(&self, name: &str, kind: &str) -> String {
        let (status, body) = self
            .call(
                &self.admin,
                Method::POST,
                &format!("/api/sites/{}/libraries", self.site),
                Some(json!({ "name": name, "kind": kind })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    async fn folder(&self, parent: &str, name: &str) -> String {
        let (status, body) = self
            .call(
                &self.admin,
                Method::POST,
                &format!("/api/nodes/{parent}/children"),
                Some(json!({ "kind": "folder", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    /// Uploads `name` (with [`bytes_of`] it) into `parent` as the administrator; its id.
    async fn upload(&self, parent: &str, name: &str) -> String {
        let response = self
            .server
            .http(Some(&self.admin))
            .post(self.server.url("/api/docs/upload"))
            .query(&[("parent", parent), ("name", name)])
            .body(bytes_of(name))
            .send()
            .await
            .unwrap();
        let (status, body) = answer(response).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        body["id"].as_str().unwrap().to_owned()
    }

    /// The live children of `parent`, by name, as the administrator sees them.
    async fn children(&self, parent: &str) -> HashMap<String, String> {
        let (status, page) = self
            .call(
                &self.admin,
                Method::GET,
                &format!("/api/nodes/{parent}/children"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name"].as_str().unwrap().to_owned(),
                    item["id"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Every live item at or below `node`: `(path, id)`, sorted.
    async fn tree(&self, node: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut todo = vec![(String::new(), node.to_owned())];
        while let Some((path, id)) = todo.pop() {
            for (name, child) in self.children(&id).await {
                let child_path = format!("{path}/{name}");
                let kind = self
                    .server
                    .records_db()
                    .node(NodeId(child.parse().unwrap()))
                    .await
                    .unwrap()
                    .unwrap()
                    .kind;
                if kind == NodeKind::Folder {
                    todo.push((child_path.clone(), child.clone()));
                }
                out.push((child_path, child));
            }
        }
        out.sort();
        out
    }

    /// An upload session started by `user` for a new file named `name` in `parent`, of two
    /// bytes; with `full`, both bytes sent.
    async fn session(&self, user: &TestUser, parent: &str, name: &str, full: bool) -> String {
        let (status, body) = self
            .call(
                user,
                Method::POST,
                "/api/uploads",
                Some(json!({
                    "parent": parent,
                    "name": name,
                    "size": 2,
                    "sha256": sha_hex(b"ab"),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_owned();
        if full {
            let (status, body) = self.chunk(user, &id).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        id
    }

    async fn chunk(&self, user: &TestUser, session: &str) -> (StatusCode, Value) {
        let response = self
            .server
            .http(Some(user))
            .put(self.server.url(&format!("/api/uploads/{session}")))
            .header(CONTENT_RANGE, "bytes 0-1/2")
            .body(b"ab".to_vec())
            .send()
            .await
            .unwrap();
        answer(response).await
    }

    async fn sync(&self, library: &str) {
        let library = NodeId(library.parse().unwrap());
        sync_once(&self.state, library, OffsetDateTime::now_utc())
            .await
            .unwrap()
            .expect("the library changed");
    }

    /// A library with a `docs` folder of [`DOCS_FILES`] (and [`BINNED`] in the bin), a
    /// `doomed` folder of [`DOOMED_FILES`] and an `other` folder of [`OTHER_FILES`]; a folder
    /// of [`OUTSIDE_FILES`] outside it; and upload sessions for each of `users`. With
    /// `connected`, the library is connected to the fake's branch and its items come from the
    /// sync; otherwise the administrator makes them.
    async fn fixture(&self, connected: bool, users: &[&TestUser]) -> Fixture {
        self.fixture_for(connected.then_some(SourceKind::Github), users)
            .await
    }

    async fn share_fixture(&self, users: &[&TestUser]) -> Fixture {
        self.fixture_for(Some(SourceKind::Share), users).await
    }

    async fn fixture_for(&self, source: Option<SourceKind>, users: &[&TestUser]) -> Fixture {
        let suffix = Uuid::new_v4().simple().to_string();
        let library = self
            .new_library(&format!("Library {suffix}"), "document")
            .await;
        let outside = self
            .folder(&self.elsewhere, &format!("Outside {suffix}"))
            .await;
        let mut items = HashMap::new();
        for name in OUTSIDE_FILES {
            items.insert((*name).to_owned(), self.upload(&outside, name).await);
        }
        // Started while the library is empty, so the connection is possible after.
        let mut sessions = HashMap::new();
        for user in users {
            let finish = self
                .session(user, &library, &format!("finish-{}.txt", user.id.0), true)
                .await;
            let chunk = self
                .session(user, &library, &format!("chunk-{}.txt", user.id.0), false)
                .await;
            sessions.insert(user.email.clone(), (finish, chunk));
        }
        let (docs, other, doomed);
        if let Some(source) = source {
            self.connect(&library, source).await;
            let mut tree: Vec<(String, Vec<u8>)> = Vec::new();
            for name in DOCS_FILES.iter().chain(BINNED) {
                tree.push((format!("docs/{name}"), bytes_of(name)));
            }
            for name in DOOMED_FILES {
                tree.push((format!("doomed/{name}"), bytes_of(name)));
            }
            for name in OTHER_FILES {
                tree.push((format!("other/{name}"), bytes_of(name)));
            }
            let files: Vec<(&str, Vec<u8>)> =
                tree.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
            match source {
                SourceKind::Github => {
                    self.fake.commit("main", &files);
                }
                SourceKind::Share => {
                    for (path, bytes) in &files {
                        self.share.put(path, bytes);
                    }
                }
                SourceKind::S3 => {
                    for (path, bytes) in &files {
                        self.s3.put(S3_BUCKET, path, bytes);
                    }
                }
                SourceKind::SharePoint => {
                    for (path, bytes) in &files {
                        self.graph_put(path, bytes);
                    }
                }
            }
            self.sync(&library).await;
            let top = self.children(&library).await;
            docs = top["docs"].clone();
            other = top["other"].clone();
            doomed = top["doomed"].clone();
            items.extend(self.children(&docs).await);
            items.extend(self.children(&other).await);
            items.extend(self.children(&doomed).await);
            // The binned files leave the branch: the sync deletes them to the bin.
            let kept: Vec<(&str, Vec<u8>)> = files
                .into_iter()
                .filter(|(path, _)| !BINNED.iter().any(|b| path.ends_with(b)))
                .collect();
            match source {
                SourceKind::Github => {
                    self.fake.commit("main", &kept);
                    self.sync(&library).await;
                    // Through the switch and straight back in the records, so each file's
                    // content is held as the switch holds it: a test that makes the library
                    // read and write (as the records do) then edits it as one switched would.
                    let path = format!("/api/libraries/{library}/source");
                    for body in [
                        json!({ "token": "github_pat_fixture_token" }),
                        json!({ "mode": "read_write" }),
                    ] {
                        let (status, answer) = self
                            .call(&self.admin, Method::PATCH, &path, Some(body))
                            .await;
                        assert_eq!(status, StatusCode::OK, "{answer}");
                    }
                    self.server
                        .records_db()
                        .set_source_mode(NodeId(library.parse().unwrap()), SourceMode::ReadOnly)
                        .await
                        .unwrap();
                }
                SourceKind::SharePoint => {
                    let drive = self.graph_drive();
                    for name in BINNED {
                        let id = self.graph_id(&format!("docs/{name}"));
                        assert!(self.graph.delete(&drive, &id), "{name}");
                    }
                    let library_id = NodeId(library.parse().unwrap());
                    let missing_at = OffsetDateTime::now_utc();
                    for at in [missing_at, missing_at + time::Duration::seconds(301)] {
                        sync_once(&self.state, library_id, at).await.unwrap();
                    }
                }
                SourceKind::Share | SourceKind::S3 => {
                    for name in BINNED {
                        let path = format!("docs/{name}");
                        if source == SourceKind::S3 {
                            self.s3.remove(S3_BUCKET, &path);
                        } else {
                            self.share.remove(&path);
                        }
                    }
                    let library_id = NodeId(library.parse().unwrap());
                    let missing_at = OffsetDateTime::now_utc();
                    sync_once(&self.state, library_id, missing_at)
                        .await
                        .unwrap()
                        .expect("the share changed");
                    sync_once(
                        &self.state,
                        library_id,
                        missing_at + time::Duration::seconds(301),
                    )
                    .await
                    .unwrap()
                    .expect("the missing share files were recycled");
                    // sheet.xlsx opened once, so ShareCraft holds the share's version of it, as
                    // the holder of a read-and-write share library would: History offers it
                    // after a save.
                    if source == SourceKind::Share {
                        let response = self
                            .server
                            .http(Some(&self.admin))
                            .get(
                                self.server
                                    .url(&format!("/api/docs/{}/content", items["sheet.xlsx"])),
                            )
                            .send()
                            .await
                            .unwrap();
                        assert_eq!(response.status(), StatusCode::OK);
                        // Every item named by its path on the share, as the switch to read
                        // and write names them (the read-and-write test sets the mode directly).
                        self.server
                            .records_db()
                            .adopt_share_paths(library_id)
                            .await
                            .unwrap();
                    }
                }
            }
            let live = self.children(&docs).await;
            for name in BINNED {
                assert!(!live.contains_key(*name), "{name} is still live");
            }
        } else {
            docs = self.folder(&library, "docs").await;
            other = self.folder(&library, "other").await;
            doomed = self.folder(&library, "doomed").await;
            for name in DOCS_FILES.iter().chain(BINNED) {
                items.insert((*name).to_owned(), self.upload(&docs, name).await);
            }
            for name in DOOMED_FILES {
                items.insert((*name).to_owned(), self.upload(&doomed, name).await);
            }
            for name in OTHER_FILES {
                items.insert((*name).to_owned(), self.upload(&other, name).await);
            }
            for name in BINNED {
                let (status, body) = self
                    .call(
                        &self.admin,
                        Method::DELETE,
                        &format!("/api/nodes/{}", items[*name]),
                        None,
                    )
                    .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            }
        }
        for name in DOCS_FILES.iter().chain(BINNED).chain(OTHER_FILES) {
            assert!(items.contains_key(*name), "{name} is missing");
        }
        Fixture {
            library,
            docs,
            other,
            doomed,
            outside,
            items,
            sessions,
        }
    }

    /// Connects the empty `library` to the fake's `octo-org/docs` branch `main` (the records
    /// API: the HTTP route comes with Task 6).
    async fn connect(&self, library: &str, kind: SourceKind) {
        if kind == SourceKind::S3 {
            self.connect_s3(library).await;
            return;
        }
        if kind == SourceKind::SharePoint {
            self.connect_sharepoint(library).await;
            return;
        }
        self.server
            .records_db()
            .connect_source(&NewSource {
                library: NodeId(library.parse().unwrap()),
                kind,
                owner: if kind == SourceKind::Github {
                    OWNER.to_owned()
                } else {
                    String::new()
                },
                repo: if kind == SourceKind::Github {
                    REPO.to_owned()
                } else {
                    String::new()
                },
                branch: if kind == SourceKind::Github {
                    "main".to_owned()
                } else {
                    String::new()
                },
                folder: String::new(),
                location: (kind == SourceKind::Share).then(|| SHARE_ROOT.to_owned()),
                mode: SourceMode::ReadOnly,
                token: None,
                poll_seconds: 300,
                connected_by: self.admin.id,
            })
            .await
            .unwrap();
    }

    /// Connects the empty `library` to the S3 fake's bucket, with its endpoint approved and the
    /// key sealed as the S3 suites seal it.
    async fn connect_s3(&self, library: &str) {
        let library = NodeId(library.parse().unwrap());
        let db = self.server.records_db();
        sqlx::query(
            "insert into settings (key, value, changed_at) values ($1, $2, now()) \
             on conflict (key) do update set value = excluded.value",
        )
        .bind(S3_ENDPOINTS)
        .bind(json!([{
            "name": S3_ENDPOINT,
            "url": self.s3.origin(),
            "region": "us-east-1",
            "path_style": true,
            "allow": ["127.0.0.0/8"],
        }]))
        .execute(db.test_pool())
        .await
        .unwrap();
        let token = self
            .state
            .secret_store()
            .put(&db, S3_SECRET.as_bytes(), &token_context(library))
            .await
            .unwrap();
        let place = S3Place {
            endpoint: S3_ENDPOINT.to_owned(),
            bucket: S3_BUCKET.to_owned(),
            prefix: String::new(),
            access_key_id: S3_KEY_ID.to_owned(),
            versioning: Versioning::Unknown,
            conditional: Tri::Unknown,
        };
        db.connect_s3_source(
            &NewSource {
                library,
                kind: SourceKind::S3,
                owner: String::new(),
                repo: String::new(),
                branch: String::new(),
                folder: String::new(),
                location: Some(s3_location(S3_ENDPOINT, S3_BUCKET, "")),
                mode: SourceMode::ReadOnly,
                token: Some(token),
                poll_seconds: 300,
                connected_by: self.admin.id,
            },
            &place,
        )
        .await
        .unwrap();
    }

    /// The fake Graph's one drive (`team/Documents`).
    fn graph_drive(&self) -> String {
        self.drive.clone()
    }

    /// The id of the item at `path` (`/`-separated) of the fake Graph's drive.
    fn graph_id(&self, path: &str) -> String {
        let drive = self.graph_drive();
        let mut at = self.graph.root_id(&drive).unwrap();
        for name in path.split('/') {
            at = self
                .graph
                .child(&drive, &at, name)
                .unwrap_or_else(|| panic!("{path} is not in the fake Graph"));
        }
        at
    }

    /// A file at `path` of the fake Graph's drive, with the folders on its way.
    fn graph_put(&self, path: &str, bytes: &[u8]) {
        let drive = self.graph_drive();
        let mut at = self.graph.root_id(&drive).unwrap();
        let mut names: Vec<&str> = path.split('/').collect();
        let file = names.pop().unwrap();
        for name in names {
            at = match self.graph.child(&drive, &at, name) {
                Some(id) => id,
                None => self.graph.add_folder(&drive, &at, name).unwrap(),
            };
        }
        self.graph.add_file(&drive, &at, file, bytes).unwrap();
    }

    /// Connects the empty `library` read-only to the fake Graph's drive, through an approved
    /// tenant and library as an administrator sets them up.
    async fn connect_sharepoint(&self, library: &str) {
        let tenant = Uuid::new_v4();
        let config = self.graph.config();
        let (status, answer) = self
            .call(
                &self.admin,
                Method::PUT,
                &format!("/api/settings/microsoft365/tenants/{tenant}"),
                Some(json!({
                    "name": "Fake Org",
                    "address": "fake.sharepoint.com",
                    "client_id": config.client_id,
                    "client_secret": config.secret,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (status, answer) = self
            .call(
                &self.admin,
                Method::POST,
                "/api/settings/microsoft365/libraries",
                Some(json!({
                    "tenant": tenant,
                    "address": "https://fake.sharepoint.com/sites/team/Documents",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let approval: Uuid = answer["id"].as_str().unwrap().parse().unwrap();
        self.server
            .records_db()
            .connect_graph_source(
                &NewSource {
                    library: NodeId(library.parse().unwrap()),
                    kind: SourceKind::SharePoint,
                    owner: String::new(),
                    repo: String::new(),
                    branch: String::new(),
                    folder: String::new(),
                    location: None,
                    mode: SourceMode::ReadOnly,
                    token: None,
                    poll_seconds: 300,
                    connected_by: self.admin.id,
                },
                &NewGraphState {
                    approval,
                    folder_id: None,
                    show_restricted: false,
                },
            )
            .await
            .unwrap();
    }

    /// The current revision of the document `doc`.
    async fn revision(&self, doc: &str) -> Option<String> {
        let (status, body) = self
            .call(&self.admin, Method::GET, &format!("/api/docs/{doc}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["revision"].as_str().map(str::to_owned)
    }

    /// Does `act` on `fx` as `user`.
    async fn perform(&self, fx: &Fixture, user: &TestUser, act: Act) -> (StatusCode, Value) {
        let (method, path, body) = match act {
            Act::CreateFolder => (
                Method::POST,
                format!("/api/nodes/{}/children", fx.docs),
                json!({ "kind": "folder", "name": format!("New folder {}", user.id.0) }),
            ),
            Act::CreateDoc => (
                Method::POST,
                "/api/docs".to_owned(),
                // A blank WordCraft file, one per person: a plain text document is made only in
                // ShareCraft's own storage.
                json!({
                    "parent": fx.docs,
                    "name": format!("Notes {}.docx", user.id.0),
                    "editor": "wordcraft",
                }),
            ),
            Act::Upload | Act::UploadReplacing => {
                // One new file per person: the S3 table runs every row for two on one fixture.
                let uploaded = format!("uploaded-{}.txt", user.id.0);
                let (name, mut query) = if act == Act::Upload {
                    (uploaded.as_str(), vec![])
                } else {
                    ("replace-me.txt", vec![("on_conflict", "replace")])
                };
                query.push(("parent", fx.docs.as_str()));
                query.push(("name", name));
                let response = self
                    .server
                    .http(Some(user))
                    .post(self.server.url("/api/docs/upload"))
                    .query(&query)
                    .body(b"new bytes".to_vec())
                    .send()
                    .await
                    .unwrap();
                return answer(response).await;
            }
            Act::StartNewFile => (
                Method::POST,
                "/api/uploads".to_owned(),
                json!({
                    "parent": fx.docs,
                    "name": format!("started-{}.txt", user.id.0),
                    "size": 2,
                    "sha256": sha_hex(b"ab"),
                }),
            ),
            Act::StartNewVersion => {
                let doc = fx.item("version.txt");
                (
                    Method::POST,
                    "/api/uploads".to_owned(),
                    json!({
                        "doc": doc,
                        "size": 2,
                        "sha256": sha_hex(b"ab"),
                        "base": self.revision(doc).await,
                    }),
                )
            }
            Act::Chunk => return self.chunk(user, &fx.sessions[&user.email].1).await,
            Act::Finish => (
                Method::POST,
                format!("/api/uploads/{}/finish", fx.sessions[&user.email].0),
                Value::Null,
            ),
            Act::Rename => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.item("rename-me.txt")),
                json!({ "name": "renamed.txt" }),
            ),
            Act::MoveWithin => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.item("move-me.txt")),
                json!({ "parent": fx.other }),
            ),
            Act::MoveIn => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.item("move-in.txt")),
                json!({ "parent": fx.docs }),
            ),
            Act::MoveOut => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.item("move-out.txt")),
                json!({ "parent": fx.outside }),
            ),
            Act::CopyIn => (
                Method::POST,
                format!("/api/nodes/{}/copy", fx.item("copy-in.txt")),
                // A name of its own: a copy into a bucket never takes a taken name.
                json!({
                    "parent": fx.docs,
                    "name": format!("copy-in-{}.txt", Uuid::new_v4().simple()),
                }),
            ),
            Act::CopyWithin => (
                Method::POST,
                format!("/api/nodes/{}/copy", fx.item("copy-me.txt")),
                // A name of its own: a copy never takes a taken name, and each person copies.
                json!({
                    "parent": fx.other,
                    "name": format!("copy-{}.txt", Uuid::new_v4().simple()),
                }),
            ),
            Act::Delete => (
                Method::DELETE,
                format!("/api/nodes/{}", fx.item("delete-me.txt")),
                Value::Null,
            ),
            Act::Restore => (
                Method::POST,
                format!("/api/bin/{}/restore", fx.item("restore-me.txt")),
                Value::Null,
            ),
            Act::BulkMove => bulk("move", fx.item("bulk-move.txt"), Some(&fx.other)),
            Act::BulkMoveIn => bulk("move", fx.item("bulk-move-in.txt"), Some(&fx.docs)),
            Act::BulkMoveOut => bulk("move", fx.item("bulk-move-out.txt"), Some(&fx.outside)),
            Act::BulkCopyIn => bulk("copy", fx.item("bulk-copy-in.txt"), Some(&fx.docs)),
            Act::BulkDelete => bulk("delete", fx.item("bulk-delete.txt"), None),
            Act::BulkRestore => bulk("restore", fx.item("bulk-restore.txt"), None),
            Act::FromTemplate => (
                Method::POST,
                format!("/api/libraries/{}/from-template", fx.library),
                json!({ "template": self.template, "parent": fx.docs }),
            ),
            Act::HistoryRestore => return self.restore_version(fx, user).await,
            Act::LiveMedia => return self.put_picture(fx, user).await,
            Act::Save => return self.save(fx, user).await,
            Act::LiveCheckpoint => (
                Method::PUT,
                format!(
                    "/api/docs/{}/live-checkpoint?ticket={}&at=0",
                    fx.item("sheet.xlsx"),
                    Uuid::new_v4()
                ),
                Value::Null,
            ),
            Act::LiveHash => (
                Method::POST,
                format!("/api/docs/{}/live-checkpoint/hash", fx.item("sheet.xlsx")),
                json!({
                    "ticket": Uuid::new_v4(),
                    "at": 0,
                    "sha256": "ab".repeat(32),
                    "session_sha256": "cd".repeat(32),
                }),
            ),
            Act::RenameFolder => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.docs),
                json!({ "name": "papers" }),
            ),
            Act::RenameLibrary => (
                Method::PATCH,
                format!("/api/nodes/{}", fx.library),
                json!({ "name": format!("Renamed {}", Uuid::new_v4().simple()) }),
            ),
            Act::DeleteFolder => (
                Method::DELETE,
                format!("/api/nodes/{}", fx.doomed),
                Value::Null,
            ),
            Act::DeleteLibrary => (
                Method::DELETE,
                format!("/api/nodes/{}", fx.library),
                Value::Null,
            ),
        };
        let body = (!body.is_null()).then_some(body);
        self.call(user, method, &path, body).await
    }

    /// A picture put for the live room of `live.docx` by `user`.
    async fn put_picture(&self, fx: &Fixture, user: &TestUser) -> (StatusCode, Value) {
        let doc = fx.item("live.docx");
        let bytes = b"picture";
        let path = format!("/api/docs/{doc}/live-media/{}", sha_hex(bytes));
        let response = self
            .server
            .http(Some(user))
            .put(self.server.url(&path))
            .header(reqwest::header::CONTENT_TYPE, "image/png")
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        answer(response).await
    }

    /// A restore of a version of `sheet.xlsx` through History, by `user`: the oldest version
    /// History offers to restore, or (where History has none) a made-up one.
    async fn restore_version(&self, fx: &Fixture, user: &TestUser) -> (StatusCode, Value) {
        let doc = fx.item("sheet.xlsx");
        let (status, history) = self
            .call(user, Method::GET, &format!("/api/docs/{doc}/history"), None)
            .await;
        let revision = if status == StatusCode::OK {
            history["versions"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|row| row["can_restore"] == true)
                .and_then(|row| row["revision"].as_str())
                .unwrap_or_else(|| panic!("nothing to restore: {history}"))
                .to_owned()
        } else {
            "ab".repeat(20)
        };
        // A restore waits while the file's room is open; an earlier row's editor leaves one
        // open for its grace, so try again until it has closed.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let answer = self
                .call(
                    user,
                    Method::POST,
                    &format!("/api/docs/{doc}/history/restore"),
                    Some(json!({ "revision": revision })),
                )
                .await;
            let open =
                answer.0 == StatusCode::CONFLICT && answer.1["error"] == "sharepoint_room_open";
            if !open || tokio::time::Instant::now() > deadline {
                return answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// A save of `sheet.xlsx` through `PUT /api/docs/{id}/content`, by `user` from an editor
    /// they opened: with the seat's token when they got it, and with a made-up one otherwise.
    async fn save(&self, fx: &Fixture, user: &TestUser) -> (StatusCode, Value) {
        let doc = fx.item("sheet.xlsx");
        let mut editor =
            FileClient::connect_as(&self.server, DocId(doc.parse().unwrap()), user).await;
        let token = editor.token().unwrap_or_else(|| "no-seat".to_owned());
        let base = self.revision(doc).await;
        let mut request = self
            .server
            .http(Some(user))
            .put(self.server.url(&format!("/api/docs/{doc}/content")))
            .header(SEAT, token)
            .body(b"new sheet".to_vec());
        if let Some(base) = &base {
            request = request.query(&[("base", base.as_str())]);
        }
        let answered = answer(request.send().await.unwrap()).await;
        editor.close().await;
        answered
    }
}

/// What a read-and-write GitHub library does with each row (owned by the GitHub track; it starts
/// as the SharePoint decisions, `sprw`, and the track sets its own).
const GITHUB_RW: &[(Act, S3rw)] = &[
    (Act::CreateFolder, Succeeds),
    (Act::CreateDoc, Succeeds),
    (Act::Upload, Succeeds),
    (Act::UploadReplacing, Succeeds),
    (Act::StartNewFile, Succeeds),
    (Act::StartNewVersion, Succeeds),
    (Act::Chunk, Succeeds),
    (Act::Finish, Succeeds),
    (Act::Rename, Succeeds),
    (Act::MoveWithin, Succeeds),
    (Act::MoveIn, Succeeds),
    (Act::MoveOut, Succeeds),
    (Act::CopyIn, Succeeds),
    (Act::CopyWithin, Succeeds),
    (Act::Delete, Succeeds),
    // The binned files left the branch before the switch, so their content was never held.
    (Act::Restore, NOT_HELD),
    (Act::BulkMove, Succeeds),
    (Act::BulkMoveIn, Succeeds),
    (Act::BulkMoveOut, Succeeds),
    (Act::BulkCopyIn, Succeeds),
    (Act::BulkDelete, Succeeds),
    (Act::BulkRestore, NOT_HELD),
    (Act::FromTemplate, UNAVAILABLE),
    (Act::HistoryRestore, Succeeds),
    (Act::Save, Succeeds),
    // A GitHub GridCraft file co-authors in a live room (D178): the live routes reach the room's
    // ticket check, as in a SharePoint library.
    (Act::LiveCheckpoint, Succeeds),
    (Act::LiveHash, Succeeds),
    (Act::LiveMedia, Succeeds),
    (Act::RenameFolder, Succeeds),
    (Act::RenameLibrary, READ_ONLY),
    (Act::DeleteFolder, Succeeds),
    (Act::DeleteLibrary, READ_ONLY),
];

fn bulk(op: &str, item: &str, parent: Option<&String>) -> (Method, String, Value) {
    let mut body = json!({ "op": op, "items": [item] });
    if let Some(parent) = parent {
        body["parent"] = json!(parent);
    }
    (Method::POST, "/api/bulk".to_owned(), body)
}

async fn answer(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

fn is_bulk(act: Act) -> bool {
    matches!(
        act,
        Act::BulkMove
            | Act::BulkMoveIn
            | Act::BulkMoveOut
            | Act::BulkCopyIn
            | Act::BulkDelete
            | Act::BulkRestore
    )
}

/// Whether `act` moves an item across the edge of the fixture's library.
fn moves_across(act: Act) -> bool {
    matches!(
        act,
        Act::MoveIn | Act::MoveOut | Act::BulkMoveIn | Act::BulkMoveOut
    )
}

/// Fails unless `answer` is the refusal (for a bulk request, its one item's).
fn assert_refused(act: Act, who: &str, (status, body): &(StatusCode, Value)) {
    if is_bulk(act) {
        assert_eq!(*status, StatusCode::OK, "{act:?} as {who}: {body}");
        assert_eq!(body[0]["ok"], false, "{act:?} as {who}: {body}");
        assert_eq!(
            body[0]["error"], "source_read_only",
            "{act:?} as {who}: {body}"
        );
    } else {
        assert_eq!(*status, StatusCode::CONFLICT, "{act:?} as {who}: {body}");
        assert_eq!(
            body["error"], "source_read_only",
            "{act:?} as {who}: {body}"
        );
        assert_eq!(body["message"], MESSAGE, "{act:?} as {who}: {body}");
    }
}

/// Every row of [`ROWS`], in a connected library, as its owner and as an administrator:
/// `409 source_read_only` with the message (one item refused for a bulk request), and the
/// library's items, their versions and the recycle bin unchanged after all of them. The sync
/// still changes the library afterwards.
#[tokio::test]
async fn every_content_route_refuses_in_a_connected_library() {
    let env = Env::new().await;
    let fx = env.fixture(true, &[&env.olive, &env.admin]).await;
    let before = env.tree(&fx.library).await;
    let revisions_before: Vec<Option<String>> = {
        let mut out = Vec::new();
        for (_, id) in &before {
            out.push(
                env.server
                    .records_db()
                    .document(DocId(id.parse().unwrap()))
                    .await
                    .unwrap()
                    .and_then(|d| d.revision),
            );
        }
        out
    };
    let outside_before = env.tree(&fx.outside).await;
    let library_id = NodeId(fx.library.parse().unwrap());
    let library_before = env
        .server
        .records_db()
        .node(library_id)
        .await
        .unwrap()
        .unwrap();

    for (user, who) in [(&env.olive, "owner"), (&env.admin, "administrator")] {
        for row in ROWS {
            let answered = env.perform(&fx, user, row.act).await;
            assert_refused(row.act, who, &answered);
        }
    }

    assert_eq!(env.tree(&fx.library).await, before, "the library changed");
    // RenameLibrary and DeleteLibrary left the library itself as it was.
    let library_after = env
        .server
        .records_db()
        .node(library_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        library_after.name, library_before.name,
        "the library was renamed"
    );
    assert!(!library_after.deleted, "the library was deleted");
    assert_eq!(library_after.parent, library_before.parent);
    let mut revisions_after = Vec::new();
    for (_, id) in &before {
        revisions_after.push(
            env.server
                .records_db()
                .document(DocId(id.parse().unwrap()))
                .await
                .unwrap()
                .and_then(|d| d.revision),
        );
    }
    assert_eq!(
        revisions_after, revisions_before,
        "a file has a new version"
    );
    assert_eq!(
        env.tree(&fx.outside).await,
        outside_before,
        "the outside folder changed"
    );
    for name in BINNED {
        let node = env
            .server
            .records_db()
            .node(NodeId(fx.item(name).parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        assert!(node.deleted, "{name} was restored");
    }

    // The sync engine, which calls the same tree functions directly, still changes it.
    env.fake.commit(
        "main",
        &[
            ("docs/read-me.txt", b"changed on the branch".to_vec()),
            ("added.txt", b"new on the branch".to_vec()),
        ],
    );
    env.sync(&fx.library).await;
    let top = env.children(&fx.library).await;
    assert!(top.contains_key("added.txt"), "{top:?}");
    assert!(!top.contains_key("other"), "{top:?}");
}

/// The same complete guarded-route table uses the same refusal for a file-share library. The
/// fixture selection is the only difference, so a route added to the table is exercised for
/// both connected-source kinds without a second copy of the table.
#[tokio::test]
async fn every_write_route_is_refused_in_a_share_library() {
    let env = Env::new().await;
    let fx = env.share_fixture(&[&env.olive, &env.admin]).await;
    for (user, who) in [
        (&env.olive, "share owner"),
        (&env.admin, "share administrator"),
    ] {
        for row in ROWS {
            let answered = env.perform(&fx, user, row.act).await;
            assert_refused(row.act, who, &answered);
        }
    }
}

/// The same table against an S3 library: every write route refuses for its owner and for an
/// administrator (the S3 twin of the file-share test above). The table is shared, not copied.
#[tokio::test]
async fn every_write_route_is_refused_in_an_s3_library() {
    let env = Env::new().await;
    let fx = env
        .fixture_for(Some(SourceKind::S3), &[&env.olive, &env.admin])
        .await;
    for (user, who) in [(&env.olive, "s3 owner"), (&env.admin, "s3 administrator")] {
        for row in ROWS {
            let answered = env.perform(&fx, user, row.act).await;
            assert_refused(row.act, who, &answered);
        }
    }
}

/// The `message` of `409 source_action_unavailable`, word for word.
const UNAVAILABLE_MESSAGE: &str = "This cannot be done yet in a library stored in S3.";

/// The `message` of `409 source_item_saving`, word for word.
const ITEM_SAVING_MESSAGE: &str = "This is still being saved to the storage. Try again when saving has finished, or discard the save that failed.";

/// The table against a read-and-write S3 library, for its owner and for an administrator: a
/// `Refused` row answers its code (with its message), and a `Succeeds` row answers as in an
/// ordinary library.
#[tokio::test]
async fn every_guarded_route_follows_its_s3_read_write_decision() {
    let env = Env::new().await;
    let fx = env
        .fixture_for(Some(SourceKind::S3), &[&env.olive, &env.admin])
        .await;
    env.server
        .records_db()
        .set_source_mode(NodeId(fx.library.parse().unwrap()), SourceMode::ReadWrite)
        .await
        .unwrap();
    // A save of read-me.txt (no row touches it) that failed and waits a day, so `docs` has a
    // save waiting below it for the RenameFolder row whatever the worker has written by then.
    {
        let db = env.server.records_db();
        let node = NodeId(fx.item("read-me.txt").parse().unwrap());
        let item = db.source_item_of(node).await.unwrap().expect("tracked");
        let blob = BlobRef::of(b"a save that waits");
        let now = OffsetDateTime::now_utc();
        db.pin_cached(&blob, now).await.unwrap();
        db.stage_write(&NewPendingWrite {
            node,
            library: NodeId(fx.library.parse().unwrap()),
            path: &item.repository_path,
            blob,
            base_tag: item.blob_sha.as_deref(),
            seen_revision: None,
            by: env.olive.id,
            flush: false,
            room: false,
            now,
        })
        .await
        .unwrap();
        assert!(
            db.fail_write(
                node,
                &blob.sha256,
                "held for the RenameFolder row",
                now + time::Duration::days(1),
            )
            .await
            .unwrap()
        );
    }
    for (user, who) in [
        (&env.olive, "s3 read-write owner"),
        (&env.admin, "s3 read-write administrator"),
    ] {
        for row in ROWS {
            // A move across the library's edge is a copy and a delete: the item is gone for the
            // next person, so these rows are checked in `library_moves.rs`.
            if moves_across(row.act) {
                continue;
            }
            let (status, body) = env.perform(&fx, user, row.act).await;
            let code = match row.s3rw.unwrap() {
                Succeeds => {
                    assert_eq!(status.as_u16(), row.ok, "{:?} as {who}: {body}", row.act);
                    continue;
                }
                Refused(code) => code,
            };
            if is_bulk(row.act) {
                assert_eq!(status, StatusCode::OK, "{:?} as {who}: {body}", row.act);
                assert_eq!(body[0]["ok"], false, "{:?} as {who}: {body}", row.act);
                assert_eq!(body[0]["error"], code, "{:?} as {who}: {body}", row.act);
                continue;
            }
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "{:?} as {who}: {body}",
                row.act
            );
            assert_eq!(body["error"], code, "{:?} as {who}: {body}", row.act);
            let message = match code {
                "source_read_only" => MESSAGE,
                "source_item_saving" => ITEM_SAVING_MESSAGE,
                _ => UNAVAILABLE_MESSAGE,
            };
            assert_eq!(body["message"], message, "{:?} as {who}: {body}", row.act);
        }
        // The deletes put their items in the bin, holding their objects: restored through the
        // bucket, so the next person deletes them again.
        for entry in [
            fx.item("delete-me.txt"),
            fx.item("bulk-delete.txt"),
            fx.doomed.as_str(),
        ] {
            let (status, body) = env
                .call(
                    user,
                    Method::POST,
                    &format!("/api/bin/{entry}/restore"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "restore as {who}: {body}");
            assert!(body["renamed"].is_null(), "restore as {who}: {body}");
        }
        // The bulk copy names no name: its original takes a new one, so the next person's copy
        // is not refused as taken.
        let (status, body) = env
            .call(
                user,
                Method::PATCH,
                &format!("/api/nodes/{}", fx.item("bulk-copy-in.txt")),
                Some(json!({
                    "name": format!("bulk-copy-in-{}.txt", Uuid::new_v4().simple()),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "rename as {who}: {body}");
    }
    // Nothing but the uploads, new folders and saves, the copies into the library, the renames,
    // moves and copies inside it, and the deletes into its holding folder and the restores out
    // of it reached the bucket (the finished sessions' files go to the library's top).
    let deleted = [
        "docs/delete-me.txt",
        "docs/bulk-delete.txt",
        "doomed/inside.txt",
    ];
    // The restored folder got a marker, which the next person's delete held with it.
    let held = |key: &str| {
        key.starts_with(".sharecraft-bin/")
            && (key.ends_with("/doomed/") || deleted.iter().any(|path| key.ends_with(path)))
    };
    for (method, key, _) in env.s3.writes() {
        if method == "COPY" {
            assert!(
                [
                    "docs/renamed.txt",
                    "other/move-me.txt",
                    "other/bulk-move.txt"
                ]
                .contains(&key.as_str())
                    || key.starts_with("other/copy-")
                    || deleted.contains(&key.as_str())
                    || key == "doomed/"
                    || held(&key),
                "{key}"
            );
            continue;
        }
        if method == "DELETE" {
            assert!(
                [
                    "docs/rename-me.txt",
                    "docs/move-me.txt",
                    "docs/bulk-move.txt"
                ]
                .contains(&key.as_str())
                    || deleted.contains(&key.as_str())
                    || key == "doomed/"
                    || held(&key),
                "{key}"
            );
            continue;
        }
        assert_eq!(method, "PUT", "{key}");
        assert!(
            key.starts_with("docs/uploaded-")
                // The blank documents, written as uploads are.
                || key.starts_with("docs/Notes ")
                || key.starts_with("finish-")
                || key.starts_with("docs/New folder ")
                || key == "docs/replace-me.txt"
                || key == "docs/sheet.xlsx"
                || key.starts_with("docs/copy-in-")
                || key.starts_with("docs/bulk-copy-in")
                // The restored folder's marker: it had none.
                || key == "doomed/",
            "{key}"
        );
    }
}

/// The table against a read-and-write SharePoint library, for its owner and for an
/// administrator: a `Refused` row answers its code, and a `Succeeds` row answers as in an
/// ordinary library, its change queued for SharePoint. Once the queue is sent, SharePoint holds
/// the uploads, the replaced file and the save with History's restore after it, and nothing else
/// changed there.
#[tokio::test]
async fn every_write_route_in_a_read_write_sharepoint_library() {
    let sprw: Vec<(Act, S3rw)> = ROWS
        .iter()
        .map(|row| (row.act, row.sprw.unwrap()))
        .collect();
    let (env, fx) = every_write_route_in(SourceKind::SharePoint, &sprw).await;

    let later = OffsetDateTime::now_utc() + time::Duration::seconds(60);
    for _ in 0..40 {
        if send_due(&env.state, later).await == 0 {
            break;
        }
    }
    let library = NodeId(fx.library.parse().unwrap());
    let queue = env
        .server
        .records_db()
        .sharepoint_queue(library)
        .await
        .unwrap();
    assert!(queue.is_empty(), "everything was sent: {queue:?}");
    let drive = env.graph_drive();
    let content = |path: &str| env.graph.content(&drive, &env.graph_id(path)).unwrap();
    // `docs` was renamed `papers`.
    for user in [&env.olive, &env.admin] {
        assert_eq!(
            content(&format!("papers/uploaded-{}.txt", user.id.0)),
            b"new bytes"
        );
        assert_eq!(content(&format!("finish-{}.txt", user.id.0)), b"ab");
        env.graph_id(&format!("papers/New folder {}", user.id.0));
    }
    assert_eq!(content("papers/replace-me.txt"), b"new bytes");
    // History's restore came after each save: SharePoint has the version the saves replaced.
    assert_eq!(content("papers/sheet.xlsx"), bytes_of("sheet.xlsx"));
    assert_eq!(content("papers/renamed.txt"), bytes_of("rename-me.txt"));
    assert_eq!(content("other/move-me.txt"), bytes_of("move-me.txt"));
    assert_eq!(content("other/bulk-move.txt"), bytes_of("bulk-move.txt"));
    assert_eq!(content("papers/copy-me.txt"), bytes_of("copy-me.txt"));
    // The deleted items were restored before their deletes went: they are where they were.
    env.graph_id("papers/delete-me.txt");
    env.graph_id("papers/bulk-delete.txt");
    env.graph_id("doomed/inside.txt");
    env.graph_id("other/kept.txt");
    assert!(env.graph.recycle_bin(&drive).is_empty());
    // The items moved out or in stay where they were.
    env.graph_id("papers/move-out.txt");
}

/// The table against a read-and-write file-share library: as the SharePoint test, with the
/// file-share track's decisions.
#[tokio::test]
async fn every_write_route_in_a_read_write_share_library() {
    every_write_route_in(SourceKind::Share, SHARE_RW).await;
}

/// The table against a read-and-write GitHub library: as the SharePoint test, with the GitHub
/// track's decisions.
#[tokio::test]
async fn every_write_route_in_a_read_write_github_library() {
    every_write_route_in(SourceKind::Github, GITHUB_RW).await;
}

/// Every table lists every [`Act`] exactly once.
#[test]
fn every_act_has_one_decision_per_kind() {
    let sprw: Vec<(Act, S3rw)> = ROWS
        .iter()
        .map(|row| (row.act, row.sprw.unwrap()))
        .collect();
    for (name, table) in [
        ("sharepoint", &sprw[..]),
        ("share", SHARE_RW),
        ("github", GITHUB_RW),
    ] {
        for row in ROWS {
            let found = table.iter().filter(|(act, _)| *act == row.act).count();
            assert_eq!(found, 1, "{:?} in the {name} table", row.act);
        }
        assert_eq!(
            table.len(),
            ROWS.len(),
            "the {name} table has no other rows"
        );
    }
}

/// The table's rows against a read-and-write library connected to `kind`, for its owner and for
/// an administrator: a `Refused` row answers its code, and a `Succeeds` row answers as in an
/// ordinary library (the status a SharePoint library answers, `sp_ok`), its change queued for
/// the store. The deletes are restored and the bulk copy's original renamed between the two
/// people. Nothing reaches the store during the requests (the worker is paused). Answers the
/// harness and the fixture, the queue still waiting.
async fn every_write_route_in(kind: SourceKind, table: &[(Act, S3rw)]) -> (Env, Fixture) {
    let env = Env::new().await;
    env.state
        .graphs()
        .set_retries_for_tests(1, std::time::Duration::from_millis(1));
    // The queue is sent by the test, not by the server's worker meanwhile.
    env.state.writes().set_paused_for_tests(true);
    let fx = env.fixture_for(Some(kind), &[&env.olive, &env.admin]).await;
    env.server
        .records_db()
        .set_source_mode(NodeId(fx.library.parse().unwrap()), SourceMode::ReadWrite)
        .await
        .unwrap();
    let writes_before = env.graph.writes();
    let store = kind.as_str();
    for (user, who) in [
        (&env.olive, format!("{store} read-write owner")),
        (&env.admin, format!("{store} read-write administrator")),
    ] {
        for row in ROWS {
            // A move across the library's edge is a copy and a delete: the item is gone for the
            // next person, so these rows are checked in `library_moves.rs`.
            if moves_across(row.act) {
                continue;
            }
            let decision = table
                .iter()
                .find(|(act, _)| *act == row.act)
                .map(|(_, decision)| *decision)
                .unwrap_or_else(|| panic!("{:?} has no {store} decision", row.act));
            let (status, body) = env.perform(&fx, user, row.act).await;
            let code = match decision {
                Succeeds => {
                    assert_eq!(status.as_u16(), row.sp_ok, "{:?} as {who}: {body}", row.act);
                    continue;
                }
                Refused(code) => code,
            };
            if is_bulk(row.act) {
                assert_eq!(status, StatusCode::OK, "{:?} as {who}: {body}", row.act);
                assert_eq!(body[0]["ok"], false, "{:?} as {who}: {body}", row.act);
                assert_eq!(body[0]["error"], code, "{:?} as {who}: {body}", row.act);
                continue;
            }
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "{:?} as {who}: {body}",
                row.act
            );
            assert_eq!(body["error"], code, "{:?} as {who}: {body}", row.act);
            if code == "source_read_only" {
                assert_eq!(body["message"], MESSAGE, "{:?} as {who}: {body}", row.act);
            }
        }
        // The deletes put their items in the bin, their deletes queued: restored, so the next
        // person deletes them again (each comes back as the item SharePoint still has).
        for entry in [
            fx.item("delete-me.txt"),
            fx.item("bulk-delete.txt"),
            fx.doomed.as_str(),
        ] {
            let (status, body) = env
                .call(
                    user,
                    Method::POST,
                    &format!("/api/bin/{entry}/restore"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "restore as {who}: {body}");
            assert!(body["renamed"].is_null(), "restore as {who}: {body}");
        }
        // The bulk copy names no name: its original takes a new one, so the next person's copy
        // is not refused as taken.
        let (status, body) = env
            .call(
                user,
                Method::PATCH,
                &format!("/api/nodes/{}", fx.item("bulk-copy-in.txt")),
                Some(json!({
                    "name": format!("bulk-copy-in-{}.txt", Uuid::new_v4().simple()),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "rename as {who}: {body}");
    }
    // Nothing reached SharePoint during the requests: changes wait in the queue.
    assert_eq!(env.graph.writes(), writes_before);
    (env, fx)
}

/// The same rows in ordinary libraries, as an owner and as an administrator (each with a
/// library of their own, since the rows change it): each succeeds.
#[tokio::test]
async fn the_same_routes_work_in_an_ordinary_library() {
    let env = Env::new().await;
    for (user, who) in [(&env.olive, "owner"), (&env.admin, "administrator")] {
        let fx = env.fixture(false, &[user]).await;
        for row in ROWS {
            let (status, body) = env.perform(&fx, user, row.act).await;
            assert_eq!(status.as_u16(), row.ok, "{:?} as {who}: {body}", row.act);
            if is_bulk(row.act) {
                assert_eq!(body[0]["ok"], true, "{:?} as {who}: {body}", row.act);
            }
        }
    }
}

/// A file or folder copied out of a connected library is an ordinary item where it lands: it
/// can be renamed and changed there. The original stays.
#[tokio::test]
async fn copying_out_of_a_connected_library_works() {
    let env = Env::new().await;
    let fx = env.fixture(true, &[]).await;
    let mut copies = Vec::new();
    for (user, item) in [
        (&env.olive, fx.item("read-me.txt")),
        (&env.admin, fx.other.as_str()),
    ] {
        let (status, body) = env
            .call(
                user,
                Method::POST,
                &format!("/api/nodes/{item}/copy"),
                Some(json!({ "parent": fx.outside })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let copy = body["node"]["id"].as_str().unwrap().to_owned();
        assert_eq!(body["node"]["parent"], fx.outside.as_str());
        let (status, body) = env
            .call(
                user,
                Method::PATCH,
                &format!("/api/nodes/{copy}"),
                Some(json!({ "name": format!("copy {}.txt", Uuid::new_v4().simple()) })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        copies.push(copy);
    }
    // The copied folder came with its file.
    assert!(env.children(&copies[1]).await.contains_key("kept.txt"));
    let read_me = &copies[0];
    let response = env
        .server
        .http(Some(&env.olive))
        .get(env.server.url(&format!("/api/docs/{read_me}/content")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.unwrap().to_vec(),
        bytes_of("read-me.txt")
    );
    // The bulk route copies out too.
    let (status, body) = env
        .call(
            &env.olive,
            Method::POST,
            "/api/bulk",
            Some(json!({ "op": "copy", "items": [fx.item("kept.txt")], "parent": fx.outside })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0]["ok"], true, "{body}");
    // The originals are still in the library.
    assert!(env.children(&fx.docs).await.contains_key("read-me.txt"));
    assert!(env.children(&fx.other).await.contains_key("kept.txt"));
}

/// Moving an item out of a connected library takes it out of the mirror: refused, alone or in
/// bulk, for the owner and an administrator, and the item stays.
#[tokio::test]
async fn moving_out_is_refused() {
    let env = Env::new().await;
    let fx = env.fixture(true, &[]).await;
    for user in [&env.olive, &env.admin] {
        for item in [fx.item("move-out.txt"), fx.other.as_str()] {
            let answered = env
                .call(
                    user,
                    Method::PATCH,
                    &format!("/api/nodes/{item}"),
                    Some(json!({ "parent": fx.outside })),
                )
                .await;
            assert_refused(Act::MoveOut, &user.email, &answered);
            let answered = env
                .call(
                    user,
                    Method::POST,
                    "/api/bulk",
                    Some(json!({ "op": "move", "items": [item], "parent": fx.outside })),
                )
                .await;
            assert_refused(Act::BulkMoveOut, &user.email, &answered);
        }
    }
    assert!(env.children(&fx.docs).await.contains_key("move-out.txt"));
    assert!(env.children(&fx.library).await.contains_key("other"));
    assert!(
        env.children(&fx.outside)
            .await
            .keys()
            .all(|n| OUTSIDE_FILES.contains(&n.as_str()))
    );
}

/// In a connected library, what reads and what changes access still works: the node, its
/// children, the document, its content and preview, the library's settings, the bin; sharing
/// and unsharing, breaking and restoring inheritance, links, requests for access and their
/// approval.
#[tokio::test]
async fn reading_listing_previewing_and_sharing_still_work() {
    let env = Env::new().await;
    let fx = env.fixture(true, &[]).await;
    let file = fx.item("read-me.txt");
    let olive = &env.olive;
    for path in [
        format!("/api/nodes/{}", fx.library),
        format!("/api/nodes/{}/children", fx.library),
        format!("/api/nodes/{}/children", fx.docs),
        format!("/api/nodes/{file}"),
        format!("/api/docs/{file}"),
        format!("/api/docs/{file}/preview"),
        format!("/api/nodes/{file}/access"),
        format!("/api/libraries/{}", fx.library),
        format!("/api/sites/{}/bin", env.site),
        format!("/api/explorer/{}", fx.library),
    ] {
        let (status, body) = env.call(olive, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let response = env
        .server
        .http(Some(olive))
        .get(env.server.url(&format!("/api/docs/{file}/content")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.unwrap().to_vec(),
        bytes_of("read-me.txt")
    );

    // Sharing: Bob gets a role on the file, can read it, and loses it again.
    let (status, body) = env
        .call(
            olive,
            Method::PUT,
            &format!("/api/nodes/{file}/access"),
            Some(json!({ "email": env.bob.email, "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = env
        .call(&env.bob, Method::GET, &format!("/api/docs/{file}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = env
        .call(
            olive,
            Method::DELETE,
            &format!("/api/nodes/{file}/access/user/{}", env.bob.id.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = env
        .call(&env.bob, Method::GET, &format!("/api/docs/{file}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Inheritance.
    for inherit in [false, true] {
        let (status, body) = env
            .call(
                olive,
                Method::POST,
                &format!("/api/nodes/{}/inheritance", fx.docs),
                Some(json!({ "inherit": inherit })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    // A sharing link, made and revoked.
    let (status, link) = env
        .call(
            olive,
            Method::POST,
            &format!("/api/nodes/{file}/links"),
            Some(json!({ "kind": "signed_in", "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{link}");
    let (status, body) = env
        .call(
            olive,
            Method::DELETE,
            &format!("/api/links/{}", link["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // Bob asks for access and Olive approves it.
    let (status, body) = env
        .call(
            &env.bob,
            Method::POST,
            &format!("/api/nodes/{file}/requests"),
            Some(json!({ "message": "please" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, open) = env.call(olive, Method::GET, "/api/requests", None).await;
    assert_eq!(status, StatusCode::OK, "{open}");
    let request = open
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["node"]["id"] == file)
        .expect("Bob's request is open")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = env
        .call(
            olive,
            Method::POST,
            &format!("/api/requests/{request}/approve"),
            Some(json!({ "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = env
        .call(&env.bob, Method::GET, &format!("/api/docs/{file}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);

    // The library's settings are not its files.
    let (status, body) = env
        .call(
            olive,
            Method::PATCH,
            &format!("/api/libraries/{}", fx.library),
            Some(json!({ "description": "Mirrors the docs repository." })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Someone who sees the library but not a folder that keeps its own access learns nothing
    // about that folder's items from a refused change either: 404, as elsewhere.
    let carol = env.server.user("Carol Partial").await;
    let db = env.server.records_db();
    db.set_node_access(
        env.admin.id,
        NodeId(fx.library.parse().unwrap()),
        Principal::User(carol.id),
        Some("editor"),
    )
    .await
    .unwrap();
    let (status, body) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/nodes/{}/inheritance", fx.other),
            Some(json!({ "inherit": false })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    db.set_node_access(
        env.admin.id,
        NodeId(fx.other.parse().unwrap()),
        Principal::User(carol.id),
        None,
    )
    .await
    .unwrap();
    let hidden = fx.item("kept.txt");
    let (status, _) = env
        .call(&carol, Method::GET, &format!("/api/nodes/{hidden}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "Carol cannot see kept.txt");
    for (method, path, body) in [
        (Method::DELETE, format!("/api/nodes/{hidden}"), None),
        (
            Method::PATCH,
            format!("/api/nodes/{hidden}"),
            Some(json!({ "name": "x.txt" })),
        ),
        (
            Method::POST,
            format!("/api/nodes/{}/children", fx.other),
            Some(json!({ "kind": "folder", "name": "x" })),
        ),
    ] {
        let (status, answered) = env.call(&carol, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {answered}");
    }
    // What she can see (a file that still inherits from the library) is refused in words.
    let answered = env
        .call(
            &carol,
            Method::DELETE,
            &format!("/api/nodes/{}", fx.item("version.txt")),
            None,
        )
        .await;
    assert_refused(Act::Delete, "Carol", &answered);

    // Someone who cannot see the library learns nothing from a refused change.
    let (status, body) = env
        .call(
            &env.bob,
            Method::DELETE,
            &format!("/api/nodes/{}", fx.item("kept.txt")),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// An editor opened on a file of a connected library joins with a viewer's seat: `can_edit`
/// false and no token, even for its owner and an administrator, and a save with any token is
/// refused. An access change while it is open (which reads access afresh) keeps it read-only.
/// So for a GitHub, a file-share and a read-only S3 library.
#[tokio::test]
async fn an_editor_opens_a_connected_file_read_only() {
    let env = Env::new().await;
    for kind in [SourceKind::Github, SourceKind::Share, SourceKind::S3] {
        let fx = env.fixture_for(Some(kind), &[]).await;
        editor_opens_read_only(&env, &fx).await;
    }
}

async fn editor_opens_read_only(env: &Env, fx: &Fixture) {
    let sheet = DocId(fx.item("sheet.xlsx").parse().unwrap());
    let mut editors = Vec::new();
    for user in [&env.olive, &env.admin] {
        let editor = FileClient::connect_as(&env.server, sheet, user).await;
        assert!(!editor.can_edit, "{}", user.email);
        assert!(editor.token().is_none(), "{} got the seat", user.email);
        assert!(
            !matches!(editor.seat, Some(SeatState::Yours { .. })),
            "{:?}",
            editor.seat
        );
        editors.push(editor);
    }
    let base = env.revision(fx.item("sheet.xlsx")).await;
    for user in [&env.olive, &env.admin] {
        let mut request = env
            .server
            .http(Some(user))
            .put(env.server.url(&format!("/api/docs/{}/content", sheet.0)))
            .header(SEAT, "no-seat")
            .body(b"changed".to_vec());
        if let Some(base) = &base {
            request = request.query(&[("base", base.as_str())]);
        }
        let answered = answer(request.send().await.unwrap()).await;
        assert_refused(Act::Save, &user.email, &answered);
    }

    // Bob joins as a viewer, then is made an editor of the file while connected: the room is
    // told his new access, still without editing.
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            sheet.into(),
            Principal::User(env.bob.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let mut bob = FileClient::connect_as(&env.server, sheet, &env.bob).await;
    assert!(!bob.can_edit);
    let (status, body) = env
        .call(
            &env.olive,
            Method::PUT,
            &format!("/api/docs/{}/access", sheet.0),
            Some(json!({ "email": env.bob.email, "role": "editor" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    bob.pump_until(|c| {
        c.received
            .iter()
            .any(|m| matches!(m, FileServerMsg::Access { .. }))
    })
    .await;
    assert!(!bob.can_edit, "an access change gave editing back");
    assert!(bob.token().is_none());
    for mut editor in editors {
        assert!(editor.token().is_none());
        editor.close().await;
    }
    bob.close().await;
}
