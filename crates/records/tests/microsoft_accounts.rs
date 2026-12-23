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
    AccountError, AccountOutcome, EntraIdentity, MicrosoftLink, MicrosoftSignInError,
    MicrosoftSigninChange, MicrosoftSigninSettings, NewEvent, NewUser, PendingMicrosoftSignin,
    SESSION_LIFETIME, SealedRow, SecretChange, SecretId, SignInError, SignInMethod,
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

/// A save of `settings`, with its secret set, or cleared when it has none.
fn save(settings: &MicrosoftSigninSettings) -> MicrosoftSigninChange {
    MicrosoftSigninChange {
        enabled: settings.enabled,
        tenant_id: settings.tenant_id,
        client_id: settings.client_id,
        secret: settings
            .secret
            .map_or(SecretChange::Clear, SecretChange::Set),
        secret_expires: settings.secret_expires,
        session_hours: settings.session_hours,
    }
}

#[tokio::test]
async fn a_save_that_keeps_the_secret_keeps_the_one_saved_by_then() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let first = secret(&test).await;
    let second = secret(&test).await;
    let mut wanted = MicrosoftSigninChange {
        enabled: false,
        tenant_id: Uuid::new_v4(),
        client_id: Uuid::new_v4(),
        secret: SecretChange::Keep,
        secret_expires: None,
        session_hours: 12,
    };
    let stored = async || {
        test.db
            .microsoft_signin_settings()
            .await
            .unwrap()
            .unwrap()
            .secret
    };
    // Keeping where there is none keeps none.
    let replaced = test.db.put_microsoft_signin_settings(root, &wanted).await;
    assert_eq!(replaced.unwrap(), None);
    assert_eq!(stored().await, None);

    for id in [first, second] {
        wanted.secret = SecretChange::Set(id);
        test.db
            .put_microsoft_signin_settings(root, &wanted)
            .await
            .unwrap();
    }
    // A save begun before the second secret went in cannot bring the first one back.
    wanted.secret = SecretChange::Keep;
    let replaced = test.db.put_microsoft_signin_settings(root, &wanted).await;
    assert_eq!(replaced.unwrap(), None);
    assert_eq!(stored().await, Some(second));

    wanted.secret = SecretChange::Clear;
    let replaced = test.db.put_microsoft_signin_settings(root, &wanted).await;
    assert_eq!(replaced.unwrap(), Some(second));
    assert_eq!(stored().await, None);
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
        .put_microsoft_signin_settings(root, &save(&settings))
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
        .put_microsoft_signin_settings(root, &save(&settings))
        .await
        .unwrap();
    assert_eq!(replaced, None);

    test.db.note_microsoft_outcome("not_allowed").await.unwrap();
    settings.secret = Some(second);
    settings.enabled = false;
    settings.session_hours = 720;
    let replaced = test
        .db
        .put_microsoft_signin_settings(root, &save(&settings))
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
                .put_microsoft_signin_settings(root, &save(&wrong))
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
    let changed: Vec<bool> = details
        .iter()
        .map(|detail| {
            let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
            detail["secret_changed"].as_bool().unwrap()
        })
        .collect();
    assert_eq!(changed, [true, false, true]);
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
        // Each its own, so that only the cap over everyone applies.
        address: format!("address-{number}"),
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
    assert_eq!(taken.address, waiting.address);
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

#[tokio::test]
async fn an_address_holds_at_most_20_pending_sign_ins() {
    let test = TestDb::create().await;
    let start = in_seconds(600);
    let from = |address: &str, number: u32| PendingMicrosoftSignin {
        address: address.to_owned(),
        ..pending(number, start + Duration::milliseconds(i64::from(number)))
    };
    // Older than any of the busy address's, and not its to drop.
    test.db.put_microsoft_signin(&from("b", 0)).await.unwrap();
    for number in 1..=21 {
        test.db
            .put_microsoft_signin(&from("a", number))
            .await
            .unwrap();
    }
    let kept: i64 = sqlx::query_scalar("select count(*) from microsoft_signins")
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();
    assert_eq!(kept, 21);
    let now = OffsetDateTime::now_utc();
    for (number, held) in [(0, true), (1, false), (2, true), (21, true)] {
        let taken = test
            .db
            .take_microsoft_signin(&pending(number, start).state_hash, now)
            .await
            .unwrap();
        assert_eq!(taken.is_some(), held, "{number}");
    }
}

