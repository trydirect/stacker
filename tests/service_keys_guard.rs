//! Guard tests for service keys in Vault config reads (TDD, R1 of
//! `previews/docs/PLAN-registry-credentials.md`).
//!
//! `_registry_auth`, `*_env` and `*_configs` carry credentials and raw
//! secret bodies. Neither `get_vault_config` nor `get_docker_compose_yaml`
//! may serve them; named config files and the compose itself stay readable.

mod common;

use serde_json::json;
use stacker::configuration::{get_configuration, Settings};
use stacker::mcp::protocol::ToolContent;
use stacker::mcp::tools::{GetDockerComposeYamlTool, GetVaultConfigTool};
use stacker::mcp::{ToolContext, ToolHandler};
use stacker::services::{AppConfig, VaultService};
use std::sync::Arc;
use tokio::sync::OnceCell;

const REGISTRY_PASSWORD: &str = "reg-secret-value";
const ENV_SECRET: &str = "env-secret-value";

#[allow(dead_code)]
static APP: OnceCell<common::TestAppWithVault> = OnceCell::const_new();

async fn app() -> Option<&'static common::TestAppWithVault> {
    let app = common::get_or_init_vault_app(&APP).await?;
    // One-time wiring: a stateful KV mock so config round-trips work, and
    // the env vars `GetVaultConfigTool` builds its `VaultService::from_env()`
    // from. Without them the tool talks to a dead 127.0.0.1:8200 and every
    // assertion would pass for the wrong reason.
    static WIRING: OnceCell<()> = OnceCell::const_new();
    WIRING
        .get_or_init(|| async {
            common::mount_vault_kv_mock(&app.vault_server).await;
            std::env::set_var("VAULT_ADDRESS", app.vault_server.uri());
            std::env::set_var("VAULT_TOKEN", "test-vault-token");
            std::env::set_var("VAULT_CONFIG_PATH_PREFIX", "agent");
        })
        .await;
    Some(app)
}

/// The guard's refusal must say so - an incidental error (dead vault, no
/// deployment) must never satisfy the refusal tests.
fn assert_service_key_refusal(result: &Result<ToolContent, String>) {
    let err = result
        .as_ref()
        .expect_err("the service key must be refused");
    assert!(
        err.contains("service key"),
        "the refusal must name the service key, got: {err}"
    );
    assert!(
        !err.contains(REGISTRY_PASSWORD) && !err.contains(ENV_SECRET),
        "the refusal must not echo secret values, got: {err}"
    );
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

fn context(settings: &Settings, pool: &sqlx::PgPool) -> ToolContext {
    ToolContext {
        user: Arc::new(stacker::models::User {
            id: common::USER_A_ID.to_string(),
            first_name: "Test".to_string(),
            last_name: "User".to_string(),
            email: common::USER_A_EMAIL.to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            suspended: false,
            access_token: None,
        }),
        pg_pool: pool.clone(),
        settings: actix_web::web::Data::new(settings.clone()),
    }
}

/// A deployment owned by User A, plus one Vault app config under `key`.
async fn seed(pool: &sqlx::PgPool, hash: &str, key: &str, content: &str) {
    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    common::create_test_deployment(pool, common::USER_A_ID, project_id, hash).await;

    let config = AppConfig {
        content: content.to_string(),
        content_type: "application/json".to_string(),
        destination_path: format!("/app/{key}"),
        file_mode: "0600".to_string(),
        owner: None,
        group: None,
    };
    VaultService::from_settings(&settings().vault)
        .expect("vault service")
        .store_app_config(hash, key, &config)
        .await
        .expect("store config");
}

fn registry_auth_content() -> String {
    json!({
        "registry": "docker.io",
        "username": "registry-user",
        "password": REGISTRY_PASSWORD,
    })
    .to_string()
}

#[tokio::test]
async fn test_get_vault_config_refuses_the_registry_auth_key() {
    let Some(app) = app().await else {
        return;
    };
    seed(
        &app.db_pool,
        "guard-reg",
        "_registry_auth",
        &registry_auth_content(),
    )
    .await;

    let result = GetVaultConfigTool
        .execute(
            json!({"deployment_hash": "guard-reg", "app_code": "_registry_auth"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    assert_service_key_refusal(&result);
}

#[tokio::test]
async fn test_get_vault_config_refuses_the_app_env_config_key() {
    let Some(app) = app().await else {
        return;
    };
    let content = format!("env-body-{ENV_SECRET}");
    seed(&app.db_pool, "guard-env", "web_env", &content).await;

    let result = GetVaultConfigTool
        .execute(
            json!({"deployment_hash": "guard-env", "app_code": "web_env"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    assert_service_key_refusal(&result);
}

#[tokio::test]
async fn test_get_vault_config_still_serves_named_config_files() {
    let Some(app) = app().await else {
        return;
    };
    let content = "server_name example.test;";
    seed(&app.db_pool, "guard-plain", "nginx.conf", content).await;

    let result = GetVaultConfigTool
        .execute(
            json!({"deployment_hash": "guard-plain", "app_code": "nginx.conf"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    let text = match result.expect("named config files stay readable") {
        ToolContent::Text { text } => text,
        ToolContent::Image { .. } => panic!("expected text content"),
    };
    assert!(text.contains(content), "got: {text}");
}

#[tokio::test]
async fn test_get_docker_compose_yaml_refuses_the_registry_auth_key() {
    let Some(app) = app().await else {
        return;
    };
    seed(
        &app.db_pool,
        "guard-reg2",
        "_registry_auth",
        &registry_auth_content(),
    )
    .await;

    let result = GetDockerComposeYamlTool
        .execute(
            json!({"deployment_hash": "guard-reg2", "app_code": "_registry_auth"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    assert_service_key_refusal(&result);
}

#[tokio::test]
async fn test_get_docker_compose_yaml_refuses_the_app_env_config_key() {
    let Some(app) = app().await else {
        return;
    };
    let content = format!("env-body-{ENV_SECRET}");
    seed(&app.db_pool, "guard-env2", "web_env", &content).await;

    let result = GetDockerComposeYamlTool
        .execute(
            json!({"deployment_hash": "guard-env2", "app_code": "web_env"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    assert_service_key_refusal(&result);
}

#[tokio::test]
async fn test_get_docker_compose_yaml_still_serves_the_compose() {
    let Some(app) = app().await else {
        return;
    };
    let content = "services: {}";
    seed(&app.db_pool, "guard-compose", "_compose", content).await;

    let result = GetDockerComposeYamlTool
        .execute(
            json!({"deployment_hash": "guard-compose"}),
            &context(&settings(), &app.db_pool),
        )
        .await;

    let text = match result.expect("the compose stays readable") {
        ToolContent::Text { text } => text,
        ToolContent::Image { .. } => panic!("expected text content"),
    };
    assert!(text.contains(content), "got: {text}");
}
