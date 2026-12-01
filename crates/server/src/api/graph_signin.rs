//! Setting up a Microsoft 365 connection with one administrator sign-in: the routes, the run's
//! task, the callback Microsoft sends the browser back to, and the answers that describe a run.
//!
//! An administrator starts a run (`POST /api/settings/microsoft365/signins`), and the page opens
//! the `authorize_url` of the answer in a new tab, where they sign in at Microsoft. Microsoft
//! sends the browser back to `GET /api/microsoft365/signin-callback` with a code. Whichever front
//! end receives it (D98: there may be several) leaves the code in the sign-in's database mailbox,
//! `graph_signin_callbacks` (D125), and the run's task in the front end that started it takes it
//! from there within two seconds, clearing it in the same statement. That task runs the whole
//! run: it redeems the code with the PKCE verifier, makes the app, its service principal, its
//! admin consent and its client secret with the administrator's token, saves the connection,
//! drops the token, and proves the app can sign in as itself. The run's state is a database row,
//! so any front end can show it (`GET .../signins/{run}`) and cancel it (`DELETE`). The verifier,
//! the nonce and the tokens never leave the memory of the front end that started it; the code
//! passes through the database for at most those seconds, and is useless without the verifier.
//!
//! What never leaves this module: a token, a code, a verifier, a client secret, a key id in an
//! answer, or a word of Microsoft's answers. The state and the nonce are answered once, in the
//! start route's `authorize_url`. A line in the log names the run, the purpose and the step only.

use std::future::Future;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use collab_core::ids::UserId;
use records::{
    AccessError, Delivered, MAX_GRAPH_TENANTS, NewGraphTenant, NewSigninRun, STOPPED_PART_WAY,
    STOPPED_START_AGAIN, SetUpBy, SetupClient, SetupIds, SigninIds, SigninOutcome, SigninPurpose,
    SigninRun, SigninState,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest as _;
use time::{Date, Month, OffsetDateTime, Time};
use uuid::Uuid;

use super::settings::{
    Approved, MAX_TENANT_NAME, admin_only, approve_as_app, graph_bases, record, sign_in_failed,
    tenant_event,
};
use super::{ApiError, JsonBody};
use crate::AppState;
use crate::auth::{MaybeSigned, Signed};
use crate::config::{DEFAULT_SETUP_CLIENT_ID, SetupClientSetting};
use crate::graph::{GraphError, http_client, secret_context, site_parts};
use crate::graph_auth::{AppTokens, read_address, sharepoint_name, sharepoint_tenant};
use crate::graph_directory::{
    DirError, Directory, NO_SITES_SELECTED, SiteRole, Upserted, app_notes, secret_name, unique_name,
};
use crate::graph_signin::{
    AdminTokens, Pending, Pkce, SigninFailure, SigninScopes, SigninTiming, Wiped, aadsts_codes,
    authorize_url, redeem_code, state_hash,
};
use crate::secrets::Secret;

// ---- what a person is told ---------------------------------------------------------------------

/// The longest a message in a run's row may be.
const MAX_MESSAGE: usize = 600;
/// The longest a library address may be (the table's limit).
const MAX_LIBRARY_ADDRESS: usize = 1000;
/// Every client secret ShareCraft makes has a name that starts so.
const SECRET_NAME_START: &str = "ShareCraft ";

const WAIT_OBJECTS: &str =
    "Microsoft is still setting up the app. This usually takes a few seconds.";
const WAIT_SECRET: &str =
    "Waiting for Microsoft to accept the new secret. This can take a few minutes.";
const WAIT_GRANT: &str =
    "Waiting for SharePoint to let ShareCraft in. This can take a few minutes.";
/// What a run says while it waits for Microsoft to send the browser back (D120).
const WAITING_SIGN_IN: &str = "Waiting for you to sign in to Microsoft in the other tab.";
const SLOW_DOWN: &str =
    "Microsoft asked ShareCraft to slow down. Choose Continue setup in a minute.";
const APP_DELETED: &str = "The app ShareCraft made earlier is in Microsoft Entra's deleted \
     items. Restore it there, or remove this connection and set up again.";
const POLICY_REFUSED: &str = "Your organisation's app policy refused a client secret of six \
     months. Set the secret by hand, with the end date your policy allows.";
const STORE_DOWN_REMOVED: &str = "The secret store could not be reached, so ShareCraft removed \
     the secret it had just made. Nothing else needs undoing. Try again when the store is back.";
const SITE_NOT_FOUND: &str = "SharePoint could not find that site.";
const NOT_LET_IN: &str = "Access is granted, but SharePoint has not let ShareCraft in yet. \
     Choose Check in a few minutes.";
const PENDING: &str = "Set up. Microsoft has not yet accepted the new secret. Choose Check again \
     in a few minutes.";
const ANOTHER_APP: &str = "Your organisation already has another app called ShareCraft. \
     ShareCraft did not change it.";
const PROGRESS_LOST: &str =
    "ShareCraft could not save its progress. Choose Continue setup to try again.";
const PROGRESS_LOST_AGAIN: &str = "ShareCraft could not save its progress. Start again.";
const CANCELLED_NOTHING: &str = "Cancelled. Nothing more was changed.";
const CANCELLED_WORKING: &str = "Cancelled. What ShareCraft already made in Microsoft 365 stays. \
     Choose Continue setup to finish.";
const CANCELLED_GRANT_NOT_MADE: &str =
    "Access was not granted. Nothing was changed in Microsoft 365.";
const CANCELLED_GRANT_MADE: &str =
    "The site was granted, but the library was not approved. Choose Check again.";
const CANCELLED_NOT_RENEWED: &str = "The secret was not renewed. The old secret still works.";
const CANCELLED_RENEWED: &str = "The secret was renewed. The new secret is in use.";
const RENEW_UNREADABLE: &str = "The new secret could not be read, so the secret was not renewed. \
     The old secret still works.";
const RENEW_UNSURE: &str = "ShareCraft could not tell whether the new secret was saved, so it \
     kept both secrets. Choose Check on the connection to see which one works.";
const STOPPED_RENEWED: &str = "The sign-in stopped part way, perhaps because ShareCraft \
     restarted. The new secret is in use.";
const STOPPED_NOT_RENEWED: &str = "The sign-in stopped part way, perhaps because ShareCraft \
     restarted. The secret was not renewed. Start again.";
const NOT_SAVED_REMOVED: &str =
    "ShareCraft could not save the new secret. It removed the new secret and kept the old one.";
/// What a first library that could not be approved ends with, after what went wrong.
const GRANT_ADVICE: &str = "Choose Approve library below. If SharePoint says ShareCraft has no \
     access yet, choose Grant access.";

/// What `wait_for_app_token` says when Microsoft's sign-in service cannot be used.
struct WaitWords {
    offline: &'static str,
    unexpected: &'static str,
}

/// Step 8 comes after the connection is saved, so a check of the connection does the same as
/// another sign-in, without one.
const SETUP_WAIT: WaitWords = WaitWords {
    offline: "Microsoft's sign-in service could not be reached. The connection is saved. Choose \
              Check again on the connection in a few minutes.",
    unexpected: "Microsoft's sign-in service gave an answer ShareCraft could not use. The \
                 connection is saved. Choose Check again on the connection in a few minutes.",
};
const RENEW_WAIT: WaitWords = WaitWords {
    offline: "Microsoft's sign-in service could not be reached, so the secret was not renewed. \
              The old secret still works.",
    unexpected: "Microsoft's sign-in service gave an answer ShareCraft could not use, so the \
                 secret was not renewed. The old secret still works.",
};
const PROVED: &str = "ShareCraft can sign in as its own app.";
const NOT_ACCEPTED: &str = "Microsoft has not accepted the secret yet. Try again in a few minutes.";
const NO_ANSWER: &str = "ShareCraft could not reach Microsoft 365. Try again in a moment.";
const SECRET_UNREADABLE: &str =
    "The saved client secret could not be read. Type the client secret again.";
const HAND_MADE: &str = "This connection was set up by hand. Renew its secret in Microsoft Entra.";
const HAND_OLD_LEFT: &str = "The new secret is in use. The old secret you made by hand is still in \
     Microsoft Entra. Delete it there when you are ready.";
const OLD_NOT_REMOVED: &str = "The new secret is in use. ShareCraft could not remove the old one \
     from Microsoft Entra. Delete it there when you are ready.";
const NEW_NOT_ACCEPTED: &str = "Microsoft did not accept the new secret within five minutes, so \
     ShareCraft removed it and kept the old one. Try again later.";
const REMOVED_WHILE: &str =
    "The connection was removed while the secret was renewed. Nothing was kept.";
const APP_NOT_FOUND: &str = "ShareCraft could not find its app in Microsoft Entra. It may have \
     been deleted there. Nothing was changed.";
const WRONG_APP: &str = "The app in Microsoft Entra is not the one this connection uses. Nothing \
     was changed.";
const GONE_BEFORE: &str = "The connection was removed. Nothing was changed.";
const REMOVED_WORKING: &str = "The connection was removed while this sign-in was working on it.";
const GRANTED_AND_APPROVED: &str = "Access is granted and the library is approved.";
const RENEW_SIGNED_OUT: &str = "Microsoft 365 did not accept the administrator's sign-in any \
     more. Start again to sign in again.";
const TRY_LATER: &str = "Microsoft 365 did not accept a request ShareCraft made. Nothing was \
     changed. Try again later.";
const RENEW_OFFLINE: &str = "Microsoft 365 could not be reached. Try again in a moment.";
const RENEW_SLOW: &str = "Microsoft asked ShareCraft to slow down. Try again in a minute.";
const LOOK_UP_APP: Words = Words {
    what: "look up the app",
    roles: APP_ROLES,
    tail: true,
};

/// What a step is called in "Microsoft 365 did not let this account {what}", and which roles it
/// needs.
struct Words {
    what: &'static str,
    roles: &'static str,
    /// Whether "Nothing more was changed." closes the sentence.
    tail: bool,
}

const APP_ROLES: &str = "That needs a Global Administrator, a Cloud Application Administrator or an Application \
     Administrator.";
const LOOK_UP: Words = Words {
    what: "look up Microsoft Graph in the directory",
    roles: "This needs the Privileged Role Administrator or Global Administrator role.",
    tail: true,
};
const MAKE_APP: Words = Words {
    what: "make the app",
    roles: APP_ROLES,
    tail: true,
};
const MAKE_SP: Words = Words {
    what: "make the app's service principal",
    roles: APP_ROLES,
    tail: true,
};
const CONSENT: Words = Words {
    what: "give the app its permission",
    roles: "That needs a Global Administrator or a Privileged Role Administrator.",
    tail: true,
};
const ADD_SECRET: Words = Words {
    what: "add a client secret to the app",
    roles: APP_ROLES,
    tail: true,
};
const FIND_SITE: Words = Words {
    what: "look up the site",
    roles: "That needs a SharePoint Administrator who is also a member of the site.",
    tail: true,
};
const GRANT_SITE: Words = Words {
    what: "grant access to the site",
    roles: "That needs a SharePoint Administrator who is also a member of the site.",
    tail: false,
};

/// The sentences in `parts`, each ending in exactly one full stop, joined by a space. A part
/// that already ends in a full stop does not get a second one.
fn join_sentences(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        let part = part.trim().trim_end_matches('.');
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
        out.push('.');
    }
    out
}

/// `message` cut to what a run's row keeps.
fn fit(message: &str) -> String {
    message.chars().take(MAX_MESSAGE).collect()
}

// ---- why a run failed ---------------------------------------------------------------------------

/// The reason word kept in the run's row, answered in its status and written in the
/// `graph_signin.failed` event. One word per kind of failure; `snake_case`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    // The sign-in itself (`SigninFailure`).
    Declined,
    Expired,
    ConditionalAccess,
    SecurityDefaults,
    Consent,
    Unverified,
    AppMissing,
    PersonalAccount,
    WrongOrganisation,
    Cancelled,
    Offline,
    Other,
    // The steps after it.
    /// Microsoft 365 answered 403: the account lacks a role.
    NotAdministrator,
    /// Microsoft asked ShareCraft to wait longer than it will.
    Throttled,
    /// The app ShareCraft made is in Entra's deleted items.
    AppDeleted,
    /// Graph in the organisation does not offer `Sites.Selected` as expected.
    NoSitesSelected,
    /// The organisation's app policy refused a client secret.
    PolicyRefused,
    /// The secret store could not keep the new secret.
    StoreUnavailable,
    /// A secret was left on the app and could not be removed.
    SecretLeft,
    /// The connection could not be saved.
    ConnectionNotSaved,
    /// SharePoint has no such site.
    SiteNotFound,
    /// Microsoft stopped accepting the administrator's sign-in part way.
    SignInLost,
    /// Microsoft refused a request ShareCraft made.
    Refused,
    /// ShareCraft could not understand an answer, or save its own progress.
    Unexpected,
    /// The run stopped part way (ShareCraft restarted, say).
    Stopped,
    /// The connection was removed while the run was working on it.
    ConnectionRemoved,
    /// Microsoft did not accept the new client secret within the bound.
    NotAccepted,
    /// The connection was made by hand: there is no app of ShareCraft's to renew.
    SetUpByHand,
}

