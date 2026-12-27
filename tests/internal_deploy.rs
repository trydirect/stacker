//! Internal production deploy (`POST /api/internal/deploy-app`): queue a
//! `deploy_app` for the user's production deployment with the image named
//! by their registry credential and the release SHA (R4 of
//! `previews/docs/PLAN-registry-credentials.md`). The credential itself
//! never leaves the platform: the image name is composed here from the
//! stored credential metadata, and `registry_auth` rides the command the
//! same way it does for any `deploy_app`.

mod common;

use serde_json::json;
use tokio::sync::OnceCell;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const REGISTRY_PASSWORD: &str = "deploy-registry-marker";

#[allow(dead_code)]
static APP: OnceCell<common::TestAppWithVault> = OnceCell::const_new();

async fn app() -> Option<&'static common::TestAppWithVault> {
    let app = common::get_or_init_vault_app(&APP).await?;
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

async fn insert_agent(pool: &sqlx::PgPool, deployment_hash: &str, status: &str) {
    sqlx::query(
        "INSERT INTO agents (deployment_hash, capabilities, status, last_heartbeat, created_at, updated_at)
         VALUES ($1, '[]'::jsonb, $2, NOW(), NOW(), NOW())",
    )
    .bind(deployment_hash)
    .bind(status)
    .execute(pool)
    .await
    .expect("insert agent");
}

async fn seed_registry_credential(user_id: &str) {
    let settings = {
        let mut configuration =
            stacker::configuration::get_configuration().expect("Failed to get configuration");
        let app = APP.get().expect("app not spawned");
        configuration.vault.address = app.vault_server.uri();
        configuration.vault.token = "test-vault-token".to_string();
        configuration.vault.api_prefix = "v1".to_string();
        configuration.vault.agent_path_prefix = "agent".to_string();
        configuration
    };
    let vault = stacker::services::VaultService::from_settings(&settings.vault).expect("vault");
    vault
        .store_secret_value(
            &vault.user_registry_auth_path(user_id),
            &json!({
                "registry": "ghcr.io",
                "username": "builder-user",
                "password": REGISTRY_PASSWORD,
            })
            .to_string(),
        )
        .await
        .expect("store registry credential");
}

async fn deployment(pool: &sqlx::PgPool, user: &str, hash: &str, agent_status: Option<&str>) {
    let project = common::create_test_project(pool, user).await;
    common::create_test_deployment(pool, user, project, hash).await;
    if let Some(status) = agent_status {
        insert_agent(pool, hash, status).await;
    }
}

fn body(user: &str, hash: &str) -> serde_json::Value {
    json!({
        "user_id": user,
        "deployment_hash": hash,
        "app_code": "web",
        "repo": "payments",
        "sha": SHA,
    })
}

async fn post(
    address: &str,
    body: &serde_json::Value,
    key: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{address}/api/internal/deploy-app"))
        .json(body);
    if let Some(key) = key {
        req = req.header("x-internal-key", key);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

async fn command_count(pool: &sqlx::PgPool, hash: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM commands WHERE deployment_hash = $1")
        .bind(hash)
        .fetch_one(pool)
        .await
        .expect("count")
}

fn key() -> Option<&'static str> {
    Some(common::TEST_INTERNAL_KEY)
}

#[tokio::test]
async fn without_the_internal_key_it_is_refused_and_nothing_is_queued() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-nokey", Some("online")).await;
    for k in [None, Some("wrong-key")] {
        let (status, _) = post(&app.address, &body(common::USER_A_ID, "dp-nokey"), k).await;
        assert_eq!(status, 401, "{k:?}");
    }
    assert_eq!(command_count(&app.db_pool, "dp-nokey").await, 0);
}

#[tokio::test]
async fn another_users_deployment_is_not_found_and_nothing_is_queued() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, "someone-else", "dp-foreign", Some("online")).await;
    let (status, _) = post(&app.address, &body(common::USER_A_ID, "dp-foreign"), key()).await;
    assert_eq!(status, 404);
    assert_eq!(command_count(&app.db_pool, "dp-foreign").await, 0);
}

