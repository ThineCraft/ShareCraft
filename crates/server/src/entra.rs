//! Signing a person in with their work or school Microsoft account (Entra ID): the address of
//! Microsoft's sign-in page, redeeming the code for an ID token, and checking that token in full
//! before anyone is let in.
//!
//! The server is a confidential client: it redeems the code with its client secret and the PKCE
//! verifier, and keeps only the ID token. An access or refresh token in the answer is wiped
//! unread. The ID token is trusted only after [`check_id_token`]: an RS256 signature by one of
//! the organisation's published keys ([`EntraKeys`]), then who it is from, who it is for, when,
//! which sign-in, and whether the person was assigned to ShareCraft.
//!
//! Nothing here logs, and a refusal says only whether the person is not allowed or the sign-in
//! failed. Secret strings are wiped as `graph_signin` does it; its module notes say what is out
//! of reach.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;
use rsa::BoxedUint;
use rsa::PublicKey as RsaPublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::sha2::Sha256;
use rsa::signature::Verifier as _;
use rsa::traits::PublicKeyParts as _;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::graph::{GraphBases, join};
use crate::graph_auth::form;
use crate::graph_signin::{Wiped, parse_body, read_body, take_string, wipe, wipe_value};

/// The app role a person must hold to sign in.
pub(crate) const USER_ROLE: &str = "ShareCraft.User";

/// What a sign-in asks Microsoft for.
const SCOPE: &str = "openid profile email";
/// The most an ID token may be.
const MAX_ID_TOKEN: usize = 16 * 1024;
/// The difference allowed between Microsoft's clock and this one, in seconds.
const CLOCK_ALLOWANCE: i64 = 5 * 60;
/// How long one request to Microsoft may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a tenant's keys are kept.
const KEYS_LAST: Duration = Duration::from_secs(24 * 60 * 60);
/// The least time between two fetches made because the keys kept would not do: they were too
/// old, or the key asked for was not among them.
const REFETCH_GAP: Duration = Duration::from_secs(60);
/// The smallest RSA modulus a signing key may have, in bits.
const MIN_KEY_BITS: u32 = 2048;

/// What a sign-in's ID token must say.
pub(crate) struct Expected {
    pub issuer: String,
    pub client_id: String,
    pub tenant_id: String,
    pub nonce: Wiped,
}

/// Why a sign-in is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Another organisation, no `ShareCraft.User` role, or a guest.
    NotAllowed,
    /// Anything else.
    Failed,
}

/// The issuer of the tenant's ID tokens: `{login}{tenant}/v2.0`, the tenant in lower case as
/// Microsoft writes it.
///
/// # Errors
/// `Failed` when the address cannot be built.
pub(crate) fn issuer(bases: &GraphBases, tenant: &str) -> Result<String, Refusal> {
    join(&bases.login, &[&tenant.to_ascii_lowercase(), "v2.0"])
        .map(String::from)
        .map_err(|_| Refusal::Failed)
}

/// Microsoft's sign-in page, which sends the browser back to `redirect` with a code. `quiet`
/// asks Microsoft to show nothing (`prompt=none`).
///
/// # Errors
/// `Failed` when the address cannot be built.
#[allow(clippy::too_many_arguments)]
pub(crate) fn authorize_url(
    bases: &GraphBases,
    tenant: &str,
    client_id: &str,
    redirect: &str,
    state: &str,
    nonce: &str,
    challenge: &str,
    quiet: bool,
) -> Result<Url, Refusal> {
    let mut url = join(&bases.login, &[tenant, "oauth2", "v2.0", "authorize"])
        .map_err(|_| Refusal::Failed)?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("client_id", client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect)
            .append_pair("scope", SCOPE)
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("response_mode", "query");
        if quiet {
            query.append_pair("prompt", "none");
        }
    }
    Ok(url)
}

