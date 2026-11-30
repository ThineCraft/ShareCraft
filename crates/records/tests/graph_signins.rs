#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::UserId;
use common::user;
use records::test_support::TestDb;
use records::{
    AccessError, NewGraphTenant, NewSigninRun, STOPPED_PART_WAY, STOPPED_START_AGAIN, SealedRow,
    SecretId, SetUpBy, SetupIds, SigninIds, SigninOutcome, SigninPurpose, SigninState,
};
use time::{Date, Duration, Month, OffsetDateTime};
use uuid::Uuid;

const TENANT_GUID: &str = "11111111-2222-3333-4444-555555555555";
const CLIENT_GUID: &str = "66666666-7777-8888-9999-000000000000";
const OBJECT_GUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const SP_GUID: &str = "bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee";
const KEY_GUID: &str = "cccccccc-bbbb-cccc-dddd-eeeeeeeeeeee";
const NEW_KEY_GUID: &str = "dddddddd-bbbb-cccc-dddd-eeeeeeeeeeee";

struct Fixture {
    test: TestDb,
    user: UserId,
}

async fn fixture() -> Fixture {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    Fixture { test, user: ann.id }
}

async fn secret(f: &Fixture, bytes: &[u8]) -> SecretId {
    f.test
        .db
        .put_secret(&SealedRow {
            key_id: 1,
            nonce: [7; 12],
            ciphertext: bytes.to_vec(),
        })
        .await
        .unwrap()
}

fn new_tenant(f: &Fixture, id: Uuid, secret: SecretId) -> NewGraphTenant {
    NewGraphTenant {
        id,
        name: "Contoso".into(),
        host: "contoso.sharepoint.com".into(),
        tenant_id: TENANT_GUID.into(),
        client_id: CLIENT_GUID.into(),
        secret,
        secret_expires: None,
        set_by: f.user,
        setup: None,
        check_pending: false,
    }
}

fn new_run(f: &Fixture) -> NewSigninRun {
    NewSigninRun {
        id: Uuid::new_v4(),
        purpose: SigninPurpose::Setup,
        started_by: f.user,
        host: "contoso.sharepoint.com".into(),
        connection: Uuid::new_v4(),
        name: "Contoso".into(),
        library_address: None,
        continued_from: None,
        site_role: "read".to_owned(),
    }
}

fn long_ago() -> OffsetDateTime {
    OffsetDateTime::now_utc() - Duration::minutes(30)
}

#[tokio::test]
async fn tenant_name_of_eighty_characters_is_accepted() {
    let f = fixture().await;
    let s = secret(&f, b"a").await;
    let mut t = new_tenant(&f, Uuid::new_v4(), s);
    t.name = "a".repeat(80);
    f.test.db.put_graph_tenant(&t).await.unwrap();
    assert_eq!(
        f.test.db.graph_tenant(t.id).await.unwrap().unwrap().name,
        t.name
    );
    t.name = "a".repeat(81);
    assert_eq!(
        f.test.db.put_graph_tenant(&t).await,
        Err(AccessError::InvalidSetting)
    );
}

