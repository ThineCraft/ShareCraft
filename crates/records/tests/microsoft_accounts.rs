#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Accounts without a password, sessions of a chosen length, the Microsoft sign-in settings
//! and the sign-ins waiting for Microsoft to answer.

use collab_core::ids::UserId;
use records::test_support::TestDb;
use records::{
    MicrosoftSigninSettings, NewUser, PendingMicrosoftSignin, SESSION_LIFETIME, SealedRow,
    SecretId, SignInError, SignInMethod,
};
use time::{Date, Duration, Month, OffsetDateTime};
use uuid::Uuid;

const PASSWORD: &str = "correct horse battery";

async fn user(test: &TestDb, email: &str, is_admin: bool) -> UserId {
    test.db
        .create_user(
            None,
            NewUser {
                email,
                name: "Ann",
                password: PASSWORD,
                is_admin,
            },
        )
        .await
        .unwrap()
        .id
}

async fn signed_in_with(test: &TestDb, user: UserId) -> String {
    sqlx::query_scalar("select signed_in_with from sessions where user_id = $1")
        .bind(user.0)
        .fetch_one(test.db.test_pool())
        .await
        .unwrap()
}

fn about(expires_at: OffsetDateTime, lifetime: Duration) -> bool {
    (expires_at - (OffsetDateTime::now_utc() + lifetime)).abs() < Duration::seconds(5)
}

#[tokio::test]
async fn password_sign_in_to_an_account_without_a_password_is_invalid() {
    let test = TestDb::create().await;
    let id = UserId(Uuid::new_v4());
    sqlx::query(
        "insert into users (id, email, name, password_hash, is_admin) \
         values ($1, 'ms@x.test', 'Ms', null, false)",
    )
    .bind(id.0)
    .execute(test.db.test_pool())
    .await
    .unwrap();

    let failure = test
        .db
        .sign_in_unrecorded("ms@x.test", "anything-long-enough")
        .await
        .unwrap_err();
    assert!(matches!(failure.error, SignInError::Invalid));
    let event = failure.event.expect("a known account's failure");
    assert_eq!(event.kind, "sign_in.failed");
    assert_eq!(event.subject, Some(id));
    assert_eq!(event.detail["reason"], "no_password");

    assert!(!test.db.has_password(id).await.unwrap());
    let ann = user(&test, "ann@x.test", false).await;
    assert!(test.db.has_password(ann).await.unwrap());
    assert!(!test.db.has_password(UserId(Uuid::new_v4())).await.unwrap());
}

#[tokio::test]
async fn start_session_uses_the_lifetime_and_method_given() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let ann = user(&test, "ann@x.test", false).await;
    let lifetime = Duration::hours(12);

    let (session, token) = test
        .db
        .start_session(ann, lifetime, SignInMethod::Microsoft)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.user.id, ann);
    assert!(about(session.expires_at, lifetime), "{session:?}");
    assert_eq!(
        test.db.session(&token).await.unwrap(),
        Some(session.clone())
    );
    assert_eq!(signed_in_with(&test, ann).await, "microsoft");
    let started: i64 = sqlx::query_scalar(
        "select count(*) from events where kind = 'session.started' and subject = $1",
    )
    .bind(ann.0)
    .fetch_one(test.db.test_pool())
    .await
    .unwrap();
    assert_eq!(started, 1);

    test.db.set_disabled(root, ann, true).await.unwrap();
    for id in [ann, UserId(Uuid::new_v4())] {
        let refused = test
            .db
            .start_session(id, lifetime, SignInMethod::Microsoft)
            .await
            .unwrap();
        assert!(refused.is_none());
    }
}

#[tokio::test]
async fn password_sessions_still_last_thirty_days() {
    let test = TestDb::create().await;
    let ann = user(&test, "ann@x.test", false).await;
    let (session, _) = test
        .db
        .sign_in_unrecorded("ann@x.test", PASSWORD)
        .await
        .unwrap();
    assert!(about(session.expires_at, SESSION_LIFETIME), "{session:?}");
    assert_eq!(signed_in_with(&test, ann).await, "password");
}

