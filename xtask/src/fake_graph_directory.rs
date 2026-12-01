//! The fake Graph's sign-in and directory side: the device-code sign-in, delegated tokens, app
//! registrations, service principals, admin consent, client secrets, and site permissions, with
//! replication lag and faults on command. A child module of `fake_graph.rs`.
//!
//! ```text
//! POST /{tenant}/oauth2/v2.0/devicecode      a device code and a user code
//! POST /{tenant}/oauth2/v2.0/token           (device-code and authorization-code grants, in
//!                                            fake_graph.rs's endpoint)
//! GET  /{tenant}/oauth2/v2.0/authorize      302 to redirect_uri with a code (PKCE S256) or an error
//! GET  /v1.0/servicePrincipals(appId='..')   Graph's (with appRoles) or a new app's
//! POST /v1.0/servicePrincipals               201, or 409 when it exists
//! GET  /v1.0/servicePrincipals/{id}/appRoleAssignments
//! POST /v1.0/servicePrincipals/{graph}/appRoleAssignedTo
//! PATCH /v1.0/applications(uniqueName='..')  with Prefer: create-if-missing, 201 or 204, or 400
//!                                            when a deleted app holds the name
//! GET  /v1.0/directory/deletedItems/microsoft.graph.application
//! POST /v1.0/directory/deletedItems/{id}/restore
//! GET  /v1.0/applications(uniqueName='..') | (appId='..') | /{id} | ?$filter=displayName eq '..'
//! POST /v1.0/applications/{id}/addPassword | removePassword
//! GET  /v1.0/sites/{host}:/sites/{name} | /sites/{host}          with a delegated token
//! GET | POST /v1.0/sites/{id}/permissions
//! PATCH /v1.0/sites/{id}/permissions/{perm}  a grant's role; the drives' write checks read it
//! ```
//!
//! Directory and permission calls take only delegated tokens, and drive and item reads and
//! writes only app tokens; the site lookup takes both. The request log holds a method, a path and a status only,
//! as the rest of the fake does. Every id, code and secret here is made up.

use std::cell::Cell;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Context, FakeGraph, Request, Response, State, Token, TokenKind, denied, parse_form, random_hex,
    rfc3339,
};

/// Microsoft Graph's own application id.
const GRAPH_APP_ID: &str = "00000003-0000-0000-c000-000000000000";
/// Its service principal's object id in the fake tenant.
const GRAPH_SP_ID: &str = "6f1c0a52-8d3e-4b7a-9c21-5e0f7a4b3d18";
/// The `Sites.Selected` application role id.
const SITES_SELECTED_ID: &str = "883ea226-0bf2-4a8f-9f9d-92c9162a727d";
/// The `Sites.Read.All` application role id.
const SITES_READ_ALL_ID: &str = "332a536c-c7ef-4017-ab91-336970924f0d";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// The letters of a user code (no vowels, so no words).
const USER_CODE_LETTERS: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";
const DAY: i64 = 86_400;

// ---- what tests and the command see ----------------------------------------------------------

/// A directory role of the person who signs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum Role {
    GlobalAdmin,
    PrivilegedRoleAdmin,
    CloudAppAdmin,
    AppAdmin,
    SharePointAdmin,
}

/// Who approves a device code.
#[derive(Clone, Debug)]
pub struct Admin {
    /// The directory (tenant) id in the ID token.
    pub tid: String,
    /// The account name (`preferred_username`).
    pub name: String,
    pub roles: Vec<Role>,
    /// The names of the sites the person belongs to (`"*"`: every site).
    pub sites: Vec<String>,
}

/// How long a new object, secret or grant is not yet known everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lag {
    /// For this many requests that meet it.
    Requests(u32),
    /// For this long after it is made.
    For(Duration),
    /// Without an end.
    Forever,
}

/// What a lag applies to, for everything made from then on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LagOf {
    /// New apps and service principals answer 404.
    NewObjects,
    /// A new secret is refused (401) at the token endpoint.
    NewSecret,
    /// A new site grant answers 403 to the app's reads.
    SiteGrant,
}

/// A step a fault can be set on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirStep {
    /// `GET /servicePrincipals(appId=<Graph's>)`.
    GraphSp,
    /// `PATCH /applications(uniqueName=..)`.
    UpsertApp,
    /// Every `GET` of an application.
    GetApp,
    /// `GET` and `POST` of a new app's service principal.
    ServicePrincipal,
    /// `appRoleAssignments` and `appRoleAssignedTo`.
    Assign,
    AddPassword,
    RemovePassword,
    /// The site lookup with a delegated token.
    Site,
    /// `GET /sites/{id}/permissions`.
    SitePermissions,
    /// `POST /sites/{id}/permissions`.
    GrantSite,
}

/// An app registration as the fake holds it.
#[derive(Clone, Debug)]
pub struct FakeApp {
    pub object_id: String,
    pub app_id: String,
    pub unique_name: Option<String>,
    pub display_name: String,
    /// `signInAudience` is `AzureADMyOrg`.
    pub single_tenant: bool,
    /// The application roles it asks for (`requiredResourceAccess`).
    pub role_ids: Vec<String>,
    /// Key id, name and end date of each client secret.
    pub passwords: Vec<(String, String, String)>,
    /// Admin consent for `Sites.Selected` has been given.
    pub sites_selected: bool,
    /// `publicClient.redirectUris`, replaced as a whole by a PATCH that carries them.
    pub redirect_uris: Vec<String>,
    /// In deleted items.
    pub deleted: bool,
}

// ---- state -------------------------------------------------------------------------------------

/// A delegated token's holder.
#[derive(Clone)]
pub(super) struct Delegated {
    admin: Admin,
    scopes: Vec<String>,
}

impl Delegated {
    fn has_scope(&self, any: &[&str]) -> bool {
        self.scopes
            .iter()
            .any(|have| any.iter().any(|want| have.eq_ignore_ascii_case(want)))
    }

    fn has_role(&self, any: &[Role]) -> bool {
        self.admin.roles.iter().any(|r| any.contains(r))
    }

    fn member_of(&self, site: &str) -> bool {
        self.admin
            .sites
            .iter()
            .any(|s| s == "*" || s.eq_ignore_ascii_case(site))
    }
}

/// A thing that is not known everywhere yet.
#[derive(Clone)]
pub(super) struct Lagging {
    requests: Cell<u32>,
    until: Option<Instant>,
    forever: bool,
}

impl Lagging {
    fn new(lag: Option<Lag>) -> Lagging {
        let mut lagging = Lagging {
            requests: Cell::new(0),
            until: None,
            forever: false,
        };
        match lag {
            Some(Lag::Requests(n)) => lagging.requests.set(n),
            Some(Lag::For(time)) => lagging.until = Some(Instant::now() + time),
            Some(Lag::Forever) => lagging.forever = true,
            None => {}
        }
        lagging
    }

    /// Whether this request meets the lag (and so is refused).
    fn blocks(&self) -> bool {
        if self.forever || self.until.is_some_and(|end| Instant::now() < end) {
            return true;
        }
        let left = self.requests.get();
        if left > 0 {
            self.requests.set(left - 1);
            return true;
        }
        false
    }
}

/// An application's permission on a site.
#[derive(Clone)]
pub(super) struct Grant {
    pub(super) app_id: String,
    pub(super) role: String,
    lag: Lagging,
}

impl Grant {
    pub(super) fn now(app_id: &str) -> Grant {
        Grant {
            app_id: app_id.to_owned(),
            role: "read".to_owned(),
            lag: Lagging::new(None),
        }
    }

