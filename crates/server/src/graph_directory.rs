// Ported from DriveCraft src/graph.rs at 60d012d (MIT, ThineCraft)
//! The administrator's calls to Microsoft Graph: the app registration, its service principal,
//! admin consent, the client secret and the permission on a site.
//!
//! Every call is made with the [`AdminTokens`] of one sign-in, against `{graph base}v1.0`. The
//! send rules are those of [`crate::graph::Graph`]: `429`, `503` and `509` wait `Retry-After` up
//! to a minute and then answer `Throttled`; `500`, `502` and `504` back off and give up after a
//! few attempts; a request that cannot be sent is `Offline`. A `401` is `Unauthorized` with no
//! renewal, because there is no refresh token. New objects are not known everywhere in Entra at
//! once, so the steps that read one soon after it was made retry a `404` or `400` on the
//! schedule of [`SigninTiming::object_waits`], within [`SigninTiming::object_bound`].
//!
//! What never leaves this module: a token, a client secret, or a word of an answer's text. An
//! error says what happened in ShareCraft's own words, a log line is a method and a path, and
//! the status alone decides what an answer means.
//!
//! Secrets: `secretText` is moved out of the parsed answer straight into a [`Secret`] (which
//! wipes itself when dropped), and the answer's body and parsed value are wiped when they are
//! finished with. Wiping is best effort. What is not wiped is the same as in `graph_signin`:
//! reqwest's, hyper's and the TLS library's own copies of the response, serde_json's parsing
//! scratch, freed memory, registers and anything the operating system swaps out. The bearer
//! token lent by [`AdminTokens::bearer`] is copied into each request's headers by reqwest.

use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, Url};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::graph::{GraphBases, GraphError, LONGEST_WAIT, error_for, join, site_parts};
use crate::graph_auth::retry_after;
use crate::graph_signin::{AdminTokens, SigninTiming, take_string, wipe_bytes, wipe_value};
use crate::secrets::Secret;

/// Microsoft Graph's own application id.
pub const GRAPH_APP_ID: &str = "00000003-0000-0000-c000-000000000000";
/// The id of the `Sites.Selected` application role.
pub const SITES_SELECTED_ROLE: &str = "883ea226-0bf2-4a8f-9f9d-92c9162a727d";
/// What is said when Graph in the organisation does not offer `Sites.Selected` as expected.
pub const NO_SITES_SELECTED: &str =
    "Microsoft Graph in this organisation does not offer the permission ShareCraft needs.";

const VERSION: &str = "v1.0";
const UNEXPECTED: &str = "Microsoft 365 gave an answer ShareCraft could not read.";
const REFUSED: &str = "Microsoft 365 refused the request.";
const SERVER_TROUBLE: &str = "Microsoft 365 is having trouble. Try again later.";
const BAD_BASE: &str = "The Microsoft Graph address could not be used.";
const BAD_NAME: &str = "A name or address could not be used in a Microsoft 365 request.";
const NOT_AN_ADDRESS: &str = "That is not a SharePoint address.";
const BAD_DATE: &str = "The end date of the secret could not be written.";

/// One request may take this long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Attempts of one request before a `5xx` or a send error is given up on.
const MAX_ATTEMPTS: u32 = 4;
/// The first back-off is twice this; each one after doubles.
const BACKOFF_BASE: Duration = Duration::from_millis(500);
/// The most body an answer may have.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// Room made at once for the answer to `addPassword`, so that growing the buffer leaves no
/// unwiped copy of the secret behind.
const SECRET_ROOM: usize = 16 * 1024;

/// What the display name of every object ShareCraft makes is.
const DISPLAY_NAME: &str = "ShareCraft";
const TAG: &str = "ShareCraft";

/// What the app may do on a site through `Sites.Selected`. Ordered: `Read` is below `Write`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SiteRole {
    Read,
    Write,
}

