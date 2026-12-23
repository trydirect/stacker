//! User-level registry credentials (R2 of
//! `previews/docs/PLAN-registry-credentials.md`): stored in Vault once per
//! user, metadata-only on the API, and picked up by `deploy_app` commands
//! that carry no `registry_auth` of their own.
//!
//! Fallback order (decision 2026-12-22): the command's own `registry_auth`
//! wins, then the deployment's stored `_registry_auth`, then the user's.

mod common;

use serde_json::json;
use stacker::configuration::{get_configuration, Settings};
use stacker::services::{AppConfig, VaultService};
use tokio::sync::OnceCell;

const USER_PASSWORD: &str = "user-registry-marker";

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

fn settings() -> Settings {
    let mut configuration = get_configuration().expect("Failed to get configuration");
    let app = APP.get().expect("app not spawned");
    configuration.vault.address = app.vault_server.uri();
    configuration.vault.token = "test-vault-token".to_string();
    configuration.vault.api_prefix = "v1".to_string();
    configuration.vault.agent_path_prefix = "agent".to_string();
    configuration
}

/// The deployment-level `_registry_auth` config (the per-deployment
/// override that must win over the user-level credential).
async fn seed_deployment_registry_auth(hash: &str, username: &str, password: &str) {
    let config = AppConfig {
        content: json!({
            "registry": "docker.io",
            "username": username,
            "password": password,
        })
        .to_string(),
        content_type: "application/json".to_string(),
        destination_path: "/app/.registry-auth.json".to_string(),
        file_mode: "0600".to_string(),
        owner: None,
        group: None,
    };
    VaultService::from_settings(&settings().vault)
        .expect("vault service")
        .store_app_config(hash, "_registry_auth", &config)
        .await
        .expect("store deployment registry auth");
}

async fn put_user_registry_auth(address: &str, username: &str) -> reqwest::Response {
    reqwest::Client::new()
        .put(format!("{address}/api/v1/registry-auth"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            // A closed loopback port: the access probe cannot reach it, so
            // the credential is stored with `access: "unreachable"` and the
            // storage/fallback tests stay hermetic (no live registry).
            "registry": "http://127.0.0.1:9",
            "username": username,
            "password": USER_PASSWORD,
        }))
        .send()
        .await
        .expect("put registry auth")
}

async fn create_deploy_app_command(
    address: &str,
    pool: &sqlx::PgPool,
    hash: &str,
    registry_auth: Option<serde_json::Value>,
) -> serde_json::Value {
    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    common::create_test_deployment(pool, common::USER_A_ID, project_id, hash).await;

    let mut parameters = json!({ "app_code": "web" });
    if let Some(auth) = registry_auth {
        parameters["registry_auth"] = auth;
    }
    let response = reqwest::Client::new()
        .post(format!("{address}/api/v1/commands"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            "deployment_hash": hash,
            "command_type": "deploy_app",
            "parameters": parameters,
        }))
        .send()
        .await
        .expect("create deploy_app command");
    assert_eq!(response.status().as_u16(), 201, "deploy_app command queued");

    sqlx::query_scalar("SELECT parameters FROM commands WHERE deployment_hash = $1")
        .bind(hash)
        .fetch_one(pool)
        .await
        .expect("command row")
}

#[tokio::test]
async fn test_registry_auth_round_trip_is_metadata_only() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };

    let put = put_user_registry_auth(&app.address, "registry-user").await;
    assert_eq!(put.status().as_u16(), 200);
    let body: serde_json::Value = put.json().await.expect("put body");
    assert_eq!(body["item"]["username"], "registry-user");
    assert_eq!(body["item"]["registry"], "http://127.0.0.1:9");
    assert!(
        !body.to_string().contains(USER_PASSWORD) && !body.to_string().contains("password"),
        "the response must be metadata only, got: {body}"
    );

    let get = reqwest::Client::new()
        .get(format!("{}/api/v1/registry-auth", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get registry auth");
    assert_eq!(get.status().as_u16(), 200);
    let body: serde_json::Value = get.json().await.expect("get body");
    assert_eq!(body["item"]["username"], "registry-user");
    assert!(
        !body.to_string().contains(USER_PASSWORD) && !body.to_string().contains("password"),
        "the response must be metadata only, got: {body}"
    );
}

#[tokio::test]
async fn test_deploy_app_picks_up_the_user_registry_auth() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    put_user_registry_auth(&app.address, "registry-user").await;

    let params =
        create_deploy_app_command(&app.address, &app.db_pool, "reg-user-level", None).await;

    assert_eq!(
        params["registry_auth"]["username"], "registry-user",
        "the user-level credential must reach the command, got: {params}"
    );
    assert_eq!(params["registry_auth"]["password"], USER_PASSWORD);
}

#[tokio::test]
async fn test_deployment_registry_auth_overrides_the_user_one() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    put_user_registry_auth(&app.address, "user-level").await;
    seed_deployment_registry_auth("reg-deploy-level", "deployment-level", "deploy-marker").await;

    let params =
        create_deploy_app_command(&app.address, &app.db_pool, "reg-deploy-level", None).await;

    assert_eq!(
        params["registry_auth"]["username"], "deployment-level",
        "the deployment override must win over the user-level one, got: {params}"
    );
}

#[tokio::test]
async fn test_command_registry_auth_wins_over_the_stored_ones() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    put_user_registry_auth(&app.address, "user-level").await;
    seed_deployment_registry_auth("reg-cmd-level", "deployment-level", "deploy-marker").await;

    let params = create_deploy_app_command(
        &app.address,
        &app.db_pool,
        "reg-cmd-level",
        Some(json!({
            "registry": "docker.io",
            "username": "command-level",
            "password": "command-marker",
        })),
    )
    .await;

    assert_eq!(
        params["registry_auth"]["username"], "command-level",
        "the command's own credential must win, got: {params}"
    );
}