/// Redeems the code with the client secret and the verifier, and gives the ID token. Nothing else
/// of the answer is read.
///
/// # Errors
/// `Failed` when Microsoft cannot be reached, refuses, or answers without a readable ID token.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn redeem(
    client: &reqwest::Client,
    bases: &GraphBases,
    tenant: &str,
    client_id: &str,
    secret: &str,
    code: &str,
    redirect: &str,
    verifier: &str,
) -> Result<Wiped, Refusal> {
    let url =
        join(&bases.login, &[tenant, "oauth2", "v2.0", "token"]).map_err(|_| Refusal::Failed)?;
    let mut body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("client_secret", secret),
        ("code", code),
        ("redirect_uri", redirect),
        ("code_verifier", verifier),
        ("scope", SCOPE),
    ]);
    let sent = client
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(REQUEST_TIMEOUT)
        .body(body.as_bytes().to_vec())
        .send()
        .await;
    wipe(&mut body);
    let response = sent.map_err(|_| Refusal::Failed)?;
    let success = response.status().is_success();
    let answer = read_body(response).await.map_err(|_| Refusal::Failed)?;
    let mut value = parse_body(answer).ok_or(Refusal::Failed)?;
    let id_token = success
        .then(|| take_string(&mut value, "id_token"))
        .flatten();
    wipe_value(&mut value);
    id_token.ok_or(Refusal::Failed)
}

/// The three parts of an ID token of an acceptable size.
fn parts(id_token: &str) -> Result<(&str, &str, &str), Refusal> {
    if id_token.len() > MAX_ID_TOKEN {
        return Err(Refusal::Failed);
    }
    let mut parts = id_token.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(header), Some(payload), Some(signature), None) => Ok((header, payload, signature)),
        _ => Err(Refusal::Failed),
    }
}

/// A part of a token as JSON; the decoded bytes are wiped.
fn decode_json(part: &str) -> Result<Value, Refusal> {
    let bytes = URL_SAFE_NO_PAD.decode(part).map_err(|_| Refusal::Failed)?;
    parse_body(bytes).ok_or(Refusal::Failed)
}

/// The header of a token signed with RS256. Every other algorithm, `none` included, is refused,
/// and so is a header with `crit`: it names rules that must be understood, and none are.
fn rs256_header(part: &str) -> Result<Value, Refusal> {
    let header = decode_json(part)?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") || header.get("crit").is_some() {
        return Err(Refusal::Failed);
    }
    Ok(header)
}

/// The id of the key the token says it is signed with.
///
/// # Errors
/// `Failed` when the token is not an RS256 token that names its key.
pub(crate) fn token_kid(id_token: &str) -> Result<String, Refusal> {
    let (header, _, _) = parts(id_token)?;
    take_string(&mut rs256_header(header)?, "kid")
        .map(Wiped::into_inner)
        .ok_or(Refusal::Failed)
}

/// Checks an ID token in the order of section 5 of the design, refusing at the first failure,
/// and gives who signed in.
///
/// # Errors
/// `NotAllowed` for another organisation, a person without the role, or a guest; otherwise
/// `Failed`.
pub(crate) fn check_id_token(
    id_token: &str,
    key: &RsaPublicKey,
    expected: &Expected,
    now: OffsetDateTime,
) -> Result<records::EntraIdentity, Refusal> {
    let (header, payload, signature) = parts(id_token)?;
    rs256_header(header)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|bytes| Signature::try_from(bytes.as_slice()).ok())
        .ok_or(Refusal::Failed)?;
    let signed = id_token
        .get(..header.len() + 1 + payload.len())
        .ok_or(Refusal::Failed)?;
    VerifyingKey::<Sha256>::new(key.clone())
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| Refusal::Failed)?;
    let mut claims = decode_json(payload)?;
    let identity = check_claims(&mut claims, expected, now.unix_timestamp());
    wipe_value(&mut claims);
    identity
}