impl SiteRole {
    /// The role as Graph and the stored run write it: `read` or `write`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            SiteRole::Read => "read",
            SiteRole::Write => "write",
        }
    }

    /// The role of a Graph role word; `owner` and `fullcontrol` count as `Write`.
    #[must_use]
    pub fn of_graph(word: &str) -> Option<SiteRole> {
        if word.eq_ignore_ascii_case("read") {
            Some(SiteRole::Read)
        } else if ["write", "owner", "fullcontrol"]
            .iter()
            .any(|known| word.eq_ignore_ascii_case(known))
        {
            Some(SiteRole::Write)
        } else {
            None
        }
    }
}

/// Why a directory call did not give what was asked. Never carries a word of Graph's answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DirError {
    /// `401`: the administrator's token was not accepted.
    #[error("Microsoft 365 did not accept the administrator's sign-in.")]
    Unauthorized,
    /// `403`: the account may not do this.
    #[error("Microsoft 365 did not let this account do that.")]
    Forbidden,
    /// `404`, and for a step that waits, still `404` at the end of the wait.
    #[error("Microsoft 365 could not find it.")]
    NotFound,
    /// `400`.
    #[error("Microsoft 365 refused the request.")]
    BadRequest,
    /// `409` and `412`.
    #[error("It already exists in Microsoft 365.")]
    Conflict,
    /// The service asked for a wait of more than a minute, or kept asking after the last attempt.
    #[error("Microsoft asked ShareCraft to wait {} seconds.", retry_after.as_secs().max(1))]
    Throttled { retry_after: Duration },
    /// The service could not be reached.
    #[error("Microsoft 365 could not be reached.")]
    Offline,
    /// Anything else, as a sentence.
    #[error("{0}")]
    Failed(&'static str),
}

impl From<GraphError> for DirError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::NotFound => DirError::NotFound,
            GraphError::Conflict => DirError::Conflict,
            GraphError::Unauthorized => DirError::Unauthorized,
            GraphError::Forbidden => DirError::Forbidden,
            GraphError::Throttled { retry_after } => DirError::Throttled { retry_after },
            GraphError::Offline => DirError::Offline,
            GraphError::Failed(sentence) => DirError::Failed(sentence),
            GraphError::Resync
            | GraphError::Locked
            | GraphError::NameTaken
            | GraphError::BadName
            | GraphError::TooLarge => DirError::Failed(REFUSED),
        }
    }
}

/// An app registration, as far as setup reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfo {
    /// The object id.
    pub object_id: String,
    /// The application (client) id.
    pub app_id: String,
    /// The client secrets it has.
    pub passwords: Vec<PasswordInfo>,
}

/// A client secret's name and key id; never its value, which Graph does not give again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordInfo {
    pub key_id: String,
    pub display_name: String,
}

/// A client secret just made. `Debug` hides the value, and the value wipes itself when dropped.
#[derive(Debug)]
pub struct NewPassword {
    pub key_id: String,
    pub secret: Secret,
    /// The day it stops working.
    pub end: Date,
}

/// What the upsert of the app did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upserted {
    /// `201`: a new app.
    Made,
    /// `204`: it existed and was set to these values (a repeat).
    Found,
}

/// `sharecraft-{connection id}`: the unique name of the app a connection's setup makes.
#[must_use]
pub fn unique_name(connection: Uuid) -> String {
    format!("sharecraft-{connection}")
}

/// The note on the app registration. `public_url` is `SHARECRAFT_PUBLIC_URL`; without one it
/// says "on this PC".
#[must_use]
pub fn app_notes(public_url: Option<&str>, today: Date) -> String {
    let place = match public_url.map(|u| u.trim().trim_end_matches('/')) {
        Some(url) if !url.is_empty() => {
            let url: String = url.chars().take(300).collect();
            format!("at {url}")
        }
        _ => "on this PC".to_owned(),
    };
    format!(
        "Made by ShareCraft {place} on {today} for reading SharePoint libraries. It has only \
         Sites.Selected. Sites are granted one by one."
    )
}

