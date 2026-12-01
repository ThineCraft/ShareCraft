//! The administrator's directory and site-permission calls against the fake Graph. No request
//! leaves the machine and every credential here is made up.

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

use fake_graph::{Admin, Config, FakeGraph, Lag, LagOf, Role, Spell};
use server::graph::{GraphBases, http_client};
use server::graph_directory::{
    DirError, Directory, NO_SITES_SELECTED, SITES_SELECTED_ROLE, SiteRole, Upserted, app_notes,
    secret_name, unique_name,
};
use server::graph_signin::{Pkce, SigninScopes, SigninTiming, authorize_url, redeem_code};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

const CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";

fn fake() -> FakeGraph {
    FakeGraph::start(Config::default()).unwrap()
}

fn bases(fake: &FakeGraph) -> GraphBases {
    GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).expect("loopback bases")
}

fn timing() -> SigninTiming {
    SigninTiming {
        object_waits: vec![Duration::from_millis(20); 20],
        object_bound: Duration::from_millis(400),
        ..SigninTiming::default()
    }
}

async fn directory_as(fake: &FakeGraph, roles: Vec<Role>, scopes: SigninScopes) -> Directory {
    let timing = timing();
    let client = http_client().unwrap();
    let bases = bases(fake);
    fake.set_authorize_admin(Admin {
        tid: fake.config().tenant_id,
        name: "admin@fake.onmicrosoft.com".to_owned(),
        roles,
        sites: vec!["*".to_owned()],
    });
    // The browser sign-in, with the fake approving at once.
    let redirect = "https://share.example.com/api/microsoft365/signin-callback";
    let pkce = Pkce::new().unwrap();
    let url = authorize_url(&bases, CLIENT, redirect, scopes, &pkce).unwrap();
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = browser.get(url).send().await.unwrap();
    let location = reqwest::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
    let code = location
        .query_pairs()
        .find(|(name, _)| name == "code")
        .map(|(_, value)| value.into_owned())
        .expect("a code");
    let tokens = redeem_code(
        &client,
        &bases,
        CLIENT,
        &code,
        redirect,
        pkce.verifier(),
        scopes,
        pkce.nonce(),
    )
    .await
    .unwrap();
    Directory::new(client, bases, tokens, timing)
}

async fn directory(fake: &FakeGraph) -> Directory {
    directory_as(
        fake,
        vec![Role::GlobalAdmin],
        SigninScopes::SetupWithLibrary,
    )
    .await
}

fn today() -> Date {
    Date::from_calendar_date(2026, Month::November, 27).unwrap()
}

fn in_days(days: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::days(days)
}

/// Makes the app and returns its object id and client id.
async fn made(dir: &Directory, name: &str) -> (String, String) {
    assert_eq!(
        dir.upsert_app(name, &app_notes(None, today())).await,
        Ok(Upserted::Made)
    );
    let app = dir.app_by_unique_name(name).await.unwrap();
    (app.object_id, app.app_id)
}

#[tokio::test]
async fn graph_sp_and_role_checked() {
    let fake = fake();
    let dir = directory(&fake).await;
    assert_eq!(dir.account(), "admin@fake.onmicrosoft.com");
    let graph_sp = dir.graph_service_principal().await.unwrap();
    assert!(!graph_sp.is_empty());
    fake.set_sites_selected_id("11111111-2222-4333-8444-555555555555");
    assert_eq!(
        dir.graph_service_principal().await,
        Err(DirError::Failed(NO_SITES_SELECTED))
    );
}

#[tokio::test]
async fn upsert_is_safe_to_repeat() {
    let fake = fake();
    let dir = directory(&fake).await;
    let name = unique_name(Uuid::new_v4());
    let notes = app_notes(Some("https://share.example.com"), today());
    assert_eq!(dir.upsert_app(&name, &notes).await, Ok(Upserted::Made));
    assert_eq!(dir.upsert_app(&name, &notes).await, Ok(Upserted::Found));
    let apps = fake.apps();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].unique_name.as_deref(), Some(name.as_str()));
    assert!(apps[0].single_tenant);
    assert_eq!(apps[0].role_ids, vec![SITES_SELECTED_ROLE.to_owned()]);
    assert_eq!(apps[0].display_name, "ShareCraft");

    let found = dir.app_by_unique_name(&name).await.unwrap();
    assert_eq!(found.object_id, apps[0].object_id);
    assert_eq!(found.app_id, apps[0].app_id);
    assert!(found.passwords.is_empty());
    assert_eq!(dir.app_by_object_id(&found.object_id).await.unwrap(), found);
    assert_eq!(dir.app_by_app_id(&found.app_id).await.unwrap(), found);
    assert_eq!(
        dir.app_by_object_id("no-such-app").await,
        Err(DirError::NotFound)
    );
}

