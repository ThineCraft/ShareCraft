//! The fake Graph's device-code sign-in, directory and site-permission routes, called with a
//! plain HTTP client. No request leaves the machine and every credential here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

use base64::Engine as _;
use fake_graph::{Admin, Config, DirStep, FakeGraph, Lag, LagOf, Role};
use serde_json::{Value, json};

const GRAPH_APP: &str = "00000003-0000-0000-c000-000000000000";
const SITES_SELECTED: &str = "883ea226-0bf2-4a8f-9f9d-92c9162a727d";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const ALL_SCOPES: &str = "openid Application.ReadWrite.All AppRoleAssignment.ReadWrite.All \
                          Sites.FullControl.All";

fn enc(text: &str) -> String {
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

async fn send(
    fake: &FakeGraph,
    method: &str,
    target: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<String>,
    form: bool,
) -> (u16, Value) {
    let client = reqwest::Client::new();
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = client.request(method, format!("{}{target}", fake.graph_base()));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(body) = body {
        request = request
            .header(
                "Content-Type",
                if form {
                    "application/x-www-form-urlencoded"
                } else {
                    "application/json"
                },
            )
            .body(body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call(
    fake: &FakeGraph,
    method: &str,
    target: &str,
    token: &str,
    body: Option<Value>,
) -> (u16, Value) {
    send(
        fake,
        method,
        target,
        Some(token),
        &[],
        body.map(|b| b.to_string()),
        false,
    )
    .await
}

async fn post_form(fake: &FakeGraph, target: &str, fields: &[(&str, &str)]) -> (u16, Value) {
    let body = fields
        .iter()
        .map(|(n, v)| format!("{}={}", enc(n), enc(v)))
        .collect::<Vec<_>>()
        .join("&");
    send(fake, "POST", target, None, &[], Some(body), true).await
}

fn admin(fake: &FakeGraph, roles: &[Role], sites: &[&str]) -> Admin {
    Admin {
        tid: fake.config().tenant_id,
        name: "admin@fake.onmicrosoft.com".to_owned(),
        roles: roles.to_vec(),
        sites: sites.iter().map(|s| (*s).to_owned()).collect(),
    }
}

async fn device_code(fake: &FakeGraph, scope: &str) -> Value {
    let (status, body) = post_form(
        fake,
        "/organizations/oauth2/v2.0/devicecode",
        &[("client_id", "setup-client"), ("scope", scope)],
    )
    .await;
    assert_eq!(status, 200);
    body
}

async fn poll(fake: &FakeGraph, device: &str) -> (u16, Value) {
    post_form(
        fake,
        "/organizations/oauth2/v2.0/token",
        &[
            ("grant_type", DEVICE_GRANT),
            ("client_id", "setup-client"),
            ("device_code", device),
        ],
    )
    .await
}

/// Signs in as `admin` with `scope` and returns the delegated access token.
async fn sign_in(fake: &FakeGraph, scope: &str, who: Admin) -> String {
    let code = device_code(fake, scope).await;
    let user = code["user_code"].as_str().unwrap();
    assert!(fake.approve_device(user, who));
    let (status, body) = poll(fake, code["device_code"].as_str().unwrap()).await;
    assert_eq!(status, 200, "{body}");
    body["access_token"].as_str().unwrap().to_owned()
}

async fn app_token(fake: &FakeGraph, app_id: &str, secret: &str) -> (u16, Value) {
    let tenant = fake.config().tenant_id;
    post_form(
        fake,
        &format!("/{tenant}/oauth2/v2.0/token"),
        &[
            ("grant_type", "client_credentials"),
            ("client_id", app_id),
            ("client_secret", secret),
        ],
    )
    .await
}

fn upsert_body() -> Value {
    json!({
        "displayName": "ShareCraft",
        "signInAudience": "AzureADMyOrg",
        "requiredResourceAccess": [{
            "resourceAppId": GRAPH_APP,
            "resourceAccess": [{ "id": SITES_SELECTED, "type": "Role" }]
        }]
    })
}

async fn upsert(fake: &FakeGraph, token: &str, name: &str) -> (u16, Value) {
    send(
        fake,
        "PATCH",
        &format!("/v1.0/applications(uniqueName='{name}')"),
        Some(token),
        &[("Prefer", "create-if-missing")],
        Some(upsert_body().to_string()),
        false,
    )
    .await
}

struct Made {
    object_id: String,
    app_id: String,
    sp_id: String,
    graph_sp: String,
}

/// An app with its service principal, and no consent yet.
async fn make_app(fake: &FakeGraph, token: &str, name: &str) -> Made {
    let (status, _) = upsert(fake, token, name).await;
    assert_eq!(status, 201);
    let (status, app) = call(
        fake,
        "GET",
        &format!("/v1.0/applications(uniqueName='{name}')"),
        token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    let app_id = app["appId"].as_str().unwrap().to_owned();
    let (status, sp) = call(
        fake,
        "POST",
        "/v1.0/servicePrincipals",
        token,
        Some(json!({"appId": app_id})),
    )
    .await;
    assert_eq!(status, 201);
    let (status, graph) = call(
        fake,
        "GET",
        &format!("/v1.0/servicePrincipals(appId='{GRAPH_APP}')"),
        token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    Made {
        object_id: app["id"].as_str().unwrap().to_owned(),
        app_id,
        sp_id: sp["id"].as_str().unwrap().to_owned(),
        graph_sp: graph["id"].as_str().unwrap().to_owned(),
    }
}

async fn consent(fake: &FakeGraph, token: &str, made: &Made) -> u16 {
    call(
        fake,
        "POST",
        &format!(
            "/v1.0/servicePrincipals/{}/appRoleAssignedTo",
            made.graph_sp
        ),
        token,
        Some(json!({
            "principalId": made.sp_id,
            "resourceId": made.graph_sp,
            "appRoleId": SITES_SELECTED,
        })),
    )
    .await
    .0
}

async fn add_password(fake: &FakeGraph, token: &str, made: &Made) -> (u16, Value) {
    call(
        fake,
        "POST",
        &format!("/v1.0/applications/{}/addPassword", made.object_id),
        token,
        Some(json!({"passwordCredential": {
            "displayName": "ShareCraft test",
            "endDateTime": "2027-11-27T00:00:00Z",
        }})),
    )
    .await
}

fn fake() -> FakeGraph {
    FakeGraph::start(Config::default()).unwrap()
}

#[tokio::test]
async fn device_code_pends_until_approved() {
    let fake = fake();
    let code = device_code(&fake, "openid Application.ReadWrite.All").await;
    let user = code["user_code"].as_str().unwrap();
    assert_eq!(user.len(), 9);
    assert_eq!(user.as_bytes().get(4), Some(&b'-'));
    assert_eq!(
        code["verification_uri"],
        format!("{}/device", fake.graph_base())
    );
    assert!(code["expires_in"].as_u64().unwrap() > 0);
    assert!(code["interval"].as_u64().unwrap() > 0);
    assert!(code["message"].as_str().unwrap().contains(user));
    assert_eq!(
        fake.scopes_asked(),
        vec!["openid Application.ReadWrite.All".to_owned()]
    );
    assert_eq!(fake.last_user_code().as_deref(), Some(user));

    let device = code["device_code"].as_str().unwrap();
    for _ in 0..2 {
        let (status, body) = poll(&fake, device).await;
        assert_eq!(status, 400);
        assert_eq!(body["error"], "authorization_pending");
    }
    let who = admin(&fake, &[Role::GlobalAdmin], &[]);
    let tid = who.tid.clone();
    assert!(fake.approve_device(user, who));
    let (status, body) = poll(&fake, device).await;
    assert_eq!(status, 200);
    assert!(!body["access_token"].as_str().unwrap().is_empty());
    assert!(body["expires_in"].as_u64().unwrap() > 0);
    assert!(body.get("refresh_token").is_none());
    let id_token = body["id_token"].as_str().unwrap();
    let parts: Vec<&str> = id_token.split('.').collect();
    assert_eq!(parts.len(), 3);
    assert!(parts[2].is_empty(), "the id token is unsigned");
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .unwrap();
    let claims: Value = serde_json::from_slice(&claims).unwrap();
    assert_eq!(claims["tid"], tid);
    assert_eq!(claims["preferred_username"], "admin@fake.onmicrosoft.com");
    assert_eq!(fake.polls(), 3);
}

#[tokio::test]
async fn refresh_token_only_with_offline_access() {
    let fake = fake();
    let code = device_code(&fake, "openid offline_access").await;
    assert!(fake.approve_device(
        code["user_code"].as_str().unwrap(),
        admin(&fake, &[Role::GlobalAdmin], &[])
    ));
    let (status, body) = poll(&fake, code["device_code"].as_str().unwrap()).await;
    assert_eq!(status, 200);
    assert!(body["refresh_token"].as_str().is_some());
    assert!(
        fake.scopes_asked()
            .iter()
            .any(|s| s.contains("offline_access"))
    );
}

#[tokio::test]
async fn declined_expired_slow_down_and_codes() {
    let fake = fake();
    let mut devices = Vec::new();
    for _ in 0..5 {
        let code = device_code(&fake, "openid").await;
        devices.push((
            code["user_code"].as_str().unwrap().to_owned(),
            code["device_code"].as_str().unwrap().to_owned(),
        ));
    }
    let word = |body: &Value| body["error"].as_str().unwrap().to_owned();
    assert!(fake.decline_device(&devices[0].0));
    let (status, body) = poll(&fake, &devices[0].1).await;
    assert_eq!(
        (status, word(&body)),
        (400, "authorization_declined".into())
    );

    assert!(fake.expire_device(&devices[1].0));
    let (status, body) = poll(&fake, &devices[1].1).await;
    assert_eq!((status, word(&body)), (400, "expired_token".into()));

    assert!(fake.slow_down_device(&devices[2].0));
    let (_, body) = poll(&fake, &devices[2].1).await;
    assert_eq!(word(&body), "slow_down");
    let (_, body) = poll(&fake, &devices[2].1).await;
    assert_eq!(word(&body), "authorization_pending");

    assert!(fake.refuse_device(&devices[3].0, &[53003]));
    let (status, body) = poll(&fake, &devices[3].1).await;
    assert_eq!(status, 400);
    assert_eq!(body["error_codes"], json!([53003]));
    assert!(body["error"].as_str().is_some());

    assert!(!fake.decline_device("NOPE-NOPE"));
    let (status, body) = poll(&fake, "unknown-device-code").await;
    assert_eq!(status, 400);
    assert_eq!(word(&body), "bad_verification_code");
}

#[tokio::test]
async fn upsert_keeps_and_reports_redirect_uris() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::CloudAppAdmin], &[])).await;
    let mut body = upsert_body();
    body["publicClient"] = json!({"redirectUris": ["https://a.example/cb", "http://localhost/"]});
    let path = "/v1.0/applications(uniqueName='uris')";
    let (status, _) = send(
        &fake,
        "PATCH",
        path,
        Some(&token),
        &[("Prefer", "create-if-missing")],
        Some(body.to_string()),
        false,
    )
    .await;
    assert_eq!(status, 201);
    let expected = vec![
        "https://a.example/cb".to_owned(),
        "http://localhost/".to_owned(),
    ];
    assert_eq!(fake.apps().remove(0).redirect_uris, expected);
    let (status, app) = call(&fake, "GET", path, &token, None).await;
    assert_eq!(status, 200);
    assert_eq!(app["publicClient"]["redirectUris"], json!(expected));
}
#[tokio::test]
async fn upsert_makes_then_updates_and_refuses_deleted() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::CloudAppAdmin], &[])).await;
    let (status, made) = upsert(&fake, &token, "sharecraft-one").await;
    assert_eq!(status, 201);
    assert!(made.get("passwordCredentials").is_some());
    let (status, _) = upsert(&fake, &token, "sharecraft-one").await;
    assert_eq!(status, 204);
    assert_eq!(fake.apps().len(), 1);
    let app = fake.apps().remove(0);
    assert_eq!(app.unique_name.as_deref(), Some("sharecraft-one"));
    assert_eq!(app.display_name, "ShareCraft");
    assert!(app.single_tenant);
    assert_eq!(app.role_ids, vec![SITES_SELECTED.to_owned()]);

    // Without the header a missing app is 404, and nothing is made.
    let (status, _) = send(
        &fake,
        "PATCH",
        "/v1.0/applications(uniqueName='sharecraft-two')",
        Some(&token),
        &[],
        Some(upsert_body().to_string()),
        false,
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(fake.apps().len(), 1);

    assert!(fake.delete_app(&app.object_id));
    let (status, _) = upsert(&fake, &token, "sharecraft-one").await;
    assert_eq!(status, 400);
    assert!(fake.apps().iter().all(|a| a.deleted));

    // Deleted items list it, and restoring it lets the upsert update it again.
    let (status, list) = call(
        &fake,
        "GET",
        "/v1.0/directory/deletedItems/microsoft.graph.application?$select=id,uniqueName&$top=999",
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(list["value"][0]["id"], app.object_id);
    assert_eq!(list["value"][0]["uniqueName"], "sharecraft-one");
    let restore = format!("/v1.0/directory/deletedItems/{}/restore", app.object_id);
    // A form body, as PowerShell sends a bodyless POST, is refused as Graph does.
    let (status, _) = send(
        &fake,
        "POST",
        &restore,
        Some(&token),
        &[("Content-Type", "application/x-www-form-urlencoded")],
        None,
        false,
    )
    .await;
    assert_eq!(status, 415);
    let (status, back) = call(&fake, "POST", &restore, &token, None).await;
    assert_eq!(status, 200);
    assert_eq!(back["appId"], app.app_id);
    let (status, _) = call(&fake, "POST", &restore, &token, None).await;
    assert_eq!(status, 404, "nothing left to restore");
    let (status, _) = upsert(&fake, &token, "sharecraft-one").await;
    assert_eq!(status, 204);
    assert!(fake.apps().iter().all(|a| !a.deleted));
}

#[tokio::test]
async fn applications_are_found_four_ways() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::AppAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-find").await;
    for target in [
        "/v1.0/applications(uniqueName='sharecraft-find')".to_owned(),
        format!("/v1.0/applications/{}", made.object_id),
        format!("/v1.0/applications(appId='{}')", made.app_id),
    ] {
        let (status, app) = call(&fake, "GET", &target, &token, None).await;
        assert_eq!(status, 200, "{target}");
        assert_eq!(app["id"], made.object_id);
        assert_eq!(app["appId"], made.app_id);
        assert_eq!(app["uniqueName"], "sharecraft-find");
    }
    let (status, list) = call(
        &fake,
        "GET",
        "/v1.0/applications?$filter=displayName%20eq%20'ShareCraft'&$select=id,uniqueName",
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(list["value"].as_array().unwrap().len(), 1);
    let (_, list) = call(
        &fake,
        "GET",
        "/v1.0/applications?$filter=displayName%20eq%20'Other'",
        &token,
        None,
    )
    .await;
    assert!(list["value"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn consent_needs_privileged_role() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::CloudAppAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-consent").await;
    assert_eq!(consent(&fake, &token, &made).await, 403);
    let (status, list) = call(
        &fake,
        "GET",
        &format!("/v1.0/servicePrincipals/{}/appRoleAssignments", made.sp_id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(list["value"].as_array().unwrap().is_empty());

    let privileged = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::PrivilegedRoleAdmin], &[]),
    )
    .await;
    assert_eq!(consent(&fake, &privileged, &made).await, 201);
    assert_eq!(consent(&fake, &privileged, &made).await, 409);
    let (_, list) = call(
        &fake,
        "GET",
        &format!("/v1.0/servicePrincipals/{}/appRoleAssignments", made.sp_id),
        &token,
        None,
    )
    .await;
    assert_eq!(list["value"][0]["appRoleId"], SITES_SELECTED);
    assert_eq!(list["value"][0]["resourceId"], made.graph_sp);
}

#[tokio::test]
async fn new_app_signs_in_only_with_consent_and_secret() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-signin").await;
    let (status, secret) = add_password(&fake, &token, &made).await;
    assert_eq!(status, 200);
    let text = secret["secretText"].as_str().unwrap();
    assert!(secret["keyId"].as_str().is_some());
    assert_eq!(secret["endDateTime"], "2027-11-27T00:00:00Z");

    let (status, _) = app_token(&fake, &made.app_id, text).await;
    assert_eq!(status, 401, "no consent yet");
    assert_eq!(consent(&fake, &token, &made).await, 201);
    assert!(fake.apps()[0].sites_selected);
    let (status, body) = app_token(&fake, &made.app_id, text).await;
    assert_eq!(status, 200);
    assert!(body["access_token"].as_str().is_some());
    let (status, _) = app_token(&fake, &made.app_id, "wrong-secret").await;
    assert_eq!(status, 401);
    assert_eq!(fake.secrets_issued(), vec![text.to_owned()]);

    // The app's own token cannot read the site until the site is granted.
    let drive = fake.add_drive("team", "Documents").unwrap();
    let app = body["access_token"].as_str().unwrap();
    let (status, _) = call(&fake, "GET", &format!("/v1.0/drives/{drive}"), app, None).await;
    assert_eq!(status, 403);

    // removePassword ends the secret.
    let key = secret["keyId"].as_str().unwrap();
    let (status, _) = call(
        &fake,
        "POST",
        &format!("/v1.0/applications/{}/removePassword", made.object_id),
        &token,
        Some(json!({"keyId": key})),
    )
    .await;
    assert_eq!(status, 204);
    let (status, _) = app_token(&fake, &made.app_id, text).await;
    assert_eq!(status, 401);
    assert!(fake.apps()[0].passwords.is_empty());
}

#[tokio::test]
async fn secret_lag_refuses_then_accepts() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-secret-lag").await;
    assert_eq!(consent(&fake, &token, &made).await, 201);
    fake.lag(LagOf::NewSecret, Lag::Requests(2));
    let (_, secret) = add_password(&fake, &token, &made).await;
    let text = secret["secretText"].as_str().unwrap();
    assert_eq!(app_token(&fake, &made.app_id, text).await.0, 401);
    assert_eq!(app_token(&fake, &made.app_id, text).await.0, 401);
    assert_eq!(app_token(&fake, &made.app_id, text).await.0, 200);

    fake.lag(
        LagOf::NewSecret,
        Lag::For(std::time::Duration::from_millis(150)),
    );
    let (_, again) = add_password(&fake, &token, &made).await;
    let text = again["secretText"].as_str().unwrap();
    assert_eq!(app_token(&fake, &made.app_id, text).await.0, 401);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(app_token(&fake, &made.app_id, text).await.0, 200);

    fake.lag(LagOf::NewSecret, Lag::Forever);
    let (_, never) = add_password(&fake, &token, &made).await;
    let text = never["secretText"].as_str().unwrap();
    for _ in 0..3 {
        assert_eq!(app_token(&fake, &made.app_id, text).await.0, 401);
    }
}