#[tokio::test]
async fn an_offline_agent_is_a_conflict() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(
        &app.db_pool,
        common::USER_A_ID,
        "dp-offline",
        Some("offline"),
    )
    .await;
    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-offline"), key()).await;
    assert_eq!(status, 409, "{resp}");
    assert_eq!(resp["error"], "agent_offline", "{resp}");
    assert_eq!(command_count(&app.db_pool, "dp-offline").await, 0);
}

#[tokio::test]
async fn without_a_registry_credential_the_deploy_is_refused() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-nocred", Some("online")).await;
    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-nocred"), key()).await;
    assert_eq!(status, 409, "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("registry"),
        "{resp}"
    );
    assert_eq!(command_count(&app.db_pool, "dp-nocred").await, 0);
}

#[tokio::test]
async fn the_deploy_carries_the_image_from_the_credential_and_the_release_sha() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-ok", Some("online")).await;
    seed_registry_credential(common::USER_A_ID).await;

    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-ok"), key()).await;
    assert_eq!(status, 201, "{resp}");
    assert!(!resp.to_string().contains(REGISTRY_PASSWORD), "{resp}");
    let command_id = resp["command_id"].as_str().expect("command_id").to_string();

    let (kind, created_by, params): (String, String, serde_json::Value) =
        sqlx::query_as("SELECT type, created_by, parameters FROM commands WHERE command_id = $1")
            .bind(&command_id)
            .fetch_one(&app.db_pool)
            .await
            .expect("command row");
    assert_eq!(
        (kind.as_str(), created_by.as_str()),
        ("deploy_app", common::USER_A_ID)
    );
    assert_eq!(params["app_code"], "web");
    assert_eq!(
        params["image"],
        format!("ghcr.io/builder-user/payments:{SHA}"),
        "{params}"
    );
    // registry_auth rides the command the same way as for any deploy_app -
    // the agent logs in with it before pulling.
    assert_eq!(
        params["registry_auth"]["username"], "builder-user",
        "{params}"
    );
    assert_eq!(
        params["registry_auth"]["password"], REGISTRY_PASSWORD,
        "{params}"
    );

    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM command_queue WHERE command_id = $1")
            .bind(&command_id)
            .fetch_one(&app.db_pool)
            .await
            .expect("queue");
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn invalid_requests_are_refused_before_anything_is_queued() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-bad", Some("online")).await;
    seed_registry_credential(common::USER_A_ID).await;

    let cases: Vec<(serde_json::Value, &str)> = vec![
        (json!("main"), "sha"),
        (json!("0123456789ABCDEF0123456789ABCDEF01234567"), "sha"),
        (json!("../etc"), "repo"),
        (json!(""), "repo"),
        (json!("../x"), "app_code"),
        (json!(""), "user_id"),
    ];
    for (value, field) in cases {
        let mut request = body(common::USER_A_ID, "dp-bad");
        request[field] = value.clone();
        let (status, resp) = post(&app.address, &request, key()).await;
        assert_eq!(status, 400, "{field}={value}: {resp}");
        assert!(!resp.to_string().contains(REGISTRY_PASSWORD), "{resp}");
    }
    assert_eq!(command_count(&app.db_pool, "dp-bad").await, 0);
}

#[tokio::test]
async fn a_repository_name_with_capitals_gives_a_lowercase_image() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-case", Some("online")).await;
    seed_registry_credential(common::USER_A_ID).await;

    let mut request = body(common::USER_A_ID, "dp-case");
    request["repo"] = json!("MyShop");
    let (status, resp) = post(&app.address, &request, key()).await;
    assert_eq!(status, 201, "{resp}");
    let command_id = resp["command_id"].as_str().expect("command_id").to_string();

    let params: serde_json::Value =
        sqlx::query_scalar("SELECT parameters FROM commands WHERE command_id = $1")
            .bind(&command_id)
            .fetch_one(&app.db_pool)
            .await
            .expect("command row");
    assert_eq!(
        params["image"],
        format!("ghcr.io/builder-user/myshop:{SHA}"),
        "{params}"
    );
}

// --- GET /api/internal/deploy-app/{command_id}?user_id= (deploy_app state) ---