    /// Whether this grant lets the application in, counting the request if it is still lagging.
    pub(super) fn lets_in(&self, app_id: &str) -> bool {
        self.app_id == app_id && !self.lag.blocks()
    }
}

struct SecretRec {
    key_id: String,
    secret: String,
    lag: Lagging,
}

struct AppRec {
    app: FakeApp,
    secrets: Vec<SecretRec>,
    sp_id: Option<String>,
    /// Assignment id and role id.
    assignments: Vec<(String, String)>,
    app_lag: Lagging,
    sp_lag: Lagging,
}

enum DeviceState {
    Pending,
    SlowDown,
    Approved(Admin),
    Declined,
    Expired,
    Refused(Vec<u64>),
    /// A token was issued; a code works once.
    Used,
}

/// What `GET /{tenant}/oauth2/v2.0/authorize` was asked. No code or verifier is kept here, only
/// what the browser sent.
#[derive(Clone, Debug, Default)]
pub struct AuthorizeRequest {
    pub tenant: String,
    pub client_id: String,
    pub response_type: String,
    pub redirect_uri: String,
    pub scope: String,
    pub state: String,
    pub nonce: String,
    pub code_challenge: String,
    pub code_challenge_method: String,
    pub prompt: String,
}

/// An authorization code the browser flow issued.
struct AuthCode {
    code: String,
    challenge: String,
    redirect_uri: String,
    nonce: String,
    scope: String,
    admin: Admin,
    used: bool,
}

struct Device {
    device_code: String,
    user_code: String,
    scope: String,
    created: Instant,
    state: DeviceState,
    polls: u32,
}

impl Device {
    fn waiting(&self) -> bool {
        matches!(self.state, DeviceState::Pending | DeviceState::SlowDown)
    }
}

pub(super) struct Dir {
    devices: Vec<Device>,
    codes: Vec<AuthCode>,
    authorize_log: Vec<AuthorizeRequest>,
    /// The next authorize answers that refuse: a code and how many are left.
    authorize_refusals: Option<(u64, u32)>,
    /// Who the browser sign-in approves as; the fake tenant's administrator when unset.
    authorize_admin: Option<Admin>,
    scopes_asked: Vec<String>,
    polls: u64,
    expires_in: u64,
    interval: u64,
    approve_after: Option<u32>,
    /// Send a refresh token even when `offline_access` was not asked for.
    refresh_anyway: bool,
    apps: Vec<AppRec>,
    sites_selected_id: String,
    longest_secret_days: Option<u32>,
    lag_objects: Option<Lag>,
    lag_secret: Option<Lag>,
    lag_grant: Option<Lag>,
    faults: Vec<(DirStep, u16, u32)>,
    issued: Vec<String>,
    /// How many more device-code requests answer `AADSTS700016` (the app is not known yet).
    app_missing: u32,
}

impl Dir {
    pub(super) fn new() -> Dir {
        Dir {
            devices: Vec::new(),
            codes: Vec::new(),
            authorize_log: Vec::new(),
            authorize_refusals: None,
            authorize_admin: None,
            scopes_asked: Vec::new(),
            polls: 0,
            expires_in: 900,
            interval: 5,
            approve_after: None,
            refresh_anyway: false,
            apps: Vec::new(),
            sites_selected_id: SITES_SELECTED_ID.to_owned(),
            longest_secret_days: None,
            lag_objects: None,
            lag_secret: None,
            lag_grant: None,
            faults: Vec::new(),
            issued: Vec::new(),
            app_missing: 0,
        }
    }

    /// The fake tenant's administrator for `--approve-after`.
    fn default_admin(host: &str, tenant: &str) -> Admin {
        let name = host.strip_suffix(".sharepoint.com").unwrap_or(host);
        Admin {
            tid: tenant.to_owned(),
            name: format!("admin@{name}.onmicrosoft.com"),
            roles: vec![Role::GlobalAdmin],
            sites: vec!["*".to_owned()],
        }
    }

    fn consented(&self, rec: &AppRec) -> bool {
        rec.assignments
            .iter()
            .any(|(_, role)| *role == self.sites_selected_id)
    }
}

// ---- the methods tests call ----------------------------------------------------------------------

impl FakeGraph {
    /// How long a device code lasts, and the seconds between polls it asks for.
    pub fn set_device_timing(&self, expires_in: u64, interval: u64) {
        let mut st = self.state();
        st.dir.expires_in = expires_in;
        st.dir.interval = interval;
    }

    /// The user code of the latest device code asked for.
    #[must_use]
    pub fn last_user_code(&self) -> Option<String> {
        self.state().dir.devices.last().map(|d| d.user_code.clone())
    }

    /// Approves a device code that is still waiting, as `admin`; false when there is none.
    pub fn approve_device(&self, user_code: &str, admin: Admin) -> bool {
        self.settle(user_code, DeviceState::Approved(admin))
    }

    /// The person declined: the next poll answers `authorization_declined`.
    pub fn decline_device(&self, user_code: &str) -> bool {
        self.settle(user_code, DeviceState::Declined)
    }

    /// The code ran out: the next poll answers `expired_token`.
    pub fn expire_device(&self, user_code: &str) -> bool {
        self.settle(user_code, DeviceState::Expired)
    }

    /// The next poll answers `slow_down`, and the one after is pending again.
    pub fn slow_down_device(&self, user_code: &str) -> bool {
        self.settle(user_code, DeviceState::SlowDown)
    }

    /// The next polls answer a failure with these `error_codes` (AADSTS numbers).
    pub fn refuse_device(&self, user_code: &str, codes: &[u64]) -> bool {
        self.settle(user_code, DeviceState::Refused(codes.to_vec()))
    }

    fn settle(&self, user_code: &str, state: DeviceState) -> bool {
        let mut st = self.state();
        match st
            .dir
            .devices
            .iter_mut()
            .find(|d| d.user_code.eq_ignore_ascii_case(user_code) && d.waiting())
        {
            Some(device) => {
                device.state = state;
                true
            }
            None => false,
        }
    }

    /// Every `scope` string the device-code endpoint was asked for.
    #[must_use]
    pub fn scopes_asked(&self) -> Vec<String> {
        self.state().dir.scopes_asked.clone()
    }

    /// The next `times` device-code requests answer `AADSTS700016`, as Microsoft does for a new
    /// app registration that is not published yet; then codes are given again.
    pub fn refuse_device_codes_as_app_missing(&self, times: u32) {
        self.state().dir.app_missing = times;
    }

    /// How many device codes have been asked for.
    #[must_use]
    pub fn device_codes(&self) -> usize {
        self.state().dir.devices.len()
    }

    /// How many device-code token requests have been made.
    #[must_use]
    pub fn polls(&self) -> u64 {
        self.state().dir.polls
    }

    /// With `Some(n)`, every device code is approved at its nth poll, as a Global Administrator
    /// of the fake tenant who belongs to every site (for browser checks).
    pub fn set_approve_after(&self, polls: Option<u32>) {
        self.state().dir.approve_after = polls;
    }

    /// With `true`, every device-code token answer carries a refresh token, whether or not
    /// `offline_access` was asked for (a real service may do this; the client must drop it).
    pub fn set_send_refresh_token_anyway(&self, on: bool) {
        self.state().dir.refresh_anyway = on;
    }

    /// Every app registration, deleted ones included.
    #[must_use]
    pub fn apps(&self) -> Vec<FakeApp> {
        let st = self.state();
        st.dir
            .apps
            .iter()
            .map(|rec| FakeApp {
                sites_selected: st.dir.consented(rec),
                ..rec.app.clone()
            })
            .collect()
    }