#[tokio::test]
async fn object_lag_answers_404_for_n_requests() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    fake.lag(LagOf::NewObjects, Lag::Requests(2));
    let (status, _) = upsert(&fake, &token, "sharecraft-object-lag").await;
    assert_eq!(status, 201);
    let target = "/v1.0/applications(uniqueName='sharecraft-object-lag')";
    assert_eq!(call(&fake, "GET", target, &token, None).await.0, 404);
    assert_eq!(call(&fake, "GET", target, &token, None).await.0, 404);
    let (status, app) = call(&fake, "GET", target, &token, None).await;
    assert_eq!(status, 200);

    // The service principal is as slow.
    let app_id = app["appId"].as_str().unwrap();
    let (status, _) = call(
        &fake,
        "POST",
        "/v1.0/servicePrincipals",
        &token,
        Some(json!({"appId": app_id})),
    )
    .await;
    assert_eq!(status, 201);
    let sp = format!("/v1.0/servicePrincipals(appId='{app_id}')");
    assert_eq!(call(&fake, "GET", &sp, &token, None).await.0, 404);
    assert_eq!(call(&fake, "GET", &sp, &token, None).await.0, 404);
    assert_eq!(call(&fake, "GET", &sp, &token, None).await.0, 200);

    fake.lag(LagOf::NewObjects, Lag::Forever);
    upsert(&fake, &token, "sharecraft-never").await;
    let never = "/v1.0/applications(uniqueName='sharecraft-never')";
    for _ in 0..3 {
        assert_eq!(call(&fake, "GET", never, &token, None).await.0, 404);
    }
}

