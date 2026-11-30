//! The administrator's browser sign-in (authorization code with PKCE) against the fake Graph: the
//! authorize address, and redeeming the code. No request leaves the machine and every credential
//! here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

use std::collections::HashMap;

use base64::Engine as _;
use fake_graph::{Admin, Config, FakeGraph, Role};
use reqwest::Url;
use server::graph::{GraphBases, http_client};
use server::graph_signin::{
    AdminTokens, Pkce, SigninFailure, SigninScopes, authorize_url, failure_for, redeem_code,
};
use sha2::{Digest, Sha256};

const CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
const REDIRECT: &str = "https://share.example.com/api/microsoft365/signin-callback";

fn fake() -> FakeGraph {
    FakeGraph::start(Config::default()).unwrap()
}

fn bases(fake: &FakeGraph) -> GraphBases {
    GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).expect("loopback bases")
}

fn admin(fake: &FakeGraph) -> Admin {
    Admin {
        tid: fake.config().tenant_id,
        name: "admin@fake.onmicrosoft.com".to_owned(),
        roles: vec![Role::GlobalAdmin],
        sites: vec!["*".to_owned()],
    }
}

fn query(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}

/// Opens `url` at the fake, which answers at once; the query Microsoft sends the browser back
/// with.
async fn authorize(url: &Url) -> HashMap<String, String> {
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = browser.get(url.clone()).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    let location = response.headers()["location"].to_str().unwrap();
    query(&Url::parse(location).unwrap())
}

async fn redeem(fake: &FakeGraph, pkce: &Pkce, code: &str) -> Result<AdminTokens, SigninFailure> {
    redeem_code(
        &http_client().unwrap(),
        &bases(fake),
        CLIENT,
        code,
        REDIRECT,
        pkce.verifier(),
        SigninScopes::Setup,
        pkce.nonce(),
    )
    .await
}