    /// Adds an app as a person would in the admin centre: no unique name, no service principal.
    /// Returns its object id and app id.
    pub fn add_app_by_hand(&self, display_name: &str) -> (String, String) {
        let mut st = self.state();
        let (object_id, app_id) = (guid(), guid());
        st.dir.apps.push(AppRec {
            app: FakeApp {
                object_id: object_id.clone(),
                app_id: app_id.clone(),
                unique_name: None,
                display_name: display_name.to_owned(),
                single_tenant: true,
                role_ids: Vec::new(),
                passwords: Vec::new(),
                sites_selected: false,
                redirect_uris: Vec::new(),
                deleted: false,
            },
            secrets: Vec::new(),
            sp_id: None,
            assignments: Vec::new(),
            app_lag: Lagging::new(None),
            sp_lag: Lagging::new(None),
        });
        (object_id, app_id)
    }

    /// Gives the app a secret made by hand, with this value; returns its key id.
    pub fn add_password_by_hand(&self, object_id: &str, secret: &str) -> Option<String> {
        let mut st = self.state();
        let rec = st
            .dir
            .apps
            .iter_mut()
            .find(|a| a.app.object_id == object_id && !a.app.deleted)?;
        let key_id = guid();
        rec.secrets.push(SecretRec {
            key_id: key_id.clone(),
            secret: secret.to_owned(),
            lag: Lagging::new(None),
        });
        rec.app.passwords.push((
            key_id.clone(),
            "made by hand".to_owned(),
            rfc3339(now_secs() + 365 * DAY),
        ));
        Some(key_id)
    }

    /// Moves the app to deleted items: it no longer signs in, and its unique name is taken.
    pub fn delete_app(&self, object_id: &str) -> bool {
        let mut st = self.state();
        match st
            .dir
            .apps
            .iter_mut()
            .find(|a| a.app.object_id == object_id && !a.app.deleted)
        {
            Some(rec) => {
                rec.app.deleted = true;
                true
            }
            None => false,
        }
    }

    /// The longest secret lifetime, in days, that `addPassword` accepts (`None`: no limit).
    pub fn set_longest_secret_days(&self, days: Option<u32>) {
        self.state().dir.longest_secret_days = days;
    }

    /// The id Graph's service principal offers for the `Sites.Selected` role.
    pub fn set_sites_selected_id(&self, id: &str) {
        self.state().dir.sites_selected_id = id.to_owned();
    }

    /// Makes what is made from now on slow to be known everywhere.
    pub fn lag(&self, of: LagOf, lag: Lag) {
        let mut st = self.state();
        let slot = match of {
            LagOf::NewObjects => &mut st.dir.lag_objects,
            LagOf::NewSecret => &mut st.dir.lag_secret,
            LagOf::SiteGrant => &mut st.dir.lag_grant,
        };
        *slot = Some(lag);
    }

    /// The next `times` calls at `step` answer `status`.
    pub fn fail_directory(&self, step: DirStep, status: u16, times: u32) {
        self.state().dir.faults.push((step, status, times));
    }