#[tokio::test]
async fn site_grant_lag_answers_403_for_n_requests() {
    let fake = fake();
    let token = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::GlobalAdmin], &["team"]),
    )
    .await;
    let made = make_app(&fake, &token, "sharecraft-grant-lag").await;
    assert_eq!(consent(&fake, &token, &made).await, 201);
    let (_, secret) = add_password(&fake, &token, &made).await;
    let (_, app) = app_token(&fake, &made.app_id, secret["secretText"].as_str().unwrap()).await;
    let app = app["access_token"].as_str().unwrap();
    let drive = fake.add_drive("team", "Documents").unwrap();
    let read = format!("/v1.0/drives/{drive}");

    fake.lag(LagOf::SiteGrant, Lag::Requests(2));
    let (_, site) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com:/sites/team",
        &token,
        None,
    )
    .await;
    let (status, _) = call(
        &fake,
        "POST",
        &format!("/v1.0/sites/{}/permissions", site["id"].as_str().unwrap()),
        &token,
        Some(json!({
            "roles": ["read"],
            "grantedToIdentities": [{"application": {"id": made.app_id, "displayName": "ShareCraft"}}],
        })),
    )
    .await;
    assert_eq!(status, 201);
    assert_eq!(call(&fake, "GET", &read, app, None).await.0, 403);
    assert_eq!(call(&fake, "GET", &read, app, None).await.0, 403);
    assert_eq!(call(&fake, "GET", &read, app, None).await.0, 200);
}