#[tokio::test]
async fn deleted_app_is_a_conflict() {
    let fake = fake();
    let dir = directory(&fake).await;
    let name = unique_name(Uuid::new_v4());
    let (object_id, _) = made(&dir, &name).await;
    assert!(fake.delete_app(&object_id));
    assert_eq!(
        dir.upsert_app(&name, &app_notes(None, today())).await,
        Err(DirError::Conflict)
    );
}

#[tokio::test]
async fn another_app_named_sharecraft_is_noticed() {
    let fake = fake();
    let dir = directory(&fake).await;
    let name = unique_name(Uuid::new_v4());
    made(&dir, &name).await;
    assert_eq!(dir.another_app_named_sharecraft(&name).await, Ok(false));
    fake.add_app_by_hand("ShareCraft");
    assert_eq!(dir.another_app_named_sharecraft(&name).await, Ok(true));
}

#[tokio::test]
async fn service_principal_found_or_made_through_lag() {
    let fake = fake();
    fake.lag(LagOf::NewObjects, Lag::Requests(3));
    let dir = directory(&fake).await;
    let (_, app_id) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let made_sp = dir.ensure_service_principal(&app_id).await.unwrap();
    assert!(!made_sp.is_empty());
    // A repeat finds the same one.
    assert_eq!(dir.ensure_service_principal(&app_id).await, Ok(made_sp));
}

#[tokio::test]
async fn object_lag_beyond_bound_fails() {
    let fake = fake();
    fake.lag(LagOf::NewObjects, Lag::Forever);
    let dir = directory(&fake).await;
    let name = unique_name(Uuid::new_v4());
    assert_eq!(
        dir.upsert_app(&name, &app_notes(None, today())).await,
        Ok(Upserted::Made)
    );
    let started = Instant::now();
    assert_eq!(dir.app_by_unique_name(&name).await, Err(DirError::NotFound));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(started.elapsed() >= Duration::from_millis(100));
}

#[tokio::test]
async fn consent_skipped_when_present() {
    let fake = fake();
    let dir = directory(&fake).await;
    let (_, app_id) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let graph_sp = dir.graph_service_principal().await.unwrap();
    let app_sp = dir.ensure_service_principal(&app_id).await.unwrap();
    let first = dir.ensure_sites_selected(&app_sp, &graph_sp).await.unwrap();
    let second = dir.ensure_sites_selected(&app_sp, &graph_sp).await.unwrap();
    assert_eq!(first, second);
    let posts = fake
        .log()
        .iter()
        .filter(|e| e.method == "POST" && e.path.ends_with("/appRoleAssignedTo"))
        .count();
    assert_eq!(posts, 1);
    assert!(fake.apps()[0].sites_selected);
}

#[tokio::test]
async fn consent_refused_is_forbidden() {
    let fake = fake();
    let dir = directory_as(&fake, vec![Role::CloudAppAdmin], SigninScopes::Setup).await;
    let (_, app_id) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let graph_sp = dir.graph_service_principal().await.unwrap();
    let app_sp = dir.ensure_service_principal(&app_id).await.unwrap();
    assert_eq!(
        dir.ensure_sites_selected(&app_sp, &graph_sp).await,
        Err(DirError::Forbidden)
    );
    assert!(!fake.apps()[0].sites_selected);
}

#[tokio::test]
async fn password_added_and_removed() {
    let fake = fake();
    let dir = directory(&fake).await;
    let (object_id, _) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let name = secret_name(Some("share.example.com"), today());
    assert_eq!(name, "ShareCraft share.example.com 2026-11-27");
    let end = in_days(365);
    let password = dir.add_password(&object_id, &name, end).await.unwrap();
    assert!(!password.key_id.is_empty());
    assert_eq!(password.end, end.date());
    assert_eq!(
        fake.secrets_issued(),
        vec![password.secret.expose().to_owned()]
    );

    let app = dir.app_by_object_id(&object_id).await.unwrap();
    assert_eq!(app.passwords.len(), 1);
    assert_eq!(app.passwords[0].key_id, password.key_id);
    assert_eq!(app.passwords[0].display_name, name);

    dir.remove_password(&object_id, &password.key_id)
        .await
        .unwrap();
    assert!(
        dir.app_by_object_id(&object_id)
            .await
            .unwrap()
            .passwords
            .is_empty()
    );
    assert_eq!(
        dir.remove_password(&object_id, &password.key_id).await,
        Err(DirError::BadRequest)
    );
}