    /// The applications granted on a site: app id and role.
    #[must_use]
    pub fn site_grants(&self, site: &str) -> Vec<(String, String)> {
        self.state()
            .sites
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(site))
            .map(|s| {
                s.grants
                    .iter()
                    .map(|g| (g.app_id.clone(), g.role.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Who the browser sign-in approves as. Without a call, the fake tenant's Global
    /// Administrator, as `--approve-after` does for the device code.
    pub fn set_authorize_admin(&self, admin: Admin) {
        self.state().dir.authorize_admin = Some(admin);
    }

    /// The next `times` authorize requests redirect back with `error=access_denied` and an
    /// `AADSTS{code}` description, as Microsoft does when a policy blocks the sign-in.
    pub fn refuse_authorize(&self, code: u64, times: u32) {
        self.state().dir.authorize_refusals = Some((code, times));
    }

    /// What every authorize request asked, in order.
    #[must_use]
    pub fn authorize_requests(&self) -> Vec<AuthorizeRequest> {
        self.state().dir.authorize_log.clone()
    }

    /// Every device code (not the user code) the fake has issued. For scans for leaks only.
    #[must_use]
    pub fn device_codes_issued(&self) -> Vec<String> {
        self.state()
            .dir
            .devices
            .iter()
            .map(|d| d.device_code.clone())
            .collect()
    }

    /// Every delegated access token the fake has issued and still holds. For scans for leaks
    /// only.
    #[must_use]
    pub fn delegated_tokens_issued(&self) -> Vec<String> {
        self.state()
            .tokens
            .iter()
            .filter(|(_, token)| matches!(token.kind, TokenKind::Delegated(_)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Every client secret `addPassword` has answered. For scans for leaks only.
    #[must_use]
    pub fn secrets_issued(&self) -> Vec<String> {
        self.state().dir.issued.clone()
    }
}

// ---- small helpers -------------------------------------------------------------------------------

/// A made-up GUID.
fn guid() -> String {
    let hex = format!("{}{}", random_hex(), random_hex());
    let part = |from: usize, to: usize| hex.get(from..to).unwrap_or("0000").to_owned();
    format!(
        "{}-{}-4{}-8{}-{}",
        part(0, 8),
        part(8, 12),
        part(13, 16),
        part(17, 20),
        part(20, 32)
    )
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// Seconds since the Unix epoch of `2027-11-27T00:00:00Z` (fractions and offsets are ignored).
fn parse_rfc3339(text: &str) -> Option<i64> {
    let num = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * DAY + hour * 3600 + minute * 60 + second)
}

static NULL: Value = Value::Null;

/// The value at a path of keys in a JSON document, or null.
fn get<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    path.iter()
        .fold(value, |at, key| at.get(*key).unwrap_or(&NULL))
}

fn body_json(req: &Request) -> Value {
    serde_json::from_slice(&req.body).unwrap_or(Value::Null)
}

fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    Response::json(
        status,
        &json!({"error": error, "error_description": description}),
    )
}

fn no_content() -> Response {
    Response::new(204, "application/json", Vec::new())
}

fn not_found(what: &str) -> Response {
    Response::error(404, "Request_ResourceNotFound", what)
}

/// `servicePrincipals(appId='x')` with `prefix` `servicePrincipals(appId='` gives `x`.
fn quoted<'a>(segment: &'a str, prefix: &str) -> Option<&'a str> {
    segment.strip_prefix(prefix)?.strip_suffix("')")
}

/// The scope without its resource: `https://graph.microsoft.com/Sites.Selected` and
/// `Sites.Selected` are the same.
fn scope_name(scope: &str) -> &str {
    scope.rsplit('/').next().unwrap_or(scope)
}

fn tenant_ok(st: &State, tenant: &str) -> bool {
    ["organizations", "common"]
        .iter()
        .any(|t| tenant.eq_ignore_ascii_case(t))
        || tenant.eq_ignore_ascii_case(&st.config.tenant_id)
}

/// The next fault set for `step`, as a response.
fn fault(st: &mut State, step: DirStep) -> Option<Response> {
    let entry = st
        .dir
        .faults
        .iter_mut()
        .find(|(s, _, left)| *s == step && *left > 0)?;
    entry.2 -= 1;
    let answer = Response::error(entry.1, "fakeFault", "A fault the test asked for.");
    // A throttled call says how long to wait: more than ShareCraft is willing to, so the step
    // ends at once instead of the test waiting.
    Some(if entry.1 == 429 {
        answer.with("Retry-After", "120")
    } else {
        answer
    })
}

// ---- device code ----------------------------------------------------------------------------------

fn user_code(st: &State) -> String {
    loop {
        let mut word = u64::from_str_radix(&random_hex(), 16).unwrap_or(0);
        let mut code = String::new();
        for at in 0..8 {
            if at == 4 {
                code.push('-');
            }
            let letter = usize::try_from(word % 20)
                .ok()
                .and_then(|i| USER_CODE_LETTERS.get(i))
                .copied()
                .unwrap_or(b'X');
            code.push(char::from(letter));
            word /= 20;
        }
        if !st.dir.devices.iter().any(|d| d.user_code == code) {
            return code;
        }
    }
}

/// `POST /{tenant}/oauth2/v2.0/devicecode`.
pub(super) fn device_code(st: &mut State, cx: &Context, req: &Request, tenant: &str) -> Response {
    if !tenant_ok(st, tenant) {
        return oauth_error(
            400,
            "invalid_request",
            "AADSTS90002: Tenant not found in this directory.",
        );
    }
    if st.dir.app_missing > 0 {
        st.dir.app_missing -= 1;
        return Response::json(
            400,
            &json!({
                "error": "unauthorized_client",
                "error_description": "AADSTS700016: Application not found in the directory.",
                "error_codes": [700_016],
            }),
        );
    }
    let form = parse_form(&String::from_utf8_lossy(&req.body));
    let scope = form
        .iter()
        .find(|(n, _)| n == "scope")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    st.dir.scopes_asked.push(scope.clone());
    let device_code = format!("fake-device-code-{}", random_hex());
    let user_code = user_code(st);
    let (expires_in, interval) = (st.dir.expires_in, st.dir.interval);
    let verification_uri = format!("{}/device", cx.graph_base);
    st.dir.devices.push(Device {
        device_code: device_code.clone(),
        user_code: user_code.clone(),
        scope,
        created: Instant::now(),
        state: DeviceState::Pending,
        polls: 0,
    });
    Response::json(
        200,
        &json!({
            "device_code": device_code,
            "user_code": user_code,
            "verification_uri": verification_uri,
            "expires_in": expires_in,
            "interval": interval,
            "message": format!(
                "To sign in, use a web browser to open the page {verification_uri} and enter \
                 the code {user_code} to authenticate."
            ),
        }),
    )
}

/// A delegated token answer for `admin`: the same JSON for every grant. `nonce` goes into the ID
/// token when the sign-in carried one.
fn issue_delegated(st: &mut State, admin: Admin, scope: String, nonce: Option<String>) -> Response {
    let scopes: Vec<String> = scope
        .split_whitespace()
        .map(|s| scope_name(s).to_owned())
        .collect();
    let offline = st.dir.refresh_anyway || scopes.iter().any(|s| s == "offline_access");
    st.counter += 1;
    let access = format!("fake-delegated-{}-{}", st.counter, random_hex());
    let lifetime = st.config.token_lifetime;
    let mut claims = json!({"tid": admin.tid, "preferred_username": admin.name});
    if let (Some(nonce), Value::Object(map)) = (nonce, &mut claims) {
        map.insert("nonce".to_owned(), Value::String(nonce));
    }
    let id_token = format!(
        "{}.{}.",
        base64url(br#"{"alg":"none","typ":"JWT"}"#),
        base64url(claims.to_string().as_bytes())
    );
    st.tokens.insert(
        access.clone(),
        Token {
            expires: Instant::now() + lifetime,
            kind: TokenKind::Delegated(Delegated { admin, scopes }),
        },
    );
    let mut answer = json!({
        "token_type": "Bearer",
        "scope": scope,
        "expires_in": lifetime.as_secs(),
        "ext_expires_in": lifetime.as_secs(),
        "access_token": access,
        "id_token": id_token,
    });
    if offline && let Value::Object(map) = &mut answer {
        map.insert(
            "refresh_token".to_owned(),
            Value::String(format!("fake-refresh-{}", random_hex())),
        );
    }
    Response::json(200, &answer)
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The device-code grant at the token endpoint.
pub(super) fn device_token(st: &mut State, form: &[(String, String)]) -> Response {
    st.dir.polls += 1;
    let code = form
        .iter()
        .find(|(n, _)| n == "device_code")
        .map_or("", |(_, v)| v.as_str());
    let (expires_in, approve_after) = (st.dir.expires_in, st.dir.approve_after);
    let default_admin = Dir::default_admin(&st.config.host, &st.config.tenant_id);
    let Some(device) = st.dir.devices.iter_mut().find(|d| d.device_code == code) else {
        return oauth_error(
            400,
            "bad_verification_code",
            "AADSTS70000: The device code is not known.",
        );
    };
    device.polls += 1;
    if device.waiting() && device.created.elapsed() >= Duration::from_secs(expires_in) {
        device.state = DeviceState::Expired;
    }
    if matches!(device.state, DeviceState::Pending)
        && approve_after.is_some_and(|n| device.polls >= n)
    {
        device.state = DeviceState::Approved(default_admin);
    }
    let admin = match &device.state {
        DeviceState::Pending => {
            return oauth_error(
                400,
                "authorization_pending",
                "AADSTS70016: Pending end-user authorization.",
            );
        }
        DeviceState::SlowDown => {
            device.state = DeviceState::Pending;
            return oauth_error(400, "slow_down", "AADSTS70016: Polling too fast.");
        }
        DeviceState::Declined => {
            return oauth_error(
                400,
                "authorization_declined",
                "AADSTS70001: The end user denied the request.",
            );
        }
        DeviceState::Expired => {
            return oauth_error(
                400,
                "expired_token",
                "AADSTS70019: The device code has expired.",
            );
        }
        DeviceState::Refused(codes) => {
            let numbers: Vec<String> = codes.iter().map(|c| format!("AADSTS{c}")).collect();
            return Response::json(
                400,
                &json!({
                    "error": "invalid_grant",
                    "error_description": format!("{}: The request was refused.", numbers.join(" ")),
                    "error_codes": codes,
                }),
            );
        }
        DeviceState::Used => {
            return oauth_error(
                400,
                "bad_verification_code",
                "AADSTS70000: The device code was already used.",
            );
        }
        DeviceState::Approved(admin) => admin.clone(),
    };
    device.state = DeviceState::Used;
    let scope = device.scope.clone();
    issue_delegated(st, admin, scope, None)
}

// ---- browser sign-in: authorization code with PKCE ----------------------------------------------

/// A query or form value, percent-encoded.
fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A `302` to `redirect` with `params` added to its query.
fn redirect_with(redirect: &str, params: &[(&str, &str)]) -> Response {
    let mut target = redirect.to_owned();
    for (at, (name, value)) in params.iter().enumerate() {
        let separator = if at == 0 && !redirect.contains('?') {
            '?'
        } else {
            '&'
        };
        target.push(separator);
        target.push_str(&format!("{name}={}", encode_component(value)));
    }
    Response::new(302, "text/plain", Vec::new())
        .with("Location", &target)
        .with("Cache-Control", "no-store")
}

/// `GET /{tenant}/oauth2/v2.0/authorize`: approves at once, as the configured administrator, by
/// redirecting to `redirect_uri` with a code and the state; or with `error` when told to refuse.
pub(super) fn authorize(st: &mut State, req: &Request, tenant: &str) -> Response {
    if !tenant_ok(st, tenant) {
        return oauth_error(
            400,
            "invalid_request",
            "AADSTS90002: Tenant not found in this directory.",
        );
    }
    let query = parse_form(req.query());
    let field = |name: &str| {
        query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let asked = AuthorizeRequest {
        tenant: tenant.to_owned(),
        client_id: field("client_id"),
        response_type: field("response_type"),
        redirect_uri: field("redirect_uri"),
        scope: field("scope"),
        state: field("state"),
        nonce: field("nonce"),
        code_challenge: field("code_challenge"),
        code_challenge_method: field("code_challenge_method"),
        prompt: field("prompt"),
    };
    st.dir.authorize_log.push(asked.clone());
    if asked.redirect_uri.is_empty() {
        return oauth_error(
            400,
            "invalid_request",
            "AADSTS900144: The request body must contain the parameter redirect_uri.",
        );
    }
    let invalid = |description: &str| {
        redirect_with(
            &asked.redirect_uri,
            &[
                ("error", "invalid_request"),
                ("error_description", description),
                ("state", &asked.state),
            ],
        )
    };
    if asked.client_id.is_empty() {
        return invalid("AADSTS900144: The request must contain the parameter client_id.");
    }
    if asked.response_type != "code" {
        return invalid("AADSTS70011: The response_type must be code.");
    }
    if asked.state.is_empty() {
        return invalid("The request must contain the parameter state.");
    }
    if asked.code_challenge.is_empty() || asked.code_challenge_method != "S256" {
        return invalid("AADSTS9000411: The request needs a code_challenge, with method S256.");
    }
    if let Some((code, left)) = st.dir.authorize_refusals.as_mut()
        && *left > 0
    {
        *left -= 1;
        let description = format!("AADSTS{code}: The sign-in was refused.");
        return redirect_with(
            &asked.redirect_uri,
            &[
                ("error", "access_denied"),
                ("error_description", &description),
                ("state", &asked.state),
            ],
        );
    }
    let admin = st
        .dir
        .authorize_admin
        .clone()
        .unwrap_or_else(|| Dir::default_admin(&st.config.host, &st.config.tenant_id));
    let code = format!("fake-auth-code-{}", random_hex());
    st.dir.codes.push(AuthCode {
        code: code.clone(),
        challenge: asked.code_challenge,
        redirect_uri: asked.redirect_uri.clone(),
        nonce: asked.nonce,
        scope: asked.scope,
        admin,
        used: false,
    });
    redirect_with(
        &asked.redirect_uri,
        &[("code", &code), ("state", &asked.state)],
    )
}

/// The `authorization_code` grant at the token endpoint: a code works once, the verifier must
/// hash to the challenge and the redirect must be the one the code was issued for.
pub(super) fn code_token(st: &mut State, form: &[(String, String)]) -> Response {
    let field = |name: &str| {
        form.iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let grant_error = |number: u64, description: &str| {
        Response::json(
            400,
            &json!({
                "error": "invalid_grant",
                "error_description": description,
                "error_codes": [number],
            }),
        )
    };
    let Some(entry) = st.dir.codes.iter_mut().find(|c| c.code == field("code")) else {
        return grant_error(70_000, "AADSTS70000: The authorization code is not known.");
    };
    if entry.used {
        return grant_error(
            54_005,
            "AADSTS54005: The authorization code was already redeemed.",
        );
    }
    if entry.redirect_uri != field("redirect_uri") {
        return grant_error(
            50_011,
            "AADSTS50011: The redirect_uri does not match the one in the request.",
        );
    }
    if base64url(&Sha256::digest(field("code_verifier").as_bytes())) != entry.challenge {
        return grant_error(
            501_481,
            "AADSTS501481: The code_verifier does not match the code_challenge.",
        );
    }
    entry.used = true;
    let (admin, scope) = (entry.admin.clone(), entry.scope.clone());
    let nonce = (!entry.nonce.is_empty()).then(|| entry.nonce.clone());
    issue_delegated(st, admin, scope, nonce)
}

/// Whether a client-credentials request from an app the fake knows is accepted: a live secret,
/// past its lag, and consent for `Sites.Selected`.
pub(super) fn app_may_sign_in(st: &mut State, app_id: &str, secret: &str) -> bool {
    let dir = &st.dir;
    let Some(rec) = dir
        .apps
        .iter()
        .find(|a| a.app.app_id == app_id && !a.app.deleted)
    else {
        return false;
    };
    if !dir.consented(rec) {
        return false;
    }
    rec.secrets
        .iter()
        .find(|s| s.secret == secret)
        .is_some_and(|s| !s.lag.blocks())
}

// ---- routing --------------------------------------------------------------------------------------

enum Route<'a> {
    SpByAppId(&'a str),
    SpCreate,
    Assignments(&'a str),
    Assign(&'a str),
    Upsert(&'a str),
    AppByName(&'a str),
    AppByAppId(&'a str),
    AppList,
    AppById(&'a str),
    DeletedApps,
    Restore(&'a str),
    AddPassword(&'a str),
    RemovePassword(&'a str),
    SiteLookup(&'a str, &'a str),
    Permissions(&'a str, bool),
    /// `PATCH /sites/{id}/permissions/{perm}`: a grant's role.
    PermissionRole(&'a str, &'a str),
}

fn route<'a>(method: &str, rest: &[&'a str]) -> Option<Route<'a>> {
    match (method, rest) {
        ("POST", ["servicePrincipals"]) => Some(Route::SpCreate),
        ("GET", ["servicePrincipals", id, "appRoleAssignments"]) => Some(Route::Assignments(id)),
        ("POST", ["servicePrincipals", id, "appRoleAssignedTo"]) => Some(Route::Assign(id)),
        ("GET", ["applications"]) => Some(Route::AppList),
        ("GET", ["applications", id]) => Some(Route::AppById(id)),
        ("GET", ["directory", "deletedItems", "microsoft.graph.application"]) => {
            Some(Route::DeletedApps)
        }
        ("POST", ["directory", "deletedItems", id, "restore"]) => Some(Route::Restore(id)),
        ("POST", ["applications", id, "addPassword"]) => Some(Route::AddPassword(id)),
        ("POST", ["applications", id, "removePassword"]) => Some(Route::RemovePassword(id)),
        ("GET", ["sites", host, "sites", name]) if host.ends_with(':') => Some(Route::SiteLookup(
            (*host).trim_end_matches(':'),
            (*name).trim_end_matches(':'),
        )),
        ("GET", ["sites", host]) if !host.ends_with(':') => Some(Route::SiteLookup(host, "")),
        ("GET", ["sites", id, "permissions"]) => Some(Route::Permissions(id, false)),
        ("POST", ["sites", id, "permissions"]) => Some(Route::Permissions(id, true)),
        ("PATCH", ["sites", id, "permissions", perm]) => Some(Route::PermissionRole(id, perm)),
        ("GET", [one]) => quoted(one, "servicePrincipals(appId='")
            .map(Route::SpByAppId)
            .or_else(|| quoted(one, "applications(uniqueName='").map(Route::AppByName))
            .or_else(|| quoted(one, "applications(appId='").map(Route::AppByAppId)),
        ("PATCH", [one]) => quoted(one, "applications(uniqueName='").map(Route::Upsert),
        _ => None,
    }
}

/// The directory and site-permission routes. `None` for a request that is not one of them, and
/// for the site lookup by an app, which is today's read of its own site.
pub(super) fn serve(
    st: &mut State,
    req: &Request,
    rest: &[&str],
    kind: &TokenKind,
) -> Option<Response> {
    let route = route(&req.method, rest)?;
    let who = match kind {
        TokenKind::Delegated(who) => who,
        TokenKind::App(_) => {
            return if matches!(route, Route::SiteLookup(..)) {
                None
            } else {
                Some(denied())
            };
        }
    };
    Some(match route {
        Route::SpByAppId(app_id) => sp_by_app_id(st, who, app_id),
        Route::SpCreate => sp_create(st, req, who),
        Route::Assignments(id) => assignments(st, who, id),
        Route::Assign(id) => assign(st, req, who, id),
        Route::Upsert(name) => upsert(st, req, who, name),
        Route::AppByName(name) => app_get(st, who, |a| a.unique_name.as_deref() == Some(name)),
        Route::AppByAppId(id) => app_get(st, who, |a| a.app_id == id),
        Route::AppById(id) => app_get(st, who, |a| a.object_id == id),
        Route::AppList => app_list(st, req, who),
        Route::DeletedApps => deleted_list(st, who),
        Route::Restore(id) => restore(st, req, who, id),
        Route::AddPassword(id) => add_password(st, req, who, id),
        Route::RemovePassword(id) => remove_password(st, req, who, id),
        Route::SiteLookup(host, name) => site_lookup(st, who, host, name),
        Route::Permissions(id, false) => permissions_get(st, who, id),
        Route::Permissions(id, true) => permissions_post(st, req, who, id),
        Route::PermissionRole(id, perm) => permission_patch(st, req, who, id, perm),
    })
}

const APP_ADMINS: &[Role] = &[Role::GlobalAdmin, Role::CloudAppAdmin, Role::AppAdmin];
const APP_SCOPE: &[&str] = &["Application.ReadWrite.All"];
const SITE_SCOPE: &[&str] = &["Sites.FullControl.All"];

fn allowed(who: &Delegated, scopes: &[&str], roles: &[Role]) -> bool {
    who.has_scope(scopes) && (roles.is_empty() || who.has_role(roles))
}

// ---- service principals ---------------------------------------------------------------------------

fn sp_by_app_id(st: &mut State, who: &Delegated, app_id: &str) -> Response {
    // Reading needs the scope only, as in Graph; creating a service principal checks roles.
    if !allowed(who, APP_SCOPE, &[]) {
        return denied();
    }
    let graph = app_id == GRAPH_APP_ID;
    if let Some(response) = fault(
        st,
        if graph {
            DirStep::GraphSp
        } else {
            DirStep::ServicePrincipal
        },
    ) {
        return response;
    }
    if graph {
        return Response::json(
            200,
            &json!({
                "id": GRAPH_SP_ID,
                "appId": GRAPH_APP_ID,
                "displayName": "Microsoft Graph",
                "appRoles": [
                    {
                        "id": st.dir.sites_selected_id,
                        "value": "Sites.Selected",
                        "displayName": "Access selected site collections",
                        "allowedMemberTypes": ["Application"],
                        "isEnabled": true,
                    },
                    {
                        "id": SITES_READ_ALL_ID,
                        "value": "Sites.Read.All",
                        "displayName": "Read items in all site collections",
                        "allowedMemberTypes": ["Application"],
                        "isEnabled": true,
                    },
                ],
                // Delegated permissions, for scripts/register-sharecraft-setup.ps1. Made-up ids.
                "oauth2PermissionScopes": [
                    {"id": "0e1d2c3b-0000-4000-8000-000000000001", "value": "openid", "type": "User", "isEnabled": true},
                    {"id": "0e1d2c3b-0000-4000-8000-000000000002", "value": "Application.ReadWrite.All", "type": "Admin", "isEnabled": true},
                    {"id": "0e1d2c3b-0000-4000-8000-000000000003", "value": "AppRoleAssignment.ReadWrite.All", "type": "Admin", "isEnabled": true},
                    {"id": "0e1d2c3b-0000-4000-8000-000000000004", "value": "Sites.FullControl.All", "type": "Admin", "isEnabled": true},
                ],
            }),
        );
    }
    let found = st
        .dir
        .apps
        .iter()
        .find(|a| a.app.app_id == app_id && !a.app.deleted && a.sp_id.is_some());
    match found {
        Some(rec) if !rec.sp_lag.blocks() => Response::json(
            200,
            &json!({"id": rec.sp_id, "appId": rec.app.app_id, "displayName": rec.app.display_name}),
        ),
        _ => not_found("The service principal was not found."),
    }
}

fn sp_create(st: &mut State, req: &Request, who: &Delegated) -> Response {
    if !allowed(who, APP_SCOPE, APP_ADMINS) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::ServicePrincipal) {
        return response;
    }
    let body = body_json(req);
    let app_id = get(&body, &["appId"]).as_str().unwrap_or_default();
    let lag = st.dir.lag_objects;
    let Some(rec) = st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.app.app_id == app_id && !a.app.deleted)
        .filter(|a| !a.app_lag.blocks())
    else {
        return Response::error(
            400,
            "Request_BadRequest",
            "The appId does not reference a valid application object.",
        );
    };
    if rec.sp_id.is_some() {
        return Response::error(
            409,
            "Request_MultipleObjectsWithSameKeyValue",
            "A service principal for that app already exists.",
        );
    }
    let id = guid();
    rec.sp_id = Some(id.clone());
    rec.sp_lag = Lagging::new(lag);
    Response::json(
        201,
        &json!({"id": id, "appId": rec.app.app_id, "displayName": rec.app.display_name}),
    )
}

fn assignments(st: &mut State, who: &Delegated, sp_id: &str) -> Response {
    // Reads need the scope only, as in Graph; the writes check roles.
    if !allowed(
        who,
        &[
            "Application.ReadWrite.All",
            "AppRoleAssignment.ReadWrite.All",
        ],
        &[],
    ) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::Assign) {
        return response;
    }
    if sp_id == GRAPH_SP_ID {
        return Response::json(200, &json!({"value": []}));
    }
    let found = st
        .dir
        .apps
        .iter()
        .find(|a| a.sp_id.as_deref() == Some(sp_id) && !a.app.deleted);
    match found {
        Some(rec) if !rec.sp_lag.blocks() => {
            let value: Vec<Value> = rec
                .assignments
                .iter()
                .map(|(id, role)| {
                    json!({
                        "id": id,
                        "appRoleId": role,
                        "principalId": sp_id,
                        "resourceId": GRAPH_SP_ID,
                    })
                })
                .collect();
            Response::json(200, &json!({ "value": value }))
        }
        _ => not_found("The service principal was not found."),
    }
}

fn assign(st: &mut State, req: &Request, who: &Delegated, graph_sp: &str) -> Response {
    if !allowed(
        who,
        &["AppRoleAssignment.ReadWrite.All"],
        &[Role::GlobalAdmin, Role::PrivilegedRoleAdmin],
    ) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::Assign) {
        return response;
    }
    if graph_sp != GRAPH_SP_ID {
        return not_found("The resource was not found.");
    }
    let body = body_json(req);
    let principal = get(&body, &["principalId"]).as_str().unwrap_or_default();
    let role = get(&body, &["appRoleId"])
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let offered = role == st.dir.sites_selected_id || role == SITES_READ_ALL_ID;
    if get(&body, &["resourceId"]).as_str() != Some(GRAPH_SP_ID) || !offered {
        return Response::error(
            400,
            "Request_BadRequest",
            "The resource or the app role is not one this tenant has.",
        );
    }
    let Some(rec) = st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.sp_id.as_deref() == Some(principal) && !a.app.deleted)
        .filter(|a| !a.sp_lag.blocks())
    else {
        return not_found("The principal does not exist.");
    };
    if rec.assignments.iter().any(|(_, r)| *r == role) {
        return Response::error(
            409,
            "Request_BadRequest",
            "Permission being assigned already exists on the object.",
        );
    }
    let id = guid();
    rec.assignments.push((id.clone(), role.clone()));
    Response::json(
        201,
        &json!({
            "id": id,
            "appRoleId": role,
            "principalId": principal,
            "resourceId": GRAPH_SP_ID,
        }),
    )
}

// ---- applications ---------------------------------------------------------------------------------

fn app_json(rec: &AppRec) -> Value {
    let passwords: Vec<Value> = rec
        .app
        .passwords
        .iter()
        .map(|(key, name, end)| json!({"keyId": key, "displayName": name, "endDateTime": end}))
        .collect();
    json!({
        "id": rec.app.object_id,
        "appId": rec.app.app_id,
        "uniqueName": rec.app.unique_name,
        "displayName": rec.app.display_name,
        "signInAudience": if rec.app.single_tenant { "AzureADMyOrg" } else { "AzureADMultipleOrgs" },
        "passwordCredentials": passwords,
        "publicClient": {"redirectUris": rec.app.redirect_uris},
    })
}

fn apply(app: &mut FakeApp, body: &Value) {
    if let Some(name) = get(body, &["displayName"]).as_str() {
        app.display_name = name.to_owned();
    }
    if let Some(audience) = get(body, &["signInAudience"]).as_str() {
        app.single_tenant = audience == "AzureADMyOrg";
    }
    if let Some(list) = get(body, &["publicClient", "redirectUris"]).as_array() {
        app.redirect_uris = list
            .iter()
            .filter_map(|u| u.as_str().map(str::to_owned))
            .collect();
    }
    if let Some(list) = get(body, &["requiredResourceAccess"]).as_array() {
        app.role_ids = list
            .iter()
            .flat_map(|r| get(r, &["resourceAccess"]).as_array().into_iter().flatten())
            .filter(|a| get(a, &["type"]) == "Role")
            .filter_map(|a| get(a, &["id"]).as_str().map(str::to_owned))
            .collect();
    }
}

fn upsert(st: &mut State, req: &Request, who: &Delegated, unique: &str) -> Response {
    if !allowed(who, APP_SCOPE, APP_ADMINS) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::UpsertApp) {
        return response;
    }
    let create = req
        .header("prefer")
        .is_some_and(|p| p.to_ascii_lowercase().contains("create-if-missing"));
    let body = body_json(req);
    let existing = st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.app.unique_name.as_deref() == Some(unique));
    if let Some(rec) = existing {
        if rec.app.deleted {
            return if create {
                // What Microsoft answers: a 400 naming the clash with the deleted copy.
                Response::error(
                    400,
                    "Request_BadRequest",
                    "Another object with the same value for property uniqueName already exists.",
                )
            } else {
                not_found("The application was not found.")
            };
        }
        apply(&mut rec.app, &body);
        return no_content();
    }
    if !create {
        return not_found("The application was not found.");
    }
    let lag = st.dir.lag_objects;
    let mut rec = AppRec {
        app: FakeApp {
            object_id: guid(),
            app_id: guid(),
            unique_name: Some(unique.to_owned()),
            display_name: String::new(),
            single_tenant: true,
            role_ids: Vec::new(),
            passwords: Vec::new(),
            sites_selected: false,
            redirect_uris: Vec::new(),
            deleted: false,
        },
        secrets: Vec::new(),
        sp_id: None,
        assignments: Vec::new(),
        app_lag: Lagging::new(lag),
        sp_lag: Lagging::new(None),
    };
    apply(&mut rec.app, &body);
    let answer = app_json(&rec);
    st.dir.apps.push(rec);
    Response::json(201, &answer)
}

fn app_get(st: &mut State, who: &Delegated, wanted: impl Fn(&FakeApp) -> bool) -> Response {
    if !allowed(who, APP_SCOPE, &[]) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::GetApp) {
        return response;
    }
    match st
        .dir
        .apps
        .iter()
        .find(|a| !a.app.deleted && wanted(&a.app))
    {
        Some(rec) if !rec.app_lag.blocks() => Response::json(200, &app_json(rec)),
        _ => not_found("The application was not found."),
    }
}

/// `GET /directory/deletedItems/microsoft.graph.application`: the apps in deleted items.
fn deleted_list(st: &mut State, who: &Delegated) -> Response {
    if !allowed(who, APP_SCOPE, &[]) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::GetApp) {
        return response;
    }
    let value: Vec<Value> = st
        .dir
        .apps
        .iter()
        .filter(|a| a.app.deleted)
        .map(app_json)
        .collect();
    Response::json(200, &json!({ "value": value }))
}

/// `POST /directory/deletedItems/{id}/restore`: brings an app back from deleted items.
fn restore(st: &mut State, req: &Request, who: &Delegated, object_id: &str) -> Response {
    if !allowed(who, APP_SCOPE, APP_ADMINS) {
        return denied();
    }
    // Graph refuses a body that is not JSON (PowerShell's bodyless POST is sent as a form).
    if req
        .header("content-type")
        .is_some_and(|t| !t.to_ascii_lowercase().starts_with("application/json"))
    {
        return Response::error(
            415,
            "UnsupportedMediaType",
            "A supported MIME type could not be found that matches the content type of the response.",
        );
    }
    if let Some(response) = fault(st, DirStep::UpsertApp) {
        return response;
    }
    match st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.app.object_id == object_id && a.app.deleted)
    {
        Some(rec) => {
            rec.app.deleted = false;
            Response::json(200, &app_json(rec))
        }
        None => not_found("The deleted item was not found."),
    }
}

fn app_list(st: &mut State, req: &Request, who: &Delegated) -> Response {
    if !allowed(who, APP_SCOPE, &[]) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::GetApp) {
        return response;
    }
    // Only `displayName eq '...'` is understood.
    let filter = parse_form(req.query())
        .into_iter()
        .find(|(n, _)| n == "$filter")
        .map(|(_, v)| v);
    let name = filter.as_deref().and_then(|f| {
        f.strip_prefix("displayName eq '")?
            .strip_suffix('\'')
            .map(str::to_owned)
    });
    let value: Vec<Value> = st
        .dir
        .apps
        .iter()
        .filter(|a| !a.app.deleted)
        .filter(|a| name.as_deref().is_none_or(|n| a.app.display_name == n))
        .filter(|a| !a.app_lag.blocks())
        .map(app_json)
        .collect();
    Response::json(200, &json!({ "value": value }))
}

/// `endDateTime` of a new secret, in seconds, from the request, or two years from now.
fn secret_end(body: &Value) -> Option<(i64, String)> {
    match get(body, &["passwordCredential", "endDateTime"]).as_str() {
        Some(text) => parse_rfc3339(text).map(|secs| (secs, text.to_owned())),
        None => {
            let secs = now_secs() + 730 * DAY;
            Some((secs, rfc3339(secs)))
        }
    }
}

fn add_password(st: &mut State, req: &Request, who: &Delegated, object_id: &str) -> Response {
    if !allowed(who, APP_SCOPE, APP_ADMINS) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::AddPassword) {
        return response;
    }
    let body = body_json(req);
    let longest = st.dir.longest_secret_days;
    let lag = st.dir.lag_secret;
    let Some(rec) = st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.app.object_id == object_id && !a.app.deleted)
        .filter(|a| !a.app_lag.blocks())
    else {
        return not_found("The application was not found.");
    };
    let Some((end_secs, end)) = secret_end(&body) else {
        return Response::error(400, "Request_BadRequest", "endDateTime is not a date.");
    };
    if longest.is_some_and(|days| end_secs - now_secs() > i64::from(days) * DAY) {
        return Response::error(
            400,
            "Request_BadRequest",
            "Credential lifetime exceeds the maximum the app management policy allows.",
        );
    }
    let name = get(&body, &["passwordCredential", "displayName"])
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (key_id, secret) = (guid(), format!("fake~{}{}", random_hex(), random_hex()));
    rec.secrets.push(SecretRec {
        key_id: key_id.clone(),
        secret: secret.clone(),
        lag: Lagging::new(lag),
    });
    rec.app
        .passwords
        .push((key_id.clone(), name.clone(), end.clone()));
    st.dir.issued.push(secret.clone());
    Response::json(
        200,
        &json!({
            "keyId": key_id,
            "displayName": name,
            "secretText": secret,
            "endDateTime": end,
        }),
    )
}

fn remove_password(st: &mut State, req: &Request, who: &Delegated, object_id: &str) -> Response {
    if !allowed(who, APP_SCOPE, APP_ADMINS) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::RemovePassword) {
        return response;
    }
    let body = body_json(req);
    let key = get(&body, &["keyId"]).as_str().unwrap_or_default();
    let Some(rec) = st
        .dir
        .apps
        .iter_mut()
        .find(|a| a.app.object_id == object_id && !a.app.deleted)
        .filter(|a| !a.app_lag.blocks())
    else {
        return not_found("The application was not found.");
    };
    let before = rec.secrets.len();
    rec.secrets.retain(|s| s.key_id != key);
    rec.app.passwords.retain(|(k, _, _)| k != key);
    if rec.secrets.len() == before {
        return Response::error(
            400,
            "Request_BadRequest",
            "No password credential has that key id.",
        );
    }
    no_content()
}