#[tokio::test]
async fn site_grant_needs_sharepoint_admin_and_membership() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-site").await;
    assert_eq!(consent(&fake, &token, &made).await, 201);
    let (_, secret) = add_password(&fake, &token, &made).await;
    let (_, app) = app_token(&fake, &made.app_id, secret["secretText"].as_str().unwrap()).await;
    let app = app["access_token"].as_str().unwrap().to_owned();
    let drive = fake.add_drive("team", "Documents").unwrap();
    let read = format!("/v1.0/drives/{drive}");
    assert_eq!(call(&fake, "GET", &read, &app, None).await.0, 403);

    let (status, site) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com:/sites/team",
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    let site_id = site["id"].as_str().unwrap().to_owned();
    let permissions = format!("/v1.0/sites/{site_id}/permissions");
    let grant = json!({
        "roles": ["read"],
        "grantedToIdentities": [{"application": {"id": made.app_id, "displayName": "ShareCraft"}}],
    });

    // A Global Administrator who is not a member of the site.
    let (status, _) = call(&fake, "POST", &permissions, &token, Some(grant.clone())).await;
    assert_eq!(status, 403);
    // A member without a SharePoint role.
    let member = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::CloudAppAdmin], &["team"]),
    )
    .await;
    let (status, _) = call(&fake, "POST", &permissions, &member, Some(grant.clone())).await;
    assert_eq!(status, 403);
    assert!(
        !fake
            .site_grants("team")
            .iter()
            .any(|(id, _)| *id == made.app_id)
    );

    let both = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::SharePointAdmin], &["team"]),
    )
    .await;
    let (status, _) = call(&fake, "POST", &permissions, &both, Some(grant)).await;
    assert_eq!(status, 201);
    assert!(
        fake.site_grants("team")
            .contains(&(made.app_id.clone(), "read".to_owned()))
    );
    assert_eq!(call(&fake, "GET", &read, &app, None).await.0, 200);

    let (status, list) = call(&fake, "GET", &permissions, &token, None).await;
    assert_eq!(status, 200);
    let mine = list["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["grantedToIdentitiesV2"][0]["application"]["id"] == made.app_id)
        .unwrap();
    assert_eq!(mine["roles"], json!(["read"]));
    assert_eq!(
        mine["grantedToIdentities"][0]["application"]["id"],
        made.app_id
    );

    // The root site by host alone, with a delegated token.
    let (status, root) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com",
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(root["id"].as_str().is_some());
    let (status, _) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com:/sites/none",
        &token,
        None,
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn app_tokens_cannot_call_the_directory_and_delegated_cannot_read_drives() {
    let fake = fake();
    let config = fake.config();
    let (status, body) = app_token(&fake, &config.client_id, &config.secret).await;
    assert_eq!(status, 200);
    let app = body["access_token"].as_str().unwrap().to_owned();
    let drive = fake.add_drive("team", "Documents").unwrap();
    let read = format!("/v1.0/drives/{drive}");
    assert_eq!(call(&fake, "GET", &read, &app, None).await.0, 200);
    // The app token still finds its site, as today.
    let lookup = "/v1.0/sites/fake.sharepoint.com:/sites/team";
    assert_eq!(call(&fake, "GET", lookup, &app, None).await.0, 200);

    for (method, target) in [
        (
            "GET",
            format!("/v1.0/servicePrincipals(appId='{GRAPH_APP}')"),
        ),
        ("PATCH", "/v1.0/applications(uniqueName='x')".to_owned()),
        ("POST", "/v1.0/servicePrincipals".to_owned()),
    ] {
        let (status, _) = call(&fake, method, &target, &app, Some(json!({}))).await;
        assert_eq!(status, 403, "{method} {target}");
    }
    let (_, site) = call(&fake, "GET", lookup, &app, None).await;
    let permissions = format!("/v1.0/sites/{}/permissions", site["id"].as_str().unwrap());
    assert_eq!(call(&fake, "GET", &permissions, &app, None).await.0, 403);

    let delegated = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::GlobalAdmin], &["team"]),
    )
    .await;
    assert_eq!(call(&fake, "GET", &read, &delegated, None).await.0, 403);
    assert_eq!(
        call(&fake, "GET", &format!("{read}/root"), &delegated, None)
            .await
            .0,
        403
    );
    assert_eq!(call(&fake, "GET", lookup, &delegated, None).await.0, 200);

    // A missing scope is 403 too.
    let narrow = sign_in(
        &fake,
        "openid",
        admin(&fake, &[Role::GlobalAdmin], &["team"]),
    )
    .await;
    assert_eq!(call(&fake, "GET", lookup, &narrow, None).await.0, 403);
    let graph_sp = format!("/v1.0/servicePrincipals(appId='{GRAPH_APP}')");
    assert_eq!(call(&fake, "GET", &graph_sp, &narrow, None).await.0, 403);
    // No token at all is 401.
    let (status, _) = send(&fake, "GET", &graph_sp, None, &[], None, false).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn secret_lifetime_beyond_policy_is_400() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    let made = make_app(&fake, &token, "sharecraft-policy").await;
    fake.set_longest_secret_days(Some(200));
    // 2027-11-27 is more than 200 days away from any date this test can run on.
    let (status, _) = add_password(&fake, &token, &made).await;
    assert_eq!(status, 400);
    assert!(fake.apps()[0].passwords.is_empty());
    assert!(fake.secrets_issued().is_empty());
    // Six months is inside it.
    let (status, ok) = call(
        &fake,
        "POST",
        &format!("/v1.0/applications/{}/addPassword", made.object_id),
        &token,
        Some(
            json!({"passwordCredential": {"displayName": "six months", "endDateTime": soon(150)}}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{ok}");
    assert_eq!(fake.apps()[0].passwords.len(), 1);
    fake.set_longest_secret_days(None);
    assert_eq!(add_password(&fake, &token, &made).await.0, 200);
}

/// An RFC 3339 date this many days from now.
fn soon(days: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let then = now + days * 86_400;
    let z = i64::try_from(then / 86_400).unwrap() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T00:00:00Z")
}

#[tokio::test]
async fn faults_answer_the_status_asked_for_a_few_times() {
    let fake = fake();
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::GlobalAdmin], &[])).await;
    fake.fail_directory(DirStep::UpsertApp, 503, 2);
    assert_eq!(upsert(&fake, &token, "sharecraft-fault").await.0, 503);
    assert_eq!(upsert(&fake, &token, "sharecraft-fault").await.0, 503);
    assert_eq!(upsert(&fake, &token, "sharecraft-fault").await.0, 201);
    fake.fail_directory(DirStep::GraphSp, 403, 1);
    let graph_sp = format!("/v1.0/servicePrincipals(appId='{GRAPH_APP}')");
    assert_eq!(call(&fake, "GET", &graph_sp, &token, None).await.0, 403);
    let (status, graph) = call(&fake, "GET", &graph_sp, &token, None).await;
    assert_eq!(status, 200);
    let role = graph["appRoles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["value"] == "Sites.Selected")
        .unwrap();
    assert_eq!(role["id"], SITES_SELECTED);
    assert_eq!(role["allowedMemberTypes"], json!(["Application"]));
    fake.set_sites_selected_id("11111111-2222-3333-4444-555555555555");
    let (_, graph) = call(&fake, "GET", &graph_sp, &token, None).await;
    assert!(graph["appRoles"].as_array().unwrap().iter().any(
        |r| r["value"] == "Sites.Selected" && r["id"] == "11111111-2222-3333-4444-555555555555"
    ));
}

