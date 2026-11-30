#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod common;
use common::user;
use records::test_support::TestDb;
use records::{CommandState, UseOutcome};
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const TENANT: &str = "11111111-2222-3333-4444-555555555555";
const CLIENT: &str = "66666666-7777-8888-9999-000000000000";
const ORIGIN: &str = "https://share.example.test";
const REDIRECT: &str = "https://share.example.test/api/microsoft365/signin-callback";

fn ttl() -> Duration {
    Duration::minutes(15)
}

#[tokio::test]
async fn making_a_command_voids_the_unused_one() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    db.make_setup_command(&[1; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    assert!(
        db.live_setup_command(&[1; 32], now)
            .await
            .unwrap()
            .is_some()
    );
    let second = db
        .make_setup_command(&[2; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    assert!(
        db.live_setup_command(&[1; 32], now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.live_setup_command(&[2; 32], now)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        db.current_setup_command().await.unwrap().unwrap().id,
        second.id
    );
    // The voided code cannot be used either.
    let outcome = db
        .use_setup_command(&[1; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap();
    assert_eq!(outcome, UseOutcome::Unknown);
    assert!(db.saved_setup_client().await.unwrap().is_none());
}

#[tokio::test]
async fn a_used_code_cannot_be_used_again() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    db.make_setup_command(&[3; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    let first = db
        .use_setup_command(&[3; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap();
    assert!(matches!(first, UseOutcome::Saved(_)));
    let second = db
        .use_setup_command(&[3; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap();
    assert_eq!(second, UseOutcome::Used);
    assert!(
        db.live_setup_command(&[3; 32], now)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn an_expired_code_is_unknown() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    db.make_setup_command(&[4; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    let later = now + ttl() + Duration::seconds(1);
    assert!(
        db.live_setup_command(&[4; 32], later)
            .await
            .unwrap()
            .is_none()
    );
    let outcome = db
        .use_setup_command(&[4; 32], CLIENT, TENANT, REDIRECT, later)
        .await
        .unwrap();
    assert_eq!(outcome, UseOutcome::Unknown);
    assert!(db.saved_setup_client().await.unwrap().is_none());
    // A hash never made is unknown too.
    let never = db
        .use_setup_command(&[9; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap();
    assert_eq!(never, UseOutcome::Unknown);
}

#[tokio::test]
async fn two_racing_uses_save_once() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let now = OffsetDateTime::now_utc();
    test.db
        .make_setup_command(&[5; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    let other = test.connect_again().await;
    let (a, b) = tokio::join!(
        test.db
            .use_setup_command(&[5; 32], CLIENT, TENANT, REDIRECT, now),
        other.use_setup_command(&[5; 32], CLIENT, TENANT, REDIRECT, now),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    let saved = outcomes
        .iter()
        .filter(|o| matches!(o, UseOutcome::Saved(_)))
        .count();
    let used = outcomes.iter().filter(|o| **o == UseOutcome::Used).count();
    assert_eq!((saved, used), (1, 1), "{outcomes:?}");
}

#[tokio::test]
async fn using_saves_the_setting_with_the_maker() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    assert!(db.saved_setup_client().await.unwrap().is_none());
    db.make_setup_command(&[6; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    let UseOutcome::Saved(client) = db
        .use_setup_command(&[6; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap()
    else {
        panic!("not saved");
    };
    assert_eq!(
        (client.client_id.as_str(), client.tenant_id.as_str()),
        (CLIENT, TENANT)
    );
    let saved = db.saved_setup_client().await.unwrap().unwrap();
    assert_eq!(saved.client_id, CLIENT);
    assert_eq!(saved.tenant_id, TENANT);
    assert!((saved.registered_at - now).abs() < Duration::seconds(1));
    assert_eq!(saved.redirect_uris, vec![REDIRECT.to_owned()]);
    let row = sqlx::query("select changed_by from settings where key = 'graph_setup_client'")
        .fetch_one(db.test_pool())
        .await
        .unwrap();
    let changed_by: Option<Uuid> = row.get("changed_by");
    assert_eq!(changed_by, Some(ann.id.0));
    // The command records the ids it was used with.
    let command = db.current_setup_command().await.unwrap().unwrap();
    assert_eq!(command.client_id.as_deref(), Some(CLIENT));
    assert_eq!(command.tenant_id.as_deref(), Some(TENANT));
}

#[tokio::test]
async fn redirects_are_added_to_never_replaced() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    let other = "https://lan.example.test:8443/api/microsoft365/signin-callback";
    for (hash, redirect) in [(10u8, REDIRECT), (11, other), (12, REDIRECT)] {
        db.make_setup_command(&[hash; 32], ORIGIN, ann.id, now, ttl())
            .await
            .unwrap();
        db.use_setup_command(&[hash; 32], CLIENT, TENANT, redirect, now)
            .await
            .unwrap();
    }
    let saved = db.saved_setup_client().await.unwrap().unwrap();
    assert_eq!(
        saved.redirect_uris,
        vec![REDIRECT.to_owned(), other.to_owned()]
    );

    // Another client starts its own list: the old addresses belong to the old registration.
    let new_client = "99999999-7777-8888-9999-000000000000";
    db.make_setup_command(&[13; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    db.use_setup_command(&[13; 32], new_client, TENANT, other, now)
        .await
        .unwrap();
    let saved = db.saved_setup_client().await.unwrap().unwrap();
    assert_eq!(saved.client_id, new_client);
    assert_eq!(saved.redirect_uris, vec![other.to_owned()]);
}

#[tokio::test]
async fn fetching_keeps_the_code_live() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    let made = db
        .make_setup_command(&[7; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    db.mark_setup_command_fetched(made.id, now).await.unwrap();
    let later = now + Duration::minutes(1);
    db.mark_setup_command_fetched(made.id, later).await.unwrap();
    let live = db
        .live_setup_command(&[7; 32], later)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.id, made.id);
    assert!(
        live.fetched_at
            .is_some_and(|t| (t - now).abs() < Duration::seconds(1))
    );
    assert_eq!(live.state(later), CommandState::Fetched);
    let outcome = db
        .use_setup_command(&[7; 32], CLIENT, TENANT, REDIRECT, later)
        .await
        .unwrap();
    assert!(matches!(outcome, UseOutcome::Saved(_)));
}

#[tokio::test]
async fn state_follows_the_row() {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let db = &test.db;
    let now = OffsetDateTime::now_utc();
    let made = db
        .make_setup_command(&[8; 32], ORIGIN, ann.id, now, ttl())
        .await
        .unwrap();
    assert_eq!(made.state(now), CommandState::Waiting);
    assert_eq!(made.state(now + ttl()), CommandState::Expired);
    db.mark_setup_command_fetched(made.id, now).await.unwrap();
    let fetched = db.current_setup_command().await.unwrap().unwrap();
    assert_eq!(fetched.state(now), CommandState::Fetched);
    assert_eq!(fetched.state(now + ttl()), CommandState::Expired);
    db.use_setup_command(&[8; 32], CLIENT, TENANT, REDIRECT, now)
        .await
        .unwrap();
    let done = db.current_setup_command().await.unwrap().unwrap();
    assert_eq!(done.state(now), CommandState::Done);
    assert_eq!(done.state(now + ttl()), CommandState::Done);
}