impl Reason {
    /// The word as stored and answered.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Reason::Declined => "declined",
            Reason::Expired => "expired",
            Reason::ConditionalAccess => "conditional_access",
            Reason::SecurityDefaults => "security_defaults",
            Reason::Consent => "consent",
            Reason::Unverified => "unverified",
            Reason::AppMissing => "app_missing",
            Reason::PersonalAccount => "personal_account",
            Reason::WrongOrganisation => "wrong_organisation",
            Reason::Cancelled => "cancelled",
            Reason::Offline => "offline",
            Reason::Other => "other",
            Reason::NotAdministrator => "not_administrator",
            Reason::Throttled => "throttled",
            Reason::AppDeleted => "app_deleted",
            Reason::NoSitesSelected => "no_sites_selected",
            Reason::PolicyRefused => "policy_refused",
            Reason::StoreUnavailable => "store_unavailable",
            Reason::SecretLeft => "secret_left",
            Reason::ConnectionNotSaved => "connection_not_saved",
            Reason::SiteNotFound => "site_not_found",
            Reason::SignInLost => "sign_in_lost",
            Reason::Refused => "refused",
            Reason::Unexpected => "unexpected",
            Reason::Stopped => "stopped",
            Reason::ConnectionRemoved => "connection_removed",
            Reason::NotAccepted => "not_accepted",
            Reason::SetUpByHand => "set_up_by_hand",
        }
    }
}

impl From<SigninFailure> for Reason {
    fn from(failure: SigninFailure) -> Reason {
        match failure {
            SigninFailure::Declined => Reason::Declined,
            SigninFailure::Expired => Reason::Expired,
            SigninFailure::ConditionalAccess => Reason::ConditionalAccess,
            SigninFailure::SecurityDefaults => Reason::SecurityDefaults,
            SigninFailure::NeedsConsent => Reason::Consent,
            SigninFailure::UnverifiedBlocked => Reason::Unverified,
            SigninFailure::AppMissing => Reason::AppMissing,
            SigninFailure::PersonalAccount => Reason::PersonalAccount,
            SigninFailure::WrongOrganisation => Reason::WrongOrganisation,
            SigninFailure::Cancelled => Reason::Cancelled,
            SigninFailure::Offline => Reason::Offline,
            SigninFailure::Other => Reason::Other,
        }
    }
}

/// How a run's task ended when it did not finish well.
enum Stop {
    /// A step failed: its key, the reason and the sentence the administrator reads.
    Failed {
        step: &'static str,
        reason: Reason,
        message: String,
    },
    /// The administrator cancelled (the route has written the row and the event).
    Cancelled,
}

/// How a run's task ended when it finished: the sentence, whether it approved a library, and
/// whether everything it was for is in place. The page reads the last two, never the sentence.
struct Finished {
    message: String,
    library_approved: bool,
    outcome: SigninOutcome,
}

impl Finished {
    fn complete(message: impl Into<String>) -> Finished {
        Finished {
            message: message.into(),
            library_approved: false,
            outcome: SigninOutcome::Complete,
        }
    }

    /// Done, with something left for the administrator to do.
    fn partial(message: impl Into<String>) -> Finished {
        Finished {
            message: message.into(),
            library_approved: false,
            outcome: SigninOutcome::Partial,
        }
    }
}

impl Stop {
    fn failed(step: &'static str, reason: Reason, message: impl Into<String>) -> Stop {
        Stop::Failed {
            step,
            reason,
            message: message.into(),
        }
    }

    /// ShareCraft's own database failed.
    fn progress_lost(step: &'static str) -> Stop {
        Stop::failed(step, Reason::Unexpected, PROGRESS_LOST)
    }
}

/// What a directory call's failure means at a step. `words` says what the step was and which
/// roles it needs.
fn stop_for(step: &'static str, words: &Words, error: &DirError) -> Stop {
    match error {
        DirError::Forbidden => {
            let lead = format!("Microsoft 365 did not let this account {}", words.what);
            let message = if words.tail {
                join_sentences(&[&lead, words.roles, "Nothing more was changed"])
            } else {
                join_sentences(&[&lead, words.roles])
            };
            Stop::failed(step, Reason::NotAdministrator, message)
        }
        DirError::Throttled { .. } => Stop::failed(step, Reason::Throttled, SLOW_DOWN),
        DirError::Offline => Stop::failed(
            step,
            Reason::Offline,
            "Microsoft 365 could not be reached. Choose Continue setup to try again.",
        ),
        DirError::Unauthorized => Stop::failed(
            step,
            Reason::SignInLost,
            "Microsoft 365 did not accept the administrator's sign-in any more. Choose Continue \
             setup to sign in again.",
        ),
        DirError::Failed(sentence) if *sentence == NO_SITES_SELECTED => {
            Stop::failed(step, Reason::NoSitesSelected, *sentence)
        }
        DirError::Failed(sentence) => Stop::failed(step, Reason::Unexpected, *sentence),
        DirError::NotFound | DirError::BadRequest | DirError::Conflict => Stop::failed(
            step,
            Reason::Refused,
            "Microsoft 365 did not accept a request ShareCraft made. Nothing more was changed. \
             Choose Continue setup to try again.",
        ),
    }
}

/// What a directory call's failure means at a step of a grant or a renewal: as [`stop_for`],
/// but a run of these cannot be continued, so nothing says "Continue setup".
fn stop_again(step: &'static str, words: &Words, error: &DirError) -> Stop {
    match error {
        DirError::Throttled { .. } => Stop::failed(step, Reason::Throttled, RENEW_SLOW),
        DirError::Offline => Stop::failed(step, Reason::Offline, RENEW_OFFLINE),
        DirError::Unauthorized => Stop::failed(step, Reason::SignInLost, RENEW_SIGNED_OUT),
        DirError::NotFound | DirError::BadRequest | DirError::Conflict => {
            Stop::failed(step, Reason::Refused, TRY_LATER)
        }
        other => stop_for(step, words, other),
    }
}

// ---- the request ----------------------------------------------------------------------------------

/// `POST /api/settings/microsoft365/signins`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SigninStart {
    /// `setup`, `grant` or `renew`.
    purpose: String,
    /// The SharePoint address (setup).
    address: Option<String>,
    /// What the connection is called (setup; the organisation's name when left out).
    name: Option<String>,
    /// A library to approve in the same run (setup).
    library: Option<String>,
    /// A failed or cancelled setup run to carry on (setup).
    #[serde(rename = "continue")]
    continue_run: Option<Uuid>,
    /// The connection to grant access on or renew (grant, renew).
    tenant: Option<Uuid>,
    /// `read` or `read_write`: what the app is given on the site (setup, grant; `read` when
    /// left out).
    access: Option<String>,
    /// The page's `location.origin`: Microsoft sends the browser back to its callback (D117).
    origin: String,
}

/// Everything a run's task knows. Never holds a token or a code.
struct Job {
    state: AppState,
    run: Uuid,
    actor: UserId,
    purpose: SigninPurpose,
    /// The SharePoint host, `contoso.sharepoint.com`.
    host: String,
    /// What the connection is called.
    name: String,
    /// The connection's id, made for this run or carried from the run being continued.
    connection: Uuid,
    /// The library to approve in the same run, as typed.
    library: Option<String>,
    /// The role the app is given on the site, never lowered.
    site_role: SiteRole,
    /// The directory (tenant) id behind the address, which the sign-in must match.
    tenant_id: String,
    /// The run carries on an earlier one.
    continued: bool,
    timing: SigninTiming,
}

/// The role a run row stores: `write`, or `read` for anything else.
fn stored_role(text: &str) -> SiteRole {
    if text == "write" {
        SiteRole::Write
    } else {
        SiteRole::Read
    }
}

/// The role a start body asks for: `read` (also when left out) or `read_write`; anything else
/// is invalid.
fn asked_role(access: Option<&str>) -> Result<Option<SiteRole>, ApiError> {
    match access {
        None => Ok(None),
        Some("read") => Ok(Some(SiteRole::Read)),
        Some("read_write") => Ok(Some(SiteRole::Write)),
        Some(_) => Err(ApiError::InvalidRequest),
    }
}

impl Job {
    /// An event of this run, by the administrator who started it.
    async fn event(&self, kind: &'static str, detail: Value) {
        record(&self.state, tenant_event(kind, self.actor, detail)).await;
    }

    /// A log line: the run, the purpose and the step.
    fn log(&self, step: &str, what: &str) {
        eprintln!(
            "sharecraft-server: sign-in run {} ({}), step {step}: {what}",
            self.run,
            self.purpose.as_str()
        );
    }
}

fn rfc3339(at: OffsetDateTime) -> Option<String> {
    at.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// A setup run that may be carried on: failed, cancelled, or still active but stale (the
/// status shows that as failed).
fn continuable(run: &SigninRun, stale: bool) -> Result<(), ApiError> {
    if run.state.is_active() && !stale && run.purpose == SigninPurpose::Setup {
        return Err(ApiError::SigninBusy);
    }
    if can_continue(run, stale) {
        Ok(())
    } else {
        Err(ApiError::InvalidRequest)
    }
}

/// Whether a run can be carried on: the same rule the status answers as `can_continue`.
fn can_continue(run: &SigninRun, stale: bool) -> bool {
    let state = if stale {
        SigninState::Failed
    } else {
        run.state
    };
    run.purpose == SigninPurpose::Setup
        && matches!(state, SigninState::Failed | SigninState::Cancelled)
        && (stale || run.signed_in_as.is_some())
}

/// Whether an active run has recorded nothing for longer than `stale_after`. Every recorded
/// step, id and wait try is a heartbeat, so a run whose task is alive never goes stale however
/// long it has been going.
fn is_stale(run: &SigninRun, stale_after: Duration) -> bool {
    let Ok(limit) = time::Duration::try_from(stale_after) else {
        return false;
    };
    run.state.is_active() && OffsetDateTime::now_utc() - run.last_step_at > limit
}

/// What a run that stopped part way says. Only a setup can be continued; a renewal says which
/// secret the connection holds.
fn stopped_message(purpose: SigninPurpose, renewed: bool) -> &'static str {
    match purpose {
        SigninPurpose::Setup => STOPPED_PART_WAY,
        SigninPurpose::Grant => STOPPED_START_AGAIN,
        SigninPurpose::Renew if renewed => STOPPED_RENEWED,
        SigninPurpose::Renew => STOPPED_NOT_RENEWED,
    }
}

/// A name that is 1 to 80 characters with no control character.
fn valid_name(text: &str) -> Result<String, ApiError> {
    let name = text.trim();
    if name.is_empty()
        || name.chars().count() > MAX_TENANT_NAME
        || name.chars().any(char::is_control)
    {
        return Err(ApiError::InvalidName);
    }
    Ok(name.to_owned())
}

