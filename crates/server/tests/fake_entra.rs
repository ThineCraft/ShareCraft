//! A local stand-in for Microsoft Entra ID on `127.0.0.1:0`: it publishes the test key as each
//! tenant's signing keys, answers `400` for a tenant a test marks unknown, and redeems the codes
//! a test grants for ID tokens it signs. Included with `mod fake_entra;`; more endpoints are
//! added to [`router`].

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    dead_code
)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::PrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::Sha256;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};
use server::graph::GraphBases;
use sha2::Digest as _;

const PEM: &str = include_str!("data/entra-test-key.pem");

/// The `kid` of the one key the fake publishes.
pub const KID: &str = "fake-1";

#[derive(Default)]
struct Shared {
    unknown: Mutex<HashSet<String>>,
    /// The client id and secret the token endpoint takes.
    client: Mutex<(String, String)>,
    /// The codes granted and not yet redeemed.
    grants: Mutex<HashMap<String, Grant>>,
    /// Every verifier sent and ID token answered, for tests that look for them elsewhere.
    seen: Mutex<Vec<String>>,
}

/// What one code is worth, and what redeeming it must show.
pub struct Grant {
    pub claims: Value,
    /// The S256 challenge the authorize address carried.
    pub challenge: String,
    /// The redirect address the authorize address carried.
    pub redirect_uri: String,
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

    /// The client id and secret redeeming a code must show.
    pub fn expect_client(&self, id: &str, secret: &str) {
        *self.shared.client.lock().unwrap() = (id.to_owned(), secret.to_owned());
    }

    /// Makes `code` redeemable once, for a token of the grant's claims.
    pub fn grant(&self, code: &str, grant: Grant) {
        self.shared
            .grants
            .lock()
            .unwrap()
            .insert(code.to_owned(), grant);
    }

    /// The verifiers received and ID tokens answered so far.
    pub fn seen(&self) -> Vec<String> {
        self.shared.seen.lock().unwrap().clone()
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
        .route("/{tenant}/oauth2/v2.0/token", post(token))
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

/// `claims` as an ID token signed with the test key.
fn id_token(claims: &Value) -> String {
    let header = json!({ "alg": "RS256", "typ": "JWT", "kid": KID });
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = SigningKey::<Sha256>::new(PrivateKey::from_pkcs8_pem(PEM).unwrap())
        .sign(input.as_bytes())
        .to_vec();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// Redeems a granted code, once, when the client, the verifier and the redirect address are
/// right.
async fn token(
    State(shared): State<Arc<Shared>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let verifier = field("code_verifier");
    shared.seen.lock().unwrap().push(verifier.clone());
    let grant = shared.grants.lock().unwrap().remove(&field("code"));
    let client = shared.client.lock().unwrap().clone();
    let right = grant.filter(|grant| {
        field("grant_type") == "authorization_code"
            && (field("client_id"), field("client_secret")) == client
            && URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes())) == grant.challenge
            && field("redirect_uri") == grant.redirect_uri
    });
    let Some(grant) = right else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_grant" })),
        )
            .into_response();
    };
    let token = id_token(&grant.claims);
    shared.seen.lock().unwrap().push(token.clone());
    Json(json!({ "token_type": "Bearer", "access_token": "not-read", "id_token": token }))
        .into_response()
}