#[tokio::test]
async fn hand_made_apps_work_with_their_secret() {
    let fake = fake();
    let (object, app_id) = fake.add_app_by_hand("By hand");
    let key = fake
        .add_password_by_hand(&object, "hand-made-secret")
        .unwrap();
    assert!(fake.add_password_by_hand("no-such-object", "x").is_none());
    let token = sign_in(&fake, ALL_SCOPES, admin(&fake, &[Role::AppAdmin], &[])).await;
    let (status, app) = call(
        &fake,
        "GET",
        &format!("/v1.0/applications(appId='{app_id}')"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(app["passwordCredentials"][0]["keyId"], key);
    assert!(app["passwordCredentials"][0].get("secretText").is_none());
    // Not consented yet: the grant is refused.
    assert_eq!(app_token(&fake, &app_id, "hand-made-secret").await.0, 401);
}

#[tokio::test]
async fn log_has_no_query_strings_or_codes() {
    let fake = fake();
    let code = device_code(&fake, ALL_SCOPES).await;
    let user = code["user_code"].as_str().unwrap().to_owned();
    assert!(fake.approve_device(&user, admin(&fake, &[Role::GlobalAdmin], &["team"])));
    let (_, body) = poll(&fake, code["device_code"].as_str().unwrap()).await;
    let token = body["access_token"].as_str().unwrap().to_owned();
    let made = make_app(&fake, &token, "sharecraft-log").await;
    let (_, secret) = add_password(&fake, &token, &made).await;
    let key = secret["keyId"].as_str().unwrap().to_owned();
    call(
        &fake,
        "GET",
        "/v1.0/applications?$filter=displayName%20eq%20'ShareCraft'&$select=id",
        &token,
        None,
    )
    .await;
    call(
        &fake,
        "POST",
        &format!("/v1.0/applications/{}/removePassword", made.object_id),
        &token,
        Some(json!({"keyId": key})),
    )
    .await;
    let log = fake.log();
    assert!(log.len() > 8);
    for entry in &log {
        assert!(!entry.path.contains('?'), "{}", entry.path);
        assert!(!entry.path.contains(&user), "{}", entry.path);
        assert!(!entry.path.contains(&key), "{}", entry.path);
        assert!(!entry.path.contains(&token), "{}", entry.path);
    }
    assert!(log.iter().any(|e| e.path.ends_with("/devicecode")));
}

#[tokio::test]
async fn approve_after_approves_on_the_nth_poll() {
    let fake = fake();
    fake.set_approve_after(Some(2));
    let code = device_code(&fake, ALL_SCOPES).await;
    let device = code["device_code"].as_str().unwrap();
    let (status, body) = poll(&fake, device).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("authorization_pending"))
    );
    let (status, body) = poll(&fake, device).await;
    assert_eq!(status, 200);
    let token = body["access_token"].as_str().unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            body["id_token"]
                .as_str()
                .unwrap()
                .split('.')
                .nth(1)
                .unwrap(),
        )
        .unwrap();
    let claims: Value = serde_json::from_slice(&claims).unwrap();
    assert_eq!(claims["tid"], fake.config().tenant_id);
    // A Global Administrator who belongs to every site.
    let made = make_app(&fake, token, "sharecraft-approve-after").await;
    assert_eq!(consent(&fake, token, &made).await, 201);
    let (_, site) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com:/sites/team",
        token,
        None,
    )
    .await;
    let (status, _) = call(
        &fake,
        "POST",
        &format!("/v1.0/sites/{}/permissions", site["id"].as_str().unwrap()),
        token,
        Some(json!({
            "roles": ["read"],
            "grantedToIdentities": [{"application": {"id": made.app_id, "displayName": "ShareCraft"}}],
        })),
    )
    .await;
    assert_eq!(status, 201);
    assert!(
        fake.site_grants("team")
            .contains(&(made.app_id.clone(), "read".to_owned()))
    );
}