async fn get_state(
    address: &str,
    command_id: &str,
    user: &str,
    key: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req = reqwest::Client::new()
        .get(format!("{address}/api/internal/deploy-app/{command_id}"))
        .query(&[("user_id", user)]);
    if let Some(key) = key {
        req = req.header("x-internal-key", key);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

/// Queue a deploy_app through the POST and return its command id.
async fn queued_deploy(app: &common::TestAppWithVault, hash: &str) -> String {
    deployment(&app.db_pool, common::USER_A_ID, hash, Some("online")).await;
    seed_registry_credential(common::USER_A_ID).await;
    let (status, resp) = post(&app.address, &body(common::USER_A_ID, hash), key()).await;
    assert_eq!(status, 201, "{resp}");
    resp["command_id"].as_str().expect("command_id").to_string()
}

#[tokio::test]
async fn the_deploy_state_is_read_by_the_owner() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let command_id = queued_deploy(app, "dp-state-owner").await;

    let (status, state) = get_state(&app.address, &command_id, common::USER_A_ID, key()).await;
    assert_eq!(status, 200, "{state}");
    assert_eq!(state["command_id"], command_id.as_str(), "{state}");
    assert_eq!(state["status"], "queued", "{state}");
    let fields: std::collections::BTreeSet<&str> = state
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        ["command_id", "error", "result", "status", "updated_at"]
            .into_iter()
            .collect(),
        "the same shape as the build-release state: {state}"
    );
}

#[tokio::test]
async fn another_users_deploy_state_is_not_found() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let command_id = queued_deploy(app, "dp-state-other").await;

    for user in ["someone-else", ""] {
        let (status, resp) = get_state(&app.address, &command_id, user, key()).await;
        assert_eq!(status, 404, "user={user:?}: {resp}");
    }
    let (status, _) = get_state(&app.address, "cmd_does_not_exist", common::USER_A_ID, key()).await;
    assert_eq!(status, 404, "an unknown id is the same 404");
}

#[tokio::test]
async fn a_build_release_command_is_not_found_through_the_deploy_state() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    deployment(
        &app.db_pool,
        common::USER_A_ID,
        "dp-state-kind",
        Some("online"),
    )
    .await;
    let command = stacker::models::Command::new(
        "cmd_dp_state_build_release".to_string(),
        "dp-state-kind".to_string(),
        "build_release".to_string(),
        common::USER_A_ID.to_string(),
    )
    .with_parameters(json!({ "app_code": "web" }));
    stacker::db::command::insert(&app.db_pool, &command)
        .await
        .expect("insert build_release");

    let (status, resp) = get_state(
        &app.address,
        "cmd_dp_state_build_release",
        common::USER_A_ID,
        key(),
    )
    .await;
    assert_eq!(status, 404, "{resp}");
}

#[tokio::test]
async fn without_the_internal_key_the_deploy_state_is_refused() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let command_id = queued_deploy(app, "dp-state-nokey").await;

    for k in [None, Some("wrong-key")] {
        let (status, resp) = get_state(&app.address, &command_id, common::USER_A_ID, k).await;
        assert_eq!(status, 401, "{k:?}: {resp}");
        assert!(!resp.to_string().contains(REGISTRY_PASSWORD), "{resp}");
    }
}

#[tokio::test]
async fn the_deploy_state_never_shows_the_registry_credential() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let command_id = queued_deploy(app, "dp-state-secret").await;

    // The stored parameters carry the credential (see the POST test); an
    // agent report could echo it in result/error. None of it may come back.
    sqlx::query(
        "UPDATE commands SET status = 'failed', result = $2, error = $3 WHERE command_id = $1",
    )
    .bind(&command_id)
    .bind(json!({
        "type": "deploy_app",
        "app_code": "web",
        "status": "failed",
        "registry_auth": { "username": "builder-user", "password": REGISTRY_PASSWORD },
        "env_vars": { "DATABASE_URL": REGISTRY_PASSWORD },
    }))
    .bind(json!({
        "code": "pull_warning",
        // pragma: allowlist secret (a test marker inside a URL, not a credential)
        "message": format!("pull https://builder-user:{REGISTRY_PASSWORD}@ghcr.io/v2/ failed"), // pragma: allowlist secret
    }))
    .execute(&app.db_pool)
    .await
    .expect("agent report");

    let (status, state) = get_state(&app.address, &command_id, common::USER_A_ID, key()).await;
    assert_eq!(status, 200, "{state}");
    assert_eq!(state["status"], "failed", "{state}");
    assert_eq!(state["result"]["app_code"], "web", "{state}");
    assert!(state.get("parameters").is_none(), "{state}");
    assert!(!state.to_string().contains(REGISTRY_PASSWORD), "{state}");
}