/// The checks on the claims of a token whose signature is good.
fn check_claims(
    claims: &mut Value,
    expected: &Expected,
    now: i64,
) -> Result<records::EntraIdentity, Refusal> {
    let text = |name: &str| claims.get(name).and_then(Value::as_str);
    let time = |name: &str| claims.get(name).and_then(Value::as_i64);
    let require = |holds: bool, refusal: Refusal| if holds { Ok(()) } else { Err(refusal) };
    let failed = Refusal::Failed;

    let issuer = text("iss").ok_or(failed)?;
    require(issuer == expected.issuer, failed)?;
    require(
        text("aud").is_some_and(|aud| aud.eq_ignore_ascii_case(&expected.client_id)),
        failed,
    )?;
    let expires = time("exp").ok_or(failed)?;
    require(expires.saturating_add(CLOCK_ALLOWANCE) > now, failed)?;
    let latest = now.saturating_add(CLOCK_ALLOWANCE);
    if claims.get("nbf").is_some() {
        require(time("nbf").is_some_and(|from| from <= latest), failed)?;
    }
    require(time("iat").is_some_and(|at| at <= latest), failed)?;
    require(text("nonce") == Some(expected.nonce.as_str()), failed)?;
    let object_id = text("oid")
        .and_then(|oid| Uuid::parse_str(oid).ok())
        .ok_or(failed)?;
    let tenant_id = text("tid")
        .filter(|tid| tid.eq_ignore_ascii_case(&expected.tenant_id))
        .and_then(|tid| Uuid::parse_str(tid).ok())
        .ok_or(Refusal::NotAllowed)?;
    let assigned = claims
        .get("roles")
        .and_then(Value::as_array)
        .is_some_and(|roles| roles.iter().any(|role| role.as_str() == Some(USER_ROLE)));
    require(assigned, Refusal::NotAllowed)?;
    // A guest carries this organisation's `tid`, but an `idp` naming where they come from.
    let member = claims
        .get("idp")
        .is_none_or(|idp| idp.as_str() == Some(issuer));
    require(member, Refusal::NotAllowed)?;

    let email = take_string(claims, "email")
        .or_else(|| take_string(claims, "preferred_username"))
        .ok_or(failed)?
        .into_inner();
    let name = take_string(claims, "name").map_or_else(|| email.clone(), Wiped::into_inner);
    Ok(records::EntraIdentity {
        tenant_id,
        object_id,
        email,
        name,
    })
}

/// One tenant's signing keys, as last fetched.
struct TenantKeys {
    keys: HashMap<String, RsaPublicKey>,
    fetched: Instant,
    /// When these were last asked for again, being too old or without the key wanted.
    refetched: Option<Instant>,
}

/// What the kept keys say about one `kid`.
enum Kept {
    Key(RsaPublicKey),
    /// Not among them, and asking again is too soon.
    Refused,
    /// They must be fetched.
    Fetch,
}

/// Each tenant's signing keys, kept for 24 hours. A token signed with a key that is not among
/// them (Microsoft changes its keys) has them fetched again, at most once a minute. Keys past
/// their 24 hours are asked for again no more often than that, and are still used for the keys
/// they hold while Microsoft cannot be reached.
pub(crate) struct EntraKeys {
    ttl: Duration,
    gap: Duration,
    tenants: Mutex<HashMap<String, TenantKeys>>,
    /// Held while fetching, so sign-ins that arrive together fetch once.
    fetching: tokio::sync::Mutex<()>,
}

impl Default for EntraKeys {
    fn default() -> Self {
        EntraKeys::with_timing(KEYS_LAST, REFETCH_GAP)
    }
}

