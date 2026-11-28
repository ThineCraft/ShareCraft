// Ported from DriveCraft src/site.rs at 60d012d (MIT, ThineCraft)
//! Signing in to Microsoft 365 as an application, and finding the tenant behind a SharePoint
//! address.
//!
//! ShareCraft is a confidential client with no person present: it asks the tenant's token
//! endpoint for an app-only token with the client-credentials grant and the tenant's client
//! secret (read through the secret store by [`crate::graph::Graphs`]). Tokens live in memory
//! only, one cache per tenant per process, and are renewed five minutes before they expire or
//! once after a 401. There is no refresh token, no person's sign-in and no token file.
//!
//! The administrator types an address such as `contoso.sharepoint.com`, not a tenant id:
//! SharePoint answers a request with an empty bearer token with `WWW-Authenticate: Bearer
//! realm="<tenant>"`, and the tenant's `contoso.onmicrosoft.com` OpenID configuration names it
//! too. Only SharePoint hosts of Microsoft 365's worldwide cloud are accepted.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::Url;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::graph::{GraphBases, GraphError, join};
use crate::secrets::Secret;

/// What every token is asked for: Microsoft Graph, with the application permissions the
/// administrator granted (`Sites.Selected` and the per-site read role).
const SCOPE: &str = "https://graph.microsoft.com/.default";
/// A token with less than this left is renewed before it is used.
pub const RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);
/// How long the tenant lookup waits for each answer.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
/// How long to wait when the sign-in service asks for a wait without saying how long.
const SIGN_IN_WAIT: Duration = Duration::from_secs(30);

const SIGN_IN_FAILED: &str = "Microsoft's sign-in service answered with an error.";
const SIGN_IN_UNEXPECTED: &str =
    "Microsoft's sign-in service gave an answer ShareCraft could not read.";
const NO_ADDRESS: &str =
    "Type the organisation's SharePoint address, such as contoso.sharepoint.com.";
const BAD_ADDRESS: &str =
    "That is not an address ShareCraft can use. Type one like contoso.sharepoint.com.";
const NATIONAL_CLOUD: &str = "That address is in one of Microsoft's government or national clouds. \
     ShareCraft works with Microsoft 365's worldwide cloud, where addresses end in .sharepoint.com.";
const NOT_SHAREPOINT: &str =
    "That is not a SharePoint address. Type one that ends in .sharepoint.com.";
const NO_ORGANISATION: &str =
    "No Microsoft 365 organisation was found at that address. Check the address.";

/// App-only tokens for one application in one tenant.
pub struct AppTokens {
    login: Url,
    tenant_id: String,
    client_id: String,
    secret: Secret,
    /// The token and when it expires. Held while a new one is fetched, so callers that arrive
    /// meanwhile wait for it instead of asking too.
    cache: Mutex<Option<(String, Instant)>>,
    /// The token endpoint's last answer refused the client id or secret (`Unauthorized`): the
    /// secret may have been changed by another front end. Cleared by the next token given.
    refused: AtomicBool,
}

impl fmt::Debug for AppTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppTokens")
            .field("tenant_id", &self.tenant_id)
            .field("client_id", &self.client_id)
            .field("secret", &"[hidden]")
            .field("cache", &"[hidden]")
            .finish()
    }
}

impl AppTokens {
    /// Tokens from the sign-in service at `bases.login` for the application `client_id` of the
    /// tenant `tenant_id`, signed in with `secret`.
    #[must_use]
    pub fn new(bases: &GraphBases, tenant_id: &str, client_id: &str, secret: Secret) -> Self {
        AppTokens {
            login: bases.login.clone(),
            tenant_id: tenant_id.to_owned(),
            client_id: client_id.to_owned(),
            secret,
            cache: Mutex::new(None),
            refused: AtomicBool::new(false),
        }
    }

    /// Whether the token endpoint's last answer refused the client id or secret (400 or 401).
    /// A wait, a failure to reach it or an unreadable answer leaves it as it was; the next
    /// token given clears it.
    #[must_use]
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    /// A token: the one held while it has more than [`RENEW_BEFORE`] left, unless `force` asks
    /// for a new one (after a 401).
    ///
    /// # Errors
    /// `Unauthorized` when the tenant, client id or secret is refused; `Throttled` when the
    /// service asks for a wait; `Offline` when it cannot be reached; `Failed` for anything else.
    pub async fn token(&self, client: &reqwest::Client, force: bool) -> Result<String, GraphError> {
        let mut cache = self.cache.lock().await;
        if !force
            && let Some((token, expires)) = cache.as_ref()
            && expires.saturating_duration_since(Instant::now()) > RENEW_BEFORE
        {
            return Ok(token.clone());
        }
        *cache = None;
        let fetched = self.fetch(client).await;
        match &fetched {
            Ok(_) => self.refused.store(false, Ordering::Relaxed),
            Err(GraphError::Unauthorized) => self.refused.store(true, Ordering::Relaxed),
            Err(_) => {}
        }
        let (token, lifetime) = fetched?;
        let now = Instant::now();
        *cache = Some((token.clone(), now.checked_add(lifetime).unwrap_or(now)));
        Ok(token)
    }