/// `POST /api/settings/microsoft365/signins`: starts a run that sets up a connection with one
/// administrator sign-in, for administrators.
///
/// Everything that can be refused is refused before the run begins: no setup app (`404
/// signin_unavailable`), an origin Microsoft cannot send the browser back to (`400 bad_origin`,
/// `400 origin_not_https`, D121) or one the saved setup client does not know (`409
/// address_not_registered`, D117), a bad name, a bad address, a host that is connected already
/// (`409 tenant_exists`), five connections already, a library on another host, another run
/// going (`409 signin_busy`). The answer is `202 {run, authorize_url, expires_at}`: the page
/// opens `authorize_url` in a new tab, and Microsoft sends the browser back to
/// [`signin_callback`]. With `continue`, the run takes up a failed or cancelled setup run again,
/// with its connection, host, name and library, and finds again what it made.
pub(crate) async fn start_signin(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(start): JsonBody<SigninStart>,
) -> Result<Response, ApiError> {
    admin_only(&signed)?;
    let Some(choice) = setup_client(&state).await? else {
        return Err(ApiError::SigninUnavailable);
    };
    let purpose = SigninPurpose::parse(&start.purpose).ok_or(ApiError::InvalidRequest)?;
    let asked = asked_role(start.access.as_deref())?;
    if asked.is_some() && purpose == SigninPurpose::Renew {
        return Err(ApiError::InvalidRequest);
    }
    let redirect = redirect_for(&start.origin, &choice)?;
    let actor = signed.session.user.id;
    if purpose != SigninPurpose::Setup {
        let role = asked.unwrap_or(SiteRole::Read);
        return start_for_connection(state, actor, purpose, start, role, choice, redirect).await;
    }
    if start.tenant.is_some() {
        return Err(ApiError::InvalidRequest);
    }
    let db = state.db();
    let timing = state.graphs().signin_timing();

    let earlier = match start.continue_run {
        None => None,
        Some(id) => {
            let run = db
                .signin_run(id)
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .ok_or(ApiError::NotFound)?;
            continuable(&run, is_stale(&run, timing.stale_after))?;
            Some(run)
        }
    };

    let typed_name = match start.name.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => Some(valid_name(text)?),
    };
    let host = match (&earlier, start.address.as_deref()) {
        (Some(run), None) => run.host.clone(),
        (earlier, address) => {
            let host = read_address(address.unwrap_or_default()).map_err(sign_in_failed)?;
            if earlier.as_ref().is_some_and(|run| run.host != host) {
                return Err(ApiError::InvalidRequest);
            }
            host
        }
    };
    let connection = earlier
        .as_ref()
        .map_or_else(Uuid::new_v4, |run| run.connection);
    let name = typed_name
        .or_else(|| earlier.as_ref().map(|run| run.name.clone()))
        .unwrap_or_else(|| {
            sharepoint_name(&host)
                .chars()
                .take(MAX_TENANT_NAME)
                .collect()
        });

    let tenants = db
        .graph_tenants()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if tenants.iter().any(|t| t.host == host && t.id != connection) {
        return Err(ApiError::AlreadyConnected(host));
    }
    if tenants.len() >= MAX_GRAPH_TENANTS && !tenants.iter().any(|t| t.id == connection) {
        return Err(AccessError::TooMany(MAX_GRAPH_TENANTS).into());
    }

    let library = match start.library.as_deref().map(str::trim) {
        None | Some("") => earlier.as_ref().and_then(|run| run.library_address.clone()),
        Some(address) => {
            let on_host = address.chars().count() <= MAX_LIBRARY_ADDRESS
                && site_parts(address).is_some_and(|(library_host, _)| library_host == host);
            if !on_host {
                return Err(ApiError::TenantSignInFailed(format!(
                    "That library is not on {host}."
                )));
            }
            Some(address.to_owned())
        }
    };

    let bases = graph_bases(&state)?;
    let client = http_client().map_err(|_| ApiError::Unavailable)?;
    let tenant_id = sharepoint_tenant(&client, &bases, &host)
        .await
        .map_err(sign_in_failed)?;

    let scopes = if library.is_some() {
        SigninScopes::SetupWithLibrary
    } else {
        SigninScopes::Setup
    };
    // A run carried on grants what the earlier one was asked to, unless told otherwise.
    let site_role = asked.unwrap_or_else(|| {
        earlier
            .as_ref()
            .map_or(SiteRole::Read, |run| stored_role(&run.site_role))
    });
    launch(
        state,
        Launch {
            actor,
            purpose,
            host,
            name,
            connection,
            library,
            site_role,
            tenant_id,
            continued_from: earlier.as_ref().map(|run| run.id),
            scopes,
            redirect,
        },
        &choice,
    )
    .await
}

/// The path Microsoft sends the browser back to, under the page's origin (D115, D117).
pub(crate) const CALLBACK_PATH: &str = "/api/microsoft365/signin-callback";

/// The callback address for a sign-in started from `origin` (D117): the origin must be one
/// Microsoft sends sign-ins back to (D121), and a saved setup client must have it registered.
fn redirect_for(origin: &str, choice: &SetupClientChoice) -> Result<String, ApiError> {
    let origin = super::setup_command::returnable_origin(origin)?;
    let redirect = format!("{origin}{CALLBACK_PATH}");
    if let (_, SetupClientSource::Saved, Some(saved)) = choice
        && !saved.redirect_uris.contains(&redirect)
    {
        return Err(ApiError::AddressNotRegistered);
    }
    Ok(redirect)
}

/// A run to begin: everything known before the sign-in is started.
struct Launch {
    actor: UserId,
    purpose: SigninPurpose,
    host: String,
    name: String,
    connection: Uuid,
    library: Option<String>,
    site_role: SiteRole,
    tenant_id: String,
    continued_from: Option<Uuid>,
    scopes: SigninScopes,
    /// Where Microsoft sends the browser back.
    redirect: String,
}

/// Grant access and renew secret: both are about a connection that is saved already, and both
/// are refused before any sign-in unless the connection can take them.
///
/// Grant needs `tenant` and `address` (a library on the connection's host); renew needs `tenant`
/// and a connection ShareCraft set up (it has the app's object id). Neither takes a name, a
/// library or a run to continue.
async fn start_for_connection(
    state: AppState,
    actor: UserId,
    purpose: SigninPurpose,
    start: SigninStart,
    site_role: SiteRole,
    choice: SetupClientChoice,
    redirect: String,
) -> Result<Response, ApiError> {
    if start.name.is_some() || start.library.is_some() || start.continue_run.is_some() {
        return Err(ApiError::InvalidRequest);
    }
    let tenant_id = start.tenant.ok_or(ApiError::InvalidRequest)?;
    let tenant = state
        .db()
        .graph_tenant(tenant_id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let (library, scopes) = match purpose {
        SigninPurpose::Grant => {
            let address = start
                .address
                .as_deref()
                .map(str::trim)
                .ok_or(ApiError::InvalidRequest)?;
            let on_host = address.chars().count() <= MAX_LIBRARY_ADDRESS
                && site_parts(address).is_some_and(|(library_host, _)| library_host == tenant.host);
            if !on_host {
                return Err(ApiError::TenantSignInFailed(format!(
                    "That library is not on {}.",
                    tenant.host
                )));
            }
            (Some(address.to_owned()), SigninScopes::Grant)
        }
        _ => {
            if start.address.is_some() {
                return Err(ApiError::InvalidRequest);
            }
            if tenant.app_object_id.is_none() {
                return Err(ApiError::TenantSignInFailed(HAND_MADE.to_owned()));
            }
            (None, SigninScopes::Renew)
        }
    };
    launch(
        state,
        Launch {
            actor,
            purpose,
            host: tenant.host.clone(),
            name: tenant.name.clone(),
            connection: tenant.id,
            library,
            site_role,
            tenant_id: tenant.tenant_id.clone(),
            continued_from: None,
            scopes,
            redirect,
        },
        &choice,
    )
    .await
}

/// Writes the run's row, keeps the sign-in's secret parts in memory (D118), starts the run's
/// task, and answers `202 {run, authorize_url, expires_at}`.
async fn launch(
    state: AppState,
    launch: Launch,
    choice: &SetupClientChoice,
) -> Result<Response, ApiError> {
    let timing = state.graphs().signin_timing();
    let bases = graph_bases(&state)?;
    let (client_id, _, _) = choice;
    // Made before the row, so a system with no randomness leaves no run behind.
    let pkce = Pkce::new().map_err(|_| {
        eprintln!("sharecraft-server: no randomness for a Microsoft sign-in");
        ApiError::Unavailable
    })?;
    let url = authorize_url(&bases, client_id, &launch.redirect, launch.scopes, &pkce)
        .map_err(|_| ApiError::Unavailable)?;
    let run = Uuid::new_v4();
    let stale_before = time::Duration::try_from(timing.stale_after)
        .ok()
        .map_or_else(OffsetDateTime::now_utc, |limit| {
            OffsetDateTime::now_utc() - limit
        });
    state
        .db()
        .begin_signin_run(
            &NewSigninRun {
                id: run,
                purpose: launch.purpose,
                started_by: launch.actor,
                host: launch.host.clone(),
                connection: launch.connection,
                name: launch.name.clone(),
                library_address: launch.library.clone(),
                continued_from: launch.continued_from,
                site_role: launch.site_role.as_str().to_owned(),
            },
            stale_before,
        )
        .await
        .map_err(|e| match e {
            AccessError::Exists => ApiError::SigninBusy,
            other => other.into(),
        })?;
    // Runs that stopped part way, this one's predecessor among them, leave no secret behind.
    forget_stray_secrets(&state, OffsetDateTime::now_utc()).await;
    let job = Job {
        state: state.clone(),
        run,
        actor: launch.actor,
        purpose: launch.purpose,
        host: launch.host.clone(),
        name: launch.name,
        connection: launch.connection,
        library: launch.library,
        site_role: launch.site_role,
        tenant_id: launch.tenant_id,
        continued: launch.continued_from.is_some(),
        timing: timing.clone(),
    };
    job.event(
        "graph_signin.started",
        json!({ "purpose": launch.purpose.as_str(), "host": launch.host }),
    )
    .await;

    let now = Instant::now();
    let deadline = now.checked_add(timing.signin_wait).unwrap_or(now);
    let key = state_hash(pkce.state());
    let expires_at = time::Duration::try_from(timing.signin_wait).map_or_else(
        |_| OffsetDateTime::now_utc(),
        |lasts| OffsetDateTime::now_utc() + lasts,
    );
    // The mailbox any front end may deliver the code to (D125); the secret parts stay here.
    if let Err(e) = state
        .db()
        .begin_signin_callback(&key, run, launch.actor, expires_at)
        .await
    {
        let _ = e;
        job.log("signed_in", "the sign-in could not be recorded");
        finish(&job, Err(Stop::progress_lost("signed_in"))).await;
        return Err(ApiError::Unavailable);
    }
    let (verifier, nonce) = pkce.into_kept();
    state.pending_signins().insert(
        key,
        Pending {
            run,
            verifier,
            nonce,
            redirect: launch.redirect,
            expires: deadline,
        },
    );
    let started = json!({
        "run": run,
        "authorize_url": url.as_str(),
        "expires_at": rfc3339(expires_at),
    });
    tokio::spawn(run_signin(
        job,
        Waiting {
            key,
            client_id: client_id.clone(),
            scopes: launch.scopes,
            deadline,
        },
    ));
    Ok((StatusCode::ACCEPTED, Json(started)).into_response())
}

// ---- the run's task --------------------------------------------------------------------------------

/// What a run's task waits on: Microsoft's answer in the mailbox under `key`, until `deadline`.
struct Waiting {
    /// The SHA-256 of the state.
    key: [u8; 32],
    /// The setup client the sign-in was started with: the code is redeemed with the same one.
    client_id: String,
    scopes: SigninScopes,
    deadline: Instant,
}

/// The whole of a run: wait for the sign-in, do the steps of its purpose, write the end.
async fn run_signin(job: Job, waiting: Waiting) {
    let outcome = match await_sign_in(&job, waiting).await {
        Ok(tokens) => match job.purpose {
            SigninPurpose::Setup => setup_steps(&job, tokens).await,
            SigninPurpose::Grant => grant_steps(&job, tokens).await,
            SigninPurpose::Renew => renew_steps(&job, tokens).await,
        },
        Err(stop) => Err(stop),
    };
    finish(&job, outcome).await;
}

/// Waits for Microsoft to send the browser back (D120, D125). Every
/// [`SigninTiming::wait_check`] it records that the run is still waiting (`false` means it was
/// cancelled: its sign-in is forgotten and nothing more is done) and looks in the mailbox, which
/// whichever front end received the redirect filled; taking the answer clears the code there.
/// Past the deadline the run is expired. With a code, it redeems it with the verifier this front
/// end kept, and checks the nonce and the organisation the address belongs to.
async fn await_sign_in(job: &Job, waiting: Waiting) -> Result<AdminTokens, Stop> {
    let state = &job.state;
    let organisation = sharepoint_name(&job.host);
    let failed = |failure: SigninFailure| {
        Stop::failed(
            "signed_in",
            Reason::from(failure),
            failure.sentence(organisation, &job.host),
        )
    };
    let forget = || state.pending_signins().forget_run(job.run);
    let Waiting {
        key,
        client_id,
        scopes,
        deadline,
    } = waiting;
    let got = loop {
        match state
            .db()
            .set_signin_step(
                job.run,
                SigninState::Waiting,
                "signed_in",
                Some(WAITING_SIGN_IN),
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                forget();
                return Err(Stop::Cancelled);
            }
            Err(e) => {
                let _ = e;
                forget();
                job.log("signed_in", "the run could not be recorded");
                return Err(Stop::progress_lost("signed_in"));
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            forget();
            return Err(failed(SigninFailure::Expired));
        }
        match state
            .db()
            .take_signin_callback(&key, OffsetDateTime::now_utc())
            .await
        {
            Ok(Some(got)) => break got,
            Ok(None) => {}
            Err(e) => {
                let _ = e;
                forget();
                job.log("signed_in", "the sign-in could not be read");
                return Err(Stop::progress_lost("signed_in"));
            }
        }
        tokio::time::sleep(job.timing.wait_check.min(left)).await;
    };
    let pending = state.pending_signins().take(&key);
    let code = match got {
        Delivered::Error { error, codes } => {
            return Err(failed(crate::graph_signin::failure_for(&error, &codes)));
        }
        Delivered::Code(code) => Wiped::new(code),
    };
    // The secret parts went with this front end's memory (it restarted, or the state expired).
    let Some(Pending {
        verifier,
        nonce,
        redirect,
        ..
    }) = pending
    else {
        return Err(failed(SigninFailure::Expired));
    };
    // Cancelled since the code came: it is not redeemed.
    begin_step(job, "signed_in", None).await?;
    let bases = graph_bases(state).map_err(|_| Stop::progress_lost("signed_in"))?;
    let client = http_client().map_err(|_| Stop::progress_lost("signed_in"))?;
    let tokens = redeem_code(
        &client,
        &bases,
        &client_id,
        code.as_str(),
        &redirect,
        verifier.as_str(),
        scopes,
        nonce.as_str(),
    )
    .await
    .map_err(failed)?;
    drop((code, verifier, nonce));
    if let Err(failure) = tokens.check_tenant(&job.tenant_id) {
        return Err(failed(failure));
    }
    job.event(
        "graph_signin.signed_in",
        json!({
            "purpose": job.purpose.as_str(),
            "host": job.host,
            "account": tokens.account(),
        }),
    )
    .await;
    let ids = SigninIds {
        signed_in_as: Some(tokens.account().chars().take(256).collect()),
        ..SigninIds::default()
    };
    if let Err(e) = state.db().set_signin_ids(job.run, &ids).await {
        let _ = e;
        job.log("signed_in", "the account could not be recorded");
    }
    Ok(tokens)
}

// ---- the callback ------------------------------------------------------------------------------------

/// What Microsoft sends the browser back with.
#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

const SIGNED_IN_PAGE: &str =
    "Signed in. ShareCraft is finishing the setup. You can close this tab.";
const EXPIRED_LINK: &str = "This sign-in link has expired. Start again in ShareCraft.";
const SOMEONE_ELSE: &str = "This sign-in was started by someone else.";
const NOT_SIGNED_IN_PAGE: &str = "Sign in to ShareCraft in this browser first, then start the \
     Microsoft sign-in again from ShareCraft.";
const CALLBACK_UNAVAILABLE: &str =
    "ShareCraft could not record the sign-in. Start again in ShareCraft in a moment.";
/// The only script the callback page runs.
const CLOSE_SCRIPT: &str = "window.close();";

/// `GET /api/microsoft365/signin-callback?code&state` or `?error&error_description&state`
/// (D119, D125): Microsoft's top-level redirect back, which carries the ShareCraft session cookie
/// (`SameSite=Lax`). Any front end may receive it: it delivers the answer into the sign-in's
/// database mailbox, and never needs the memory of the front end that started the sign-in. Only
/// the person who started it may finish it: no session is `401`, another person `403`, and
/// neither uses the state. An unknown, used or expired state, or a query that cannot be read, is
/// `400`. Each state works once. A code goes to the run's task, which redeems it; an error fails
/// the run with the sentence for its AADSTS code, which the page shows too. The page is a small
/// HTML page, `no-store`, with `Referrer-Policy: no-referrer`, so the code never leaves in a
/// referrer; nothing of the query is logged or echoed.
pub(crate) async fn signin_callback(
    State(state): State<AppState>,
    MaybeSigned(signed): MaybeSigned,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let Some(signed) = signed else {
        return callback_page(StatusCode::UNAUTHORIZED, NOT_SIGNED_IN_PAGE, false);
    };
    let Ok(Query(CallbackQuery {
        code,
        state: sent_state,
        error,
        error_description,
    })) = query
    else {
        return callback_page(StatusCode::BAD_REQUEST, EXPIRED_LINK, false);
    };
    let code = code.map(Wiped::new);
    let Some(sent_state) = sent_state.map(Wiped::new) else {
        return callback_page(StatusCode::BAD_REQUEST, EXPIRED_LINK, false);
    };
    let key = state_hash(sent_state.as_str());
    drop(sent_state);
    let db = state.db();
    let now = OffsetDateTime::now_utc();
    let waiting = match db.waiting_signin_callback(&key, now).await {
        Ok(Some(waiting)) => waiting,
        Ok(None) => return callback_page(StatusCode::BAD_REQUEST, EXPIRED_LINK, false),
        Err(_) => {
            return callback_page(StatusCode::SERVICE_UNAVAILABLE, CALLBACK_UNAVAILABLE, false);
        }
    };
    if waiting.started_by != signed.session.user.id {
        return callback_page(StatusCode::FORBIDDEN, SOMEONE_ELSE, false);
    }
    let host = match db.signin_run(waiting.run).await {
        Ok(Some(run)) if run.state.is_active() => run.host,
        Ok(_) => return callback_page(StatusCode::BAD_REQUEST, EXPIRED_LINK, false),
        Err(_) => {
            return callback_page(StatusCode::SERVICE_UNAVAILABLE, CALLBACK_UNAVAILABLE, false);
        }
    };
    let (delivered, sentence, close) = match (code, error) {
        (Some(code), None) => (
            Delivered::Code(code.into_inner()),
            SIGNED_IN_PAGE.to_owned(),
            true,
        ),
        (_, error) => {
            let codes = error_description
                .as_deref()
                .map(aadsts_codes)
                .unwrap_or_default();
            let error = error.unwrap_or_default();
            let failure = crate::graph_signin::failure_for(&error, &codes);
            (
                Delivered::Error { error, codes },
                failure.sentence(sharepoint_name(&host), &host),
                false,
            )
        }
    };
    let handed = db.deliver_signin_callback(&key, &delivered, now).await;
    if let Delivered::Code(code) = delivered {
        drop(Wiped::new(code));
    }
    match handed {
        Ok(true) => callback_page(StatusCode::OK, &sentence, close),
        // Another answer came first, or the sign-in expired or ended meanwhile.
        Ok(false) => callback_page(StatusCode::BAD_REQUEST, EXPIRED_LINK, false),
        Err(_) => callback_page(StatusCode::SERVICE_UNAVAILABLE, CALLBACK_UNAVAILABLE, false),
    }
}

/// `text` safe inside HTML.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// The callback's page: the sentence, a link back to the storage settings, and on success the
/// one script that closes the tab (allowed by its hash, nothing else may run).
fn callback_page(status: StatusCode, sentence: &str, close: bool) -> Response {
    let script = if close {
        format!("<script>{CLOSE_SCRIPT}</script>")
    } else {
        String::new()
    };
    let page = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta \
         name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>Microsoft \
         sign-in - ShareCraft</title>\n<link rel=\"stylesheet\" href=\"/style.css\">\n</head>\n\
         <body>\n<main class=\"signin-callback\">\n<h1>ShareCraft</h1>\n<p>{}</p>\n<p><a \
         href=\"/sharing.html#storage\">Back to ShareCraft</a></p>\n</main>\n{script}\n</body>\n\
         </html>\n",
        escape_html(sentence)
    );
    let hash = base64::engine::general_purpose::STANDARD
        .encode(sha2::Sha256::digest(CLOSE_SCRIPT.as_bytes()));
    let policy = format!(
        "default-src 'self'; script-src 'sha256-{hash}'; frame-ancestors 'none'; base-uri \
         'none'; form-action 'none'"
    );
    let mut response = (status, page).into_response();
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        headers.insert(CONTENT_SECURITY_POLICY, policy);
    }
    response
}

