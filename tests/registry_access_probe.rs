//! Registry access check on save (R3 part 1 of
//! `previews/docs/PLAN-registry-credentials.md`): when the user stores a
//! registry credential, the server probes the registry the way a pull
//! would authenticate. A credential the registry explicitly rejects is
//! refused at save time instead of surfacing at deploy time; a registry
//! that cannot be reached from here is stored and marked `unreachable`.

mod common;

use serde_json::json;
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USER_PASSWORD: &str = "probe-registry-marker";

#[allow(dead_code)]
static APP: OnceCell<common::TestAppWithVault> = OnceCell::const_new();

async fn app() -> Option<&'static common::TestAppWithVault> {
    let app = common::get_or_init_vault_app(&APP).await?;
    static WIRING: OnceCell<()> = OnceCell::const_new();
    WIRING
        .get_or_init(|| async {
            common::mount_vault_kv_mock(&app.vault_server).await;
        })
        .await;
    Some(app)
}

async fn put_registry_auth(
    address: &str,
    registry: &str,
    username: &str,
    password: &str,
) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .put(format!("{address}/api/v1/registry-auth"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            "registry": registry,
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .expect("put registry auth");
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

async fn get_registry_auth(address: &str) -> u16 {
    reqwest::Client::new()
        .get(format!("{address}/api/v1/registry-auth"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get registry auth")
        .status()
        .as_u16()
}

/// The standard Bearer challenge; `token_status` is what the token
/// endpoint answers to the credential.
async fn mock_registry(token_status: u16) -> MockServer {
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/"))
        .respond_with(
            ResponseTemplate::new(401).insert_header(
                "WWW-Authenticate",
                format!(
                    "Bearer realm=\"{}/token\",service=\"test-registry\"",
                    registry.uri()
                )
                .as_str(),
            ),
        )
        .mount(&registry)
        .await;
    let token_response = if token_status == 200 {
        ResponseTemplate::new(200).set_body_json(json!({"token": "probe-token"}))
    } else {
        ResponseTemplate::new(token_status)
    };
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(token_response)
        .mount(&registry)
        .await;
    registry
}

#[tokio::test]
async fn test_put_registry_auth_probe_accepts() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let registry = mock_registry(200).await;

    let (status, body) = put_registry_auth(
        &app.address,
        &format!("http://{}", registry.address()),
        "probe-user",
        USER_PASSWORD,
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["item"]["access"], "ok", "{body}");
    assert!(!body.to_string().contains(USER_PASSWORD), "{body}");
    assert_eq!(get_registry_auth(&app.address).await, 200);
}

#[tokio::test]
async fn test_put_registry_auth_probe_refuses_a_rejected_credential_and_stores_nothing() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let registry = mock_registry(401).await;

    let (status, body) = put_registry_auth(
        &app.address,
        &format!("http://{}", registry.address()),
        "probe-user",
        USER_PASSWORD,
    )
    .await;

    assert_eq!(status, 400, "{body}");
    assert!(!body.to_string().contains(USER_PASSWORD), "{body}");
    assert_eq!(
        get_registry_auth(&app.address).await,
        404,
        "nothing must be stored"
    );
}

#[tokio::test]
async fn test_put_registry_auth_marks_an_unreachable_registry_and_stores_it() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };

    // Port 9 (discard) on loopback: connection refused, nothing listens.
    let (status, body) = put_registry_auth(
        &app.address,
        "http://127.0.0.1:9",
        "probe-user",
        USER_PASSWORD,
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["item"]["access"], "unreachable", "{body}");
    assert_eq!(
        get_registry_auth(&app.address).await,
        200,
        "the credential is kept"
    );
}