#[tokio::test]
async fn refused_microsoft_sign_ins_count_as_failed() {
    let test = TestDb::create().await;
    for kind in [
        "sign_in.failed",
        "sign_in.microsoft_refused",
        "sign_in.locked",
    ] {
        test.db
            .append_event(&NewEvent {
                kind,
                actor: None,
                subject: None,
                document: None,
                node: None,
                detail: serde_json::json!({}),
            })
            .await
            .unwrap();
    }
    let now = OffsetDateTime::now_utc();
    let days = test.db.sign_in_days(now.date(), 2).await.unwrap();
    assert_eq!(days.iter().map(|d| d.failed).sum::<i64>(), 2);
    assert_eq!(days.iter().map(|d| d.locked).sum::<i64>(), 1);
    let hours = test
        .db
        .sign_in_hours(now - Duration::hours(1), "UTC")
        .await
        .unwrap();
    assert_eq!(hours.iter().map(|h| h.failed).sum::<i64>(), 2);
}

#[tokio::test]
async fn a_lifetime_past_the_end_of_time_is_an_error() {
    let test = TestDb::create().await;
    let ann = user(&test, "ann@x.test", false).await;
    let started = test
        .db
        .start_session(ann, Duration::MAX, SignInMethod::Microsoft)
        .await;
    assert!(started.is_err());
}

#[tokio::test]
async fn keeping_a_sign_in_drops_the_expired_ones() {
    let test = TestDb::create().await;
    let count = || async {
        sqlx::query_scalar::<_, i64>("select count(*) from microsoft_signins")
            .fetch_one(test.db.test_pool())
            .await
            .unwrap()
    };
    test.db
        .put_microsoft_signin(&pending(1, in_seconds(-1)))
        .await
        .unwrap();
    assert_eq!(count().await, 1);
    test.db
        .put_microsoft_signin(&pending(2, in_seconds(600)))
        .await
        .unwrap();
    assert_eq!(count().await, 1);
}
const HOURS: Duration = Duration::hours(12);

fn person(email: &str) -> EntraIdentity {
    EntraIdentity {
        tenant_id: Uuid::from_u128(1),
        object_id: Uuid::new_v4(),
        email: email.to_owned(),
        name: "Ann Example".to_owned(),
    }
}

async fn enter(test: &TestDb, who: &EntraIdentity) -> (UserId, AccountOutcome) {
    let (session, _, outcome) = test.db.sign_in_microsoft(who, HOURS).await.unwrap();
    (session.user.id, outcome)
}

async fn refused(test: &TestDb, who: &EntraIdentity) -> MicrosoftSignInError {
    test.db.sign_in_microsoft(who, HOURS).await.unwrap_err()
}

async fn number(test: &TestDb, table: &'static str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
        .fetch_one(test.db.test_pool())
        .await
        .unwrap()
}

/// The actor and detail of every event of this kind, oldest first.
async fn events(test: &TestDb, kind: &str) -> Vec<(Option<Uuid>, serde_json::Value)> {
    let rows: Vec<(Option<Uuid>, String)> =
        sqlx::query_as("select actor, detail::text from events where kind = $1 order by id")
            .bind(kind)
            .fetch_all(test.db.test_pool())
            .await
            .unwrap();
    rows.into_iter()
        .map(|(actor, detail)| (actor, serde_json::from_str(&detail).unwrap()))
        .collect()
}

#[tokio::test]
async fn first_sign_in_creates_an_account_without_a_password() {
    let test = TestDb::create().await;
    let mut who = person(" New@X.Test ");
    who.name = "é".repeat(61);
    let (session, token, outcome) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    assert_eq!(outcome, AccountOutcome::Created);
    assert_eq!(session.user.email, "New@X.Test");
    assert_eq!(session.user.name, "é".repeat(60));
    assert!(!session.user.is_admin);
    assert!(about(session.expires_at, HOURS), "{session:?}");
    let id = session.user.id;
    assert!(!test.db.has_password(id).await.unwrap());
    assert_eq!(test.db.session(&token).await.unwrap(), Some(session));
    assert_eq!(signed_in_with(&test, id).await, "microsoft");

    let created = events(&test, "user.created").await;
    assert_eq!(
        created,
        [(
            None,
            serde_json::json!({ "is_admin": false, "via": "microsoft" })
        )]
    );
    let signed_in = events(&test, "sign_in.microsoft").await;
    assert_eq!(
        signed_in,
        [(Some(id.0), serde_json::json!({ "account": "created" }))]
    );
    assert_eq!(
        test.db.microsoft_links().await.unwrap().get(&id),
        Some(&MicrosoftLink::Linked)
    );
}