// --- the image must be in the registry --------------------------------------

/// A registry with the standard Bearer challenge whose manifest of
/// `builder-user/payments:SHA` answers `manifest_status`.
async fn registry_with_manifest(manifest_status: u16) -> wiremock::MockServer {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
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
    Mock::given(method("GET"))
        .and(path("/token"))
        .and(query_param(
            "scope",
            "repository:builder-user/payments:pull",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "pull-token" })))
        .mount(&registry)
        .await;
    Mock::given(method("HEAD"))
        .and(path(format!("/v2/builder-user/payments/manifests/{SHA}")))
        .respond_with(ResponseTemplate::new(manifest_status))
        .mount(&registry)
        .await;
    registry
}

/// The user's credential for the mock registry at `registry`.
async fn seed_registry_credential_for(user_id: &str, registry: &str) {
    let settings = {
        let mut configuration =
            stacker::configuration::get_configuration().expect("Failed to get configuration");
        let app = APP.get().expect("app not spawned");
        configuration.vault.address = app.vault_server.uri();
        configuration.vault.token = "test-vault-token".to_string();
        configuration.vault.api_prefix = "v1".to_string();
        configuration.vault.agent_path_prefix = "agent".to_string();
        configuration
    };
    let vault = stacker::services::VaultService::from_settings(&settings.vault).expect("vault");
    vault
        .store_secret_value(
            &vault.user_registry_auth_path(user_id),
            &json!({
                "registry": registry,
                "username": "builder-user",
                "password": REGISTRY_PASSWORD,
            })
            .to_string(),
        )
        .await
        .expect("store registry credential");
}

#[tokio::test]
async fn an_image_the_ci_has_not_pushed_is_refused_with_its_name() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let registry = registry_with_manifest(404).await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-nopush", Some("online")).await;
    seed_registry_credential_for(common::USER_A_ID, &registry.uri()).await;

    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-nopush"), key()).await;
    assert_eq!(status, 409, "{resp}");
    assert_eq!(resp["error"], "image not found", "{resp}");
    assert_eq!(
        resp["image"],
        format!("{}/builder-user/payments:{SHA}", registry.uri()),
        "{resp}"
    );
    assert!(!resp.to_string().contains(REGISTRY_PASSWORD), "{resp}");
    assert_eq!(command_count(&app.db_pool, "dp-nopush").await, 0);
}

#[tokio::test]
async fn an_image_the_credential_cannot_pull_is_refused() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    // Docker Hub's answer for a repository never pushed.
    let registry = registry_with_manifest(401).await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-nopull", Some("online")).await;
    seed_registry_credential_for(common::USER_A_ID, &registry.uri()).await;

    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-nopull"), key()).await;
    assert_eq!(status, 409, "{resp}");
    assert_eq!(resp["error"], "image not found", "{resp}");
    assert_eq!(command_count(&app.db_pool, "dp-nopull").await, 0);
}

#[tokio::test]
async fn a_pushed_image_is_queued() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    let registry = registry_with_manifest(200).await;
    deployment(&app.db_pool, common::USER_A_ID, "dp-pushed", Some("online")).await;
    seed_registry_credential_for(common::USER_A_ID, &registry.uri()).await;

    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-pushed"), key()).await;
    assert_eq!(status, 201, "{resp}");
    assert_eq!(command_count(&app.db_pool, "dp-pushed").await, 1);
}

#[tokio::test]
async fn an_unreachable_registry_does_not_block_the_deploy() {
    let Some(app) = app().await else {
        return;
    };
    common::set_test_internal_key();
    let _vault = common::lock_vault_mock().await;
    // Nothing listens on this port: the check proves nothing.
    deployment(
        &app.db_pool,
        common::USER_A_ID,
        "dp-unreach",
        Some("online"),
    )
    .await;
    seed_registry_credential_for(common::USER_A_ID, "http://127.0.0.1:9").await;

    let (status, resp) = post(&app.address, &body(common::USER_A_ID, "dp-unreach"), key()).await;
    assert_eq!(status, 201, "{resp}");
    assert_eq!(command_count(&app.db_pool, "dp-unreach").await, 1);
}