    /// Asks the token endpoint for a token with the client-credentials grant.
    async fn fetch(&self, client: &reqwest::Client) -> Result<(String, Duration), GraphError> {
        let url = join(&self.login, &[&self.tenant_id, "oauth2", "v2.0", "token"])?;
        let body = form(&[
            ("grant_type", "client_credentials"),
            ("client_id", &self.client_id),
            ("client_secret", self.secret.expose()),
            ("scope", SCOPE),
        ]);
        // The error is dropped: its text can name the address.
        let response = client
            .post(url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| GraphError::Offline)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            // The answer's text (AADSTS codes and the like) is never kept.
            return Err(match status {
                400 | 401 => GraphError::Unauthorized,
                429 | 503 => GraphError::Throttled {
                    retry_after: retry_after(response.headers()).unwrap_or(SIGN_IN_WAIT),
                },
                _ => GraphError::Failed(SIGN_IN_FAILED),
            });
        }
        let bytes = response.bytes().await.map_err(|_| GraphError::Offline)?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| GraphError::Failed(SIGN_IN_UNEXPECTED))?;
        let token = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or(GraphError::Failed(SIGN_IN_UNEXPECTED))?;
        let seconds = value
            .get("expires_in")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()))
            .ok_or(GraphError::Failed(SIGN_IN_UNEXPECTED))?;
        Ok((token.to_owned(), Duration::from_secs(seconds)))
    }
}

/// `Retry-After` in seconds, when the answer has one.
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// `pairs` as an `application/x-www-form-urlencoded` body.
pub(crate) fn form(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (name, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        encode_into(&mut out, name);
        out.push('=');
        encode_into(&mut out, value);
    }
    out
}

fn encode_into(out: &mut String, text: &str) {
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
}

// ---- the tenant behind an address ----------------------------------------------------------------

/// The SharePoint host in what the administrator typed: a bare host, a link to any page of the
/// site, or just the organisation's name (taken as `<name>.sharepoint.com`). Lower case.
///
/// # Errors
/// `Failed` with a sentence for an empty or unusable address, an address in a national cloud,
/// and any address that is not a SharePoint host.
pub fn read_address(input: &str) -> Result<String, GraphError> {
    let mut text = input.trim();
    if text.is_empty() {
        return Err(GraphError::Failed(NO_ADDRESS));
    }
    for scheme in ["https://", "http://"] {
        if text
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        {
            text = text.get(scheme.len()..).unwrap_or_default();
        }
    }
    let host = text.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or(host); // drop any user@ part
    let host = host.split(':').next().unwrap_or(host); // drop any port
    let mut host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        || host.starts_with(['.', '-'])
        || host.contains("..")
    {
        return Err(GraphError::Failed(BAD_ADDRESS));
    }
    if !host.contains('.') {
        host = format!("{host}.sharepoint.com");
    }
    // The organisation's own host is one label below sharepoint.com: what the tables accept.
    if let Some(name) = host.strip_suffix(".sharepoint.com") {
        return if name.is_empty() || name.contains('.') {
            Err(GraphError::Failed(BAD_ADDRESS))
        } else {
            Ok(host)
        };
    }
    if host.contains(".sharepoint.") {
        return Err(GraphError::Failed(NATIONAL_CLOUD));
    }
    Err(GraphError::Failed(NOT_SHAREPOINT))
}

/// The organisation's name in its SharePoint host: `contoso` for contoso.sharepoint.com,
/// contoso-my.sharepoint.com and contoso-admin.sharepoint.com.
#[must_use]
pub fn sharepoint_name(host: &str) -> &str {
    let name = host.strip_suffix(".sharepoint.com").unwrap_or(host);
    name.strip_suffix("-my")
        .or_else(|| name.strip_suffix("-admin"))
        .unwrap_or(name)
}

