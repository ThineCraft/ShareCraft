//! The one-time setup command routes: making a code, the served script, and the script's answer.
//! Every id and code here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{TestServer, spawn_server_config_without_workers};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::config::SetupClientSetting;

const ORIGIN: &str = "https://share.example.com";
const CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
const TENANT: &str = "9f8e7d6c-1111-4222-8333-0a1b2c3d4e5f";
const EXPIRED: &str = "Write-Host 'This setup command has expired or was already used. Make a new one in ShareCraft.'";

async fn server_with(setting: SetupClientSetting) -> TestServer {
    spawn_server_config_without_workers(|config| {
        config.graph_setup_client = setting;
    })
    .await
}

async fn server() -> TestServer {
    server_with(SetupClientSetting::Unset).await
}

async fn make(server: &TestServer, admin: &common::TestUser, origin: &str) -> (StatusCode, Value) {
    let response = server
        .http(Some(admin))
        .post(server.url("/api/settings/microsoft365/setup-commands"))
        .json(&json!({ "origin": origin }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

async fn fetch(server: &TestServer, code: &str, query: &str) -> reqwest::Response {
    server
        .http(None)
        .get(server.url(&format!("/api/microsoft365/setup-script/{code}{query}")))
        .send()
        .await
        .unwrap()
}

async fn post(server: &TestServer, code: &str, body: &Value) -> (StatusCode, String) {
    let response = server
        .http(None)
        .request(
            Method::POST,
            server.url(&format!("/api/microsoft365/setup-script/{code}")),
        )
        .json(body)
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

async fn current(server: &TestServer, admin: &common::TestUser) -> Value {
    server
        .http(Some(admin))
        .get(server.url("/api/settings/microsoft365/setup-commands/current"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// The callback address of a command made from `origin`.
fn callback(origin: &str) -> String {
    format!("{origin}/api/microsoft365/signin-callback")
}

fn ids_for(origin: &str) -> Value {
    json!({ "client_id": CLIENT, "tenant_id": TENANT, "redirect_uri": callback(origin) })
}

fn ids() -> Value {
    ids_for(ORIGIN)
}

#[tokio::test]
async fn making_needs_an_admin() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let member = server.user("Setup member").await;
    let body = json!({ "origin": ORIGIN });
    let url = server.url("/api/settings/microsoft365/setup-commands");
    let nobody = server
        .http(None)
        .post(&url)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(nobody.status(), StatusCode::UNAUTHORIZED);
    let other = server
        .http(Some(&member))
        .post(&url)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::FORBIDDEN);
    let url = server.url("/api/settings/microsoft365/setup-commands/current");
    assert_eq!(
        server.http(None).get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .http(Some(&member))
            .get(&url)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let (status, answer) = make(&server, &admin, ORIGIN).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let code = answer["code"].as_str().unwrap();
    assert_eq!(code.len(), 43);
    let script_url = format!("{ORIGIN}/api/microsoft365/setup-script/{code}");
    assert_eq!(answer["script_url"], script_url);
    assert_eq!(answer["windows"], format!("irm '{script_url}' | iex"));
    assert_eq!(
        answer["pwsh"],
        format!("pwsh -c \"irm '{script_url}' | iex\"")
    );
    assert_eq!(answer["download_url"], format!("{script_url}?download=1"));
    assert!(answer["expires_at"].as_str().unwrap().contains('T'));
    assert_eq!(current(&server, &admin).await["state"], "waiting");
    let events: Vec<String> = sqlx::query_scalar(
        "select detail::text from events where kind = 'graph_setup_command.made'",
    )
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    assert!(!events[0].contains(code), "the code is never recorded");
}

#[tokio::test]
async fn making_is_refused_when_env_fixes_or_hides() {
    for setting in [
        SetupClientSetting::Fixed(CLIENT.to_owned()),
        SetupClientSetting::Off,
    ] {
        let server = server_with(setting).await;
        let admin = server.admin("Setup admin").await;
        let (status, answer) = make(&server, &admin, ORIGIN).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        assert_eq!(current(&server, &admin).await, json!({ "state": null }));
    }
}

#[tokio::test]
async fn bad_origins_are_refused() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    for bad in [
        "javascript:x",
        "https://a/b",
        "https://a?x",
        "https://u@a",
        "https://a'b",
    ] {
        let (status, answer) = make(&server, &admin, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(answer["error"], "bad_origin", "{bad}");
        assert!(!answer.to_string().contains(bad), "{bad} was echoed");
    }
    assert_eq!(current(&server, &admin).await, json!({ "state": null }));
}

#[tokio::test]
async fn the_script_carries_origin_and_code() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, "https://share.example.com/").await;
    let code = answer["code"].as_str().unwrap();
    let response = fetch(&server, code, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(headers.get("content-disposition").is_none());
    let text = response.text().await.unwrap();
    assert!(text.starts_with("& {\n"), "{}", &text[..40]);
    assert!(text.ends_with(&format!("\n}} -ShareCraft '{ORIGIN}' -Code '{code}'\n")));
    assert!(text.contains("ShareCraft Setup"));
    assert_eq!(current(&server, &admin).await["state"], "fetched");
    // Fetching does not use the code: it can be fetched again.
    assert_eq!(fetch(&server, code, "").await.text().await.unwrap(), text);
}

#[tokio::test]
async fn download_sets_the_file_name() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    let response = fetch(&server, code, "?download=1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"sharecraft-setup.ps1\""
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains(&format!("-Code '{code}'"))
    );
}

#[tokio::test]
async fn an_unknown_code_gets_the_expired_script() {
    let server = server().await;
    for code in [
        "not-a-code",
        "a%27b",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    ] {
        let response = fetch(&server, code, "").await;
        assert_eq!(response.status(), StatusCode::OK, "{code}");
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        let text = response.text().await.unwrap();
        assert_eq!(text.trim_end(), EXPIRED, "{code}");
        assert!(!text.contains("& {"));
    }
}

#[tokio::test]
async fn posting_saves_and_voids() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    let upper = json!({ "client_id": CLIENT.to_uppercase(), "tenant_id": TENANT.to_uppercase(), "redirect_uri": callback(ORIGIN) });
    let (status, text) = post(&server, code, &upper).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({ "saved": true })
    );
    // The saved client is the one in use.
    let saved = server
        .records_db()
        .saved_setup_client()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (saved.client_id.as_str(), saved.tenant_id.as_str()),
        (CLIENT, TENANT)
    );
    let settings: Value = server
        .http(Some(&admin))
        .get(server.url("/api/settings/microsoft365"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["setup_client"]["source"], "saved");
    assert_eq!(settings["setup_client"]["tenant_id"], TENANT);
    let now = current(&server, &admin).await;
    assert_eq!(now["state"], "done");
    assert_eq!(now["tenant_id"], TENANT);
    // The code is void for fetching too.
    let text = fetch(&server, code, "").await.text().await.unwrap();
    assert_eq!(text.trim_end(), EXPIRED);
    let events: Vec<String> =
        sqlx::query_scalar("select kind from events where kind like 'graph_setup_%' order by id")
            .fetch_all(server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(
        events,
        ["graph_setup_command.made", "graph_setup_client.saved"]
    );
}

#[tokio::test]
async fn posting_twice_is_410() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    assert_eq!(post(&server, code, &ids()).await.0, StatusCode::OK);
    let other =
        json!({ "client_id": TENANT, "tenant_id": CLIENT, "redirect_uri": callback(ORIGIN) });
    let (status, text) = post(&server, code, &other).await;
    assert_eq!(status, StatusCode::GONE, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["error"],
        "setup_command_used"
    );
    // The second post changed nothing.
    let saved = server
        .records_db()
        .saved_setup_client()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.client_id, CLIENT);
}

#[tokio::test]
async fn posting_non_guids_is_400_without_echo() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    for body in [
        json!({ "client_id": "evil-client-value", "tenant_id": TENANT, "redirect_uri": callback(ORIGIN) }),
        json!({ "client_id": CLIENT, "tenant_id": "evil-tenant-value", "redirect_uri": callback(ORIGIN) }),
        json!({ "client_id": "", "tenant_id": "", "redirect_uri": "" }),
        json!({ "client_id": CLIENT }),
        json!({ "client_id": CLIENT, "tenant_id": TENANT }),
        json!({ "client_id": CLIENT, "tenant_id": TENANT, "redirect_uri": callback(ORIGIN), "extra": "evil-extra-value" }),
    ] {
        let (status, text) = post(&server, code, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!text.contains("evil"), "{text}");
        assert!(!text.contains(CLIENT) && !text.contains(TENANT), "{text}");
    }
    // None of it used the code.
    assert_eq!(current(&server, &admin).await["state"], "waiting");
    assert_eq!(post(&server, code, &ids()).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_newer_command_voids_the_older() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, first) = make(&server, &admin, ORIGIN).await;
    let (_, second) = make(&server, &admin, "http://127.0.0.1:8080").await;
    let (old, new) = (
        first["code"].as_str().unwrap(),
        second["code"].as_str().unwrap(),
    );
    assert_ne!(old, new);
    let text = fetch(&server, old, "").await.text().await.unwrap();
    assert_eq!(text.trim_end(), EXPIRED);
    let (status, _) = post(&server, old, &ids()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        server
            .records_db()
            .saved_setup_client()
            .await
            .unwrap()
            .is_none()
    );
    let text = fetch(&server, new, "").await.text().await.unwrap();
    assert!(text.ends_with(&format!(
        "\n}} -ShareCraft 'http://127.0.0.1:8080' -Code '{new}'\n"
    )));
    assert_eq!(
        post(&server, new, &ids_for("http://127.0.0.1:8080"))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn posting_without_origin_is_accepted() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    // PowerShell sends no Origin header and no cookie.
    let response = reqwest::Client::new()
        .post(server.url(&format!("/api/microsoft365/setup-script/{code}")))
        .json(&ids())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({ "saved": true })
    );
}

