//! The administrator's device-code sign-in against the fake Graph. No request leaves the
//! machine and every credential here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

use std::time::{Duration, Instant};

use fake_graph::{Admin, Config, FakeGraph, Role};
use server::graph::{GraphBases, http_client};
use server::graph_signin::{
    AdminTokens, DeviceCode, Poll, SigninFailure, SigninScopes, SigninTiming, start_device_code,
};

const CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";

fn fake() -> FakeGraph {
    FakeGraph::start(Config::default()).unwrap()
}

fn bases(fake: &FakeGraph) -> GraphBases {
    GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).expect("loopback bases")
}

fn timing() -> SigninTiming {
    SigninTiming {
        poll_floor: Duration::from_millis(50),
        ..SigninTiming::default()
    }
}

fn admin(fake: &FakeGraph) -> Admin {
    Admin {
        tid: fake.config().tenant_id,
        name: "admin@fake.onmicrosoft.com".to_owned(),
        roles: vec![Role::GlobalAdmin],
        sites: vec!["*".to_owned()],
    }
}

async fn start(fake: &FakeGraph, timing: &SigninTiming) -> DeviceCode {
    start_device_code(
        &http_client().unwrap(),
        &bases(fake),
        CLIENT,
        SigninScopes::Setup,
        timing,
    )
    .await
    .unwrap()
}

async fn poll(fake: &FakeGraph, code: &mut DeviceCode) -> Poll {
    code.poll(&http_client().unwrap(), &bases(fake), CLIENT)
        .await
}

fn tokens(poll: Poll) -> AdminTokens {
    match poll {
        Poll::Done(tokens) => tokens,
        other => panic!("expected tokens, got {other:?}"),
    }
}

#[tokio::test]
async fn device_sign_in_end_to_end() {
    let fake = fake();
    let mut code = start(&fake, &timing()).await;
    assert_eq!(
        code.verification_uri().as_str(),
        format!("{}/device", fake.graph_base())
    );
    assert_eq!(Some(code.user_code().to_owned()), fake.last_user_code());
    assert!(matches!(poll(&fake, &mut code).await, Poll::Pending));
    assert!(matches!(poll(&fake, &mut code).await, Poll::Pending));
    let who = admin(&fake);
    assert!(fake.approve_device(code.user_code(), who.clone()));
    let signed_in = tokens(poll(&fake, &mut code).await);
    assert_eq!(signed_in.tenant_id(), who.tid);
    assert_eq!(signed_in.account(), who.name);
    assert!(!signed_in.bearer().is_empty());
    assert!(signed_in.check_tenant(&who.tid).is_ok());
    let asked = fake.scopes_asked();
    assert_eq!(asked, vec![SigninScopes::Setup.scope()]);
    assert!(asked.iter().all(|scope| !scope.contains("offline_access")));
    // A code works once: asking again is refused.
    assert!(matches!(
        poll(&fake, &mut code).await,
        Poll::Failed(SigninFailure::Expired)
    ));
}

#[tokio::test]
async fn interval_floor_and_slow_down() {
    let fake = fake();
    fake.set_device_timing(900, 1);
    let mut code = start(&fake, &timing()).await;
    assert_eq!(code.wait(), Duration::from_secs(1));
    assert!(fake.slow_down_device(code.user_code()));
    assert!(matches!(poll(&fake, &mut code).await, Poll::Pending));
    assert_eq!(code.wait(), Duration::from_secs(6));

    // An interval below the floor is lifted to it.
    fake.set_device_timing(900, 0);
    let code = start(&fake, &timing()).await;
    assert_eq!(code.wait(), Duration::from_millis(50));
}

#[tokio::test]
async fn expiry_is_capped_and_ends_without_another_poll() {
    let fake = fake();
    fake.set_device_timing(5000, 1);
    let cap = Duration::from_millis(200);
    let timing = SigninTiming {
        code_cap: cap,
        ..timing()
    };
    let mut code = start(&fake, &timing).await;
    assert!(code.expires_at() <= Instant::now() + cap);
    assert!(!code.expired());
    tokio::time::sleep(cap + Duration::from_millis(100)).await;
    assert!(code.expired());
    let before = fake.polls();
    assert!(matches!(
        poll(&fake, &mut code).await,
        Poll::Failed(SigninFailure::Expired)
    ));
    assert_eq!(fake.polls(), before);
}