// ---- sites ----------------------------------------------------------------------------------------

fn site_lookup(st: &mut State, who: &Delegated, host: &str, name: &str) -> Response {
    if !allowed(who, SITE_SCOPE, &[]) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::Site) {
        return response;
    }
    let found = st
        .sites
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(name))
        .filter(|_| host.eq_ignore_ascii_case(&st.config.host));
    match found {
        Some(site) => {
            let path = if name.is_empty() {
                String::new()
            } else {
                format!("/sites/{}", site.name)
            };
            Response::json(
                200,
                &json!({
                    "id": site.id,
                    "name": site.name,
                    "displayName": site.name,
                    "webUrl": format!("https://{}{path}", st.config.host),
                }),
            )
        }
        None => not_found("The site was not found."),
    }
}

fn permissions_get(st: &mut State, who: &Delegated, site_id: &str) -> Response {
    if !allowed(who, SITE_SCOPE, &[]) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::SitePermissions) {
        return response;
    }
    let Some(site) = st.sites.iter().find(|s| s.id.eq_ignore_ascii_case(site_id)) else {
        return not_found("The site was not found.");
    };
    let value: Vec<Value> = site
        .grants
        .iter()
        .enumerate()
        .map(|(at, g)| permission_json(at, &g.app_id, &g.role, ""))
        .collect();
    Response::json(200, &json!({ "value": value }))
}

