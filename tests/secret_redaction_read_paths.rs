//! Leak-stop tests (D5) for the agent snapshot and the deploy-upsert logs.
//!
//! A secret-looking value must never appear in the snapshot response
//! (`apps[].environment`, `apps[].config_files[].content`,
//! `commands[].parameters`) or in any log line — while the agent's deploy
//! channel (`GET /agent/commands/wait/{hash}`) keeps delivering the real
//! values it writes to the remote host with.

mod common;

use serde_json::{json, Value};
use stacker::models::{Command, CommandPriority};
use std::time::Duration;
use tokio::sync::OnceCell;

// Value-class fixtures: shaped like real connection strings and tokens but
// obviously fake (`demo`, zero runs). This repository is public — nothing
// here may look like a working credential.
const URL_WITH_PASSWORD: &str =
    "postgresql://demo_user:demo_pass_12345@db.internal.example:5432/demo"; // pragma: allowlist secret
const URL_WITH_PASSWORD_MASKED: &str =
    "postgresql://demo_user:[REDACTED]@db.internal.example:5432/demo"; // pragma: allowlist secret
const ENDPOINT_WITH_PASSWORD: &str =
    "https://demo_user:demo_pass_12345@api.internal.example:8443/hook"; // pragma: allowlist secret
const ENDPOINT_WITH_PASSWORD_MASKED: &str =
    "https://demo_user:[REDACTED]@api.internal.example:8443/hook"; // pragma: allowlist secret
const URL_PASSWORD_CLEARTEXT: &str = "demo_pass_12345"; // pragma: allowlist secret

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();
static VAULT_MOCK_READY: OnceCell<()> = OnceCell::const_new();

/// Agent registration writes its bearer token to Vault and authentication
/// reads it back, so these tests need a Vault that answers.
async fn app() -> common::TestAppWithVaultFresh {
    let shared = common::get_or_init_vault_app_fresh(&APP)
        .await
        .expect("Failed to start test app");
    VAULT_MOCK_READY
        .get_or_init(|| async {
            common::mount_vault_kv_mock(shared.vault_server).await;
        })
        .await;
    shared
}

async fn register_test_agent(
    client: &reqwest::Client,
    app: &common::TestAppWithVaultFresh,
    deployment_hash: &str,
) -> (String, String) {
    let register_response = client
        .post(format!("{}/api/v1/agent/register", app.address))
        .header("X-Internal-Key", common::TEST_INTERNAL_KEY)
        .json(&json!({
            "deployment_hash": deployment_hash,
            "agent_version": "1.0.0",
            "capabilities": ["docker", "compose"],
            "system_info": { "os": "linux", "arch": "x86_64" }
        }))
        .send()
        .await
        .expect("Failed to register agent");

    let register_result: Value = register_response
        .json()
        .await
        .expect("Failed to parse register response");
    let agent_id = register_result["data"]["item"]["agent_id"]
        .as_str()
        .expect("Missing agent_id")
        .to_string();
    let agent_token = register_result["data"]["item"]["agent_token"] // pragma: allowlist secret
        .as_str()
        .expect("Missing agent_token")
        .to_string();
    (agent_id, agent_token)
}

/// A project + deployment pair owned by the test user.
async fn seed_deployment(app: &common::TestAppWithVaultFresh, name: &str) -> (i32, String) {
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let deployment_hash = format!("{}_{}", name, uuid::Uuid::new_v4());
    common::create_test_deployment(&app.db_pool, "test_user_id", project_id, &deployment_hash)
        .await;
    (project_id, deployment_hash)
}

/// Seed an app row (raw values — writes are not masked) through the public
/// create endpoint. The env always carries one key-based secret (`API_TOKEN`
/// per call) and one value-class secret (`DATABASE_URL`, whose password hides
/// under a name no heuristic matches).
async fn seed_app(
    app: &common::TestAppWithVaultFresh,
    project_id: i32,
    code: &str,
    env: Value,
    config_files: Value,
) {
    let mut env = env;
    env["DATABASE_URL"] = json!(URL_WITH_PASSWORD);
    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/apps", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "code": code,
            "image": "nginx:stable",
            "env": env,
            "config_files": config_files,
        }))
        .send()
        .await
        .expect("Failed to create app");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "seeding the app should succeed"
    );
}

/// A stored command whose `parameters` carry rendered secret material in the
/// three shapes a `deploy_app` payload has.
async fn seed_command(
    app: &common::TestAppWithVaultFresh,
    deployment_hash: &str,
    secret: &str,
    queued: bool,
) -> String {
    let command_id = format!("cmd_{}", uuid::Uuid::new_v4());
    let command = Command::new(
        command_id.clone(),
        deployment_hash.to_string(),
        "deploy_app".to_string(),
        "test_user_id".to_string(),
    )
    .with_priority(CommandPriority::Normal)
    .with_parameters(json!({
        "app_code": "web",
        "parameters": {
            "env_vars": { "API_TOKEN": secret },
            "config_files": [{ "name": ".env", "content": format!("API_TOKEN={}", secret) }],
            "compose_content": format!("services:\n  web:\n    environment:\n      API_TOKEN: {}", secret),
            "endpoint": ENDPOINT_WITH_PASSWORD,
        }
    }));
    let saved = stacker::db::command::insert(&app.db_pool, &command)
        .await
        .expect("Failed to save command");
    if queued {
        stacker::db::command::add_to_queue(
            &app.db_pool,
            &saved.command_id,
            &saved.deployment_hash,
            &CommandPriority::Normal,
        )
        .await
        .expect("Failed to queue command");
    }
    command_id
}