/// Records that the run is working on `key`, with the sentence the page shows while it waits.
/// `Cancelled` when the run was cancelled meanwhile.
async fn begin_step(job: &Job, key: &'static str, message: Option<&str>) -> Result<(), Stop> {
    match job
        .state
        .db()
        .set_signin_step(job.run, SigninState::Working, key, message)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Stop::Cancelled),
        Err(e) => {
            let _ = e;
            job.log(key, "the step could not be recorded");
            Err(Stop::progress_lost(key))
        }
    }
}

/// Records ids the run learned. A failure is logged: the run goes on with what it holds.
async fn learned(job: &Job, step: &str, ids: SigninIds) {
    if let Err(e) = job.state.db().set_signin_ids(job.run, &ids).await {
        let _ = e;
        job.log(step, "ids could not be recorded");
    }
}

/// Calls `attempt` until it finds something (`Some`), recording the wait sentence before each
/// try so a cancelled run stops asking. The pauses are `waits` and then the last one over and
/// over; when the next pause would pass `bound` the answer is `None`.
async fn wait_within<T, F, Fut>(
    job: &Job,
    key: &'static str,
    message: &'static str,
    waits: &[Duration],
    bound: Duration,
    mut attempt: F,
) -> Result<Option<T>, Stop>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<T>, Stop>>,
{
    let started = Instant::now();
    let mut tries = 0usize;
    loop {
        begin_step(job, key, Some(message)).await?;
        if let Some(found) = attempt().await? {
            return Ok(Some(found));
        }
        let pause = waits
            .get(tries)
            .or_else(|| waits.last())
            .copied()
            .unwrap_or(Duration::from_secs(30));
        tries += 1;
        if started.elapsed().saturating_add(pause) > bound {
            return Ok(None);
        }
        tokio::time::sleep(pause).await;
    }
}

/// Waits until the app can sign in as itself with its client secret (a client-credentials token
/// is given), for as long as [`SigninTiming::secret_waits`] and [`SigninTiming::secret_bound`]
/// allow. `true` when it works, `false` when the bound passed first (Microsoft has not yet
/// accepted the secret). Used by setup and, later, by renewing and granting.
async fn wait_for_app_token(
    job: &Job,
    key: &'static str,
    tokens: &AppTokens,
    client: &reqwest::Client,
    words: &WaitWords,
) -> Result<bool, Stop> {
    let waits = &job.timing.secret_waits;
    let found = wait_within(
        job,
        key,
        WAIT_SECRET,
        waits,
        job.timing.secret_bound,
        || async move {
            match tokens.token(client, true).await {
                Ok(_) => Ok(Some(())),
                // A new secret is not known everywhere at once; a slow service is waited out.
                Err(GraphError::Unauthorized | GraphError::Throttled { .. }) => Ok(None),
                Err(GraphError::Offline) => Err(Stop::failed(key, Reason::Offline, words.offline)),
                Err(_) => Err(Stop::failed(key, Reason::Unexpected, words.unexpected)),
            }
        },
    )
    .await?;
    Ok(found.is_some())
}

/// What happened to the library a setup was asked to approve.
enum Library {
    /// None was given.
    None,
    /// Approved.
    Approved,
    /// Granted, but SharePoint has not let the app in within the bound.
    NotLetIn,
    /// Not tried: the app could not yet sign in.
    Waiting,
    /// Refused, with the reason in a sentence.
    Refused(String),
}

/// The ids of the app a setup made or found.
struct AppIds {
    object_id: String,
    app_id: String,
    sp_id: String,
}