#[test]
fn pkce_values_are_random_base64url_and_the_challenge_is_s256() {
    let one = Pkce::new().unwrap();
    let two = Pkce::new().unwrap();
    for value in [one.verifier(), one.state(), one.nonce(), one.challenge()] {
        assert_eq!(value.len(), 43, "{value}");
        assert!(
            value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }
    let hashed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(one.verifier().as_bytes()));
    assert_eq!(one.challenge(), hashed);
    assert_ne!(one.verifier(), two.verifier());
    assert_ne!(one.state(), two.state());
    assert_ne!(one.nonce(), two.nonce());
    assert_ne!(one.state(), one.nonce());
    let shown = format!("{one:?}");
    for secret in [one.verifier(), one.state(), one.nonce()] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[test]
fn authorize_url_carries_everything_microsoft_needs() {
    let fake = fake();
    let pkce = Pkce::new().unwrap();
    let url = authorize_url(&bases(&fake), CLIENT, REDIRECT, SigninScopes::Grant, &pkce).unwrap();
    assert_eq!(
        url.as_str().split('?').next().unwrap(),
        format!("{}/organizations/oauth2/v2.0/authorize", fake.graph_base())
    );
    let asked = query(&url);
    assert_eq!(asked["client_id"], CLIENT);
    assert_eq!(asked["response_type"], "code");
    assert_eq!(asked["redirect_uri"], REDIRECT);
    assert_eq!(asked["scope"], SigninScopes::Grant.scope());
    assert_eq!(asked["state"], pkce.state());
    assert_eq!(asked["nonce"], pkce.nonce());
    assert_eq!(asked["code_challenge"], pkce.challenge());
    assert_eq!(asked["code_challenge_method"], "S256");
    assert_eq!(asked["prompt"], "select_account");
    assert!(!asked.contains_key("code_verifier"));
    assert!(!url.as_str().contains(pkce.verifier()));
}

#[tokio::test]
async fn browser_sign_in_end_to_end() {
    let fake = fake();
    let who = admin(&fake);
    fake.set_authorize_admin(who.clone());
    let pkce = Pkce::new().unwrap();
    let url = authorize_url(&bases(&fake), CLIENT, REDIRECT, SigninScopes::Setup, &pkce).unwrap();
    let back = authorize(&url).await;
    assert_eq!(back["state"], pkce.state());
    let signed_in = redeem(&fake, &pkce, &back["code"]).await.unwrap();
    assert_eq!(signed_in.tenant_id(), who.tid);
    assert_eq!(signed_in.account(), who.name);
    assert!(!signed_in.bearer().is_empty());
    assert!(signed_in.check_tenant(&who.tid).is_ok());
    // A code works once.
    assert_eq!(
        redeem(&fake, &pkce, &back["code"]).await.unwrap_err(),
        SigninFailure::Other
    );
}

#[tokio::test]
async fn a_wrong_verifier_or_nonce_is_refused() {
    let fake = fake();
    let pkce = Pkce::new().unwrap();
    let other = Pkce::new().unwrap();
    let url = authorize_url(&bases(&fake), CLIENT, REDIRECT, SigninScopes::Setup, &pkce).unwrap();
    let back = authorize(&url).await;
    let client = http_client().unwrap();
    // Another verifier: Microsoft refuses.
    let wrong = redeem_code(
        &client,
        &bases(&fake),
        CLIENT,
        &back["code"],
        REDIRECT,
        other.verifier(),
        SigninScopes::Setup,
        pkce.nonce(),
    )
    .await;
    assert_eq!(wrong.unwrap_err(), SigninFailure::Other);
    // The right verifier, but an ID token for another sign-in: ShareCraft refuses.
    let wrong_nonce = redeem_code(
        &client,
        &bases(&fake),
        CLIENT,
        &back["code"],
        REDIRECT,
        pkce.verifier(),
        SigninScopes::Setup,
        other.nonce(),
    )
    .await;
    assert_eq!(wrong_nonce.unwrap_err(), SigninFailure::Other);
}

#[tokio::test]
async fn wrong_tenant_is_refused() {
    let fake = fake();
    let mut who = admin(&fake);
    let expected = who.tid.clone();
    who.tid = "11111111-2222-4333-8444-555555555555".to_owned();
    fake.set_authorize_admin(who.clone());
    let pkce = Pkce::new().unwrap();
    let url = authorize_url(&bases(&fake), CLIENT, REDIRECT, SigninScopes::Setup, &pkce).unwrap();
    let back = authorize(&url).await;
    let signed_in = redeem(&fake, &pkce, &back["code"]).await.unwrap();
    assert_eq!(signed_in.tenant_id(), who.tid);
    assert_eq!(
        signed_in.check_tenant(&expected),
        Err(SigninFailure::WrongOrganisation)
    );
    assert!(signed_in.check_tenant(&who.tid.to_uppercase()).is_ok());
}

#[tokio::test]
async fn offline_service_is_offline() {
    let pkce = Pkce::new().unwrap();
    // Nothing listens on port 1 of the loopback address: the connection is refused.
    let dead = GraphBases::loopback("http://127.0.0.1:1", "http://127.0.0.1:1").unwrap();
    let answer = redeem_code(
        &http_client().unwrap(),
        &dead,
        CLIENT,
        "fake-code",
        REDIRECT,
        pkce.verifier(),
        SigninScopes::Setup,
        pkce.nonce(),
    )
    .await;
    assert_eq!(answer.unwrap_err(), SigninFailure::Offline);
}

#[tokio::test]
async fn refresh_token_is_dropped_unread() {
    let fake = fake();
    fake.set_send_refresh_token_anyway(true);
    let pkce = Pkce::new().unwrap();
    let url = authorize_url(&bases(&fake), CLIENT, REDIRECT, SigninScopes::Setup, &pkce).unwrap();
    let back = authorize(&url).await;
    let signed_in = redeem(&fake, &pkce, &back["code"]).await.unwrap();
    let shown = format!("{signed_in:?}");
    assert!(!shown.contains("fake-refresh"), "{shown}");
    assert!(!shown.contains(signed_in.bearer()), "{shown}");
}

#[test]
fn security_defaults_and_declines_have_their_own_failures() {
    assert_eq!(
        failure_for("access_denied", &[530_035]),
        SigninFailure::SecurityDefaults
    );
    assert!(SigninFailure::SecurityDefaults.opens_manual());
    assert_eq!(
        SigninFailure::SecurityDefaults.sentence("contoso", "contoso.sharepoint.com"),
        "Your organisation's security defaults block this sign-in. Sign in with an account that has MFA set up, or set ShareCraft up by hand below."
    );
    assert_eq!(
        failure_for("access_denied", &[65004]),
        SigninFailure::Declined
    );
    assert_eq!(
        failure_for("access_denied", &[53003]),
        SigninFailure::ConditionalAccess
    );
}