/// The name of a client secret: `ShareCraft share.example.com 2026-11-27`, or
/// `ShareCraft this PC 2026-11-27` without a public address.
#[must_use]
pub fn secret_name(public_host: Option<&str>, today: Date) -> String {
    let place = match public_host.map(str::trim) {
        Some(host) if !host.is_empty() => host.chars().take(100).collect::<String>(),
        _ => "this PC".to_owned(),
    };
    format!("ShareCraft {place} {today}")
}

/// One answer: its status, and its body as JSON (`Null` when it has none). Wipes the value when
/// dropped.
struct Reply {
    status: u16,
    value: Value,
}

impl Drop for Reply {
    fn drop(&mut self) {
        wipe_value(&mut self.value);
    }
}

/// The calls of one administrator's sign-in.
pub struct Directory {
    client: reqwest::Client,
    bases: GraphBases,
    tokens: AdminTokens,
    timing: SigninTiming,
}

impl fmt::Debug for Directory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Directory").finish_non_exhaustive()
    }
}

impl Directory {
    /// A directory client that speaks with `tokens`.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        bases: GraphBases,
        tokens: AdminTokens,
        timing: SigninTiming,
    ) -> Self {
        Directory {
            client,
            bases,
            tokens,
            timing,
        }
    }

    /// The account that signed in.
    #[must_use]
    pub fn account(&self) -> &str {
        self.tokens.account()
    }

    // ---- the calls of design section 7 ---------------------------------------------------------

    /// Step 1: Graph's service principal in this tenant, after checking that it offers
    /// `Sites.Selected` as an application role with the expected id. This also proves the token
    /// works before anything is changed.
    ///
    /// # Errors
    /// `Failed(NO_SITES_SELECTED)` when the role is missing or has another id; as any call.
    pub async fn graph_service_principal(&self) -> Result<String, DirError> {
        let key = keyed("servicePrincipals", "appId", GRAPH_APP_ID)?;
        let reply = self
            .send(
                Method::GET,
                self.url(&[key.as_str()], Some("$select=id,appRoles"))?,
            )
            .await?;
        let id = string_at(&reply.value, "/id").ok_or(DirError::Failed(UNEXPECTED))?;
        let offered = reply
            .value
            .pointer("/appRoles")
            .and_then(Value::as_array)
            .and_then(|roles| {
                roles.iter().find(|role| {
                    role.get("value").and_then(Value::as_str) == Some("Sites.Selected")
                        && role
                            .get("allowedMemberTypes")
                            .and_then(Value::as_array)
                            .is_some_and(|kinds| {
                                kinds
                                    .iter()
                                    .any(|kind| kind.as_str() == Some("Application"))
                            })
                })
            })
            .and_then(|role| role.get("id").and_then(Value::as_str));
        if offered == Some(SITES_SELECTED_ROLE) {
            Ok(id)
        } else {
            Err(DirError::Failed(NO_SITES_SELECTED))
        }
    }

    /// Step 2: makes the app registration, or sets an existing one to the same values.
    ///
    /// # Errors
    /// `Conflict` when the app was deleted and Microsoft still holds its unique name (`409` or
    /// `400`); `Forbidden` for an account that may not make apps; as any call.
    pub async fn upsert_app(&self, unique_name: &str, notes: &str) -> Result<Upserted, DirError> {
        let key = keyed("applications", "uniqueName", unique_name)?;
        let body = json!({
            "displayName": DISPLAY_NAME,
            "signInAudience": "AzureADMyOrg",
            "notes": notes,
            "tags": [TAG],
            "requiredResourceAccess": [{
                "resourceAppId": GRAPH_APP_ID,
                "resourceAccess": [{ "id": SITES_SELECTED_ROLE, "type": "Role" }],
            }],
        });
        let request = Request {
            method: Method::PATCH,
            url: self.url(&[key.as_str()], None)?,
            prefer: Some("create-if-missing"),
            body: Some(&body),
            room: 0,
            once: false,
        };
        match self.send_with(&request).await {
            Ok(reply) if reply.status == 201 => Ok(Upserted::Made),
            Ok(_) => Ok(Upserted::Found),
            Err(DirError::BadRequest | DirError::Conflict) => Err(DirError::Conflict),
            Err(other) => Err(other),
        }
    }

    /// Step 2, read back: the app with this unique name. A `404` or `400` is retried on the
    /// object wait, because the app may have been made a moment ago.
    ///
    /// # Errors
    /// `NotFound` when it is still not known at the end of the wait; as any call.
    pub async fn app_by_unique_name(&self, unique_name: &str) -> Result<AppInfo, DirError> {
        let key = keyed("applications", "uniqueName", unique_name)?;
        self.waiting(|| async { self.read_app(&[key.as_str()]).await })
            .await
    }

    /// The app with this object id.
    ///
    /// # Errors
    /// As any call; `NotFound` when there is none.
    pub async fn app_by_object_id(&self, id: &str) -> Result<AppInfo, DirError> {
        self.read_app(&["applications", id]).await
    }

    /// The app with this application (client) id.
    ///
    /// # Errors
    /// As any call; `NotFound` when there is none.
    pub async fn app_by_app_id(&self, app_id: &str) -> Result<AppInfo, DirError> {
        let key = keyed("applications", "appId", app_id)?;
        self.read_app(&[key.as_str()]).await
    }

    /// Whether the organisation has another app called "ShareCraft" than the one with this
    /// unique name (one made by hand, say). It is not used and not changed.
    ///
    /// # Errors
    /// As any call.
    pub async fn another_app_named_sharecraft(&self, unique_name: &str) -> Result<bool, DirError> {
        let url = self.url(
            &["applications"],
            Some("$filter=displayName%20eq%20%27ShareCraft%27&$select=id,uniqueName"),
        )?;
        let reply = self.send(Method::GET, url).await?;
        let found = reply
            .value
            .pointer("/value")
            .and_then(Value::as_array)
            .ok_or(DirError::Failed(UNEXPECTED))?;
        Ok(found
            .iter()
            .any(|app| app.get("uniqueName").and_then(Value::as_str) != Some(unique_name)))
    }

    /// Step 3: the app's service principal, found or made. A `404` or `400` is retried on the
    /// object wait, and a `409` from making it (it was made meanwhile) reads it again.
    ///
    /// # Errors
    /// `NotFound` or `BadRequest` when the app is still not known at the end of the wait;
    /// `Forbidden` for an account that may not make service principals; as any call.
    pub async fn ensure_service_principal(&self, app_id: &str) -> Result<String, DirError> {
        self.waiting(|| async {
            match self.service_principal_of(app_id).await {
                Err(DirError::NotFound) => {}
                other => return other,
            }
            let body = json!({ "appId": app_id, "tags": [TAG] });
            let request = Request {
                method: Method::POST,
                url: self.url(&["servicePrincipals"], None)?,
                prefer: None,
                body: Some(&body),
                room: 0,
                once: false,
            };
            match self.send_with(&request).await {
                Ok(reply) => string_at(&reply.value, "/id").ok_or(DirError::Failed(UNEXPECTED)),
                Err(DirError::Conflict) => self.service_principal_of(app_id).await,
                Err(other) => Err(other),
            }
        })
        .await
    }

    /// Step 4: admin consent for `Sites.Selected`, skipped when the app's service principal
    /// already has it. Returns the assignment's id. A `404` or `400` is retried on the object
    /// wait.
    ///
    /// # Errors
    /// `Forbidden` for an account that may not give consent; as any call.
    pub async fn ensure_sites_selected(
        &self,
        app_sp: &str,
        graph_sp: &str,
    ) -> Result<String, DirError> {
        match self.sites_selected_given(app_sp, graph_sp).await? {
            Some(id) => Ok(id),
            None => self.give_sites_selected(app_sp, graph_sp).await,
        }
    }

    /// Step 4, the read half: the id of the assignment that already gives the app's service
    /// principal `Sites.Selected`, if there is one. A `404` or `400` is retried on the object
    /// wait. A caller that may be cancelled checks between this and [`Self::give_sites_selected`].
    ///
    /// # Errors
    /// As any call.
    pub async fn sites_selected_given(
        &self,
        app_sp: &str,
        graph_sp: &str,
    ) -> Result<Option<String>, DirError> {
        self.waiting(|| async { self.assignment_of(app_sp, graph_sp).await })
            .await
    }

    /// Step 4, the write half: gives the app's service principal `Sites.Selected` (admin
    /// consent). Returns the assignment's id.
    ///
    /// # Errors
    /// `Forbidden` for an account that may not give consent; as any call.
    pub async fn give_sites_selected(
        &self,
        app_sp: &str,
        graph_sp: &str,
    ) -> Result<String, DirError> {
        self.waiting(|| async {
            if let Some(id) = self.assignment_of(app_sp, graph_sp).await? {
                return Ok(id);
            }
            let body = json!({
                "principalId": app_sp,
                "resourceId": graph_sp,
                "appRoleId": SITES_SELECTED_ROLE,
            });
            let request = Request {
                method: Method::POST,
                url: self.url(&["servicePrincipals", graph_sp, "appRoleAssignedTo"], None)?,
                prefer: None,
                body: Some(&body),
                room: 0,
                once: false,
            };
            match self.send_with(&request).await {
                Ok(reply) => string_at(&reply.value, "/id").ok_or(DirError::Failed(UNEXPECTED)),
                // Made meanwhile: read it again.
                Err(DirError::Conflict) => self
                    .assignment_of(app_sp, graph_sp)
                    .await?
                    .ok_or(DirError::Conflict),
                Err(other) => Err(other),
            }
        })
        .await
    }

    /// Step 5: a new client secret on the app. The value is in the answer once and goes straight
    /// into a [`Secret`].
    ///
    /// # Errors
    /// `BadRequest` when the organisation's app policy refuses the lifetime; as any call.
    pub async fn add_password(
        &self,
        object_id: &str,
        name: &str,
        end: OffsetDateTime,
    ) -> Result<NewPassword, DirError> {
        let end_text = end
            .to_offset(UtcOffset::UTC)
            .format(&Rfc3339)
            .map_err(|_| DirError::Failed(BAD_DATE))?;
        let body = json!({
            "passwordCredential": { "displayName": name, "endDateTime": end_text },
        });
        let request = Request {
            method: Method::POST,
            url: self.url(&["applications", object_id, "addPassword"], None)?,
            prefer: None,
            body: Some(&body),
            room: SECRET_ROOM,
            // A new secret is never asked for twice by itself: a request that failed after
            // Microsoft acted on it would leave a second, unrecorded secret on the app. The
            // caller decides what a failure means.
            once: true,
        };
        let mut reply = self.send_with(&request).await?;
        // At once, before anything that can fail: the value leaves the answer for a `Secret`.
        let secret = take_string(&mut reply.value, "secretText");
        let key_id = string_at(&reply.value, "/keyId");
        let ends = reply
            .value
            .pointer("/endDateTime")
            .and_then(Value::as_str)
            .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok())
            .map_or_else(|| end.date(), OffsetDateTime::date);
        match (secret, key_id) {
            (Some(secret), Some(key_id)) => Ok(NewPassword {
                key_id,
                secret: Secret::new(secret.into_inner()),
                end: ends,
            }),
            _ => Err(DirError::Failed(UNEXPECTED)),
        }
    }

    /// Removes one client secret from the app.
    ///
    /// # Errors
    /// As any call; `BadRequest` when the app has no secret with that key id.
    pub async fn remove_password(&self, object_id: &str, key_id: &str) -> Result<(), DirError> {
        let body = json!({ "keyId": key_id });
        let request = Request {
            method: Method::POST,
            url: self.url(&["applications", object_id, "removePassword"], None)?,
            prefer: None,
            body: Some(&body),
            room: 0,
            once: false,
        };
        self.send_with(&request).await.map(|_| ())
    }

    // ---- the calls of design section 10 --------------------------------------------------------

    /// The id of the site an address names: `GET /sites/{host}:/sites/{name}`, or the host's
    /// root site for an address with no site path.
    ///
    /// # Errors
    /// `NotFound` when there is no such site; `Failed` for an address that is not usable; as any
    /// call.
    pub async fn site_id(&self, address: &str) -> Result<String, DirError> {
        let (host, named) = site_parts(address).ok_or(DirError::Failed(NOT_AN_ADDRESS))?;
        let url = match named {
            Some((kind, name)) => self.url(
                &["sites", &format!("{host}:"), &kind, &format!("{name}:")],
                Some("$select=id"),
            )?,
            None => self.url(&["sites", &host], Some("$select=id"))?,
        };
        let reply = self.send(Method::GET, url).await?;
        string_at(&reply.value, "/id").ok_or(DirError::Failed(UNEXPECTED))
    }

    /// The app's permission on the site: the id of the grant naming `client_id`, and its role
    /// (`owner` and `fullcontrol` count as [`SiteRole::Write`]). `None` when there is no grant
    /// with a role Graph knows. When several grants name the app, the strongest is the answer.
    ///
    /// # Errors
    /// As any call.
    pub async fn site_role(
        &self,
        site_id: &str,
        client_id: &str,
    ) -> Result<Option<(String, SiteRole)>, DirError> {
        let reply = self
            .send(
                Method::GET,
                self.url(&["sites", site_id, "permissions"], None)?,
            )
            .await?;
        let grants = reply
            .value
            .pointer("/value")
            .and_then(Value::as_array)
            .ok_or(DirError::Failed(UNEXPECTED))?;
        let mut found: Option<(String, SiteRole)> = None;
        for grant in grants {
            let names_app = ["grantedToIdentitiesV2", "grantedToIdentities"]
                .iter()
                .filter_map(|key| grant.get(*key).and_then(Value::as_array))
                .flatten()
                .any(|identity| {
                    identity
                        .pointer("/application/id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.eq_ignore_ascii_case(client_id))
                });
            let role = grant
                .get("roles")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(SiteRole::of_graph)
                .max();
            let (Some(role), true, Some(id)) = (role, names_app, string_at(grant, "/id")) else {
                continue;
            };
            if found.as_ref().is_none_or(|(_, best)| role > *best) {
                found = Some((id, role));
            }
        }
        Ok(found)
    }

    /// Raises the app's grant to `role`: `PATCH /sites/{id}/permissions/{permission}`.
    ///
    /// # Errors
    /// `Forbidden` for an account that may not change grants on this site; as any call.
    pub async fn raise_site(
        &self,
        site_id: &str,
        permission: &str,
        role: SiteRole,
    ) -> Result<(), DirError> {
        let body = json!({ "roles": [role.as_str()] });
        let request = Request {
            method: Method::PATCH,
            url: self.url(&["sites", site_id, "permissions", permission], None)?,
            prefer: None,
            body: Some(&body),
            room: 0,
            once: false,
        };
        self.send_with(&request).await.map(|_| ())
    }

    /// Gives the app `role` on the site.
    ///
    /// # Errors
    /// `Forbidden` for an account that may not grant on this site; as any call.
    pub async fn grant_site(
        &self,
        site_id: &str,
        client_id: &str,
        role: SiteRole,
    ) -> Result<(), DirError> {
        let body = json!({
            "roles": [role.as_str()],
            "grantedToIdentities": [{
                "application": { "id": client_id, "displayName": DISPLAY_NAME },
            }],
        });
        let request = Request {
            method: Method::POST,
            url: self.url(&["sites", site_id, "permissions"], None)?,
            prefer: None,
            body: Some(&body),
            room: 0,
            once: false,
        };
        self.send_with(&request).await.map(|_| ())
    }

    // ---- reading ---------------------------------------------------------------------------

    async fn read_app(&self, segments: &[&str]) -> Result<AppInfo, DirError> {
        let url = self.url(segments, Some("$select=id,appId,passwordCredentials"))?;
        let reply = self.send(Method::GET, url).await?;
        app_info(&reply.value).ok_or(DirError::Failed(UNEXPECTED))
    }

    /// The id of the service principal of an app, `NotFound` when there is none.
    async fn service_principal_of(&self, app_id: &str) -> Result<String, DirError> {
        let key = keyed("servicePrincipals", "appId", app_id)?;
        let reply = self
            .send(Method::GET, self.url(&[key.as_str()], Some("$select=id"))?)
            .await?;
        string_at(&reply.value, "/id").ok_or(DirError::Failed(UNEXPECTED))
    }

    /// The id of the assignment that gives the service principal `Sites.Selected`, if any.
    async fn assignment_of(
        &self,
        app_sp: &str,
        graph_sp: &str,
    ) -> Result<Option<String>, DirError> {
        let url = self.url(
            &["servicePrincipals", app_sp, "appRoleAssignments"],
            Some("$select=id,appRoleId,resourceId"),
        )?;
        let reply = self.send(Method::GET, url).await?;
        let list = reply
            .value
            .pointer("/value")
            .and_then(Value::as_array)
            .ok_or(DirError::Failed(UNEXPECTED))?;
        Ok(list
            .iter()
            .find(|item| {
                item.get("resourceId").and_then(Value::as_str) == Some(graph_sp)
                    && item.get("appRoleId").and_then(Value::as_str) == Some(SITES_SELECTED_ROLE)
            })
            .and_then(|item| string_at(item, "/id")))
    }

    // ---- the object wait -------------------------------------------------------------------

    /// Runs `attempt` until it is not `NotFound` or `BadRequest`, pausing as
    /// [`SigninTiming::object_waits`] says, and giving up when the next pause would pass
    /// [`SigninTiming::object_bound`]. The last error is the answer then.
    async fn waiting<T, F, Fut>(&self, mut attempt: F) -> Result<T, DirError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, DirError>>,
    {
        let started = Instant::now();
        let mut pauses = self.timing.object_waits.iter();
        loop {
            match attempt().await {
                Err(error @ (DirError::NotFound | DirError::BadRequest)) => {
                    let Some(pause) = pauses.next() else {
                        return Err(error);
                    };
                    if started.elapsed().saturating_add(*pause) > self.timing.object_bound {
                        return Err(error);
                    }
                    tokio::time::sleep(*pause).await;
                }
                done => return done,
            }
        }
    }

    // ---- sending ---------------------------------------------------------------------------

    /// `{graph base}v1.0/{segments}` with an optional query, each segment escaped as one.
    fn url(&self, segments: &[&str], query: Option<&str>) -> Result<Url, DirError> {
        let mut all = vec![VERSION];
        all.extend_from_slice(segments);
        let mut url = join(&self.bases.graph, &all).map_err(|_| DirError::Failed(BAD_BASE))?;
        url.set_query(query);
        Ok(url)
    }

    async fn send(&self, method: Method, url: Url) -> Result<Reply, DirError> {
        self.send_with(&Request {
            method,
            url,
            prefer: None,
            body: None,
            room: 0,
            once: false,
        })
        .await
    }

    /// The back-off before attempt `attempt + 1`: doubling from twice the base.
    fn backoff(attempt: u32) -> Duration {
        BACKOFF_BASE.saturating_mul(1u32 << attempt.min(6))
    }

    /// Sends a request with the administrator's token, honouring the service's throttling and
    /// retrying what is safe to retry. Only a success is returned; every other status is an
    /// error decided by the status alone.
    async fn send_with(&self, request: &Request<'_>) -> Result<Reply, DirError> {
        let body = match request.body {
            Some(value) => {
                Some(serde_json::to_vec(value).map_err(|_| DirError::Failed(UNEXPECTED))?)
            }
            None => None,
        };
        // What is being asked, for the log: the method and the path only.
        let path: String = request.url.path().chars().take(90).collect();
        let what = format!("{} {path}", request.method);
        let mut attempt = 0u32;
        loop {
            let mut builder = self
                .client
                .request(request.method.clone(), request.url.clone())
                .bearer_auth(self.tokens.bearer())
                .timeout(REQUEST_TIMEOUT);
            if let Some(prefer) = request.prefer {
                builder = builder.header("Prefer", prefer);
            }
            if let Some(bytes) = &body {
                builder = builder
                    .header(CONTENT_TYPE, "application/json")
                    .body(bytes.clone());
            }
            attempt += 1;
            // A sending error is dropped: its text can carry the address.
            let Ok(response) = builder.send().await else {
                if request.once || attempt >= MAX_ATTEMPTS {
                    eprintln!(
                        "sharecraft-server: Graph {what} could not be sent after {attempt} attempts"
                    );
                    return Err(DirError::Offline);
                }
                tokio::time::sleep(Self::backoff(attempt)).await;
                continue;
            };
            let status = response.status().as_u16();
            if response.status().is_success() {
                let value = read_value(response, request.room).await?;
                return Ok(Reply { status, value });
            }
            match status {
                code @ (429 | 503 | 509) => {
                    let delay =
                        retry_after(response.headers()).unwrap_or_else(|| Self::backoff(attempt));
                    if delay > LONGEST_WAIT || attempt >= MAX_ATTEMPTS {
                        eprintln!(
                            "sharecraft-server: Graph answered {code} to {what}; asked to wait {}s",
                            delay.as_secs()
                        );
                        return Err(DirError::Throttled { retry_after: delay });
                    }
                    eprintln!(
                        "sharecraft-server: Graph answered {code} to {what}; waiting {}s as asked",
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                }
                code @ (500 | 502 | 504) => {
                    if request.once || attempt >= MAX_ATTEMPTS {
                        eprintln!(
                            "sharecraft-server: Graph answered {code} to {what} {attempt} times"
                        );
                        return Err(DirError::Failed(SERVER_TROUBLE));
                    }
                    tokio::time::sleep(Self::backoff(attempt)).await;
                }
                400 => return Err(DirError::BadRequest),
                code => return Err(error_for(code).into()),
            }
        }
    }
}

/// One request, ready to send.
struct Request<'a> {
    method: Method,
    url: Url,
    /// A `Prefer` header.
    prefer: Option<&'static str>,
    /// A JSON body.
    body: Option<&'a Value>,
    /// Room to make for the answer's body at once (for an answer that holds a secret).
    room: usize,
    /// Send once: a send error or a `5xx` is the answer, with no second try. For a request that
    /// is not safe to repeat (it makes something new).
    once: bool,
}