/// Setup, design steps 1 to 8. Takes the administrator's token; it is dropped before the app is
/// asked to sign in as itself.
async fn setup_steps(job: &Job, tokens: AdminTokens) -> Result<Finished, Stop> {
    let state = &job.state;
    let db = state.db();
    let bases = graph_bases(state).map_err(|_| Stop::progress_lost("signed_in"))?;
    let client = http_client().map_err(|_| Stop::progress_lost("signed_in"))?;
    let existing = if job.continued {
        db.graph_tenant(job.connection)
            .await
            .map_err(|_| Stop::progress_lost("signed_in"))?
    } else {
        None
    };
    let dir = Directory::new(client.clone(), bases.clone(), tokens, job.timing.clone());

    // Step 1: Graph's service principal. This also proves the token works.
    begin_step(job, "signed_in", None).await?;
    let graph_sp = dir
        .graph_service_principal()
        .await
        .map_err(|e| stop_for("signed_in", &LOOK_UP, &e))?;

    // Step 2: the app registration, made or found again.
    begin_step(job, "app", Some(WAIT_OBJECTS)).await?;
    let unique = unique_name(job.connection);
    let notes = app_notes(
        state
            .deployment()
            .production()
            .map(|production| production.public.origin()),
        OffsetDateTime::now_utc().date(),
    );
    let upserted = match dir.upsert_app(&unique, &notes).await {
        Ok(upserted) => upserted,
        Err(DirError::Conflict) => {
            return Err(Stop::failed("app", Reason::AppDeleted, APP_DELETED));
        }
        Err(e) => return Err(stop_for("app", &MAKE_APP, &e)),
    };
    let app = dir
        .app_by_unique_name(&unique)
        .await
        .map_err(|e| stop_for("app", &MAKE_APP, &e))?;
    learned(
        job,
        "app",
        SigninIds {
            app_object_id: Some(app.object_id.clone()),
            app_id: Some(app.app_id.clone()),
            ..SigninIds::default()
        },
    )
    .await;
    job.event(
        "graph_setup.app_made",
        json!({
            "tenant": job.name,
            "app_id": app.app_id,
            "result": match upserted {
                Upserted::Made => "made",
                Upserted::Found => "found",
            },
        }),
    )
    .await;
    // Another app with the same display name, made by hand, is left alone and mentioned.
    let another = dir
        .another_app_named_sharecraft(&unique)
        .await
        .unwrap_or(false);
    // A run carried on removes the secrets an earlier run made and could not record.
    if job.continued {
        let keep = existing.as_ref().and_then(|t| t.secret_key_id.as_deref());
        for password in &app.passwords {
            if password.display_name.starts_with(SECRET_NAME_START)
                && Some(password.key_id.as_str()) != keep
                && dir
                    .remove_password(&app.object_id, &password.key_id)
                    .await
                    .is_err()
            {
                job.log(
                    "app",
                    "a secret of an earlier run was not removed from the app",
                );
            }
        }
    }

    // Steps 3 and 4: its service principal, and admin consent for Sites.Selected.
    begin_step(job, "permission", Some(WAIT_OBJECTS)).await?;
    let sp_id = dir
        .ensure_service_principal(&app.app_id)
        .await
        .map_err(|e| stop_for("permission", &MAKE_SP, &e))?;
    learned(
        job,
        "permission",
        SigninIds {
            app_sp_id: Some(sp_id.clone()),
            ..SigninIds::default()
        },
    )
    .await;
    let given = dir
        .sites_selected_given(&sp_id, &graph_sp)
        .await
        .map_err(|e| stop_for("permission", &CONSENT, &e))?;
    // A cancel during the waits above must stop before consent is given.
    begin_step(job, "permission", Some(WAIT_OBJECTS)).await?;
    let assignment = match given {
        Some(id) => id,
        None => dir
            .give_sites_selected(&sp_id, &graph_sp)
            .await
            .map_err(|e| stop_for("permission", &CONSENT, &e))?,
    };
    learned(
        job,
        "permission",
        SigninIds {
            role_assignment_id: Some(assignment),
            ..SigninIds::default()
        },
    )
    .await;
    job.event("graph_setup.consented", json!({ "tenant": job.name }))
        .await;

    // A run carried on whose connection was saved with a secret that is still on the app has
    // steps 5 and 6 done already.
    let saved_secret = existing
        .as_ref()
        .filter(|t| t.set_up_by == SetUpBy::Signin)
        .filter(|t| {
            t.secret_key_id
                .as_deref()
                .is_some_and(|key| app.passwords.iter().any(|p| p.key_id == key))
        })
        .map(|t| t.secret);
    let ids = AppIds {
        object_id: app.object_id,
        app_id: app.app_id,
        sp_id,
    };
    let secret_id = match saved_secret {
        Some(secret_id) => secret_id,
        None => make_secret(job, &dir, &ids).await?,
    };

    // Step 7: the first library's site, while the administrator's token is held.
    let mut library = Library::None;
    if let Some(address) = &job.library {
        // The connection is saved, so a library that cannot be granted does not fail the setup:
        // it is left unapproved, and step 8 still proves the connection.
        library = match grant_site(job, dir, &ids.app_id, address).await {
            Ok(()) => Library::Waiting,
            Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            Err(Stop::Failed { message, .. }) => Library::Refused(message),
        };
    } else {
        drop(dir);
    }

    // Step 8: as its own app, with the new secret.
    begin_step(job, "check", Some(WAIT_SECRET)).await?;
    let secret = state
        .secret_store()
        .get(db, secret_id, &secret_context(job.connection))
        .await
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| Stop::failed("check", Reason::StoreUnavailable, SECRET_UNREADABLE))?;
    let app_tokens = AppTokens::new(&bases, &job.tenant_id, &ids.app_id, Secret::new(secret));
    let works = wait_for_app_token(job, "check", &app_tokens, &client, &SETUP_WAIT).await?;
    drop(app_tokens);
    if works {
        if let Err(e) = db.set_graph_check_pending(job.connection, false).await {
            let _ = e;
            job.log("check", "the pending check was not cleared");
        }
        if let (Some(address), Library::Waiting) = (&job.library, &library) {
            library = approve_first_library(job, "check", address).await?;
        }
    }
    let complete = works && matches!(library, Library::None | Library::Approved);
    Ok(Finished {
        message: done_message(&job.name, works, &library, another),
        library_approved: matches!(library, Library::Approved),
        outcome: if complete {
            SigninOutcome::Complete
        } else {
            SigninOutcome::Partial
        },
    })
}

/// A client secret left on the app, in words.
fn left_sentence(name: &str) -> String {
    format!(
        "A client secret named '{name}' was left on the app ShareCraft in Microsoft Entra. Delete \
         it there."
    )
}

/// Forgets a secret that is not wanted, in ShareCraft's store (when it was stored) and in
/// Microsoft, while the administrator's token is still held. `false` when Microsoft kept it: the
/// event `graph_setup.secret_left` then names it (its name and key id only).
async fn abandon_secret(
    job: &Job,
    dir: &Directory,
    object_id: &str,
    key_id: &str,
    name: &str,
    stored: Option<records::SecretId>,
) -> bool {
    if let Some(id) = stored {
        job.state.secret_store().forget(job.state.db(), id).await;
    }
    match dir.remove_password(object_id, key_id).await {
        // A secret that is not there any more is as good as removed.
        Ok(()) | Err(DirError::BadRequest) => true,
        Err(_) => {
            job.event(
                "graph_setup.secret_left",
                json!({ "name": name, "key_id": key_id }),
            )
            .await;
            false
        }
    }
}

/// Housekeeping, and the start of every run: forgets the sealed client secrets of runs that
/// stopped part way (failed, expired, cancelled or gone quiet) when no connection holds them, and
/// says so with `graph_setup.secret_left` naming the key, so the administrator can delete it in
/// Microsoft Entra. A secret a connection points at is never touched. The key itself stays in
/// Microsoft until the next continued setup or renewal removes secrets that ShareCraft made.
pub(crate) async fn forget_stray_secrets(state: &AppState, now: OffsetDateTime) {
    let stale_after = state.graphs().signin_timing().stale_after;
    let quiet_since = time::Duration::try_from(stale_after)
        .ok()
        .map_or(now, |limit| now - limit);
    let strays = match state.db().stray_signin_secrets(quiet_since).await {
        Ok(strays) => strays,
        Err(e) => {
            eprintln!("sharecraft-server: sign-in secrets could not be looked for: {e}");
            return;
        }
    };
    for stray in strays {
        state.secret_store().forget(state.db(), stray.secret).await;
        record(
            state,
            tenant_event(
                "graph_setup.secret_left",
                stray.started_by,
                json!({ "tenant": stray.name, "key_id": stray.key_id }),
            ),
        )
        .await;
    }
}

/// A client secret just made and stored.
struct StoredSecret {
    /// Its name in Microsoft Entra.
    name: String,
    key_id: String,
    /// The stored secret's row.
    secret_id: records::SecretId,
    /// The day it stops working.
    end: Date,
}

/// Step 5 (and the renewal's): adds a client secret to the app, stores it at once, and records
/// its ids in the run. The secret's lifetime is 12 months, or 6 when the organisation's policy
/// refuses that. When the store fails, the new secret is removed in Microsoft again.
async fn add_and_store_secret(
    job: &Job,
    dir: &Directory,
    object_id: &str,
) -> Result<StoredSecret, Stop> {
    let state = &job.state;
    let db = state.db();
    begin_step(job, "secret", None).await?;
    let today = OffsetDateTime::now_utc().date();
    let public_host = state
        .deployment()
        .production()
        .map(|production| production.public.host().to_owned());
    let name = secret_name(public_host.as_deref(), today);
    // 12 months; the organisation's policy may refuse that, and then 6 months once.
    let mut months = 12;
    let created = loop {
        let end = OffsetDateTime::new_utc(add_months(today, months), Time::MIDNIGHT);
        match dir.add_password(object_id, &name, end).await {
            Ok(created) => break created,
            Err(DirError::BadRequest) if months > 6 => months = 6,
            Err(DirError::BadRequest) => {
                return Err(Stop::failed(
                    "secret",
                    Reason::PolicyRefused,
                    POLICY_REFUSED,
                ));
            }
            Err(e) if job.purpose == SigninPurpose::Setup => {
                return Err(stop_for("secret", &ADD_SECRET, &e));
            }
            Err(e) => return Err(stop_again("secret", &ADD_SECRET, &e)),
        }
    };
    // At once, before anything else that can fail.
    let stored = state
        .secret_store()
        .put(
            db,
            created.secret.expose().as_bytes(),
            &secret_context(job.connection),
        )
        .await;
    let secret_id = match stored {
        Ok(id) => id,
        Err(e) => {
            // The store's error is logged by `ApiError::secret`-style callers elsewhere; here
            // only the step is named.
            let _ = e;
            job.log("secret", "the secret store failed");
            let removed = abandon_secret(job, dir, object_id, &created.key_id, &name, None).await;
            return Err(if removed {
                Stop::failed("secret", Reason::StoreUnavailable, STORE_DOWN_REMOVED)
            } else {
                Stop::failed(
                    "secret",
                    Reason::SecretLeft,
                    format!(
                        "The secret store could not be reached, and ShareCraft could not remove \
                         the secret it had just made. {}",
                        left_sentence(&name)
                    ),
                )
            });
        }
    };
    learned(
        job,
        "secret",
        SigninIds {
            new_key_id: Some(created.key_id.clone()),
            new_secret: Some(secret_id),
            ..SigninIds::default()
        },
    )
    .await;
    Ok(StoredSecret {
        name,
        key_id: created.key_id.clone(),
        secret_id,
        end: created.end,
    })
}

/// Step 5, and step 6 that follows it: adds a client secret to the app, stores it at once, and
/// saves the connection. Answers the stored secret's id.
async fn make_secret(job: &Job, dir: &Directory, app: &AppIds) -> Result<records::SecretId, Stop> {
    let state = &job.state;
    let db = state.db();
    let StoredSecret {
        name,
        key_id,
        secret_id,
        end,
    } = add_and_store_secret(job, dir, &app.object_id).await?;

    // Step 6: the connection, saved before the app is asked to sign in.
    if let Err(stop) = begin_step(job, "connection", None).await {
        // Cancelled between the secret and the connection: the secret is not wanted.
        abandon_secret(job, dir, &app.object_id, &key_id, &name, Some(secret_id)).await;
        return Err(stop);
    }
    let saved = db
        .put_graph_tenant(&NewGraphTenant {
            id: job.connection,
            name: job.name.clone(),
            host: job.host.clone(),
            tenant_id: job.tenant_id.clone(),
            client_id: app.app_id.clone(),
            secret: secret_id,
            secret_expires: Some(end),
            set_by: job.actor,
            setup: Some(SetupIds {
                app_object_id: app.object_id.clone(),
                app_sp_id: app.sp_id.clone(),
                secret_key_id: key_id.clone(),
            }),
            check_pending: true,
        })
        .await;
    match saved {
        Ok(replaced) => {
            if let Some(old) = replaced {
                state.secret_store().forget(db, old).await;
            }
            state.graphs().forget(job.connection);
            job.event(
                "graph_tenant.saved",
                json!({ "tenant": job.name, "host": job.host }),
            )
            .await;
            Ok(secret_id)
        }
        Err(e) => {
            // Continue is refused for a host that is connected or a full list, so only a save
            // that failed for another reason offers it.
            let (why, retry) = match e {
                AccessError::Exists => (
                    format!(
                        "{} was connected while this sign-in was running, so ShareCraft did not \
                         save this connection.",
                        job.host
                    ),
                    false,
                ),
                AccessError::TooMany(_) => (
                    "ShareCraft already has as many connections as it keeps, so it did not save \
                     this one."
                        .to_owned(),
                    false,
                ),
                other => {
                    let _ = other;
                    job.log("connection", "the connection was not saved");
                    ("ShareCraft could not save the connection.".to_owned(), true)
                }
            };
            let removed =
                abandon_secret(job, dir, &app.object_id, &key_id, &name, Some(secret_id)).await;
            Err(if removed {
                let mut parts = vec![why.as_str(), "The secret it had made was removed"];
                if retry {
                    parts.push("Choose Continue setup to try again");
                }
                Stop::failed(
                    "connection",
                    Reason::ConnectionNotSaved,
                    join_sentences(&parts),
                )
            } else {
                Stop::failed(
                    "connection",
                    Reason::SecretLeft,
                    format!("{why} {}", left_sentence(&name)),
                )
            })
        }
    }
}

/// What the site of an address is called, for the event: its name, or the host for the root site.
fn site_label(address: &str) -> String {
    match site_parts(address) {
        Some((_, Some((_, name)))) => name,
        Some((host, None)) => host,
        None => String::new(),
    }
}