/// What a permission's id starts with; the rest is the grant's place in the site's list.
const PERMISSION_ID_PREFIX: &str = "aTowaS50fG1zLnNwLmV4dHw";

fn permission_json(at: usize, app_id: &str, role: &str, display_name: &str) -> Value {
    let identity = json!({"application": {"id": app_id, "displayName": display_name}});
    json!({
        "id": format!("{PERMISSION_ID_PREFIX}{at}"),
        "roles": [role],
        "grantedToIdentitiesV2": [identity.clone()],
        "grantedToIdentities": [identity],
    })
}

/// The first role in a permission body (`read` when there is none); every role must be one
/// Graph knows for a site permission.
fn role_of(body: &Value) -> Result<String, Response> {
    let roles: Vec<&str> = get(body, &["roles"])
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let all_known = get(body, &["roles"])
        .as_array()
        .is_none_or(|r| r.len() == roles.len());
    if !all_known
        || roles
            .iter()
            .any(|r| !["read", "write", "owner", "fullcontrol"].contains(r))
    {
        return Err(Response::error(
            400,
            "invalidRequest",
            "A role must be read, write, owner or fullcontrol.",
        ));
    }
    Ok(roles.first().copied().unwrap_or("read").to_owned())
}

/// Changes the role of one grant, as `PATCH /sites/{id}/permissions/{perm}` does; the write
/// checks of the drives read the role from the grant.
fn permission_patch(
    st: &mut State,
    req: &Request,
    who: &Delegated,
    site_id: &str,
    perm: &str,
) -> Response {
    if !allowed(who, SITE_SCOPE, &[Role::GlobalAdmin, Role::SharePointAdmin]) {
        return denied();
    }
    let Some(site) = st
        .sites
        .iter_mut()
        .find(|s| s.id.eq_ignore_ascii_case(site_id))
    else {
        return not_found("The site was not found.");
    };
    if !who.member_of(&site.name) {
        return denied();
    }
    let body = body_json(req);
    let role = match role_of(&body) {
        Ok(role) => role,
        Err(response) => return response,
    };
    let at = perm
        .strip_prefix(PERMISSION_ID_PREFIX)
        .and_then(|n| n.parse::<usize>().ok());
    match at.and_then(|at| site.grants.get_mut(at).map(|grant| (at, grant))) {
        Some((at, grant)) => {
            grant.role.clone_from(&role);
            Response::json(200, &permission_json(at, &grant.app_id, &role, ""))
        }
        None => not_found("The permission was not found."),
    }
}