#[tokio::test]
async fn reads_need_the_scope_only_and_writes_keep_their_roles() {
    let fake = fake();
    let token = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::PrivilegedRoleAdmin], &[]),
    )
    .await;
    let graph_sp = format!("/v1.0/servicePrincipals(appId='{GRAPH_APP}')");
    assert_eq!(call(&fake, "GET", &graph_sp, &token, None).await.0, 200);
    assert_eq!(
        call(&fake, "GET", "/v1.0/applications", &token, None)
            .await
            .0,
        200
    );
    // Creating is refused, by role.
    let (status, _) = call(
        &fake,
        "POST",
        "/v1.0/servicePrincipals",
        &token,
        Some(json!({"appId": "x"})),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(upsert(&fake, &token, "sharecraft-pra").await.0, 403);
}

#[tokio::test]
async fn a_device_code_works_once() {
    let fake = fake();
    let code = device_code(&fake, "openid").await;
    assert!(fake.approve_device(
        code["user_code"].as_str().unwrap(),
        admin(&fake, &[Role::GlobalAdmin], &[])
    ));
    let device = code["device_code"].as_str().unwrap();
    assert_eq!(poll(&fake, device).await.0, 200);
    let (status, body) = poll(&fake, device).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "bad_verification_code");
}

#[tokio::test]
async fn site_grant_roles_must_be_known() {
    let fake = fake();
    let token = sign_in(
        &fake,
        ALL_SCOPES,
        admin(&fake, &[Role::GlobalAdmin], &["team"]),
    )
    .await;
    let (_, site) = call(
        &fake,
        "GET",
        "/v1.0/sites/fake.sharepoint.com:/sites/team",
        &token,
        None,
    )
    .await;
    let target = format!("/v1.0/sites/{}/permissions", site["id"].as_str().unwrap());
    let grant = |roles: Value| {
        json!({
            "roles": roles,
            "grantedToIdentities": [{"application": {"id": "app-1", "displayName": "ShareCraft"}}],
        })
    };
    for bad in [json!(["reader"]), json!(["read", "admin"]), json!([7])] {
        let (status, _) = call(&fake, "POST", &target, &token, Some(grant(bad))).await;
        assert_eq!(status, 400);
    }
    for good in ["read", "write", "owner", "fullcontrol"] {
        let (status, _) = call(&fake, "POST", &target, &token, Some(grant(json!([good])))).await;
        assert_eq!(status, 201, "{good}");
    }
}