/// Step 7: finds the site of the first library and gives the app `read` on it, unless it has a
/// grant already. The administrator's token ends with this step.
///
/// The connection is saved by now, so a failure here does not fail the setup: the caller leaves
/// the library unapproved and says why. The sentences of a failure therefore never offer
/// Continue setup.
async fn grant_site(job: &Job, dir: Directory, app_id: &str, address: &str) -> Result<(), Stop> {
    begin_step(job, "library", None).await?;
    let site_id = match dir.site_id(address).await {
        Ok(id) => id,
        Err(DirError::NotFound) => {
            return Err(Stop::failed(
                "library",
                Reason::SiteNotFound,
                SITE_NOT_FOUND,
            ));
        }
        Err(e) => return Err(library_stop(&FIND_SITE, &e)),
    };
    let present = dir
        .site_role(&site_id, app_id)
        .await
        .map_err(|e| library_stop(&FIND_SITE, &e))?;
    give_role(job, &dir, &site_id, app_id, address, present, |e| {
        library_stop(&GRANT_SITE, e)
    })
    .await
}

/// Makes the app's grant at least the run's role: no grant is made, a weaker one is raised, a
/// stronger one is left as it is. Never lowers. `stop` says what a failed write means.
async fn give_role(
    job: &Job,
    dir: &Directory,
    site_id: &str,
    app_id: &str,
    address: &str,
    present: Option<(String, SiteRole)>,
    stop: impl Fn(&DirError) -> Stop,
) -> Result<(), Stop> {
    let wanted = job.site_role;
    match present {
        None => {
            dir.grant_site(site_id, app_id, wanted)
                .await
                .map_err(|e| stop(&e))?;
            job.event(
                "graph_site.granted",
                json!({
                    "tenant": job.name,
                    "site": site_label(address),
                    "role": wanted.as_str(),
                }),
            )
            .await;
        }
        Some((permission, have)) if have < wanted => {
            dir.raise_site(site_id, &permission, wanted)
                .await
                .map_err(|e| stop(&e))?;
            job.event(
                "graph_site.raised",
                json!({
                    "tenant": job.name,
                    "site": site_label(address),
                    "role": wanted.as_str(),
                }),
            )
            .await;
        }
        Some(_) => {}
    }
    Ok(())
}

/// What a directory call's failure means at step 7: a sentence that offers no Continue.
fn library_stop(words: &Words, error: &DirError) -> Stop {
    let (reason, message) = match error {
        DirError::Forbidden => (
            Reason::NotAdministrator,
            join_sentences(&[
                &format!("Microsoft 365 did not let this account {}", words.what),
                words.roles,
            ]),
        ),
        DirError::Throttled { .. } => (
            Reason::Throttled,
            "Microsoft asked ShareCraft to slow down.".to_owned(),
        ),
        DirError::Offline => (
            Reason::Offline,
            "Microsoft 365 could not be reached.".to_owned(),
        ),
        DirError::Unauthorized => (
            Reason::SignInLost,
            "Microsoft 365 did not accept the administrator's sign-in any more.".to_owned(),
        ),
        DirError::Failed(sentence) => (Reason::Unexpected, (*sentence).to_owned()),
        DirError::NotFound | DirError::BadRequest | DirError::Conflict => (
            Reason::Refused,
            "Microsoft 365 did not accept a request ShareCraft made.".to_owned(),
        ),
    };
    Stop::failed("library", reason, message)
}

/// What an approval that failed says to the administrator.
fn approval_sentence(error: &ApiError) -> String {
    match error {
        ApiError::TenantSignInFailed(sentence) => sentence.clone(),
        ApiError::LibraryNotFound(sentence) => (*sentence).to_owned(),
        ApiError::Microsoft365Unreachable => NO_ANSWER.to_owned(),
        _ => "Approve it from the list of libraries.".to_owned(),
    }
}

/// Approves the first library as the app, waiting for the site grant to take effect. Only after
/// the app has been proved to sign in with its new secret.
async fn approve_first_library(
    job: &Job,
    key: &'static str,
    address: &str,
) -> Result<Library, Stop> {
    let state = &job.state;
    let tenant = match state.db().graph_tenant(job.connection).await {
        Ok(Some(tenant)) => tenant,
        Ok(None) => {
            return Err(Stop::failed(
                key,
                Reason::ConnectionRemoved,
                REMOVED_WORKING,
            ));
        }
        Err(_) => return Err(Stop::progress_lost(key)),
    };
    let (tenant, actor) = (&tenant, job.actor);
    let found = wait_within(
        job,
        key,
        WAIT_GRANT,
        &job.timing.grant_waits,
        job.timing.grant_bound,
        || async move {
            Ok(match approve_as_app(state, tenant, address, actor).await {
                Ok(Approved::Library(_)) | Err(ApiError::LibraryApproved(_)) => {
                    Some(Library::Approved)
                }
                Ok(Approved::NotGranted { .. }) => None,
                Err(e) => Some(Library::Refused(approval_sentence(&e))),
            })
        },
    )
    .await?;
    Ok(found.unwrap_or(Library::NotLetIn))
}

/// Grant access, design section 10. Takes the administrator's token; it is dropped before the
/// app is asked to read the library. The run ends with the library approved, or with the grant
/// made and SharePoint not yet letting the app in.
async fn grant_steps(job: &Job, tokens: AdminTokens) -> Result<Finished, Stop> {
    let state = &job.state;
    let bases = graph_bases(state).map_err(|_| Stop::progress_lost("signed_in"))?;
    let client = http_client().map_err(|_| Stop::progress_lost("signed_in"))?;
    let Some(address) = job.library.clone() else {
        return Err(Stop::progress_lost("signed_in"));
    };
    let tenant = connection_of(job, "signed_in").await?;
    let dir = Directory::new(client, bases, tokens, job.timing.clone());

    // The site, from the address.
    begin_step(job, "site", None).await?;
    let site_id = match dir.site_id(&address).await {
        Ok(id) => id,
        Err(DirError::NotFound) => {
            return Err(Stop::failed("site", Reason::SiteNotFound, SITE_NOT_FOUND));
        }
        Err(e) => return Err(stop_again("site", &FIND_SITE, &e)),
    };

    // An existing grant is left as it is; otherwise the app is given `read`. A cancel is looked
    // for before the one write.
    begin_step(job, "grant", None).await?;
    let present = dir
        .site_role(&site_id, &tenant.client_id)
        .await
        .map_err(|e| stop_again("grant", &FIND_SITE, &e))?;
    if present
        .as_ref()
        .is_none_or(|(_, have)| *have < job.site_role)
    {
        begin_step(job, "grant", None).await?;
    }
    give_role(
        job,
        &dir,
        &site_id,
        &tenant.client_id,
        &address,
        present,
        |e| stop_again("grant", &GRANT_SITE, e),
    )
    .await?;
    drop(dir);

    // As the app: the library, waiting for the grant to take effect.
    begin_step(job, "approve", Some(WAIT_GRANT)).await?;
    Ok(
        match approve_first_library(job, "approve", &address).await? {
            Library::Refused(sentence) => Finished::partial(format!(
                "Access is granted. ShareCraft could not approve the library. {sentence}"
            )),
            Library::Approved => Finished {
                message: GRANTED_AND_APPROVED.to_owned(),
                library_approved: true,
                outcome: SigninOutcome::Complete,
            },
            Library::NotLetIn | Library::Waiting | Library::None => Finished::partial(NOT_LET_IN),
        },
    )
}

/// The run's connection, or the run's failure when it is gone.
async fn connection_of(job: &Job, step: &'static str) -> Result<records::GraphTenant, Stop> {
    match job.state.db().graph_tenant(job.connection).await {
        Ok(Some(tenant)) => Ok(tenant),
        Ok(None) => Err(Stop::failed(step, Reason::ConnectionRemoved, GONE_BEFORE)),
        Err(_) => Err(Stop::progress_lost(step)),
    }
}

/// Waits until the new secret signs in as the app, while the administrator's token is held.
/// `true` when it does, `false` when the bound passes first.
async fn prove_secret(
    job: &Job,
    tenant: &records::GraphTenant,
    stored: &StoredSecret,
    client: &reqwest::Client,
) -> Result<bool, Stop> {
    let state = &job.state;
    let bases = graph_bases(state).map_err(|_| Stop::progress_lost("prove"))?;
    let secret = state
        .secret_store()
        .get(
            state.db(),
            stored.secret_id,
            &secret_context(job.connection),
        )
        .await
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| Stop::failed("prove", Reason::StoreUnavailable, RENEW_UNREADABLE))?;
    let tokens = AppTokens::new(
        &bases,
        &tenant.tenant_id,
        &tenant.client_id,
        Secret::new(secret),
    );
    wait_for_app_token(job, "prove", &tokens, client, &RENEW_WAIT).await
}

/// What the connection's row says after the commit answered with an error: the answer may have
/// been lost after the update was made.
#[derive(Debug, PartialEq, Eq)]
enum AfterCommitError {
    /// The row holds the new secret: the commit was made.
    Held,
    /// The row holds another secret: it was not.
    NotHeld,
    /// There is no row any more.
    Removed,
    /// The row could not be read.
    Unreadable,
}

/// `held` is the secret the connection holds now, or an error when it could not be read.
fn after_commit_error(
    held: Result<Option<records::SecretId>, ()>,
    new: records::SecretId,
) -> AfterCommitError {
    match held {
        Ok(Some(secret)) if secret == new => AfterCommitError::Held,
        Ok(Some(_)) => AfterCommitError::NotHeld,
        Ok(None) => AfterCommitError::Removed,
        Err(()) => AfterCommitError::Unreadable,
    }
}

/// Renew the secret, design section 11 and D97: a new secret is added and stored, proved to sign
/// in as the app, and only then committed to the connection; the old secret is removed last, and
/// only when ShareCraft made it. Whatever goes wrong before the commit removes the new secret and
/// keeps the old one.
async fn renew_steps(job: &Job, tokens: AdminTokens) -> Result<Finished, Stop> {
    let state = &job.state;
    let db = state.db();
    let bases = graph_bases(state).map_err(|_| Stop::progress_lost("signed_in"))?;
    let client = http_client().map_err(|_| Stop::progress_lost("signed_in"))?;
    let tenant = connection_of(job, "signed_in").await?;
    let Some(object_id) = tenant.app_object_id.clone() else {
        return Err(Stop::failed("signed_in", Reason::SetUpByHand, HAND_MADE));
    };
    let dir = Directory::new(client.clone(), bases, tokens, job.timing.clone());

    // The app, by the object id ShareCraft recorded.
    begin_step(job, "app", None).await?;
    let app = match dir.app_by_object_id(&object_id).await {
        Ok(app) => app,
        Err(DirError::NotFound) => {
            return Err(Stop::failed("app", Reason::Refused, APP_NOT_FOUND));
        }
        Err(e) => return Err(stop_again("app", &LOOK_UP_APP, &e)),
    };
    if app.app_id != tenant.client_id {
        return Err(Stop::failed("app", Reason::Refused, WRONG_APP));
    }

    // The new secret, stored at once.
    let stored = add_and_store_secret(job, &dir, &app.object_id).await?;

    // Prove it signs in, with the administrator's token still held. Not accepted, or cancelled,
    // or anything else: the new secret goes and the old one stays.
    let proved = prove_secret(job, &tenant, &stored, &client).await;
    if !matches!(proved, Ok(true)) {
        let removed = abandon_secret(
            job,
            &dir,
            &app.object_id,
            &stored.key_id,
            &stored.name,
            Some(stored.secret_id),
        )
        .await;
        return Err(match proved {
            Ok(_) if removed => Stop::failed("prove", Reason::NotAccepted, NEW_NOT_ACCEPTED),
            Ok(_) => Stop::failed(
                "prove",
                Reason::SecretLeft,
                format!(
                    "Microsoft did not accept the new secret within five minutes. {}",
                    left_sentence(&stored.name)
                ),
            ),
            // Whatever stopped the proof, a new secret Microsoft kept is named.
            Err(Stop::Failed { step, message, .. }) if !removed => Stop::failed(
                step,
                Reason::SecretLeft,
                format!("{message} {}", left_sentence(&stored.name)),
            ),
            Err(stop) => stop,
        });
    }

    // Commit: one update. A cancel is looked for first.
    if let Err(stop) = begin_step(job, "commit", None).await {
        abandon_secret(
            job,
            &dir,
            &app.object_id,
            &stored.key_id,
            &stored.name,
            Some(stored.secret_id),
        )
        .await;
        return Err(stop);
    }
    let renewed = match db
        .renew_graph_secret(job.connection, stored.secret_id, &stored.key_id, stored.end)
        .await
    {
        Ok(renewed) => renewed,
        Err(e) => {
            let mut recovered: Option<records::RenewedSecret> = None;
            let (reason, sentence) = match e {
                AccessError::NotFound => (Reason::ConnectionRemoved, REMOVED_WHILE),
                other => {
                    let _ = other;
                    job.log("commit", "the new secret was not saved");
                    // The answer may have been lost after the update was made: the row says
                    // which secret it holds. A secret the row points at is never forgotten.
                    let held = db
                        .graph_tenant(job.connection)
                        .await
                        .map(|row| row.map(|row| row.secret))
                        .map_err(|_| ());
                    match after_commit_error(held, stored.secret_id) {
                        AfterCommitError::Held => {
                            recovered = Some(records::RenewedSecret {
                                old_secret: tenant.secret,
                                old_key_id: tenant.secret_key_id.clone(),
                            });
                            (Reason::ConnectionNotSaved, NOT_SAVED_REMOVED)
                        }
                        AfterCommitError::NotHeld => {
                            (Reason::ConnectionNotSaved, NOT_SAVED_REMOVED)
                        }
                        // The connection is gone: the new secret is not wanted, and it is
                        // removed in Microsoft (naming the key if that fails).
                        AfterCommitError::Removed => (Reason::ConnectionRemoved, REMOVED_WHILE),
                        // Unreadable: the sealed secret stays, and the next housekeeping
                        // forgets it if no connection holds it.
                        AfterCommitError::Unreadable => {
                            return Err(Stop::failed(
                                "commit",
                                Reason::ConnectionNotSaved,
                                RENEW_UNSURE,
                            ));
                        }
                    }
                }
            };
            if let Some(renewed) = recovered {
                renewed
            } else {
                let removed = abandon_secret(
                    job,
                    &dir,
                    &app.object_id,
                    &stored.key_id,
                    &stored.name,
                    Some(stored.secret_id),
                )
                .await;
                return Err(if removed {
                    Stop::failed("commit", reason, sentence)
                } else {
                    Stop::failed(
                        "commit",
                        Reason::SecretLeft,
                        format!("{sentence} {}", left_sentence(&stored.name)),
                    )
                });
            }
        }
    };
    state.secret_store().forget(db, renewed.old_secret).await;
    state.graphs().forget(job.connection);
    if tenant.check_pending
        && let Err(e) = db.set_graph_check_pending(job.connection, false).await
    {
        let _ = e;
        job.log("commit", "the pending check was not cleared");
    }
    job.event(
        "graph_secret.renewed",
        json!({
            "tenant": job.name,
            "key_id": stored.key_id,
            "expires": stored.end.to_string(),
        }),
    )
    .await;

    // The old secret goes, when ShareCraft made it.
    // The renewal is committed, so this is its cleanup: a cancel does not stop it (and the step
    // is only noted while the run is still active).
    let _ = begin_step(job, "remove_old", None).await;
    let Some(old_key) = renewed.old_key_id else {
        return Ok(Finished::partial(HAND_OLD_LEFT));
    };
    match dir.remove_password(&app.object_id, &old_key).await {
        // A secret that is not there any more is as good as removed.
        Ok(()) | Err(DirError::BadRequest) => {
            job.event(
                "graph_secret.old_removed",
                json!({ "tenant": job.name, "key_id": old_key }),
            )
            .await;
            Ok(Finished::complete(format!(
                "Renewed. ShareCraft is using a new client secret that lasts until {}. The old \
                 one was removed from Microsoft Entra.",
                stored.end
            )))
        }
        Err(_) => {
            let name = app
                .passwords
                .iter()
                .find(|password| password.key_id == old_key)
                .map_or("", |password| password.display_name.as_str());
            job.event(
                "graph_setup.secret_left",
                json!({ "name": name, "key_id": old_key }),
            )
            .await;
            Ok(Finished::partial(OLD_NOT_REMOVED))
        }
    }
}