#[tokio::test]
async fn signin_tenant_keeps_its_ids_and_manual_change_keeps_them() {
    let f = fixture().await;
    let s = secret(&f, b"made").await;
    let mut t = new_tenant(&f, Uuid::new_v4(), s);
    t.setup = Some(SetupIds {
        app_object_id: OBJECT_GUID.into(),
        app_sp_id: SP_GUID.into(),
        secret_key_id: KEY_GUID.into(),
    });
    t.check_pending = true;
    f.test.db.put_graph_tenant(&t).await.unwrap();
    let row = f.test.db.graph_tenant(t.id).await.unwrap().unwrap();
    assert_eq!(row.set_up_by, SetUpBy::Signin);
    assert_eq!(row.app_object_id.as_deref(), Some(OBJECT_GUID));
    assert_eq!(row.app_sp_id.as_deref(), Some(SP_GUID));
    assert_eq!(row.secret_key_id.as_deref(), Some(KEY_GUID));
    assert!(row.check_pending);

    // A manual change with a typed secret: the key id goes, the rest stays.
    let typed = secret(&f, b"typed").await;
    let mut manual = new_tenant(&f, t.id, typed);
    manual.name = "Contoso Ltd".into();
    let replaced = f.test.db.put_graph_tenant(&manual).await.unwrap();
    assert_eq!(replaced, Some(s));
    let row = f.test.db.graph_tenant(t.id).await.unwrap().unwrap();
    assert_eq!(row.name, "Contoso Ltd");
    assert_eq!(row.set_up_by, SetUpBy::Signin);
    assert_eq!(row.app_object_id.as_deref(), Some(OBJECT_GUID));
    assert_eq!(row.app_sp_id.as_deref(), Some(SP_GUID));
    assert_eq!(row.secret_key_id, None);
    assert!(!row.check_pending);

    // A manual change that keeps the secret keeps its key id too.
    let again = secret(&f, b"again").await;
    let mut resumed = new_tenant(&f, t.id, again);
    resumed.setup = Some(SetupIds {
        app_object_id: OBJECT_GUID.into(),
        app_sp_id: SP_GUID.into(),
        secret_key_id: NEW_KEY_GUID.into(),
    });
    f.test.db.put_graph_tenant(&resumed).await.unwrap();
    let kept = new_tenant(&f, t.id, again);
    assert_eq!(f.test.db.put_graph_tenant(&kept).await.unwrap(), None);
    let row = f.test.db.graph_tenant(t.id).await.unwrap().unwrap();
    assert_eq!(row.secret_key_id.as_deref(), Some(NEW_KEY_GUID));

    // A tenant typed by hand is manual.
    let by_hand = secret(&f, b"hand").await;
    let mut other = new_tenant(&f, Uuid::new_v4(), by_hand);
    other.host = "fabrikam.sharepoint.com".into();
    f.test.db.put_graph_tenant(&other).await.unwrap();
    let row = f.test.db.graph_tenant(other.id).await.unwrap().unwrap();
    assert_eq!(row.set_up_by, SetUpBy::Manual);
    assert_eq!(row.app_object_id, None);
}

#[tokio::test]
async fn one_active_run_at_a_time() {
    let f = fixture().await;
    let db = &f.test.db;
    let first = new_run(&f);
    db.begin_signin_run(&first, long_ago()).await.unwrap();
    let second = new_run(&f);
    assert_eq!(
        db.begin_signin_run(&second, long_ago()).await,
        Err(AccessError::Exists)
    );
    assert_eq!(db.active_signin_run().await.unwrap().unwrap().id, first.id);
    assert!(
        db.finish_signin_run(first.id, SigninState::Done, None, "Connected.")
            .await
            .unwrap()
    );
    assert!(db.active_signin_run().await.unwrap().is_none());
    assert_eq!(
        db.last_signin_run().await.unwrap().unwrap().state,
        SigninState::Done
    );
    db.begin_signin_run(&second, long_ago()).await.unwrap();
    let run = db.signin_run(second.id).await.unwrap().unwrap();
    assert_eq!(run.state, SigninState::Waiting);
    assert_eq!(run.purpose, SigninPurpose::Setup);
}

#[tokio::test]
async fn stale_run_does_not_block_a_new_one() {
    let f = fixture().await;
    let db = &f.test.db;
    let first = new_run(&f);
    db.begin_signin_run(&first, long_ago()).await.unwrap();
    let second = new_run(&f);
    db.begin_signin_run(&second, OffsetDateTime::now_utc() + Duration::minutes(1))
        .await
        .unwrap();
    let old = db.signin_run(first.id).await.unwrap().unwrap();
    assert_eq!(old.state, SigninState::Failed);
    assert_eq!(old.reason.as_deref(), Some("stopped"));
    assert_eq!(old.message.as_deref(), Some(STOPPED_PART_WAY));
    assert!(old.finished_at.is_some());
    assert_eq!(db.active_signin_run().await.unwrap().unwrap().id, second.id);
}

#[tokio::test]
async fn a_run_that_keeps_recording_is_not_stale_however_old_it_is() {
    let f = fixture().await;
    let db = &f.test.db;
    let first = new_run(&f);
    db.begin_signin_run(&first, long_ago()).await.unwrap();
    // Started long ago, but the last step is recent.
    sqlx::query("update graph_signin_runs set started_at = now() - interval '40 minutes'")
        .execute(db.test_pool())
        .await
        .unwrap();
    let second = new_run(&f);
    assert_eq!(
        db.begin_signin_run(&second, long_ago()).await,
        Err(AccessError::Exists)
    );
    assert_eq!(
        db.signin_run(first.id).await.unwrap().unwrap().state,
        SigninState::Waiting
    );
    // Silent for 40 minutes: stopped, and a grant says to start again.
    sqlx::query("update graph_signin_runs set last_step_at = now() - interval '40 minutes'")
        .execute(db.test_pool())
        .await
        .unwrap();
    db.begin_signin_run(&second, long_ago()).await.unwrap();
    let old = db.signin_run(first.id).await.unwrap().unwrap();
    assert_eq!(old.state, SigninState::Failed);
    assert_eq!(old.message.as_deref(), Some(STOPPED_PART_WAY));

    // Every recorded step and every recorded id is a heartbeat.
    sqlx::query("update graph_signin_runs set last_step_at = now() - interval '40 minutes'")
        .execute(db.test_pool())
        .await
        .unwrap();
    let before = db
        .signin_run(second.id)
        .await
        .unwrap()
        .unwrap()
        .last_step_at;
    db.set_signin_step(second.id, SigninState::Working, "app", None)
        .await
        .unwrap();
    let after_step = db
        .signin_run(second.id)
        .await
        .unwrap()
        .unwrap()
        .last_step_at;
    assert!(after_step > before + Duration::minutes(30));
    sqlx::query("update graph_signin_runs set last_step_at = now() - interval '40 minutes'")
        .execute(db.test_pool())
        .await
        .unwrap();
    db.set_signin_ids(second.id, &SigninIds::default())
        .await
        .unwrap();
    let after_ids = db
        .signin_run(second.id)
        .await
        .unwrap()
        .unwrap()
        .last_step_at;
    assert!(after_ids > before + Duration::minutes(30));
}