#[tokio::test]
async fn an_admin_of_another_tenant_has_its_own_tid() {
    let fake = fake();
    let mut other = admin(&fake, &[Role::GlobalAdmin], &[]);
    other.tid = "0b9d4c71-2e6a-4f13-8a55-c3d7e1f90a24".to_owned();
    assert_ne!(other.tid, fake.config().tenant_id);
    let code = device_code(&fake, "openid").await;
    assert!(fake.approve_device(code["user_code"].as_str().unwrap(), other.clone()));
    let (_, body) = poll(&fake, code["device_code"].as_str().unwrap()).await;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            body["id_token"]
                .as_str()
                .unwrap()
                .split('.')
                .nth(1)
                .unwrap(),
        )
        .unwrap();
    let claims: Value = serde_json::from_slice(&claims).unwrap();
    assert_eq!(claims["tid"], other.tid);
}

// ---- browser sign-in (authorization code with PKCE) ---------------------------------------------

const REDIRECT: &str = "https://sharecraft.example/api/microsoft365/signin-callback";

fn challenge_of(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Asks `/authorize` without following the redirect; returns the status and the `Location`.
async fn authorize(
    fake: &FakeGraph,
    redirect: &str,
    state: &str,
    nonce: &str,
    challenge: &str,
) -> (u16, String) {
    let query = [
        ("client_id", "setup-client"),
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("scope", ALL_SCOPES),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "select_account"),
    ]
    .iter()
    .map(|(n, v)| format!("{}={}", enc(n), enc(v)))
    .collect::<Vec<_>>()
    .join("&");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = client
        .get(format!(
            "{}/organizations/oauth2/v2.0/authorize?{query}",
            fake.graph_base()
        ))
        .send()
        .await
        .unwrap();
    let location = response
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (response.status().as_u16(), location)
}

/// The `name` parameter of a redirect's query, decoded.
fn param(location: &str, name: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (n, v) = pair.split_once('=')?;
        (n == name).then(|| {
            let bytes = v.as_bytes();
            let mut out = Vec::new();
            let mut at = 0;
            while at < bytes.len() {
                if bytes[at] == b'%' {
                    out.push(u8::from_str_radix(&v[at + 1..at + 3], 16).unwrap());
                    at += 3;
                } else {
                    out.push(bytes[at]);
                    at += 1;
                }
            }
            String::from_utf8(out).unwrap()
        })
    })
}