#[tokio::test]
async fn declined_expired_and_refused_codes() {
    let fake = fake();
    let mut declined = start(&fake, &timing()).await;
    assert!(fake.decline_device(declined.user_code()));
    assert!(matches!(
        poll(&fake, &mut declined).await,
        Poll::Failed(SigninFailure::Declined)
    ));

    let mut expired = start(&fake, &timing()).await;
    assert!(fake.expire_device(expired.user_code()));
    assert!(matches!(
        poll(&fake, &mut expired).await,
        Poll::Failed(SigninFailure::Expired)
    ));

    let mut refused = start(&fake, &timing()).await;
    assert!(fake.refuse_device(refused.user_code(), &[53003]));
    assert!(matches!(
        poll(&fake, &mut refused).await,
        Poll::Failed(SigninFailure::ConditionalAccess)
    ));

    let mut unknown = start(&fake, &timing()).await;
    assert!(fake.refuse_device(unknown.user_code(), &[12345]));
    assert!(matches!(
        poll(&fake, &mut unknown).await,
        Poll::Failed(SigninFailure::Other)
    ));
}

#[tokio::test]
async fn network_errors_are_ridden_out_twice_then_offline() {
    let fake = fake();
    let mut code = start(&fake, &timing()).await;
    let client = http_client().unwrap();
    // Nothing listens on port 1 of the loopback address: the connection is refused.
    let dead = GraphBases::loopback("http://127.0.0.1:1", "http://127.0.0.1:1").unwrap();
    let before = code.wait();
    assert!(matches!(
        code.poll(&client, &dead, CLIENT).await,
        Poll::Pending
    ));
    assert!(matches!(
        code.poll(&client, &dead, CLIENT).await,
        Poll::Pending
    ));
    // The usual wait, not a longer one.
    assert_eq!(code.wait(), before);
    // An answer from the service starts the count again.
    assert!(matches!(poll(&fake, &mut code).await, Poll::Pending));
    assert!(matches!(
        code.poll(&client, &dead, CLIENT).await,
        Poll::Pending
    ));
    assert!(matches!(
        code.poll(&client, &dead, CLIENT).await,
        Poll::Pending
    ));
    assert!(matches!(
        code.poll(&client, &dead, CLIENT).await,
        Poll::Failed(SigninFailure::Offline)
    ));
}

#[tokio::test]
async fn wrong_tenant_is_refused() {
    let fake = fake();
    let mut code = start(&fake, &timing()).await;
    let mut who = admin(&fake);
    let expected = who.tid.clone();
    who.tid = "11111111-2222-4333-8444-555555555555".to_owned();
    assert!(fake.approve_device(code.user_code(), who.clone()));
    let signed_in = tokens(poll(&fake, &mut code).await);
    assert_eq!(signed_in.tenant_id(), who.tid);
    assert_eq!(
        signed_in.check_tenant(&expected),
        Err(SigninFailure::WrongOrganisation)
    );
    assert!(signed_in.check_tenant(&who.tid.to_uppercase()).is_ok());
}

#[tokio::test]
async fn refresh_token_is_dropped_unread() {
    let fake = fake();
    fake.set_send_refresh_token_anyway(true);

    // The switch works: a raw poll of another code does get a refresh token.
    let raw = reqwest::Client::new();
    let base = fake.graph_base();
    let started: serde_json::Value = raw
        .post(format!("{base}/organizations/oauth2/v2.0/devicecode"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("client_id={CLIENT}&scope=openid"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(fake.approve_device(started["user_code"].as_str().unwrap(), admin(&fake)));
    let device = started["device_code"].as_str().unwrap();
    let answer: serde_json::Value = raw
        .post(format!("{base}/organizations/oauth2/v2.0/token"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code\
             &client_id={CLIENT}&device_code={device}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let refresh = answer["refresh_token"].as_str().unwrap().to_owned();
    assert!(refresh.starts_with("fake-refresh-"));

    // The sign-in never keeps one.
    let mut code = start(&fake, &timing()).await;
    assert!(fake.approve_device(code.user_code(), admin(&fake)));
    let poll_result = poll(&fake, &mut code).await;
    let shown = format!("{poll_result:?}");
    assert!(!shown.contains("refresh"), "{shown}");
    let signed_in = tokens(poll_result);
    let shown = format!("{signed_in:?}");
    assert!(!shown.contains("fake-refresh"), "{shown}");
    assert!(!shown.contains(signed_in.bearer()), "{shown}");
}
