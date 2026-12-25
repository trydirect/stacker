//! A project save whose Stack Builder `dockerhub_*` fields feed the user-level
//! registry credential (`services::registry_auth::feed_dockerhub_credentials`)
//! must not hand Vault error text to the client: a Vault failure answers the
//! generic 500 message, and the detail goes to the server log only - without
//! the credential.
//!
//! Failure injection: the app talks to a wiremock Vault
//! (`common::spawn_app_with_vault`). The test resets it and mounts a stub on
//! the user's `.../registry_auth` secret path that answers 500 with a marker
//! body, which `VaultError::Other("Vault store failed with 500 ...: <body>")`
//! would carry into the response without the fix. The image points at a
//! closed loopback registry, so the access probe answers `unreachable`
//! without a live registry and the save reaches the Vault store.

mod common;

use serde_json::{json, Value};
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, ResponseTemplate};

const VAULT_DETAIL_MARKER: &str = "vault-internal-detail-marker";
const REGISTRY_AUTH_PATH: &str = r"^/v1/.*/users/[^/]+/registry_auth$";

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();

async fn app() -> Option<common::TestAppWithVaultFresh> {
    common::get_or_init_vault_app_fresh(&APP).await
}

/// A Stack Builder form whose single web app carries the dockerhub_* fields.
/// `custom: true` skips the Docker Hub connector's image check.
fn project_payload(stack_code: &str, password: &str) -> Value {
    json!({
        "custom": {
            "custom_stack_code": stack_code,
            "project_name": format!("Project {stack_code}"),
            "networks": [{"id": "default-network", "name": "default_network"}],
            "web": [{
                "_id": "web-1",
                "name": "Website",
                "code": "website",
                "type": "web",
                "custom": true,
                "dockerhub_image": "127.0.0.1:9/team/app:1.0",
                "dockerhub_user": "builder-user",
                "dockerhub_password": password,
                "domain": "example.com",
                "restart": "always",
                "network": ["default-network"],
                "environment": [],
                "shared_ports": [{"host_port": "80", "container_port": "8080"}],
                "volumes": []
            }],
            "service": [],
            "feature": []
        }
    })
}

#[tokio::test]
async fn test_project_save_vault_failure_returns_generic_message() {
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

    let password = format!("builder-failure-password-{}", uuid::Uuid::new_v4());
    let response = reqwest::Client::new()
        .post(format!("{}/project", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&project_payload("r6-vault-failure", &password))
        .send()
        .await
        .expect("create project request");

    assert_eq!(response.status().as_u16(), 500);
    let body: Value = response.json().await.expect("project body is json");
    let text = body.to_string();
    assert_eq!(
        body["message"], "registry credentials could not be saved",
        "generic 500 message, got: {body}"
    );
    assert!(
        !text.contains(VAULT_DETAIL_MARKER),
        "the Vault response body must not reach the client, got: {body}"
    );
    assert!(
        !text.contains(&app.vault_server.uri()),
        "the Vault address must not reach the client, got: {body}"
    );
    assert!(
        !text.contains("registry_auth") && !text.contains("Vault"),
        "no Vault path or Vault error text in the response, got: {body}"
    );
    assert!(!text.contains(&password));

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