async fn secret(test: &TestDb) -> SecretId {
    test.db
        .put_secret(&SealedRow {
            key_id: 1,
            nonce: [7; 12],
            ciphertext: vec![1, 2, 3],
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn settings_row_round_trips_and_reports_the_replaced_secret() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    assert_eq!(test.db.microsoft_signin_settings().await.unwrap(), None);
    // Noting an outcome before anything is configured does nothing.
    test.db.note_microsoft_outcome("failed").await.unwrap();
    assert_eq!(test.db.microsoft_signin_settings().await.unwrap(), None);

    let first = secret(&test).await;
    let second = secret(&test).await;
    let mut settings = MicrosoftSigninSettings {
        enabled: true,
        tenant_id: Uuid::new_v4(),
        client_id: Uuid::new_v4(),
        secret: Some(first),
        secret_expires: Some(Date::from_calendar_date(2027, Month::June, 1).unwrap()),
        session_hours: 12,
        last_outcome: None,
        last_outcome_at: None,
    };
    let replaced = test
        .db
        .put_microsoft_signin_settings(root, &settings)
        .await
        .unwrap();
    assert_eq!(replaced, None);
    assert_eq!(
        test.db.microsoft_signin_settings().await.unwrap(),
        Some(settings.clone())
    );
    // Saving the same secret again replaces nothing.
    let replaced = test
        .db
        .put_microsoft_signin_settings(root, &settings)
        .await
        .unwrap();
    assert_eq!(replaced, None);

    test.db.note_microsoft_outcome("not_allowed").await.unwrap();
    settings.secret = Some(second);
    settings.enabled = false;
    settings.session_hours = 720;
    let replaced = test
        .db
        .put_microsoft_signin_settings(root, &settings)
        .await
        .unwrap();
    assert_eq!(replaced, Some(first));
    // The last outcome is kept by a save.
    let stored = test.db.microsoft_signin_settings().await.unwrap().unwrap();
    assert_eq!(stored.last_outcome.as_deref(), Some("not_allowed"));
    assert!(stored.last_outcome_at.is_some());
    assert_eq!(
        stored,
        MicrosoftSigninSettings {
            last_outcome: stored.last_outcome.clone(),
            last_outcome_at: stored.last_outcome_at,
            ..settings.clone()
        }
    );

    for hours in [0, 721] {
        let wrong = MicrosoftSigninSettings {
            session_hours: hours,
            ..settings.clone()
        };
        assert!(
            test.db
                .put_microsoft_signin_settings(root, &wrong)
                .await
                .is_err(),
            "{hours}"
        );
    }

    let details: Vec<String> = sqlx::query_scalar(
        "select detail::text from events where kind = 'settings.microsoft_signin' order by id",
    )
    .fetch_all(test.db.test_pool())
    .await
    .unwrap();
    assert_eq!(details.len(), 3);
    for detail in details {
        assert!(!detail.contains(&first.0.to_string()), "{detail}");
        assert!(!detail.contains(&second.0.to_string()), "{detail}");
    }
}

fn pending(number: u32, expires_at: OffsetDateTime) -> PendingMicrosoftSignin {
    let mut state_hash = [0; 32];
    state_hash[..4].copy_from_slice(&number.to_be_bytes());
    PendingMicrosoftSignin {
        state_hash,
        binding_hash: [9; 32],
        sealed: SealedRow {
            key_id: 3,
            nonce: [5; 12],
            ciphertext: vec![4, 5, 6],
        },
        next: "/sites/a".to_owned(),
        quiet: true,
        expires_at,
    }
}

/// Now plus `seconds`, on a whole second, so the database gives back exactly what was put.
fn in_seconds(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(OffsetDateTime::now_utc().unix_timestamp() + seconds)
        .unwrap()
}

#[tokio::test]
async fn pending_sign_in_is_taken_once_and_not_after_expiry() {
    let test = TestDb::create().await;
    let waiting = pending(1, in_seconds(600));
    test.db.put_microsoft_signin(&waiting).await.unwrap();
    let now = OffsetDateTime::now_utc();
    let taken = test
        .db
        .take_microsoft_signin(&waiting.state_hash, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(taken.state_hash, waiting.state_hash);
    assert_eq!(taken.binding_hash, waiting.binding_hash);
    assert!(taken.sealed == waiting.sealed);
    assert_eq!(taken.next, waiting.next);
    assert_eq!(taken.quiet, waiting.quiet);
    assert_eq!(taken.expires_at, waiting.expires_at);
    let again = test
        .db
        .take_microsoft_signin(&waiting.state_hash, now)
        .await
        .unwrap();
    assert!(again.is_none());

    let late = pending(2, in_seconds(-1));
    test.db.put_microsoft_signin(&late).await.unwrap();
    let taken = test
        .db
        .take_microsoft_signin(&late.state_hash, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert!(taken.is_none());
}

#[tokio::test]
async fn pending_sign_ins_are_capped_at_1000() {
    let test = TestDb::create().await;
    let start = in_seconds(600);
    for number in 0..1001 {
        let expires_at = start + Duration::milliseconds(i64::from(number));
        test.db
            .put_microsoft_signin(&pending(number, expires_at))
            .await
            .unwrap();
    }
    let now = OffsetDateTime::now_utc();
    let kept: i64 = sqlx::query_scalar("select count(*) from microsoft_signins")
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();
    assert_eq!(kept, 1000);
    let first = test
        .db
        .take_microsoft_signin(&pending(0, start).state_hash, now)
        .await
        .unwrap();
    assert!(first.is_none());
    let last = test
        .db
        .take_microsoft_signin(&pending(1000, start).state_hash, now)
        .await
        .unwrap();
    assert!(last.is_some());
}