async fn agent_snapshot(
    client: &reqwest::Client,
    app: &common::TestAppWithVaultFresh,
    deployment_hash: &str,
    agent_id: &str,
    agent_token: &str,
) -> (String, Value) {
    let response = client
        .get(format!(
            "{}/api/v1/agent/deployments/{}",
            app.address, deployment_hash
        ))
        .header("X-Agent-Id", agent_id)
        .header("Authorization", format!("Bearer {}", agent_token))
        .send()
        .await
        .expect("Failed to fetch snapshot");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.text().await.expect("Failed to read snapshot body");
    let parsed: Value = serde_json::from_str(&body).expect("Snapshot body should be JSON");
    (body, parsed["item"].clone())
}

fn assert_snapshot_is_redacted(body: &str, snapshot: &Value, secret: &str) {
    assert!(
        !body.contains(secret),
        "the secret value must not appear anywhere in the snapshot response: {body}"
    );
    assert!(
        !body.contains(URL_PASSWORD_CLEARTEXT),
        "value-level secrets (URL passwords) must not appear in the snapshot: {body}"
    );

    let app = &snapshot["apps"][0];
    assert_eq!(
        app["environment"]["API_TOKEN"], "[REDACTED]",
        "app env must be masked like GET .../env"
    );
    assert_eq!(app["environment"]["VISIBLE_SETTING"], "visible-value");
    assert_eq!(
        app["environment"]["DATABASE_URL"], URL_WITH_PASSWORD_MASKED,
        "a URL password under an unrecognised key name must still be masked"
    );

    let env_file = app["config_files"]
        .as_array()
        .and_then(|files| files.iter().find(|file| file["name"] == ".env"))
        .expect("the .env config file should be listed");
    let content = env_file["content"].as_str().expect("content is a string");
    assert!(
        content.contains("API_TOKEN=[REDACTED]"),
        "config file values must be masked: {content}"
    );
    assert!(
        content.contains("VISIBLE_SETTING=visible-value"),
        "{content}"
    );
    assert!(
        content.contains(URL_WITH_PASSWORD_MASKED),
        "config file URL passwords must be masked: {content}"
    );

    let parameters = &snapshot["commands"][0]["parameters"];
    assert_eq!(
        parameters["parameters"]["env_vars"]["API_TOKEN"], "<redacted>",
        "command parameters must be masked like the other command read APIs"
    );
    assert_eq!(
        parameters["parameters"]["endpoint"], ENDPOINT_WITH_PASSWORD_MASKED,
        "value-level secrets in command parameters must be masked"
    );
    assert_eq!(
        parameters["parameters"]["config_files"][0]["content"],
        "<redacted>"
    );
    assert_eq!(parameters["parameters"]["compose_content"], "<redacted>");
}

#[tokio::test]
async fn snapshot_response_carries_no_secret_values() {
    let app = app().await;
    let client = reqwest::Client::new();
    let (project_id, deployment_hash) = seed_deployment(&app, "snap").await;
    let secret = format!("snapshot-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    seed_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "VISIBLE_SETTING": "visible-value" }),
        json!([{ "name": ".env", "content": format!("API_TOKEN={}\nDATABASE_URL={}\nVISIBLE_SETTING=visible-value", secret, URL_WITH_PASSWORD) }]),
    )
    .await;
    seed_command(&app, &deployment_hash, &secret, false).await;
    let (agent_id, agent_token) = register_test_agent(&client, &app, &deployment_hash).await;

    let (body, snapshot) =
        agent_snapshot(&client, &app, &deployment_hash, &agent_id, &agent_token).await;
    assert_snapshot_is_redacted(&body, &snapshot, &secret);
    assert_eq!(
        snapshot["apps"][0]["code"],
        code.as_str(),
        "the seeded app should be in the snapshot"
    );
}

#[tokio::test]
async fn project_snapshot_carries_no_secret_values() {
    let app = app().await;
    let client = reqwest::Client::new();
    let (project_id, deployment_hash) = seed_deployment(&app, "projsnap").await;
    let secret = format!("project-snapshot-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    seed_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "VISIBLE_SETTING": "visible-value" }),
        json!([{ "name": ".env", "content": format!("API_TOKEN={}\nDATABASE_URL={}\nVISIBLE_SETTING=visible-value", secret, URL_WITH_PASSWORD) }]),
    )
    .await;
    seed_command(&app, &deployment_hash, &secret, false).await;
    let (_agent_id, _agent_token) = register_test_agent(&client, &app, &deployment_hash).await;

    // This route is the CLI's project-scoped view: Casbin grants
    // `GET /api/v1/agent/project/:project_id` to `group_user` only (migration
    // 20260324130000), so it is called with the user token, not the agent one.
    let response = client
        .get(format!(
            "{}/api/v1/agent/project/{}",
            app.address, project_id
        ))
        .bearer_auth("test-bearer-token")
        .send()
        .await
        .expect("Failed to fetch project snapshot");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.text().await.expect("Failed to read body");
    let parsed: Value = serde_json::from_str(&body).expect("body should be JSON");
    assert_snapshot_is_redacted(&body, &parsed["item"], &secret);
}