fn permissions_post(st: &mut State, req: &Request, who: &Delegated, site_id: &str) -> Response {
    if !allowed(who, SITE_SCOPE, &[Role::GlobalAdmin, Role::SharePointAdmin]) {
        return denied();
    }
    let Some(site_name) = st
        .sites
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(site_id))
        .map(|s| s.name.clone())
    else {
        return not_found("The site was not found.");
    };
    if !who.member_of(&site_name) {
        return denied();
    }
    if let Some(response) = fault(st, DirStep::GrantSite) {
        return response;
    }
    let body = body_json(req);
    let identity = ["grantedToIdentitiesV2", "grantedToIdentities"]
        .iter()
        .find_map(|key| get(&body, &[*key]).as_array()?.first().cloned())
        .unwrap_or(Value::Null);
    let Some(app_id) = get(&identity, &["application", "id"]).as_str() else {
        return Response::error(
            400,
            "invalidRequest",
            "The grant needs an application identity.",
        );
    };
    let display = get(&identity, &["application", "displayName"])
        .as_str()
        .unwrap_or_default();
    let role = match role_of(&body) {
        Ok(role) => role,
        Err(response) => return response,
    };
    let lag = st.dir.lag_grant;
    let Some(site) = st
        .sites
        .iter_mut()
        .find(|s| s.id.eq_ignore_ascii_case(site_id))
    else {
        return not_found("The site was not found.");
    };
    site.grants.retain(|g| g.app_id != app_id);
    site.grants.push(Grant {
        app_id: app_id.to_owned(),
        role: role.clone(),
        lag: Lagging::new(lag),
    });
    let at = site.grants.len().saturating_sub(1);
    Response::json(201, &permission_json(at, app_id, &role, display))
}