#[tokio::test]
async fn password_beyond_policy_is_bad_request() {
    let fake = fake();
    fake.set_longest_secret_days(Some(200));
    let dir = directory(&fake).await;
    let (object_id, _) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let name = secret_name(None, today());
    assert_eq!(name, "ShareCraft this PC 2026-11-27");
    assert!(matches!(
        dir.add_password(&object_id, &name, in_days(365)).await,
        Err(DirError::BadRequest)
    ));
    assert!(fake.secrets_issued().is_empty());
    assert!(
        dir.add_password(&object_id, &name, in_days(180))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn site_grant_detected_then_made() {
    let fake = fake();
    let dir = directory(&fake).await;
    let (_, app_id) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let address = format!(
        "https://{}/sites/team/Shared%20Documents",
        fake.config().host
    );
    let site = dir.site_id(&address).await.unwrap();
    assert!(dir.site_role(&site, &app_id).await.unwrap().is_none());
    dir.grant_site(&site, &app_id, SiteRole::Read)
        .await
        .unwrap();
    let (permission, role) = dir.site_role(&site, &app_id).await.unwrap().unwrap();
    assert_eq!(role, SiteRole::Read);
    dir.raise_site(&site, &permission, SiteRole::Write)
        .await
        .unwrap();
    assert_eq!(
        dir.site_role(&site, &app_id).await.unwrap().unwrap().1,
        SiteRole::Write
    );
    dir.raise_site(&site, &permission, SiteRole::Read)
        .await
        .unwrap();
    assert_eq!(
        fake.site_grants("team")
            .into_iter()
            .filter(|(id, _)| *id == app_id)
            .collect::<Vec<_>>(),
        vec![(app_id.clone(), "read".to_owned())]
    );
    assert_eq!(
        dir.site_id(&format!("https://{}/sites/nothing", fake.config().host))
            .await,
        Err(DirError::NotFound)
    );
    assert!(matches!(
        dir.site_id("not a link").await,
        Err(DirError::Failed(_))
    ));
}

#[tokio::test]
async fn site_grant_needs_a_site_administrator() {
    let fake = fake();
    let dir = directory_as(
        &fake,
        vec![Role::CloudAppAdmin],
        SigninScopes::SetupWithLibrary,
    )
    .await;
    let (_, app_id) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let site = dir
        .site_id(&format!("https://{}/sites/team", fake.config().host))
        .await
        .unwrap();
    assert_eq!(
        dir.grant_site(&site, &app_id, SiteRole::Read).await,
        Err(DirError::Forbidden)
    );
}

#[tokio::test]
async fn throttled_long_wait_is_throttled() {
    let fake = fake();
    let dir = directory(&fake).await;
    fake.throttle(429, 120, Spell::Next(1));
    let started = Instant::now();
    assert_eq!(
        dir.graph_service_principal().await,
        Err(DirError::Throttled {
            retry_after: Duration::from_secs(120)
        })
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn short_throttle_is_waited_out() {
    let fake = fake();
    let dir = directory(&fake).await;
    fake.throttle(429, 1, Spell::Next(1));
    assert!(dir.graph_service_principal().await.is_ok());
}

#[tokio::test]
async fn unreachable_graph_is_offline() {
    let fake = fake();
    let dir = directory(&fake).await;
    drop(fake);
    assert_eq!(dir.graph_service_principal().await, Err(DirError::Offline));
}

#[tokio::test]
async fn no_secret_in_debug_or_errors() {
    let fake = fake();
    let dir = directory(&fake).await;
    let (object_id, _) = made(&dir, &unique_name(Uuid::new_v4())).await;
    let password = dir
        .add_password(&object_id, "ShareCraft this PC 2026-11-27", in_days(365))
        .await
        .unwrap();
    let mut texts = vec![format!("{password:?}"), format!("{dir:?}")];
    for error in [
        DirError::Unauthorized,
        DirError::Forbidden,
        DirError::NotFound,
        DirError::BadRequest,
        DirError::Conflict,
        DirError::Throttled {
            retry_after: Duration::from_secs(3),
        },
        DirError::Offline,
        DirError::Failed(NO_SITES_SELECTED),
    ] {
        texts.push(format!("{error:?}"));
        texts.push(error.to_string());
    }
    // Errors from real calls too.
    for error in [
        dir.app_by_object_id("no-such-app").await.unwrap_err(),
        dir.remove_password(&object_id, "no-such-key")
            .await
            .unwrap_err(),
    ] {
        texts.push(format!("{error:?}"));
        texts.push(error.to_string());
    }
    let issued = fake.secrets_issued();
    assert_eq!(issued.len(), 1);
    for text in &texts {
        for secret in &issued {
            assert!(!text.contains(secret.as_str()), "a secret leaked: {text}");
        }
    }
    assert!(format!("{password:?}").contains("[hidden]"));
}

#[test]
fn names_and_notes() {
    let connection = Uuid::parse_str("0b1c2d3e-4f50-4162-8374-85960a1b2c3d").unwrap();
    assert_eq!(
        unique_name(connection),
        "sharecraft-0b1c2d3e-4f50-4162-8374-85960a1b2c3d"
    );
    assert_eq!(
        app_notes(Some("https://share.example.com"), today()),
        "Made by ShareCraft at https://share.example.com on 2026-11-27 for reading SharePoint \
         libraries. It has only Sites.Selected. Sites are granted one by one."
    );
    assert!(app_notes(None, today()).starts_with("Made by ShareCraft on this PC on 2026-11-27 "));
}