impl EntraKeys {
    fn with_timing(ttl: Duration, gap: Duration) -> Self {
        EntraKeys {
            ttl,
            gap,
            tenants: Mutex::default(),
            fetching: tokio::sync::Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, TenantKeys>> {
        // The map holds no invariant a panic elsewhere could break.
        self.tenants.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn kept(&self, tenant: &str, kid: &str) -> Kept {
        let tenants = self.lock();
        let Some(kept) = tenants.get(tenant) else {
            return Kept::Fetch;
        };
        let asked_lately = kept.refetched.is_some_and(|at| at.elapsed() < self.gap);
        let current = kept.fetched.elapsed() < self.ttl;
        match kept.keys.get(kid) {
            Some(key) if current || asked_lately => Kept::Key(key.clone()),
            None if asked_lately => Kept::Refused,
            _ => Kept::Fetch,
        }
    }

    /// The tenant's key named `kid`.
    ///
    /// # Errors
    /// `Failed` when the keys cannot be fetched or hold no such key.
    pub(crate) async fn key(
        &self,
        client: &reqwest::Client,
        bases: &GraphBases,
        tenant: &str,
        kid: &str,
    ) -> Result<RsaPublicKey, Refusal> {
        let tenant = tenant.to_ascii_lowercase();
        if let Kept::Key(key) = self.kept(&tenant, kid) {
            return Ok(key);
        }
        let _fetching = self.fetching.lock().await;
        // Another sign-in may have fetched while this one waited.
        match self.kept(&tenant, kid) {
            Kept::Key(key) => return Ok(key),
            Kept::Refused => return Err(Refusal::Failed),
            Kept::Fetch => {}
        }
        // Noted before asking, so a fetch that fails counts too.
        if let Some(kept) = self.lock().get_mut(&tenant) {
            kept.refetched = Some(Instant::now());
        }
        match fetch_keys(client, bases, &tenant).await {
            Ok(keys) => {
                let key = keys.get(kid).cloned();
                self.keep(tenant, keys);
                key.ok_or(Refusal::Failed)
            }
            // Only keys too old can hold `kid` here: they serve until new ones are had.
            Err(refusal) => self
                .lock()
                .get(&tenant)
                .and_then(|kept| kept.keys.get(kid).cloned())
                .ok_or(refusal),
        }
    }

    /// Fetches the tenant's keys once, to learn that Microsoft knows the tenant.
    ///
    /// # Errors
    /// `Failed` when they cannot be fetched or there are none.
    pub(crate) async fn check_tenant(
        &self,
        client: &reqwest::Client,
        bases: &GraphBases,
        tenant: &str,
    ) -> Result<(), Refusal> {
        let tenant = tenant.to_ascii_lowercase();
        let _fetching = self.fetching.lock().await;
        let keys = fetch_keys(client, bases, &tenant).await?;
        self.keep(tenant, keys);
        Ok(())
    }

    fn keep(&self, tenant: String, keys: HashMap<String, RsaPublicKey>) {
        let mut tenants = self.lock();
        let refetched = tenants.get(&tenant).and_then(|kept| kept.refetched);
        tenants.insert(
            tenant,
            TenantKeys {
                keys,
                fetched: Instant::now(),
                refetched,
            },
        );
    }
}

/// The RSA signing keys the tenant publishes, by `kid`; other entries are skipped.
async fn fetch_keys(
    client: &reqwest::Client,
    bases: &GraphBases,
    tenant: &str,
) -> Result<HashMap<String, RsaPublicKey>, Refusal> {
    let url =
        join(&bases.login, &[tenant, "discovery", "v2.0", "keys"]).map_err(|_| Refusal::Failed)?;
    let response = client
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| Refusal::Failed)?;
    if !response.status().is_success() {
        return Err(Refusal::Failed);
    }
    let body = read_body(response).await.map_err(|_| Refusal::Failed)?;
    let value = parse_body(body).ok_or(Refusal::Failed)?;
    let keys: HashMap<String, RsaPublicKey> = value
        .get("keys")
        .and_then(Value::as_array)
        .ok_or(Refusal::Failed)?
        .iter()
        .filter_map(rsa_key)
        .collect();
    if keys.is_empty() {
        return Err(Refusal::Failed);
    }
    Ok(keys)
}

/// One entry of the key set, if it is an RSA key with a `kid`, not marked for anything but
/// signing, of at least [`MIN_KEY_BITS`].
fn rsa_key(entry: &Value) -> Option<(String, RsaPublicKey)> {
    let text = |name: &str| entry.get(name).and_then(Value::as_str);
    let number = |name: &str| {
        let bytes = URL_SAFE_NO_PAD.decode(text(name)?).ok()?;
        Some(BoxedUint::from_be_slice_vartime(&bytes))
    };
    let for_signing = entry
        .get("use")
        .is_none_or(|purpose| purpose.as_str() == Some("sig"));
    if text("kty")? != "RSA" || !for_signing {
        return None;
    }
    let key = RsaPublicKey::new(number("n")?, number("e")?).ok()?;
    if key.n().bit_width_vartime() < MIN_KEY_BITS {
        return None;
    }
    Some((text("kid")?.to_owned(), key))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::routing::{get, post};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use rsa::pkcs1v15::SigningKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::sha2::Sha256;
    use rsa::signature::{SignatureEncoding, Signer};
    use rsa::traits::PublicKeyParts;
    use rsa::{BoxedUint, PrivateKey};
    use serde_json::json;

    use super::*;

    const TENANT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
    const OTHER_TENANT: &str = "99999999-9999-4999-8999-999999999999";
    const CLIENT: &str = "11111111-2222-4333-8444-555555555555";
    const OID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const NONCE: &str = "n-1";
    const NOW: i64 = 1_800_000_000;
    const PEM: &str = include_str!("../tests/data/entra-test-key.pem");

    fn private_key() -> PrivateKey {
        PrivateKey::from_pkcs8_pem(PEM).unwrap()
    }

    fn public_key() -> RsaPublicKey {
        private_key().to_public_key()
    }

    fn other_key() -> RsaPublicKey {
        let key = public_key();
        let mut n = key.n().to_be_bytes_trimmed_vartime().to_vec();
        let at = n.len() - 2;
        n[at] ^= 0x10;
        RsaPublicKey::new(BoxedUint::from_be_slice_vartime(&n), key.e().clone()).unwrap()
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(NOW).unwrap()
    }

    fn expected() -> Expected {
        Expected {
            issuer: issuer(&GraphBases::production().unwrap(), TENANT).unwrap(),
            client_id: CLIENT.to_owned(),
            tenant_id: TENANT.to_owned(),
            nonce: Wiped::new(NONCE.to_owned()),
        }
    }

    fn claims() -> Value {
        json!({
            "iss": format!("https://login.microsoftonline.com/{TENANT}/v2.0"),
            "aud": CLIENT,
            "exp": NOW + 3600,
            "nbf": NOW,
            "iat": NOW,
            "nonce": NONCE,
            "oid": OID,
            "tid": TENANT,
            "roles": ["ShareCraft.User"],
            "email": "ann@contoso.test",
            "preferred_username": "ann.upn@contoso.test",
            "name": "Ann Example",
        })
    }

    fn signed(header: &Value, claims: &Value) -> String {
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = SigningKey::<Sha256>::new(private_key())
            .sign(input.as_bytes())
            .to_vec();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn token(claims: &Value) -> String {
        signed(&json!({"alg": "RS256", "typ": "JWT", "kid": "a"}), claims)
    }

    fn with(name: &str, value: Value) -> Value {
        let mut claims = claims();
        claims[name] = value;
        claims
    }

    fn without(name: &str) -> Value {
        let mut claims = claims();
        claims.as_object_mut().unwrap().remove(name);
        claims
    }

    fn check(token: &str) -> Result<records::EntraIdentity, Refusal> {
        check_id_token(token, &public_key(), &expected(), now())
    }

    #[test]
    fn good_token_gives_the_identity() {
        assert_eq!(
            expected().issuer,
            format!("https://login.microsoftonline.com/{TENANT}/v2.0")
        );
        // Microsoft's issuer is lower-case, however the tenant was written.
        let bases = GraphBases::production().unwrap();
        assert_eq!(
            issuer(&bases, &TENANT.to_ascii_uppercase()).unwrap(),
            expected().issuer
        );
        let identity = check(&token(&claims())).unwrap();
        assert_eq!(identity.tenant_id.to_string(), TENANT);
        assert_eq!(identity.object_id.to_string(), OID);
        assert_eq!(identity.email, "ann@contoso.test");
        assert_eq!(identity.name, "Ann Example");
        // The audience is compared without case, a home `idp` is a member, and the name falls
        // back to the email.
        let upper = with("aud", json!(CLIENT.to_ascii_uppercase()));
        assert!(check(&token(&upper)).is_ok());
        let home = with("idp", json!(expected().issuer));
        assert!(check(&token(&home)).is_ok());
        let nameless = check(&token(&without("name"))).unwrap();
        assert_eq!(nameless.name, "ann@contoso.test");
        assert!(check(&token(&without("nbf"))).is_ok());
    }

    #[test]
    fn email_falls_back_to_preferred_username() {
        let identity = check(&token(&without("email"))).unwrap();
        assert_eq!(identity.email, "ann.upn@contoso.test");
        let mut neither = without("email");
        neither
            .as_object_mut()
            .unwrap()
            .remove("preferred_username");
        assert_eq!(check(&token(&neither)).unwrap_err(), Refusal::Failed);
    }

    #[test]
    fn each_check_refuses_on_its_own() {
        use Refusal::{Failed, NotAllowed};
        let good = token(&claims());
        let (input, signature) = good.rsplit_once('.').unwrap();
        let mut bytes = URL_SAFE_NO_PAD.decode(signature).unwrap();
        bytes[0] ^= 1;
        let bad_signature = format!("{input}.{}", URL_SAFE_NO_PAD.encode(bytes));
        let none = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none","kid":"a"}"#),
            URL_SAFE_NO_PAD.encode(claims().to_string())
        );
        let hs256 = signed(&json!({"alg": "HS256", "kid": "a"}), &claims());
        for (what, token) in [
            ("alg none", none),
            ("alg HS256", hs256),
            ("bad signature", bad_signature),
            ("two parts", input.to_owned()),
            ("four parts", format!("{good}.x")),
        ] {
            assert_eq!(check(&token).unwrap_err(), Failed, "{what}");
        }
        assert_eq!(
            check_id_token(&good, &other_key(), &expected(), now()).unwrap_err(),
            Failed,
            "other key"
        );

        let other_issuer = format!("https://login.microsoftonline.com/{OTHER_TENANT}/v2.0");
        let other_idp = format!("https://sts.windows.net/{OTHER_TENANT}/");
        for (what, claims, refusal) in [
            ("iss", with("iss", json!(other_issuer)), Failed),
            ("aud", with("aud", json!(OTHER_TENANT)), Failed),
            ("aud list", with("aud", json!([CLIENT])), Failed),
            ("exp past", with("exp", json!(NOW - 301)), Failed),
            ("exp missing", without("exp"), Failed),
            ("nbf ahead", with("nbf", json!(NOW + 301)), Failed),
            ("nbf text", with("nbf", json!("soon")), Failed),
            ("iat ahead", with("iat", json!(NOW + 301)), Failed),
            ("iat missing", without("iat"), Failed),
            ("nonce", with("nonce", json!("n-2")), Failed),
            ("nonce missing", without("nonce"), Failed),
            ("oid missing", without("oid"), Failed),
            ("oid text", with("oid", json!("not-a-guid")), Failed),
            ("tid", with("tid", json!(OTHER_TENANT)), NotAllowed),
            ("roles missing", without("roles"), NotAllowed),
            ("roles other", with("roles", json!(["Other"])), NotAllowed),
            ("guest", with("idp", json!(other_idp)), NotAllowed),
        ] {
            assert_eq!(check(&token(&claims)).unwrap_err(), refusal, "{what}");
        }
    }

    #[test]
    fn clock_allowance_is_five_minutes() {
        assert!(check(&token(&with("exp", json!(NOW - 299)))).is_ok());
        assert!(check(&token(&with("nbf", json!(NOW + 299)))).is_ok());
        assert!(check(&token(&with("iat", json!(NOW + 299)))).is_ok());
    }

    #[test]
    fn oversized_token_is_refused() {
        let long = "a".repeat(16 * 1024 + 1);
        assert_eq!(check(&long).unwrap_err(), Refusal::Failed);
        assert_eq!(token_kid(&long).unwrap_err(), Refusal::Failed);
        // A token that is right in every other way is refused for its size alone.
        let padded = token(&with("padding", json!("x".repeat(16 * 1024))));
        assert_eq!(check(&padded).unwrap_err(), Refusal::Failed);
    }

    #[test]
    fn the_kid_is_read_only_from_an_rs256_header() {
        assert_eq!(token_kid(&token(&claims())).unwrap(), "a");
        for header in [
            json!({"alg": "none", "kid": "a"}),
            json!({"alg": "HS256", "kid": "a"}),
            json!({"alg": "RS256"}),
        ] {
            assert_eq!(
                token_kid(&signed(&header, &claims())).unwrap_err(),
                Refusal::Failed,
                "{header}"
            );
        }
    }

    #[test]
    fn authorize_url_has_exactly_the_parameters() {
        let bases = GraphBases::production().unwrap();
        let build = |quiet| {
            authorize_url(
                &bases,
                TENANT,
                CLIENT,
                "https://sc.test/api/auth/microsoft/callback",
                "st",
                "no",
                "ch",
                quiet,
            )
            .unwrap()
        };
        let pairs = |url: &Url| {
            url.query_pairs()
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect::<Vec<_>>()
        };
        let mut wanted: Vec<(String, String)> = [
            ("client_id", CLIENT),
            ("response_type", "code"),
            (
                "redirect_uri",
                "https://sc.test/api/auth/microsoft/callback",
            ),
            ("scope", "openid profile email"),
            ("state", "st"),
            ("nonce", "no"),
            ("code_challenge", "ch"),
            ("code_challenge_method", "S256"),
            ("response_mode", "query"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        let url = build(false);
        assert_eq!(
            url.as_str().split('?').next().unwrap(),
            format!("https://login.microsoftonline.com/{TENANT}/oauth2/v2.0/authorize")
        );
        assert_eq!(pairs(&url), wanted);
        wanted.push(("prompt".to_owned(), "none".to_owned()));
        assert_eq!(pairs(&build(true)), wanted);
    }

    // ---- against a local server -----------------------------------------------------------------

    async fn serve(app: Router) -> GraphBases {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        GraphBases::loopback(&base, &base).unwrap()
    }

    fn jwks(kids: &[&str]) -> String {
        let key = public_key();
        let n = URL_SAFE_NO_PAD.encode(key.n().to_be_bytes_trimmed_vartime());
        let e = URL_SAFE_NO_PAD.encode(key.e().to_be_bytes_trimmed_vartime());
        let mut keys = vec![
            json!({"kty": "EC", "kid": "ec"}),
            json!({"kty": "RSA", "kid": "broken", "n": "!!", "e": e}),
            json!({"kty": "RSA", "n": n, "e": e}),
        ];
        keys.extend(
            kids.iter()
                .map(|kid| json!({"kty": "RSA", "kid": kid, "n": n, "e": e})),
        );
        json!({ "keys": keys }).to_string()
    }

    /// A keys address that answers with each of `sets` in turn, the last one for ever after,
    /// and counts the requests.
    async fn keys_server(sets: &[&[&str]]) -> (GraphBases, Arc<AtomicUsize>) {
        let bodies: Arc<Vec<String>> = Arc::new(sets.iter().map(|set| jwks(set)).collect());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let app = Router::new().route(
            &format!("/{TENANT}/discovery/v2.0/keys"),
            get(move || {
                let at = seen.fetch_add(1, Ordering::SeqCst).min(bodies.len() - 1);
                let body = bodies[at].clone();
                async move { body }
            }),
        );
        (serve(app).await, count)
    }

    #[test]
    fn an_issuer_that_cannot_be_built_is_refused() {
        let mut bases = GraphBases::production().unwrap();
        bases.login = Url::parse("mailto:nobody@invalid.test").unwrap();
        assert_eq!(issuer(&bases, TENANT).unwrap_err(), Refusal::Failed);
    }

    #[test]
    fn a_header_with_crit_is_refused() {
        let token = signed(
            &json!({"alg": "RS256", "kid": "a", "crit": ["b64"], "b64": true}),
            &claims(),
        );
        assert_eq!(token_kid(&token).unwrap_err(), Refusal::Failed);
        assert_eq!(check(&token).unwrap_err(), Refusal::Failed);
    }

    #[test]
    fn keys_not_for_signing_or_too_small_are_skipped() {
        let key = public_key();
        let n = key.n().to_be_bytes_trimmed_vartime();
        let e = URL_SAFE_NO_PAD.encode(key.e().to_be_bytes_trimmed_vartime());
        let entry =
            |n: &[u8]| json!({"kty": "RSA", "kid": "a", "n": URL_SAFE_NO_PAD.encode(n), "e": e});
        let with_use = |value: Value| {
            let mut entry = entry(&n);
            entry["use"] = value;
            entry
        };
        assert!(rsa_key(&entry(&n)).is_some());
        assert!(rsa_key(&with_use(json!("sig"))).is_some());
        assert!(rsa_key(&with_use(json!("enc"))).is_none());
        assert!(rsa_key(&with_use(json!(1))).is_none());

        // An odd number of 2,040 bits is a well-formed public key, and too small.
        let mut small = n[..255].to_vec();
        small[0] |= 0x80;
        small[254] |= 1;
        assert!(rsa_key(&entry(&small)).is_none());
        // Leading zeros do not make it bigger.
        let mut padded = vec![0];
        padded.extend_from_slice(&small);
        assert!(rsa_key(&entry(&padded)).is_none());
    }

    #[tokio::test]
    async fn expired_keys_are_asked_for_once_a_gap_and_kept_while_microsoft_is_away() {
        // The second set has no usable key, so that fetch and every later one fails.
        let (bases, count) = keys_server(&[&["a"], &[]]).await;
        let client = crate::graph::http_client().unwrap();
        let keys = EntraKeys::with_timing(Duration::ZERO, REFETCH_GAP);
        for _ in 0..4 {
            assert_eq!(
                keys.key(&client, &bases, TENANT, "a").await.unwrap(),
                public_key()
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 2, "once a minute");
        assert_eq!(
            keys.key(&client, &bases, TENANT, "c").await.unwrap_err(),
            Refusal::Failed
        );
        assert_eq!(count.load(Ordering::SeqCst), 2);

        // Once the gap has passed it asks again, and still has the old keys.
        let (bases, count) = keys_server(&[&["a"], &[]]).await;
        let keys = EntraKeys::with_timing(Duration::ZERO, Duration::ZERO);
        for _ in 0..3 {
            assert!(keys.key(&client, &bases, TENANT, "a").await.is_ok());
        }
        assert!(keys.key(&client, &bases, TENANT, "c").await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn unknown_kid_refetches_once() {
        let (bases, count) = keys_server(&[&["a"], &["a", "b"]]).await;
        let client = crate::graph::http_client().unwrap();
        let keys = EntraKeys::default();
        assert_eq!(
            keys.key(&client, &bases, TENANT, "a").await.unwrap(),
            public_key()
        );
        assert!(keys.key(&client, &bases, TENANT, "b").await.is_ok());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        for unknown in ["c", "broken", "ec"] {
            assert_eq!(
                keys.key(&client, &bases, TENANT, unknown)
                    .await
                    .unwrap_err(),
                Refusal::Failed
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 2, "once a minute");

        // Once the gap has passed, an unknown kid asks again.
        let (bases, count) = keys_server(&[&["a"]]).await;
        let keys = EntraKeys::with_timing(KEYS_LAST, Duration::ZERO);
        assert!(keys.key(&client, &bases, TENANT, "a").await.is_ok());
        for _ in 0..2 {
            assert!(keys.key(&client, &bases, TENANT, "c").await.is_err());
        }
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn keys_are_cached_for_a_day() {
        let (bases, count) = keys_server(&[&["a"]]).await;
        let client = crate::graph::http_client().unwrap();
        let keys = EntraKeys::default();
        assert_eq!(keys.ttl, Duration::from_secs(24 * 60 * 60));
        assert_eq!(keys.gap, Duration::from_secs(60));
        for _ in 0..2 {
            assert!(keys.key(&client, &bases, TENANT, "a").await.is_ok());
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // Keys past their time are fetched again.
        let keys = EntraKeys::with_timing(Duration::ZERO, REFETCH_GAP);
        for _ in 0..2 {
            assert!(keys.key(&client, &bases, TENANT, "a").await.is_ok());
        }
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn checking_a_tenant_fetches_its_keys_once() {
        let (bases, count) = keys_server(&[&["a"]]).await;
        let client = crate::graph::http_client().unwrap();
        let keys = EntraKeys::default();
        keys.check_tenant(&client, &bases, TENANT).await.unwrap();
        assert!(keys.key(&client, &bases, TENANT, "a").await.is_ok());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            keys.check_tenant(&client, &bases, OTHER_TENANT)
                .await
                .unwrap_err(),
            Refusal::Failed
        );
        let (empty, _) = keys_server(&[&[]]).await;
        assert!(
            EntraKeys::default()
                .check_tenant(&client, &empty, TENANT)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn redeem_posts_the_code_and_gives_only_the_id_token() {
        let posted = Arc::new(Mutex::new(String::new()));
        let seen = posted.clone();
        let app = Router::new().route(
            &format!("/{TENANT}/oauth2/v2.0/token"),
            post(move |body: String| {
                let good = body.contains("code=good");
                *seen.lock().unwrap() = body;
                async move {
                    if good {
                        (
                            axum::http::StatusCode::OK,
                            r#"{"access_token":"a","refresh_token":"r","id_token":"i.d.t"}"#,
                        )
                    } else {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            r#"{"error":"invalid_grant","id_token":"i.d.t"}"#,
                        )
                    }
                }
            }),
        );
        let bases = serve(app).await;
        let client = crate::graph::http_client().unwrap();
        let ask = |code: &'static str| {
            let (client, bases) = (client.clone(), bases.clone());
            async move {
                redeem(
                    &client,
                    &bases,
                    TENANT,
                    CLIENT,
                    "s e",
                    code,
                    "https://sc.test/cb",
                    "ver",
                )
                .await
                .map(Wiped::into_inner)
            }
        };
        assert_eq!(ask("good").await.unwrap(), "i.d.t");
        assert_eq!(
            *posted.lock().unwrap(),
            format!(
                "grant_type=authorization_code&client_id={CLIENT}&client_secret=s%20e&code=good\
                 &redirect_uri=https%3A%2F%2Fsc.test%2Fcb&code_verifier=ver\
                 &scope=openid%20profile%20email"
            )
        );
        assert_eq!(ask("bad").await.unwrap_err(), Refusal::Failed);
    }
}