#[tokio::test]
async fn agent_command_wait_still_delivers_full_parameters() {
    let app = app().await;
    let client = reqwest::Client::new();
    let (_project_id, deployment_hash) = seed_deployment(&app, "wait").await;
    let secret = format!("deploy-secret-{}", uuid::Uuid::new_v4());
    seed_command(&app, &deployment_hash, &secret, true).await;
    let (agent_id, agent_token) = register_test_agent(&client, &app, &deployment_hash).await;

    let response = client
        .get(format!(
            "{}/api/v1/agent/commands/wait/{}?timeout=5&interval=1",
            app.address, deployment_hash
        ))
        .header("X-Agent-Id", agent_id)
        .header("Authorization", format!("Bearer {}", agent_token))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .expect("Failed to poll for commands");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("wait response should be JSON");

    // This is the by-design secret channel: the agent writes the remote .env
    // and compose from these values, so they must arrive unmasked.
    let parameters = &body["item"]["parameters"];
    assert_eq!(
        parameters["parameters"]["env_vars"]["API_TOKEN"],
        secret.as_str(),
        "the deploy channel must keep delivering real values"
    );
    assert_eq!(
        parameters["parameters"]["config_files"][0]["content"],
        format!("API_TOKEN={}", secret)
    );
    assert!(parameters["parameters"]["compose_content"]
        .as_str()
        .expect("compose_content is a string")
        .contains(&secret));
    assert_eq!(
        parameters["parameters"]["endpoint"], ENDPOINT_WITH_PASSWORD,
        "the deploy channel must keep delivering URL passwords unmasked"
    );
}

#[tokio::test]
async fn snapshot_logs_carry_no_secret_values() {
    let logs = common::log_capture::capture_logs();
    let app = app().await;
    let client = reqwest::Client::new();
    let (project_id, deployment_hash) = seed_deployment(&app, "snaplog").await;
    let secret = format!("snapshot-log-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    seed_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret }),
        json!([{ "name": ".env", "content": format!("API_TOKEN={}\nDATABASE_URL={}", secret, URL_WITH_PASSWORD) }]),
    )
    .await;
    seed_command(&app, &deployment_hash, &secret, false).await;
    let (agent_id, agent_token) = register_test_agent(&client, &app, &deployment_hash).await;

    let (_body, snapshot) =
        agent_snapshot(&client, &app, &deployment_hash, &agent_id, &agent_token).await;
    assert_eq!(snapshot["apps"][0]["code"], code.as_str());

    let contents = logs.contents();
    assert!(
        contents.contains("Snapshot response prepared"),
        "the snapshot log line should still be emitted: {contents}"
    );
    assert!(
        contents.contains(&code),
        "the log should still name the apps it returned: {contents}"
    );
    assert!(
        !contents.contains(&secret),
        "no log line may carry a secret value: {contents}"
    );
    assert!(
        !contents.contains(URL_PASSWORD_CLEARTEXT),
        "no log line may carry a value-level secret: {contents}"
    );
}

#[tokio::test]
async fn deploy_upsert_logs_carry_no_secret_values() {
    let logs = common::log_capture::capture_logs();
    let app = app().await;
    let client = reqwest::Client::new();
    let (project_id, deployment_hash) = seed_deployment(&app, "upsertlog").await;
    let secret = format!("upsert-log-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    let response = client
        .post(format!("{}/api/v1/commands", app.address))
        .bearer_auth("test_token_authenticated")
        .json(&json!({
            "deployment_hash": deployment_hash,
            "command_type": "deploy_app",
            "parameters": {
                "app_code": code,
                "deployment_id": project_id,
                "env": { "API_TOKEN": secret },
                "image": "nginx:stable",
            }
        }))
        .send()
        .await
        .expect("Failed to create deploy_app command");
    assert!(
        response.status().is_success(),
        "deploy_app command creation should succeed, got {}",
        response.status()
    );

    let contents = logs.contents();
    assert!(
        contents.contains("UPSERT_APP_CONFIG"),
        "the upsert log lines should still be emitted: {contents}"
    );
    assert!(
        contents.contains("env_keys"),
        "the upsert should log env keys: {contents}"
    );
    assert!(
        contents.contains(&code),
        "the upsert should log the app code: {contents}"
    );
    assert!(
        !contents.contains(&secret),
        "no log line may carry a secret value: {contents}"
    );
    assert!(
        !contents.contains(URL_PASSWORD_CLEARTEXT),
        "no log line may carry a value-level secret: {contents}"
    );
}