#[tokio::test]
async fn a_name_an_account_may_not_have_is_cleaned() {
    let test = TestDb::create().await;
    let mut who = person("a@x.test");
    who.name = " <Ann>\u{7} ".to_owned();
    let (session, _, _) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    assert_eq!(session.user.name, "Ann");
    let mut who = person("b@x.test");
    who.name = "  ".to_owned();
    let (session, _, _) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    assert_eq!(session.user.name, "b@x.test");
}

#[tokio::test]
async fn a_name_and_email_with_no_letter_or_digit_get_a_fixed_name() {
    let test = TestDb::create().await;
    // The email is cleaned like any name before it stands in for one.
    let mut who = person("<a>@x.test");
    who.name = "--".to_owned();
    let (session, _, _) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    assert_eq!(session.user.name, "a@x.test");
    let mut who = person("-@_._");
    who.name = "--".to_owned();
    let (session, _, _) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    assert_eq!(session.user.name, "Microsoft user");
}

#[tokio::test]
async fn a_linked_account_deleted_during_a_sign_in_is_looked_up_again() {
    let test = TestDb::create().await;
    let who = person("ann@x.test");
    let gone = Uuid::new_v4();
    sqlx::query(
        "insert into users (id, email, name, password_hash, is_admin) \
         values ($1, 'ann@x.test', 'Ann', null, false)",
    )
    .bind(gone)
    .execute(test.db.test_pool())
    .await
    .unwrap();
    sqlx::query("insert into entra_links (user_id, tenant_id, object_id) values ($1, $2, $3)")
        .bind(gone)
        .bind(who.tenant_id)
        .bind(who.object_id)
        .execute(test.db.test_pool())
        .await
        .unwrap();
    // Deleted but not yet committed: the sign-in sees the link, then waits for the account.
    let mut deleting = test.db.test_pool().begin().await.unwrap();
    sqlx::query("delete from users where id = $1")
        .bind(gone)
        .execute(&mut *deleting)
        .await
        .unwrap();
    let (db, signing_in) = (test.db.clone(), who.clone());
    let sign_in = tokio::spawn(async move { db.sign_in_microsoft(&signing_in, HOURS).await });
    let mut waiting = 0_i64;
    for _ in 0..500 {
        waiting = sqlx::query_scalar(
            "select count(*) from pg_stat_activity \
             where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(waiting > 0, "the sign-in never waited for the account");
    deleting.commit().await.unwrap();

    let (session, _, outcome) = sign_in.await.unwrap().unwrap();
    assert_eq!(outcome, AccountOutcome::Created);
    assert_ne!(session.user.id.0, gone);
}

#[tokio::test]
async fn an_address_that_is_not_one_makes_no_account() {
    let test = TestDb::create().await;
    for email in ["", "ann", "a b@x.test", "a\0@x.test"] {
        let error = refused(&test, &person(email)).await;
        assert_eq!(error, MicrosoftSignInError::InvalidEmail, "{email:?}");
    }
    assert_eq!(number(&test, "users").await, 0);
    // A linked account keeps its address.
    let mut who = person("ann@x.test");
    let (id, _) = enter(&test, &who).await;
    who.email = "not an address".to_owned();
    assert_eq!(enter(&test, &who).await, (id, AccountOutcome::Existing));
    assert_eq!(test.db.user(id).await.unwrap().unwrap().email, "ann@x.test");
}

#[tokio::test]
async fn second_sign_in_finds_the_same_account_by_object_id() {
    let test = TestDb::create().await;
    let mut who = person("ann@x.test");
    let (id, _) = enter(&test, &who).await;
    assert_eq!(enter(&test, &who).await, (id, AccountOutcome::Existing));
    assert!(
        events(&test, "account.microsoft_details_changed")
            .await
            .is_empty()
    );

    who.email = "ann.married@x.test".to_owned();
    who.name = "Ann Married".to_owned();
    assert_eq!(enter(&test, &who).await, (id, AccountOutcome::Existing));
    let user = test.db.user(id).await.unwrap().unwrap();
    assert_eq!(user.email, "ann.married@x.test");
    assert_eq!(user.name, "Ann Married");
    assert_eq!(number(&test, "users").await, 1);
    assert_eq!(
        events(&test, "account.microsoft_details_changed").await,
        [(
            Some(id.0),
            serde_json::json!({ "changed": ["name", "email"] })
        )]
    );
    let stamped: bool = sqlx::query_scalar(
        "select last_sign_in_at > linked_at from entra_links where user_id = $1",
    )
    .bind(id.0)
    .fetch_one(test.db.test_pool())
    .await
    .unwrap();
    assert!(stamped);
}

#[tokio::test]
async fn email_of_another_account_is_not_taken() {
    let test = TestDb::create().await;
    user(&test, "root@x.test", true).await;
    let mut who = person("ann@x.test");
    let (id, _) = enter(&test, &who).await;
    who.email = "ROOT@x.test".to_owned();
    assert_eq!(enter(&test, &who).await, (id, AccountOutcome::Existing));
    assert_eq!(test.db.user(id).await.unwrap().unwrap().email, "ann@x.test");
    assert_eq!(
        events(&test, "account.microsoft_details_changed").await,
        [(Some(id.0), serde_json::json!({ "email_kept": true }))]
    );
}

#[tokio::test]
async fn existing_email_is_refused_until_marked() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let ann = user(&test, "ann@x.test", false).await;
    let who = person("ann@x.test");
    assert_eq!(
        refused(&test, &who).await,
        MicrosoftSignInError::AccountExists
    );
    assert_eq!(number(&test, "sessions").await, 0);
    assert_eq!(number(&test, "entra_links").await, 0);

    test.db
        .set_microsoft_connect_next(root, ann, true)
        .await
        .unwrap();
    assert_eq!(
        test.db.microsoft_links().await.unwrap().get(&ann),
        Some(&MicrosoftLink::ConnectNext)
    );
    assert_eq!(enter(&test, &who).await, (ann, AccountOutcome::Linked));
    assert!(test.db.has_password(ann).await.unwrap());
    assert_eq!(
        test.db.microsoft_links().await.unwrap(),
        [(ann, MicrosoftLink::Linked)].into()
    );
    let marked: bool = sqlx::query_scalar("select microsoft_connect_next from users where id = $1")
        .bind(ann.0)
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();
    assert!(!marked);
    assert_eq!(
        events(&test, "account.microsoft_linked").await,
        [(Some(ann.0), serde_json::json!({ "by": "connect_next" }))]
    );
    assert_eq!(
        events(&test, "account.microsoft_connect_next").await,
        [(Some(root.0), serde_json::json!({ "on": true }))]
    );

    // A second identity with the same email is not let into a linked account, marked or not.
    leave_a_mark(&test, ann).await;
    assert_eq!(
        refused(&test, &person("ann@x.test")).await,
        MicrosoftSignInError::AccountExists
    );
}

/// A mark on a linked account, which can no longer be asked for but must still do no harm.
async fn leave_a_mark(test: &TestDb, user: UserId) {
    sqlx::query("update users set microsoft_connect_next = true where id = $1")
        .bind(user.0)
        .execute(test.db.test_pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_linked_account_cannot_be_marked_to_connect() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let (ann, _) = enter(&test, &person("ann@x.test")).await;
    assert_eq!(
        test.db.set_microsoft_connect_next(root, ann, true).await,
        Err(AccountError::MicrosoftLinked)
    );
    assert!(
        events(&test, "account.microsoft_connect_next")
            .await
            .is_empty()
    );
    let marked: bool = sqlx::query_scalar("select microsoft_connect_next from users where id = $1")
        .bind(ann.0)
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();
    assert!(!marked);
    // Taking a mark away is still allowed.
    test.db
        .set_microsoft_connect_next(root, ann, false)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_withdrawn_mark_links_nothing() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let ann = user(&test, "ann@x.test", false).await;
    for on in [true, false] {
        test.db
            .set_microsoft_connect_next(root, ann, on)
            .await
            .unwrap();
    }
    assert!(test.db.microsoft_links().await.unwrap().is_empty());
    assert_eq!(
        refused(&test, &person("ann@x.test")).await,
        MicrosoftSignInError::AccountExists
    );
}

#[tokio::test]
async fn email_match_ignores_case_and_spaces() {
    let test = TestDb::create().await;
    user(&test, "ann@x.test", false).await;
    assert_eq!(
        refused(&test, &person(" Ann@X.Test ")).await,
        MicrosoftSignInError::AccountExists
    );
    assert_eq!(number(&test, "users").await, 1);
}

#[tokio::test]
async fn disabled_account_is_refused() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let who = person("ann@x.test");
    let (linked, _) = enter(&test, &who).await;
    let marked = user(&test, "bob@x.test", false).await;
    test.db
        .set_microsoft_connect_next(root, marked, true)
        .await
        .unwrap();
    for id in [linked, marked] {
        test.db.set_disabled(root, id, true).await.unwrap();
    }
    let sessions = number(&test, "sessions").await;
    assert_eq!(refused(&test, &who).await, MicrosoftSignInError::Disabled);
    assert_eq!(
        refused(&test, &person("bob@x.test")).await,
        MicrosoftSignInError::Disabled
    );
    assert_eq!(number(&test, "sessions").await, sessions);
    assert_eq!(number(&test, "entra_links").await, 1);
}

#[tokio::test]
async fn another_tenant_same_object_id_is_another_person() {
    let test = TestDb::create().await;
    let first = person("ann@x.test");
    let (ann, _) = enter(&test, &first).await;
    let second = EntraIdentity {
        tenant_id: Uuid::from_u128(2),
        email: "other@y.test".to_owned(),
        ..first
    };
    let (other, outcome) = enter(&test, &second).await;
    assert_eq!(outcome, AccountOutcome::Created);
    assert_ne!(ann, other);
    assert_eq!(number(&test, "users").await, 2);
}

#[tokio::test]
async fn removing_the_link_ends_microsoft_sessions_only() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let ann = user(&test, "ann@x.test", false).await;
    // A mark left on a linked account must not undo the removal.
    test.db
        .set_microsoft_connect_next(root, ann, true)
        .await
        .unwrap();
    let who = person("ann@x.test");
    let (_, microsoft, _) = test.db.sign_in_microsoft(&who, HOURS).await.unwrap();
    let (_, password) = test.db.sign_in("ann@x.test", PASSWORD).await.unwrap();
    leave_a_mark(&test, ann).await;

    let id = test.db.session(&microsoft).await.unwrap().unwrap().id;
    let ended = test.db.remove_microsoft_link(root, ann).await.unwrap();
    assert_eq!(ended, Some(vec![id]));
    assert_eq!(test.db.session(&microsoft).await.unwrap(), None);
    assert!(test.db.session(&password).await.unwrap().is_some());
    assert!(test.db.microsoft_links().await.unwrap().is_empty());
    assert_eq!(
        events(&test, "account.microsoft_unlinked").await,
        [(Some(root.0), serde_json::json!({ "sessions_ended": 1 }))]
    );
    assert_eq!(
        refused(&test, &who).await,
        MicrosoftSignInError::AccountExists
    );

    assert_eq!(
        test.db.remove_microsoft_link(root, ann).await.unwrap(),
        None
    );
    assert_eq!(events(&test, "account.microsoft_unlinked").await.len(), 1);
}

