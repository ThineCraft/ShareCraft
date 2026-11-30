#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod common;
use common::user;
use records::test_support::TestDb;
use records::{Delivered, NewSigninRun, SigninPurpose, WaitingCallback};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// A waiting run started by a new administrator, and its starter.
async fn run(test: &TestDb, name: &str) -> (Uuid, collab_core::ids::UserId) {
    let ann = user(test, name, true).await;
    let id = Uuid::new_v4();
    test.db
        .begin_signin_run(
            &NewSigninRun {
                id,
                purpose: SigninPurpose::Setup,
                started_by: ann.id,
                host: "contoso.sharepoint.com".to_owned(),
                connection: Uuid::new_v4(),
                name: "Contoso".to_owned(),
                library_address: None,
                continued_from: None,
                site_role: "read".to_owned(),
            },
            OffsetDateTime::now_utc() - Duration::minutes(30),
        )
        .await
        .unwrap();
    (id, ann.id)
}

#[tokio::test]
async fn a_code_is_delivered_once_and_taken_once() {
    let test = TestDb::create().await;
    let db = &test.db;
    let (run, ann) = run(&test, "Ann").await;
    let now = OffsetDateTime::now_utc();
    let later = now + Duration::minutes(10);
    db.begin_signin_callback(&[1; 32], run, ann, later)
        .await
        .unwrap();
    assert_eq!(
        db.waiting_signin_callback(&[1; 32], now).await.unwrap(),
        Some(WaitingCallback {
            run,
            started_by: ann
        })
    );
    assert!(
        db.waiting_signin_callback(&[2; 32], now)
            .await
            .unwrap()
            .is_none()
    );
    // Nothing to take yet.
    assert!(
        db.take_signin_callback(&[1; 32], now)
            .await
            .unwrap()
            .is_none()
    );

    let code = Delivered::Code("the-code".to_owned());
    assert!(
        db.deliver_signin_callback(&[1; 32], &code, now)
            .await
            .unwrap()
    );
    // Delivered once: a second answer is refused, and the state no longer waits.
    let other = Delivered::Code("another".to_owned());
    assert!(
        !db.deliver_signin_callback(&[1; 32], &other, now)
            .await
            .unwrap()
    );
    assert!(
        db.waiting_signin_callback(&[1; 32], now)
            .await
            .unwrap()
            .is_none()
    );

    // Taken once, and the code is cleared in the row.
    assert_eq!(
        db.take_signin_callback(&[1; 32], now).await.unwrap(),
        Some(code)
    );
    assert!(
        db.take_signin_callback(&[1; 32], now)
            .await
            .unwrap()
            .is_none()
    );
    let left: Option<String> =
        sqlx::query_scalar("select code from graph_signin_callbacks where state_hash = $1")
            .bind(&[1u8; 32][..])
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert!(left.is_none(), "the code stayed in the row");
    assert!(!format!("{:?}", Delivered::Code("secret-x".to_owned())).contains("secret-x"));
}

#[tokio::test]
async fn an_error_is_delivered_with_its_numbers() {
    let test = TestDb::create().await;
    let db = &test.db;
    let (run, ann) = run(&test, "Ann").await;
    let now = OffsetDateTime::now_utc();
    db.begin_signin_callback(&[3; 32], run, ann, now + Duration::minutes(10))
        .await
        .unwrap();
    let error = Delivered::Error {
        error: "access_denied".to_owned(),
        codes: vec![530_035],
    };
    assert!(
        db.deliver_signin_callback(&[3; 32], &error, now)
            .await
            .unwrap()
    );
    assert_eq!(
        db.take_signin_callback(&[3; 32], now).await.unwrap(),
        Some(error)
    );
}

#[tokio::test]
async fn an_expired_mailbox_takes_nothing_and_is_swept() {
    let test = TestDb::create().await;
    let db = &test.db;
    let (run, ann) = run(&test, "Ann").await;
    let now = OffsetDateTime::now_utc();
    let ends = now + Duration::minutes(10);
    db.begin_signin_callback(&[4; 32], run, ann, ends)
        .await
        .unwrap();
    db.begin_signin_callback(&[5; 32], run, ann, ends)
        .await
        .unwrap();
    let code = Delivered::Code("c".to_owned());
    assert!(
        db.deliver_signin_callback(&[5; 32], &code, now)
            .await
            .unwrap()
    );
    let after = ends + Duration::seconds(1);
    assert!(
        db.waiting_signin_callback(&[4; 32], after)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !db.deliver_signin_callback(&[4; 32], &code, after)
            .await
            .unwrap()
    );
    assert!(
        db.take_signin_callback(&[5; 32], after)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(db.forget_expired_signin_callbacks(now).await.unwrap(), 0);
    assert_eq!(db.forget_expired_signin_callbacks(after).await.unwrap(), 2);
}

#[tokio::test]
async fn a_finished_runs_mailbox_is_forgotten() {
    let test = TestDb::create().await;
    let db = &test.db;
    let (run, ann) = run(&test, "Ann").await;
    // One run is active at a time: the first ends before the second begins.
    assert!(db.cancel_signin_run(run).await.unwrap());
    let (other, bob) = self::run(&test, "Bob").await;
    let now = OffsetDateTime::now_utc();
    let ends = now + Duration::minutes(10);
    db.begin_signin_callback(&[6; 32], run, ann, ends)
        .await
        .unwrap();
    db.begin_signin_callback(&[7; 32], other, bob, ends)
        .await
        .unwrap();
    db.forget_signin_callbacks(run).await.unwrap();
    assert!(
        db.waiting_signin_callback(&[6; 32], now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.waiting_signin_callback(&[7; 32], now)
            .await
            .unwrap()
            .is_some()
    );
}
