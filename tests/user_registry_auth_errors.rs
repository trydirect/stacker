//! `PUT/GET /api/v1/registry-auth` must not hand internal error text to the
//! client: a Vault or serialization failure answers a generic 500 message,
//! and the detail (which can carry Vault paths, addresses and upstream
//! response bodies) goes to the server log only - without the credential.
//!
//! Failure injection: the app talks to a wiremock Vault
//! (`common::spawn_app_with_vault`). Each test resets it and mounts a stub on
//! the user's `.../registry_auth` secret path that answers 500 with a marker
//! body (or, for the unparsable case, 200 with a stored value that is not a
//! credential). The marker would reach the response through
//! `VaultError::Other("Vault returned 500 ...: <body>")` before the fix.

mod common;

use serde_json::json;
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, ResponseTemplate};

const VAULT_DETAIL_MARKER: &str = "vault-internal-detail-marker";
const REGISTRY_AUTH_PATH: &str = r"^/v1/.*/users/[^/]+/registry_auth$";

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();

async fn app() -> Option<common::TestAppWithVaultFresh> {
    common::get_or_init_vault_app_fresh(&APP).await
}

fn assert_generic(body: &serde_json::Value, expected: &str, vault_uri: &str) {
    let text = body.to_string();
    assert_eq!(
        body["message"], expected,
        "generic 500 message, got: {body}"
    );
    assert!(
        !text.contains(VAULT_DETAIL_MARKER),
        "the Vault response body must not reach the client, got: {body}"
    );
    assert!(
        !text.contains(vault_uri),
        "the Vault address must not reach the client, got: {body}"
    );
    assert!(
        !text.contains("registry_auth") && !text.contains("Vault"),
        "no Vault path or Vault error text in the response, got: {body}"
    );
}

#[tokio::test]
async fn test_registry_auth_put_vault_failure_returns_generic_message() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    app.vault_server.reset().await;
    Mock::given(method("POST"))
        .and(path_regex(REGISTRY_AUTH_PATH))
        .respond_with(ResponseTemplate::new(500).set_body_string(VAULT_DETAIL_MARKER))
        .mount(app.vault_server)
        .await;

    let password = format!("put-failure-password-{}", uuid::Uuid::new_v4());
    let response = reqwest::Client::new()
        .put(format!("{}/api/v1/registry-auth", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            // A closed loopback port: the access probe answers `unreachable`
            // without a live registry, so the request reaches the Vault store.
            "registry": "http://127.0.0.1:9",
            "username": "registry-user",
            "password": password,
        }))
        .send()
        .await
        .expect("put registry auth");

    assert_eq!(response.status().as_u16(), 500);
    let body: serde_json::Value = response.json().await.expect("put body");
    assert_generic(
        &body,
        "registry credentials could not be saved",
        &app.vault_server.uri(),
    );
    assert!(!body.to_string().contains(&password));

    let contents = logs.contents();
    assert!(
        contents.contains("registry-auth: vault store failed")
            && contents.contains(VAULT_DETAIL_MARKER),
        "the detailed error must be logged server-side: {contents}"
    );
    assert!(
        !contents.contains(&password),
        "the credential must never be logged"
    );
}

#[tokio::test]
async fn test_registry_auth_get_vault_failure_returns_generic_message() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    app.vault_server.reset().await;
    Mock::given(method("GET"))
        .and(path_regex(REGISTRY_AUTH_PATH))
        .respond_with(ResponseTemplate::new(500).set_body_string(VAULT_DETAIL_MARKER))
        .mount(app.vault_server)
        .await;

    let response = reqwest::Client::new()
        .get(format!("{}/api/v1/registry-auth", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get registry auth");

    assert_eq!(response.status().as_u16(), 500);
    let body: serde_json::Value = response.json().await.expect("get body");
    assert_generic(
        &body,
        "registry credentials could not be read",
        &app.vault_server.uri(),
    );

    let contents = logs.contents();
    assert!(
        contents.contains("registry-auth: vault fetch failed")
            && contents.contains(VAULT_DETAIL_MARKER),
        "the detailed error must be logged server-side: {contents}"
    );
}

#[tokio::test]
async fn test_registry_auth_get_unparsable_value_returns_generic_message() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    app.vault_server.reset().await;
    // A stored value that is a JSON string, not a credential: serde_json's
    // error for it quotes the value ("invalid type: string \"...\"").
    let stored = format!("\"{VAULT_DETAIL_MARKER}-{}\"", uuid::Uuid::new_v4());
    Mock::given(method("GET"))
        .and(path_regex(REGISTRY_AUTH_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "data": { "value": stored } } })),
        )
        .mount(app.vault_server)
        .await;

    let response = reqwest::Client::new()
        .get(format!("{}/api/v1/registry-auth", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get registry auth");

    assert_eq!(response.status().as_u16(), 500);
    let body: serde_json::Value = response.json().await.expect("get body");
    assert_generic(
        &body,
        "registry credentials could not be read",
        &app.vault_server.uri(),
    );

    let contents = logs.contents();
    assert!(
        contents.contains("registry-auth: stored credential unparsable"),
        "the failure must be logged server-side: {contents}"
    );
    assert!(
        !contents.contains(stored.trim_matches('"')),
        "the stored value must never be logged"
    );
}