#[tokio::test]
async fn a_grant_or_renewal_that_stopped_says_to_start_again() {
    let f = fixture().await;
    let db = &f.test.db;
    let mut grant = new_run(&f);
    grant.purpose = SigninPurpose::Grant;
    db.begin_signin_run(&grant, long_ago()).await.unwrap();
    let next = new_run(&f);
    db.begin_signin_run(&next, OffsetDateTime::now_utc() + Duration::minutes(1))
        .await
        .unwrap();
    let old = db.signin_run(grant.id).await.unwrap().unwrap();
    assert_eq!(old.reason.as_deref(), Some("stopped"));
    assert_eq!(old.message.as_deref(), Some(STOPPED_START_AGAIN));
    assert!(!STOPPED_START_AGAIN.contains("Continue"));
}

#[tokio::test]
async fn secrets_nothing_holds_are_found_once() {
    let f = fixture().await;
    let db = &f.test.db;
    let soon = OffsetDateTime::now_utc() + Duration::minutes(1);
    async fn made(db: &records::Db, run: Uuid, s: SecretId, key: &str) {
        db.set_signin_ids(
            run,
            &SigninIds {
                new_key_id: Some(key.into()),
                new_secret: Some(s),
                ..SigninIds::default()
            },
        )
        .await
        .unwrap();
    }

    // Failed, and no connection holds the secret: a stray.
    let failed = new_run(&f);
    db.begin_signin_run(&failed, long_ago()).await.unwrap();
    let s1 = secret(&f, b"one").await;
    made(db, failed.id, s1, KEY_GUID).await;
    // Active and fresh: not yet.
    assert!(
        db.stray_signin_secrets(long_ago())
            .await
            .unwrap()
            .is_empty()
    );
    db.finish_signin_run(failed.id, SigninState::Failed, Some("stopped"), "Stopped.")
        .await
        .unwrap();
    let strays = db.stray_signin_secrets(long_ago()).await.unwrap();
    assert_eq!(strays.len(), 1);
    assert_eq!(strays[0].run, failed.id);
    assert_eq!(strays[0].secret, s1);
    assert_eq!(strays[0].key_id.as_deref(), Some(KEY_GUID));

    // A connection that holds the secret keeps it.
    let held = new_run(&f);
    db.begin_signin_run(&held, long_ago()).await.unwrap();
    let s2 = secret(&f, b"two").await;
    made(db, held.id, s2, NEW_KEY_GUID).await;
    db.put_graph_tenant(&new_tenant(&f, held.connection, s2))
        .await
        .unwrap();
    db.finish_signin_run(held.id, SigninState::Failed, Some("other"), "Failed.")
        .await
        .unwrap();
    let strays = db.stray_signin_secrets(long_ago()).await.unwrap();
    assert_eq!(strays.len(), 1);
    assert_eq!(strays[0].run, failed.id);

    // An active run that went quiet is a stray too; a cancelled one only after the quiet time.
    let quiet = new_run(&f);
    db.begin_signin_run(&quiet, long_ago()).await.unwrap();
    let s3 = secret(&f, b"three").await;
    made(db, quiet.id, s3, "eeeeeeee-bbbb-cccc-dddd-eeeeeeeeeeee").await;
    assert_eq!(db.stray_signin_secrets(long_ago()).await.unwrap().len(), 1);
    assert_eq!(db.stray_signin_secrets(soon).await.unwrap().len(), 2);
    db.cancel_signin_run(quiet.id).await.unwrap();
    assert_eq!(db.stray_signin_secrets(long_ago()).await.unwrap().len(), 1);
    assert_eq!(db.stray_signin_secrets(soon).await.unwrap().len(), 2);

    // Forgotten secrets are not found again.
    db.delete_secret(s1).await.unwrap();
    db.delete_secret(s3).await.unwrap();
    assert!(db.stray_signin_secrets(soon).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_finished_run_keeps_its_outcome_and_library_flag() {
    let f = fixture().await;
    let db = &f.test.db;
    let run = new_run(&f);
    db.begin_signin_run(&run, long_ago()).await.unwrap();
    db.finish_signin_run_with(
        run.id,
        SigninState::Done,
        None,
        "Done.",
        true,
        Some(SigninOutcome::Complete),
    )
    .await
    .unwrap();
    let row = db.signin_run(run.id).await.unwrap().unwrap();
    assert!(row.library_approved);
    assert_eq!(row.outcome, Some(SigninOutcome::Complete));
    let plain = new_run(&f);
    db.begin_signin_run(&plain, long_ago()).await.unwrap();
    db.finish_signin_run(plain.id, SigninState::Failed, Some("other"), "No.")
        .await
        .unwrap();
    let row = db.signin_run(plain.id).await.unwrap().unwrap();
    assert!(!row.library_approved);
    assert_eq!(row.outcome, None);
}

#[tokio::test]
async fn cancelled_run_refuses_steps() {
    let f = fixture().await;
    let db = &f.test.db;
    let run = new_run(&f);
    db.begin_signin_run(&run, long_ago()).await.unwrap();
    assert!(
        db.set_signin_step(run.id, SigninState::Working, "signed_in", None)
            .await
            .unwrap()
    );
    assert!(db.cancel_signin_run(run.id).await.unwrap());
    assert!(
        !db.set_signin_step(run.id, SigninState::Working, "app", None)
            .await
            .unwrap()
    );
    assert!(
        !db.finish_signin_run(run.id, SigninState::Done, None, "Done.")
            .await
            .unwrap()
    );
    assert!(!db.cancel_signin_run(run.id).await.unwrap());
    let row = db.signin_run(run.id).await.unwrap().unwrap();
    assert_eq!(row.state, SigninState::Cancelled);
    assert_eq!(row.step.as_deref(), Some("signed_in"));
}

#[tokio::test]
async fn continued_run_carries_the_ids() {
    let f = fixture().await;
    let db = &f.test.db;
    let a = new_run(&f);
    db.begin_signin_run(&a, long_ago()).await.unwrap();
    db.set_signin_ids(
        a.id,
        &SigninIds {
            signed_in_as: Some("ana@contoso.com".into()),
            app_object_id: Some(OBJECT_GUID.into()),
            app_id: Some(CLIENT_GUID.into()),
            app_sp_id: Some(SP_GUID.into()),
            role_assignment_id: Some("role-1".into()),
            ..SigninIds::default()
        },
    )
    .await
    .unwrap();
    // A later call that knows nothing new leaves the columns alone.
    db.set_signin_ids(a.id, &SigninIds::default())
        .await
        .unwrap();
    db.finish_signin_run(a.id, SigninState::Failed, Some("other"), "It failed.")
        .await
        .unwrap();

    let mut b = new_run(&f);
    b.connection = a.connection;
    b.continued_from = Some(a.id);
    db.begin_signin_run(&b, long_ago()).await.unwrap();
    let row = db.signin_run(b.id).await.unwrap().unwrap();
    assert_eq!(row.app_object_id.as_deref(), Some(OBJECT_GUID));
    assert_eq!(row.app_id.as_deref(), Some(CLIENT_GUID));
    assert_eq!(row.app_sp_id.as_deref(), Some(SP_GUID));
    assert_eq!(row.role_assignment_id.as_deref(), Some("role-1"));
    assert_eq!(row.signed_in_as, None);

    let mut missing = new_run(&f);
    missing.continued_from = Some(Uuid::new_v4());
    db.cancel_signin_run(b.id).await.unwrap();
    assert_eq!(
        db.begin_signin_run(&missing, long_ago()).await,
        Err(AccessError::NotFound)
    );
}

#[tokio::test]
async fn forgetting_a_secret_clears_the_run_column() {
    let f = fixture().await;
    let db = &f.test.db;
    let run = new_run(&f);
    db.begin_signin_run(&run, long_ago()).await.unwrap();
    let s = secret(&f, b"fresh").await;
    db.set_signin_ids(
        run.id,
        &SigninIds {
            new_key_id: Some(KEY_GUID.into()),
            new_secret: Some(s),
            ..SigninIds::default()
        },
    )
    .await
    .unwrap();
    let row = db.signin_run(run.id).await.unwrap().unwrap();
    assert_eq!(row.new_secret, Some(s));
    assert_eq!(row.new_key_id.as_deref(), Some(KEY_GUID));
    db.delete_secret(s).await.unwrap();
    let row = db.signin_run(run.id).await.unwrap().unwrap();
    assert_eq!(row.new_secret, None);
    assert_eq!(row.new_key_id.as_deref(), Some(KEY_GUID));
}

#[tokio::test]
async fn renewal_swaps_secret_key_and_date_at_once() {
    let f = fixture().await;
    let db = &f.test.db;
    let old = secret(&f, b"old").await;
    let mut t = new_tenant(&f, Uuid::new_v4(), old);
    t.setup = Some(SetupIds {
        app_object_id: OBJECT_GUID.into(),
        app_sp_id: SP_GUID.into(),
        secret_key_id: KEY_GUID.into(),
    });
    db.put_graph_tenant(&t).await.unwrap();
    let new = secret(&f, b"new").await;
    let expires = Date::from_calendar_date(2028, Month::November, 27).unwrap();
    let renewed = db
        .renew_graph_secret(t.id, new, NEW_KEY_GUID, expires)
        .await
        .unwrap();
    assert_eq!(renewed.old_secret, old);
    assert_eq!(renewed.old_key_id.as_deref(), Some(KEY_GUID));
    let row = db.graph_tenant(t.id).await.unwrap().unwrap();
    assert_eq!(row.secret, new);
    assert_eq!(row.secret_key_id.as_deref(), Some(NEW_KEY_GUID));
    assert_eq!(row.secret_expires, Some(expires));

    db.set_graph_check_pending(t.id, true).await.unwrap();
    assert!(db.graph_tenant(t.id).await.unwrap().unwrap().check_pending);
    db.set_graph_check_pending(t.id, false).await.unwrap();
    assert!(!db.graph_tenant(t.id).await.unwrap().unwrap().check_pending);

    db.remove_graph_tenant(t.id).await.unwrap();
    let again = secret(&f, b"again").await;
    assert_eq!(
        db.renew_graph_secret(t.id, again, NEW_KEY_GUID, expires)
            .await
            .unwrap_err(),
        AccessError::NotFound
    );
}

#[tokio::test]
async fn old_finished_runs_are_forgotten_active_ones_kept() {
    let f = fixture().await;
    let db = &f.test.db;
    let done = new_run(&f);
    db.begin_signin_run(&done, long_ago()).await.unwrap();
    db.finish_signin_run(done.id, SigninState::Done, None, "Done.")
        .await
        .unwrap();
    let active = new_run(&f);
    db.begin_signin_run(&active, long_ago()).await.unwrap();
    // Both are older than the cut, but only the finished one goes.
    sqlx::query(
        "update graph_signin_runs set started_at = now() - interval '40 days', \
             finished_at = case when state = 'done' then now() - interval '40 days' end",
    )
    .execute(db.test_pool())
    .await
    .unwrap();
    let cut = OffsetDateTime::now_utc() - Duration::days(30);
    assert_eq!(db.forget_signin_runs_before(cut).await.unwrap(), 1);
    assert!(db.signin_run(done.id).await.unwrap().is_none());
    assert!(db.signin_run(active.id).await.unwrap().is_some());
    assert_eq!(db.forget_signin_runs_before(cut).await.unwrap(), 0);
}

#[tokio::test]
async fn a_run_records_the_role_it_gives_the_app_on_the_site() {
    let f = fixture().await;
    let db = &f.test.db;
    let read = new_run(&f);
    db.begin_signin_run(&read, long_ago()).await.unwrap();
    assert_eq!(
        db.signin_run(read.id).await.unwrap().unwrap().site_role,
        "read"
    );
    db.cancel_signin_run(read.id).await.unwrap();

    let write = NewSigninRun {
        id: Uuid::new_v4(),
        site_role: "write".to_owned(),
        ..new_run(&f)
    };
    db.begin_signin_run(&write, long_ago()).await.unwrap();
    assert_eq!(
        db.signin_run(write.id).await.unwrap().unwrap().site_role,
        "write"
    );
    db.cancel_signin_run(write.id).await.unwrap();

    let other = NewSigninRun {
        id: Uuid::new_v4(),
        site_role: "owner".to_owned(),
        ..new_run(&f)
    };
    assert_eq!(
        db.begin_signin_run(&other, long_ago()).await,
        Err(AccessError::InvalidSetting)
    );
}
