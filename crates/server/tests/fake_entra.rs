//! A local stand-in for Microsoft Entra ID on `127.0.0.1:0`: it publishes the test key as each
//! tenant's signing keys, and answers `400` for a tenant a test marks unknown. Included with
//! `mod fake_entra;`; more endpoints are added to [`router`].

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    dead_code
)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::PrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::json;
use server::graph::GraphBases;

const PEM: &str = include_str!("data/entra-test-key.pem");

/// The `kid` of the one key the fake publishes.
pub const KID: &str = "fake-1";

#[derive(Default)]
struct Shared {
    unknown: Mutex<HashSet<String>>,
}

pub struct FakeEntra {
    origin: String,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeEntra {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeEntra {
    pub async fn start() -> FakeEntra {
        let shared = Arc::new(Shared::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = router(shared.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeEntra {
            origin,
            shared,
            task,
        }
    }

    /// The bases that point a server at this fake.
    pub fn bases(&self) -> GraphBases {
        GraphBases::loopback(&self.origin, &self.origin).unwrap()
    }

    /// Answers `400` for this tenant from now on, as Microsoft does for one it does not know.
    pub fn mark_unknown(&self, tenant: &str) {
        self.shared
            .unknown
            .lock()
            .unwrap()
            .insert(tenant.to_owned());
    }
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/{tenant}/discovery/v2.0/keys", get(keys))
        .with_state(shared)
}

async fn keys(State(shared): State<Arc<Shared>>, Path(tenant): Path<String>) -> Response {
    if shared.unknown.lock().unwrap().contains(&tenant) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_tenant" })),
        )
            .into_response();
    }
    let key = PrivateKey::from_pkcs8_pem(PEM).unwrap().to_public_key();
    let number = |bytes: Box<[u8]>| URL_SAFE_NO_PAD.encode(bytes);
    Json(json!({ "keys": [{
        "kty": "RSA",
        "use": "sig",
        "kid": KID,
        "n": number(key.n().to_be_bytes_trimmed_vartime()),
        "e": number(key.e().to_be_bytes_trimmed_vartime()),
    }] }))
    .into_response()
}