#[tokio::test]
async fn only_administrators_may_mark_or_unlink() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    let gone = user(&test, "gone@x.test", true).await;
    let ann = user(&test, "ann@x.test", false).await;
    test.db.set_disabled(root, gone, true).await.unwrap();
    for actor in [ann, gone] {
        assert_eq!(
            test.db.set_microsoft_connect_next(actor, ann, true).await,
            Err(AccountError::Forbidden)
        );
        assert_eq!(
            test.db.remove_microsoft_link(actor, ann).await,
            Err(AccountError::Forbidden)
        );
    }
    let nobody = UserId(Uuid::new_v4());
    assert_eq!(
        test.db.set_microsoft_connect_next(root, nobody, true).await,
        Err(AccountError::NotFound)
    );
    assert_eq!(
        test.db.remove_microsoft_link(root, nobody).await,
        Err(AccountError::NotFound)
    );
    assert!(
        events(&test, "account.microsoft_connect_next")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn sign_ins_of_one_person_at_once_make_one_account() {
    let test = TestDb::create().await;
    let root = user(&test, "root@x.test", true).await;
    for round in 0..10 {
        let email = format!("p{round}@x.test");
        // Half the rounds create the account, half link a marked one.
        if round % 2 == 1 {
            let id = user(&test, &email, false).await;
            test.db
                .set_microsoft_connect_next(root, id, true)
                .await
                .unwrap();
        }
        let who = person(&email);
        let (a, b, c) = tokio::join!(
            test.db.sign_in_microsoft(&who, HOURS),
            test.db.sign_in_microsoft(&who, HOURS),
            test.db.sign_in_microsoft(&who, HOURS),
        );
        let ids = [a, b, c].map(|signed_in| signed_in.unwrap().0.user.id);
        assert!(ids.iter().all(|id| *id == ids[0]), "round {round}: {ids:?}");
    }
    assert_eq!(number(&test, "users").await, 11);
    assert_eq!(number(&test, "entra_links").await, 10);
}