#[tokio::test]
async fn post_back_saves_the_redirect() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    for origin in [ORIGIN, "http://localhost:8787", ORIGIN] {
        let (_, answer) = make(&server, &admin, origin).await;
        let code = answer["code"].as_str().unwrap();
        let (status, text) = post(&server, code, &ids_for(origin)).await;
        assert_eq!(status, StatusCode::OK, "{origin}: {text}");
    }
    let saved = server
        .records_db()
        .saved_setup_client()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.redirect_uris,
        [callback(ORIGIN), callback("http://localhost:8787")]
    );
    let settings: Value = server
        .http(Some(&admin))
        .get(server.url("/api/settings/microsoft365"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        settings["setup_client"]["redirect_uris"],
        json!([callback(ORIGIN), callback("http://localhost:8787")])
    );
    assert!(
        settings["setup_client"]["registered_at"]
            .as_str()
            .unwrap()
            .contains('T')
    );
}

#[tokio::test]
async fn post_back_with_a_foreign_redirect_is_400() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let (_, answer) = make(&server, &admin, ORIGIN).await;
    let code = answer["code"].as_str().unwrap();
    for redirect in [
        "https://evil.example.com/api/microsoft365/signin-callback".to_owned(),
        format!("{ORIGIN}/api/microsoft365/other"),
        format!("{ORIGIN}/api/microsoft365/signin-callback/"),
        format!("{ORIGIN}:443/api/microsoft365/signin-callback"),
        "http://share.example.com/api/microsoft365/signin-callback".to_owned(),
    ] {
        let body = json!({ "client_id": CLIENT, "tenant_id": TENANT, "redirect_uri": redirect });
        let (status, text) = post(&server, code, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{redirect}: {text}");
        assert!(!text.contains("evil"), "{text}");
    }
    // None of it used the code.
    assert_eq!(current(&server, &admin).await["state"], "waiting");
    assert!(
        server
            .records_db()
            .saved_setup_client()
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(post(&server, code, &ids()).await.0, StatusCode::OK);
}

#[tokio::test]
async fn making_from_an_http_lan_address_is_refused() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    for origin in ["http://192.168.1.10:8787", "http://sharecraft.lan"] {
        let (status, answer) = make(&server, &admin, origin).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{origin}: {answer}");
        assert_eq!(answer["error"], "origin_not_https", "{origin}");
    }
    assert_eq!(current(&server, &admin).await, json!({ "state": null }));
}

#[tokio::test]
async fn other_posts_without_origin_are_still_refused() {
    let server = server().await;
    let admin = server.admin("Setup admin").await;
    let response = reqwest::Client::new()
        .post(server.url("/api/settings/microsoft365/setup-commands"))
        .header("cookie", admin.cookie.clone())
        .json(&json!({ "origin": ORIGIN }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
