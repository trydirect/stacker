//! A stored registry credential that does not parse must not reach the log
//! verbatim: serde_json's message quotes the offending value
//! (`invalid type: string "..."`), and that value is the credential.
//! The parse-failure log lines keep only the serde category, line and column.
//!
//! Sites: `routes/internal_deploy.rs` (user credential for the internal
//! deploy), `routes/command/create.rs` `enrich_deploy_app_with_compose`
//! (the deployment's `_registry_auth` override, and the user-level fallback).
//!
//! Failure injection: the app talks to the stateful wiremock Vault KV mock
//! (`common::mount_vault_kv_mock`); each test stores, through
//! `VaultService`, a value that is a JSON string carrying a unique marker
//! instead of a credential object, then drives the route and reads the
//! captured logs (`common::log_capture`).

mod common;

use serde_json::json;
use stacker::configuration::{get_configuration, Settings};
use stacker::services::{AppConfig, VaultService};
use tokio::sync::OnceCell;

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();

async fn app() -> Option<common::TestAppWithVaultFresh> {
    let app = common::get_or_init_vault_app_fresh(&APP).await?;
    static WIRING: OnceCell<()> = OnceCell::const_new();
    WIRING
        .get_or_init(|| async {
            common::mount_vault_kv_mock(app.vault_server).await;
            std::env::set_var("VAULT_ADDRESS", app.vault_server.uri());
            std::env::set_var("VAULT_TOKEN", "test-vault-token");
            std::env::set_var("VAULT_CONFIG_PATH_PREFIX", "agent");
        })
        .await;
    Some(app)
}

fn settings() -> Settings {
    let mut configuration = get_configuration().expect("Failed to get configuration");
    let app = APP.get().expect("app not spawned");
    configuration.vault.address = app.vault_server.uri();
    configuration.vault.token = "test-vault-token".to_string();
    configuration.vault.api_prefix = "v1".to_string();
    configuration.vault.agent_path_prefix = "agent".to_string();
    configuration
}

fn vault() -> VaultService {
    VaultService::from_settings(&settings().vault).expect("vault service")
}

/// A secret value that parses as JSON but not as a credential; serde_json
/// quotes it in its error message.
fn unparsable_value(tag: &str) -> (String, String) {
    let marker = format!("unparsable-credential-{tag}-{}", uuid::Uuid::new_v4());
    (format!("\"{marker}\""), marker)
}

async fn seed_user_value(value: &str) {
    let vault = vault();
    vault
        .store_secret_value(&vault.user_registry_auth_path(common::USER_A_ID), value)
        .await
        .expect("store user registry value");
}

async fn clear_user_value() {
    let vault = vault();
    let _ = vault
        .delete_secret_value(&vault.user_registry_auth_path(common::USER_A_ID))
        .await;
}

async fn post_deploy_app_command(app: &common::TestAppWithVaultFresh, hash: &str) {
    let project_id = common::create_test_project(&app.db_pool, common::USER_A_ID).await;
    common::create_test_deployment(&app.db_pool, common::USER_A_ID, project_id, hash).await;
    let response = reqwest::Client::new()
        .post(format!("{}/api/v1/commands", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            "deployment_hash": hash,
            "command_type": "deploy_app",
            "parameters": { "app_code": "web" },
        }))
        .send()
        .await
        .expect("create deploy_app command");
    assert_eq!(
        response.status().as_u16(),
        201,
        "an unparsable stored credential is skipped, the command is still queued"
    );
}

#[tokio::test]
async fn test_deploy_app_unparsable_deployment_registry_auth_is_not_logged() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let hash = format!("reg-parse-dep-{}", uuid::Uuid::new_v4().simple());
    let (value, marker) = unparsable_value("deployment");
    vault()
        .store_app_config(
            &hash,
            "_registry_auth",
            &AppConfig {
                content: value,
                content_type: "application/json".to_string(),
                destination_path: "/app/.registry-auth.json".to_string(),
                file_mode: "0600".to_string(),
                owner: None,
                group: None,
            },
        )
        .await
        .expect("store deployment registry auth");

    post_deploy_app_command(&app, &hash).await;

    let contents = logs.contents();
    assert!(
        contents.contains("Failed to parse stored registry auth from Vault"),
        "the parse failure must still be logged: {contents}"
    );
    assert!(
        !contents.contains(&marker),
        "the stored deployment credential must never be logged"
    );
}

#[tokio::test]
async fn test_deploy_app_unparsable_user_registry_auth_is_not_logged() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let hash = format!("reg-parse-user-{}", uuid::Uuid::new_v4().simple());
    let (value, marker) = unparsable_value("user");
    seed_user_value(&value).await;

    post_deploy_app_command(&app, &hash).await;
    clear_user_value().await;

    let contents = logs.contents();
    assert!(
        contents.contains("Failed to parse the user's registry auth from Vault"),
        "the parse failure must still be logged: {contents}"
    );
    assert!(
        !contents.contains(&marker),
        "the stored user credential must never be logged"
    );
}

#[tokio::test]
async fn test_internal_deploy_unparsable_user_registry_auth_is_not_logged() {
    let logs = common::log_capture::capture_logs();
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let hash = format!("reg-parse-int-{}", uuid::Uuid::new_v4().simple());
    let project_id = common::create_test_project(&app.db_pool, common::USER_A_ID).await;
    common::create_test_deployment(&app.db_pool, common::USER_A_ID, project_id, &hash).await;
    sqlx::query(
        "INSERT INTO agents (deployment_hash, capabilities, status, last_heartbeat, created_at, updated_at)
         VALUES ($1, '[]'::jsonb, 'online', NOW(), NOW(), NOW())",
    )
    .bind(&hash)
    .execute(&app.db_pool)
    .await
    .expect("insert agent");
    let (value, marker) = unparsable_value("internal");
    seed_user_value(&value).await;

    let response = reqwest::Client::new()
        .post(format!("{}/api/internal/deploy-app", app.address))
        .header("x-internal-key", common::TEST_INTERNAL_KEY)
        .json(&json!({
            "user_id": common::USER_A_ID,
            "deployment_hash": hash,
            "app_code": "web",
            "repo": "payments",
            "sha": "0123456789abcdef0123456789abcdef01234567",
        }))
        .send()
        .await
        .expect("internal deploy request");
    clear_user_value().await;

    assert_eq!(response.status().as_u16(), 500);
    let body: serde_json::Value = response.json().await.expect("body is json");
    assert!(!body.to_string().contains(&marker));

    let contents = logs.contents();
    assert!(
        contents.contains("deploy-app: registry credential unparsable"),
        "the parse failure must still be logged: {contents}"
    );
    assert!(
        !contents.contains(&marker),
        "the stored user credential must never be logged"
    );
}