/// The sentence a finished setup ends with.
fn done_message(name: &str, works: bool, library: &Library, another: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if works {
        parts.push(format!(
            "Connected to {name}. ShareCraft signed in as its own app."
        ));
    } else {
        parts.push(PENDING.to_owned());
    }
    match library {
        Library::None if works => parts.push("Approve a library next.".to_owned()),
        Library::None => {}
        Library::Approved => parts.push("The library is approved.".to_owned()),
        Library::NotLetIn => parts.push(NOT_LET_IN.to_owned()),
        Library::Waiting => parts.push("Then approve the library.".to_owned()),
        Library::Refused(sentence) => parts.push(format!(
            "ShareCraft could not approve the library. {} {GRANT_ADVICE}",
            join_sentences(&[sentence])
        )),
    }
    if another {
        parts.push(ANOTHER_APP.to_owned());
    }
    parts.join(" ")
}

/// `date` and `months` later (the last day of the month when that day is not there).
fn add_months(date: Date, months: u8) -> Date {
    let counted = u32::from(u8::from(date.month())) - 1 + u32::from(months);
    let year = date.year() + i32::try_from(counted / 12).unwrap_or(0);
    let month = u8::try_from(counted % 12 + 1)
        .ok()
        .and_then(|number| Month::try_from(number).ok())
        .unwrap_or(date.month());
    let day = date.day().min(month.length(year));
    Date::from_calendar_date(year, month, day).unwrap_or(date)
}

/// Ends the run: done, or failed with its reason (or expired), or nothing more for a run that
/// was cancelled (the route has written it).
async fn finish(job: &Job, outcome: Result<Finished, Stop>) {
    let db = job.state.db();
    // However it ended, nothing more may arrive for it.
    job.state.pending_signins().forget_run(job.run);
    if db.forget_signin_callbacks(job.run).await.is_err() {
        job.log("end", "the sign-in's mailbox could not be forgotten");
    }
    match outcome {
        Ok(finished) => match db
            .finish_signin_run_with(
                job.run,
                SigninState::Done,
                None,
                &fit(&finished.message),
                finished.library_approved,
                Some(finished.outcome),
            )
            .await
        {
            Ok(true) => {
                if job.purpose == SigninPurpose::Setup {
                    job.event(
                        "graph_setup.completed",
                        json!({ "tenant": job.name, "host": job.host }),
                    )
                    .await;
                }
            }
            // Cancelled meanwhile: the route's word stands.
            Ok(false) => {}
            Err(_) => job.log("end", "the end could not be recorded"),
        },
        Err(Stop::Cancelled) => {}
        Err(Stop::Failed {
            step,
            reason,
            message,
        }) => {
            // Only a setup can be continued.
            let message = if job.purpose != SigninPurpose::Setup && message == PROGRESS_LOST {
                PROGRESS_LOST_AGAIN.to_owned()
            } else {
                message
            };
            let state = if reason == Reason::Expired {
                SigninState::Expired
            } else {
                SigninState::Failed
            };
            match db
                .finish_signin_run(job.run, state, Some(reason.as_str()), &fit(&message))
                .await
            {
                Ok(true) => {
                    job.event(
                        "graph_signin.failed",
                        json!({
                            "purpose": job.purpose.as_str(),
                            "step": step,
                            "reason": reason.as_str(),
                        }),
                    )
                    .await;
                }
                Ok(false) => {}
                Err(_) => job.log("end", "the end could not be recorded"),
            }
        }
    }
}

// ---- what a run looks like ------------------------------------------------------------------------

/// The keys of a run's steps, in order.
fn step_keys(purpose: SigninPurpose, has_library: bool) -> Vec<&'static str> {
    match purpose {
        SigninPurpose::Setup => {
            let mut keys = vec!["signed_in", "app", "permission", "secret", "connection"];
            if has_library {
                keys.push("library");
            }
            keys.push("check");
            keys
        }
        SigninPurpose::Grant => vec!["signed_in", "site", "grant", "approve"],
        SigninPurpose::Renew => vec![
            "signed_in",
            "app",
            "secret",
            "prove",
            "commit",
            "remove_old",
        ],
    }
}

/// Each step with its state: `done` before the step reached, `current` for it while the run is
/// going, `failed` for it when the run failed, `waiting` for every step that has not begun (and
/// for the one reached, when the run was cancelled or expired). Every step of a finished run is
/// `done`.
fn steps_out(keys: &[&'static str], reached: Option<&str>, state: SigninState) -> Vec<Value> {
    let at = reached
        .and_then(|key| keys.iter().position(|k| *k == key))
        .unwrap_or(0);
    keys.iter()
        .enumerate()
        .map(|(index, key)| {
            let word = if state == SigninState::Done || index < at {
                "done"
            } else if index == at {
                match state {
                    SigninState::Waiting | SigninState::Working => "current",
                    SigninState::Failed => "failed",
                    _ => "waiting",
                }
            } else {
                "waiting"
            };
            json!({ "key": key, "state": word })
        })
        .collect()
}

/// What a cancelled run says. Grant and renew say what was and was not done; only setup can be
/// continued. `renewed`: the connection already holds the secret this run made.
fn cancelled_message(run: &SigninRun, renewed: bool) -> String {
    match run.purpose {
        SigninPurpose::Setup if run.signed_in_as.is_some() => CANCELLED_WORKING.to_owned(),
        SigninPurpose::Setup => CANCELLED_NOTHING.to_owned(),
        // The grant was made at the step `grant`; the library is approved after it.
        SigninPurpose::Grant if run.step.as_deref() == Some("approve") => {
            CANCELLED_GRANT_MADE.to_owned()
        }
        SigninPurpose::Grant => CANCELLED_GRANT_NOT_MADE.to_owned(),
        SigninPurpose::Renew if renewed => CANCELLED_RENEWED.to_owned(),
        SigninPurpose::Renew => CANCELLED_NOT_RENEWED.to_owned(),
    }
}

/// A run as the status answers it. Never a code, a state, a key id or a secret id.
fn run_out(run: &SigninRun, stale_after: Duration, check_pending: bool, renewed: bool) -> Value {
    let stale = is_stale(run, stale_after);
    let state = if stale {
        SigninState::Failed
    } else {
        run.state
    };
    let reason = if stale {
        Some(Reason::Stopped.as_str().to_owned())
    } else {
        run.reason.clone()
    };
    let message = if stale || reason.as_deref() == Some(Reason::Stopped.as_str()) {
        Some(stopped_message(run.purpose, renewed).to_owned())
    } else {
        match run.state {
            SigninState::Waiting => Some(WAITING_SIGN_IN.to_owned()),
            SigninState::Cancelled => Some(cancelled_message(run, renewed)),
            _ => run.message.clone(),
        }
    };
    // How a run that is done ended, for the page: never read from the sentence.
    let outcome = (state == SigninState::Done)
        .then(|| run.outcome.unwrap_or(SigninOutcome::Complete).as_str());
    let can_continue = can_continue(run, stale);
    let keys = step_keys(run.purpose, run.library_address.is_some());
    json!({
        "run": run.id,
        "purpose": run.purpose.as_str(),
        "state": state.as_str(),
        "step": run.step,
        "steps": steps_out(&keys, run.step.as_deref(), state),
        "message": message,
        "reason": reason,
        "can_continue": can_continue,
        "signed_in_as": run.signed_in_as,
        "connection": run.connection,
        "library": run.library_address,
        "check_pending": check_pending,
        "library_approved": run.library_approved && state == SigninState::Done,
        "outcome": outcome,
    })
}

/// A run as the status answers it, with whether its connection waits for Microsoft.
async fn status_of(state: &AppState, run: &SigninRun) -> Result<Value, ApiError> {
    let tenant = state
        .db()
        .graph_tenant(run.connection)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let pending = tenant.as_ref().is_some_and(|tenant| tenant.check_pending);
    // A renewal that was cancelled after its commit: the row holds the key this run made.
    let renewed = run.new_key_id.is_some()
        && tenant
            .as_ref()
            .is_some_and(|tenant| tenant.secret_key_id == run.new_key_id);
    Ok(run_out(
        run,
        state.graphs().signin_timing().stale_after,
        pending,
        renewed,
    ))
}

/// `GET /api/settings/microsoft365/signins/{run}`: where the run stands, for administrators:
/// `{run, purpose, state, step, steps: [{key, state}], message, reason, can_continue,
/// signed_in_as, connection, library, check_pending, library_approved, outcome}`. `outcome` is
/// `complete` or `partial` for a run that is done, else null; the page reads it and
/// `library_approved`, never the sentence. A run that is waiting or working and has recorded
/// nothing for longer than the stale time reads as failed (`stopped`). Never a code or a state.
pub(crate) async fn signin_status(
    State(state): State<AppState>,
    signed: Signed,
    Path(run): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let run = state
        .db()
        .signin_run(run)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(status_of(&state, &run).await?))
}

/// `DELETE /api/settings/microsoft365/signins/{run}`: cancels a run that is waiting or working,
/// for administrators. Works on a run whose task is gone. `409 signin_finished` when it has
/// finished. Recorded as `graph_signin.cancelled`.
pub(crate) async fn cancel_signin(
    State(state): State<AppState>,
    signed: Signed,
    Path(run): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let db = state.db();
    let row = db
        .signin_run(run)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let cancelled = db
        .cancel_signin_run(run)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if !cancelled {
        return Err(ApiError::SigninFinished);
    }
    // A later answer from Microsoft for it does nothing; its task ends at its next check.
    state.pending_signins().forget_run(run);
    if let Err(e) = db.forget_signin_callbacks(run).await {
        let _ = e;
        eprintln!("sharecraft-server: sign-in run {run}: its mailbox could not be forgotten");
    }
    record(
        &state,
        tenant_event(
            "graph_signin.cancelled",
            signed.session.user.id,
            json!({ "purpose": row.purpose.as_str(), "host": row.host }),
        ),
    )
    .await;
    Ok(Json(json!({ "cancelled": true })))
}