/// The Microsoft 365 directory (tenant) id behind a SharePoint address.
///
/// SharePoint answers a request carrying an empty bearer token with "who are you?", and that
/// answer names the tenant. If it does not, the organisation's original `name.onmicrosoft.com`
/// domain is looked up at the sign-in service. With loopback (test) bases, the SharePoint host
/// is reached at the Graph base, where the fake Graph answers for it.
///
/// # Errors
/// `Failed` for an address [`read_address`] refuses, before any request, and when no
/// organisation is found; `Offline` when neither SharePoint nor the sign-in service answers.
pub async fn sharepoint_tenant(
    client: &reqwest::Client,
    bases: &GraphBases,
    input: &str,
) -> Result<String, GraphError> {
    let host = read_address(input)?;
    let site = if bases.is_loopback() {
        bases.graph.clone()
    } else {
        Url::parse(&format!("https://{host}/")).map_err(|_| GraphError::Failed(BAD_ADDRESS))?
    };
    let asked = client
        .get(join(&site, &["_vti_bin", "client.svc"])?)
        .header(AUTHORIZATION, "Bearer")
        .timeout(LOOKUP_TIMEOUT)
        .send()
        .await;
    let mut unreachable = false;
    match &asked {
        Ok(response) => {
            for value in response.headers().get_all(WWW_AUTHENTICATE) {
                if let Some(id) = value.to_str().ok().and_then(realm) {
                    return Ok(id);
                }
            }
        }
        Err(e) => unreachable = e.is_connect() || e.is_timeout(),
    }
    drop(asked);
    let domain = format!("{}.onmicrosoft.com", sharepoint_name(&host));
    let url = join(
        &bases.login,
        &[&domain, "v2.0", ".well-known", "openid-configuration"],
    )?;
    match client.get(url).timeout(LOOKUP_TIMEOUT).send().await {
        Ok(response) if response.status().is_success() => {
            let bytes = response.bytes().await.map_err(|_| GraphError::Offline)?;
            let found = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|doc| doc.get("issuer")?.as_str().and_then(tenant_in_issuer));
            if let Some(id) = found {
                return Ok(id);
            }
        }
        Ok(_) => {}
        Err(_) => return Err(GraphError::Offline),
    }
    if unreachable {
        Err(GraphError::Offline)
    } else {
        Err(GraphError::Failed(NO_ORGANISATION))
    }
}

/// The tenant id in a `WWW-Authenticate: Bearer realm="…"` answer.
fn realm(header: &str) -> Option<String> {
    let at = header.find("realm=\"")? + "realm=\"".len();
    let rest = header.get(at..)?;
    let id = rest.get(..rest.find('"')?)?;
    is_guid(id).then(|| id.to_ascii_lowercase())
}

/// The tenant id in an issuer such as `https://login.microsoftonline.com/<id>/v2.0`.
fn tenant_in_issuer(issuer: &str) -> Option<String> {
    issuer
        .split('/')
        .find(|p| is_guid(p))
        .map(str::to_ascii_lowercase)
}

/// Whether `s` is a GUID such as a directory or application id.
pub(crate) fn is_guid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn sharepoint_addresses_in_any_form() {
        for (typed, host) in [
            ("contoso.sharepoint.com", "contoso.sharepoint.com"),
            ("  Contoso.SharePoint.com/ ", "contoso.sharepoint.com"),
            (
                "https://contoso.sharepoint.com/sites/Finance/Shared%20Documents/Forms/AllItems.aspx",
                "contoso.sharepoint.com",
            ),
            (
                "contoso-my.sharepoint.com/personal/alex",
                "contoso-my.sharepoint.com",
            ),
            ("contoso", "contoso.sharepoint.com"),
        ] {
            assert_eq!(read_address(typed).unwrap(), host, "{typed}");
        }
    }

    #[test]
    fn only_sharepoint_of_the_worldwide_cloud() {
        for bad in [
            "",
            "not an address",
            "contoso..sharepoint.com",
            ".sharepoint.com",
            // More than the one label the stored host allows.
            "a.b.sharepoint.com",
        ] {
            assert!(read_address(bad).is_err(), "{bad}");
        }
        assert_eq!(
            read_address("a.b.sharepoint.com"),
            Err(GraphError::Failed(BAD_ADDRESS))
        );
        let gov = read_address("contoso.sharepoint.us")
            .unwrap_err()
            .to_string();
        assert!(gov.contains("worldwide"), "{gov}");
        assert_eq!(
            read_address("https://northwind.sharecraft.io/libraries"),
            Err(GraphError::Failed(NOT_SHAREPOINT))
        );
    }

    #[test]
    fn organisation_name_from_any_sharepoint_host() {
        assert_eq!(sharepoint_name("contoso.sharepoint.com"), "contoso");
        assert_eq!(sharepoint_name("contoso-my.sharepoint.com"), "contoso");
        assert_eq!(sharepoint_name("contoso-admin.sharepoint.com"), "contoso");
    }

    #[test]
    fn tenant_id_from_sharepoint_and_microsoft_answers() {
        let header = r#"Bearer realm="3A5B1C2D-0000-4000-8000-1234567890AB",client_id="00000003-0000-0ff1-ce00-000000000000",trusted_issuers="x""#;
        assert_eq!(
            realm(header).as_deref(),
            Some("3a5b1c2d-0000-4000-8000-1234567890ab")
        );
        assert_eq!(realm(r#"Bearer realm="""#), None);
        assert_eq!(realm(r#"Bearer realm="unterminated"#), None);
        assert_eq!(realm("NTLM"), None);
        assert_eq!(
            tenant_in_issuer(
                "https://login.microsoftonline.com/3a5b1c2d-0000-4000-8000-1234567890ab/v2.0"
            )
            .as_deref(),
            Some("3a5b1c2d-0000-4000-8000-1234567890ab")
        );
    }

    #[test]
    fn form_bodies_are_encoded() {
        assert_eq!(
            form(&[("a", "b c"), ("scope", SCOPE), ("s", "x&y=z~")]),
            "a=b%20c&scope=https%3A%2F%2Fgraph.microsoft.com%2F.default&s=x%26y%3Dz~"
        );
    }
}