/// A path segment of the form `name(key='value')`, for an address by a key other than the id.
/// A value with a quote in it is refused rather than let into the key.
fn keyed(name: &str, key: &str, value: &str) -> Result<String, DirError> {
    if value.is_empty() || value.contains('\'') {
        return Err(DirError::Failed(BAD_NAME));
    }
    Ok(format!("{name}({key}='{value}')"))
}

/// The string at a JSON pointer.
fn string_at(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn app_info(value: &Value) -> Option<AppInfo> {
    let passwords = value
        .pointer("/passwordCredentials")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    Some(PasswordInfo {
                        key_id: string_at(item, "/keyId")?,
                        display_name: string_at(item, "/displayName").unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(AppInfo {
        object_id: string_at(value, "/id")?,
        app_id: string_at(value, "/appId")?,
        passwords,
    })
}

/// A successful answer's body as JSON, read into one buffer this module owns and wiped once it
/// is parsed. An empty body is `Null`.
async fn read_value(mut response: reqwest::Response, room: usize) -> Result<Value, DirError> {
    let mut body: Vec<u8> = Vec::with_capacity(room);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_BODY {
                    wipe_bytes(&mut body);
                    return Err(DirError::Failed(UNEXPECTED));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => {
                wipe_bytes(&mut body);
                return Err(DirError::Offline);
            }
        }
    }
    let parsed = if body.iter().all(u8::is_ascii_whitespace) {
        Ok(Value::Null)
    } else {
        serde_json::from_slice(&body).map_err(|_| DirError::Failed(UNEXPECTED))
    };
    wipe_bytes(&mut body);
    parsed
}