async fn redeem(fake: &FakeGraph, code: &str, redirect: &str, verifier: &str) -> (u16, Value) {
    post_form(
        fake,
        "/organizations/oauth2/v2.0/token",
        &[
            ("grant_type", "authorization_code"),
            ("client_id", "setup-client"),
            ("code", code),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
            ("scope", ALL_SCOPES),
        ],
    )
    .await
}

const VERIFIER: &str = "0123456789abcdef0123456789abcdef0123456789a";

#[tokio::test]
async fn authorize_redirects_with_code_and_state() {
    let fake = fake();
    let (status, location) = authorize(
        &fake,
        REDIRECT,
        "state-1",
        "nonce-1",
        &challenge_of(VERIFIER),
    )
    .await;
    assert_eq!(status, 302);
    assert!(location.starts_with(&format!("{REDIRECT}?")), "{location}");
    assert_eq!(param(&location, "state").as_deref(), Some("state-1"));
    assert!(!param(&location, "code").unwrap().is_empty());
    let asked = fake.authorize_requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].redirect_uri, REDIRECT);
    assert_eq!(asked[0].state, "state-1");
    assert_eq!(asked[0].nonce, "nonce-1");
    assert_eq!(asked[0].code_challenge_method, "S256");
}

#[tokio::test]
async fn code_needs_the_right_verifier() {
    let fake = fake();
    let (_, location) = authorize(&fake, REDIRECT, "s", "n", &challenge_of(VERIFIER)).await;
    let code = param(&location, "code").unwrap();
    let (status, body) = redeem(
        &fake,
        &code,
        REDIRECT,
        "some-other-verifier-value-that-is-long-enough",
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "invalid_grant");
    // A wrong try does not spend the code.
    let (status, body) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn code_works_once() {
    let fake = fake();
    let (_, location) = authorize(&fake, REDIRECT, "s", "n", &challenge_of(VERIFIER)).await;
    let code = param(&location, "code").unwrap();
    let (first, body) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(first, 200, "{body}");
    assert!(
        body["access_token"]
            .as_str()
            .unwrap()
            .starts_with("fake-delegated-")
    );
    let (second, body) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(second, 400);
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test]
async fn code_needs_the_same_redirect() {
    let fake = fake();
    let (_, location) = authorize(&fake, REDIRECT, "s", "n", &challenge_of(VERIFIER)).await;
    let code = param(&location, "code").unwrap();
    let (status, body) = redeem(
        &fake,
        &code,
        "https://elsewhere.example/api/microsoft365/signin-callback",
        VERIFIER,
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test]
async fn id_token_carries_nonce_and_tid() {
    let fake = fake();
    let (_, location) = authorize(&fake, REDIRECT, "s", "the-nonce", &challenge_of(VERIFIER)).await;
    let code = param(&location, "code").unwrap();
    let (status, body) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(status, 200, "{body}");
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            body["id_token"]
                .as_str()
                .unwrap()
                .split('.')
                .nth(1)
                .unwrap(),
        )
        .unwrap();
    let claims: Value = serde_json::from_slice(&claims).unwrap();
    assert_eq!(claims["nonce"], "the-nonce");
    assert_eq!(claims["tid"], fake.config().tenant_id);
    // The same token JSON as the device grant: scopes, refresh token with offline_access.
    assert_eq!(body["token_type"], "Bearer");
    assert!(body["expires_in"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn authorize_can_refuse_with_a_code() {
    let fake = fake();
    fake.refuse_authorize(530_035, 1);
    let (status, location) =
        authorize(&fake, REDIRECT, "state-9", "n", &challenge_of(VERIFIER)).await;
    assert_eq!(status, 302);
    assert!(location.starts_with(&format!("{REDIRECT}?")), "{location}");
    assert_eq!(param(&location, "error").as_deref(), Some("access_denied"));
    assert!(
        param(&location, "error_description")
            .unwrap()
            .starts_with("AADSTS530035"),
        "{location}"
    );
    assert_eq!(param(&location, "state").as_deref(), Some("state-9"));
    assert!(param(&location, "code").is_none());
    // Only the next `times` answers refuse.
    let (_, again) = authorize(&fake, REDIRECT, "state-9", "n", &challenge_of(VERIFIER)).await;
    assert!(param(&again, "code").is_some());
    assert_eq!(fake.authorize_requests().len(), 2);
}

#[tokio::test]
async fn refused_codes_carry_numeric_error_codes() {
    let fake = fake();
    let (_, location) = authorize(&fake, REDIRECT, "s", "n", &challenge_of(VERIFIER)).await;
    let code = param(&location, "code").unwrap();
    let (_, body) = redeem(&fake, "no-such-code", REDIRECT, VERIFIER).await;
    assert_eq!(body["error_codes"], json!([70000]));
    let (_, body) = redeem(&fake, &code, "https://elsewhere.example/cb", VERIFIER).await;
    assert_eq!(body["error_codes"], json!([50011]));
    let (_, body) = redeem(
        &fake,
        &code,
        REDIRECT,
        "wrong-verifier-wrong-verifier-wrong-verifier",
    )
    .await;
    assert_eq!(body["error_codes"], json!([501481]));
    let (status, _) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(status, 200);
    let (_, body) = redeem(&fake, &code, REDIRECT, VERIFIER).await;
    assert_eq!(body["error_codes"], json!([54005]));
}