/// What `GET /api/settings/microsoft365` adds: `{signin_available, setup_command_allowed,
/// setup_client: {source, tenant_id, registered_at, redirect_uris} | null, active_run,
/// last_run}`. `registered_at` (when a setup command saved the client; the page counts down
/// from it, D122) and `tenant_id` are null and `redirect_uris` empty unless the client is the
/// saved one. A run that is active but stale is not the active one: it is the last, as failed.
pub(crate) async fn signin_summary(state: &AppState) -> Result<Value, ApiError> {
    let db = state.db();
    let stale_after = state.graphs().signin_timing().stale_after;
    let active = db
        .active_signin_run()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let last = db
        .last_signin_run()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let (active, last) = match active {
        Some(run) if !is_stale(&run, stale_after) => (Some(run), last),
        Some(run) => (None, Some(run)),
        None => (None, last),
    };
    let active_run = match &active {
        Some(run) => Some(status_of(state, run).await?),
        None => None,
    };
    let last_run = match &last {
        Some(run) => Some(status_of(state, run).await?),
        None => None,
    };
    let (client, allowed) = (setup_client(state).await?, setup_command_allowed(state));
    Ok(json!({
        "signin_available": client.is_some(),
        "setup_command_allowed": allowed,
        "setup_client": client.as_ref().map(|(_, source, saved)| json!({
            "source": source.as_str(),
            "tenant_id": saved.as_ref().map(|saved| saved.tenant_id.as_str()),
            "registered_at": saved.as_ref().and_then(|saved| rfc3339(saved.registered_at)),
            "redirect_uris": saved.as_ref().map_or(&[][..], |saved| saved.redirect_uris.as_slice()),
        })),
        "active_run": active_run,
        "last_run": last_run,
    }))
}

/// Where the setup client id in use comes from (D103).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupClientSource {
    /// `SHARECRAFT_GRAPH_SETUP_CLIENT_ID` names it.
    Environment,
    /// The `graph_setup_client` setting a setup command saved.
    Saved,
    /// [`DEFAULT_SETUP_CLIENT_ID`].
    BuiltIn,
}

impl SetupClientSource {
    /// The word the settings answer uses.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SetupClientSource::Environment => "environment",
            SetupClientSource::Saved => "saved",
            SetupClientSource::BuiltIn => "built_in",
        }
    }
}

/// The setup client in use: its id, where it came from, and the saved setting when that is it.
pub(crate) type SetupClientChoice = (String, SetupClientSource, Option<SetupClient>);

/// D103 without the database: the environment's GUID wins, `off` hides everything, else the saved
/// setting, else the built-in id.
pub(crate) fn choose_setup_client(
    setting: &SetupClientSetting,
    saved: Option<SetupClient>,
    built_in: Option<&str>,
) -> Option<SetupClientChoice> {
    match setting {
        SetupClientSetting::Fixed(id) => Some((id.clone(), SetupClientSource::Environment, None)),
        SetupClientSetting::Off => None,
        SetupClientSetting::Unset => match saved {
            Some(saved) => Some((
                saved.client_id.clone(),
                SetupClientSource::Saved,
                Some(saved),
            )),
            None => built_in.map(|id| (id.to_owned(), SetupClientSource::BuiltIn, None)),
        },
    }
}

/// The setup client to use now, read on every call so a saved id needs no restart (D103).
/// `None` when the sign-in is not available.
pub(crate) async fn setup_client(state: &AppState) -> Result<Option<SetupClientChoice>, ApiError> {
    let setting = &state.config().graph_setup_client;
    let saved = match setting {
        SetupClientSetting::Unset => state
            .db()
            .saved_setup_client()
            .await
            .map_err(|e| ApiError::unavailable(&e))?,
        _ => None,
    };
    Ok(choose_setup_client(setting, saved, DEFAULT_SETUP_CLIENT_ID))
}

/// Whether a setup command may be made: only while the environment says nothing (D104).
pub(crate) fn setup_command_allowed(state: &AppState) -> bool {
    command_allowed_by(&state.config().graph_setup_client)
}

fn command_allowed_by(setting: &SetupClientSetting) -> bool {
    matches!(setting, SetupClientSetting::Unset)
}

/// `POST /api/settings/microsoft365/tenants/{id}/check`: asks for the app's own token again, as
/// when the connection was saved, for administrators; `404` when there is no such connection.
/// Answers `{ok, message}`. When it works, the connection no longer waits for Microsoft.
pub(crate) async fn check_connection(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let db = state.db();
    let tenant = db
        .graph_tenant(id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let secret = state
        .secret_store()
        .get(db, tenant.secret, &secret_context(id))
        .await
        .map_err(|e| ApiError::secret(&e))?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| ApiError::TenantSignInFailed(SECRET_UNREADABLE.to_owned()))?;
    let bases = graph_bases(&state)?;
    let client = http_client().map_err(|_| ApiError::Unavailable)?;
    let tokens = AppTokens::new(
        &bases,
        &tenant.tenant_id,
        &tenant.client_id,
        Secret::new(secret),
    );
    let answer = match tokens.token(&client, true).await {
        Ok(_) => {
            db.set_graph_check_pending(id, false)
                .await
                .map_err(|e| ApiError::unavailable(&e))?;
            state.graphs().forget(id);
            json!({ "ok": true, "message": PROVED })
        }
        Err(GraphError::Unauthorized) => json!({ "ok": false, "message": NOT_ACCEPTED }),
        Err(_) => json!({ "ok": false, "message": NO_ANSWER }),
    };
    Ok(Json(answer))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ENV_ID: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
    const BUILT_IN: &str = "11111111-1111-4111-8111-111111111111";

    fn saved() -> SetupClient {
        SetupClient {
            client_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            tenant_id: "33333333-3333-4333-8333-333333333333".to_owned(),
            registered_at: OffsetDateTime::now_utc(),
            redirect_uris: Vec::new(),
        }
    }

    #[test]
    fn env_guid_wins_over_saved() {
        let chosen = choose_setup_client(
            &SetupClientSetting::Fixed(ENV_ID.to_owned()),
            Some(saved()),
            Some(BUILT_IN),
        )
        .unwrap();
        assert_eq!(chosen.0, ENV_ID);
        assert_eq!(chosen.1, SetupClientSource::Environment);
    }

    #[test]
    fn env_off_hides_even_when_saved() {
        assert!(
            choose_setup_client(&SetupClientSetting::Off, Some(saved()), Some(BUILT_IN)).is_none()
        );
    }

    #[test]
    fn saved_is_used_when_env_unset() {
        let chosen =
            choose_setup_client(&SetupClientSetting::Unset, Some(saved()), Some(BUILT_IN)).unwrap();
        assert_eq!(chosen.0, saved().client_id);
        assert_eq!(chosen.1, SetupClientSource::Saved);
        assert!(chosen.2.is_some());
    }

    #[test]
    fn built_in_used_when_nothing_saved() {
        let chosen = choose_setup_client(&SetupClientSetting::Unset, None, Some(BUILT_IN)).unwrap();
        assert_eq!(chosen.0, BUILT_IN);
        assert_eq!(chosen.1, SetupClientSource::BuiltIn);
        assert!(choose_setup_client(&SetupClientSetting::Unset, None, None).is_none());
    }

    #[test]
    fn command_allowed_only_when_env_unset() {
        assert!(command_allowed_by(&SetupClientSetting::Unset));
        assert!(!command_allowed_by(&SetupClientSetting::Off));
        assert!(!command_allowed_by(&SetupClientSetting::Fixed(
            ENV_ID.to_owned()
        )));
    }

    #[test]
    fn every_sign_in_failure_has_the_same_word_here() {
        for failure in [
            SigninFailure::Declined,
            SigninFailure::Expired,
            SigninFailure::ConditionalAccess,
            SigninFailure::NeedsConsent,
            SigninFailure::UnverifiedBlocked,
            SigninFailure::AppMissing,
            SigninFailure::PersonalAccount,
            SigninFailure::WrongOrganisation,
            SigninFailure::Cancelled,
            SigninFailure::Offline,
            SigninFailure::Other,
        ] {
            assert_eq!(Reason::from(failure).as_str(), failure.reason());
        }
    }

    #[test]
    fn reason_words_are_snake_case_and_distinct() {
        let all = [
            Reason::Declined,
            Reason::Expired,
            Reason::ConditionalAccess,
            Reason::Consent,
            Reason::Unverified,
            Reason::AppMissing,
            Reason::PersonalAccount,
            Reason::WrongOrganisation,
            Reason::Cancelled,
            Reason::Offline,
            Reason::Other,
            Reason::NotAdministrator,
            Reason::Throttled,
            Reason::AppDeleted,
            Reason::NoSitesSelected,
            Reason::PolicyRefused,
            Reason::StoreUnavailable,
            Reason::SecretLeft,
            Reason::ConnectionNotSaved,
            Reason::SiteNotFound,
            Reason::SignInLost,
            Reason::Refused,
            Reason::Unexpected,
            Reason::Stopped,
            Reason::ConnectionRemoved,
            Reason::NotAccepted,
            Reason::SetUpByHand,
        ];
        let words: Vec<&str> = all.iter().map(|r| r.as_str()).collect();
        for word in &words {
            assert!(
                word.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{word}"
            );
        }
        let mut sorted = words.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), words.len());
    }

    #[test]
    fn joined_sentences_never_double_a_full_stop() {
        assert_eq!(
            join_sentences(&["One.", "Two", " Three. "]),
            "One. Two. Three."
        );
        let message = join_sentences(&[
            "Microsoft 365 did not let this account look up Microsoft Graph in the directory",
            LOOK_UP.roles,
            "Nothing more was changed",
        ]);
        assert!(!message.contains(".."), "{message}");
        assert!(message.contains(LOOK_UP.roles), "{message}");
        assert!(message.ends_with("Nothing more was changed."), "{message}");
    }

    #[test]
    fn a_lost_commit_answer_is_read_from_the_row() {
        let new = records::SecretId(Uuid::new_v4());
        let other = records::SecretId(Uuid::new_v4());
        assert_eq!(
            after_commit_error(Ok(Some(new)), new),
            AfterCommitError::Held
        );
        assert_eq!(
            after_commit_error(Ok(Some(other)), new),
            AfterCommitError::NotHeld
        );
        // A connection that is gone: the new secret goes, and the run says so.
        assert_eq!(after_commit_error(Ok(None), new), AfterCommitError::Removed);
        assert_eq!(
            after_commit_error(Err(()), new),
            AfterCommitError::Unreadable
        );
    }

    #[test]
    fn only_a_setup_that_stopped_offers_continue() {
        assert!(stopped_message(SigninPurpose::Setup, false).contains("Continue setup"));
        for purpose in [SigninPurpose::Grant, SigninPurpose::Renew] {
            for renewed in [false, true] {
                assert!(
                    !stopped_message(purpose, renewed).contains("Continue"),
                    "{purpose:?}"
                );
            }
        }
        assert!(stopped_message(SigninPurpose::Renew, true).contains("new secret is in use"));
    }

    #[test]
    fn months_are_added_to_the_end_of_a_short_month() {
        let date = |y, m: Month, d| Date::from_calendar_date(y, m, d).unwrap();
        assert_eq!(
            add_months(date(2026, Month::November, 27), 12),
            date(2027, Month::November, 27)
        );
        assert_eq!(
            add_months(date(2026, Month::November, 27), 6),
            date(2027, Month::May, 27)
        );
        assert_eq!(
            add_months(date(2028, Month::February, 29), 12),
            date(2029, Month::February, 28)
        );
        assert_eq!(
            add_months(date(2026, Month::August, 31), 6),
            date(2027, Month::February, 28)
        );
    }

    #[test]
    fn steps_are_marked_by_where_the_run_stands() {
        let keys = step_keys(SigninPurpose::Setup, true);
        let words = |state, at: &str| -> Vec<String> {
            steps_out(&keys, Some(at), state)
                .iter()
                .map(|s| s["state"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            words(SigninState::Working, "secret"),
            [
                "done", "done", "done", "current", "waiting", "waiting", "waiting"
            ]
        );
        assert_eq!(
            words(SigninState::Failed, "app"),
            [
                "done", "failed", "waiting", "waiting", "waiting", "waiting", "waiting"
            ]
        );
        assert_eq!(words(SigninState::Done, "check"), ["done"; 7]);
        assert_eq!(
            step_keys(SigninPurpose::Setup, false),
            [
                "signed_in",
                "app",
                "permission",
                "secret",
                "connection",
                "check"
            ]
        );
    }
}
