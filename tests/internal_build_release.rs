//! Internal build_release endpoints, called by a trusted service with the
//! shared service key (`x-internal-key`): queue a `build_release` agent
//! command on a user's deployment, and read its state.

mod common;

use common::{
    create_test_deployment, create_test_project, spawn_app_two_users, USER_A_ID, USER_A_TOKEN,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, ResponseTemplate};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const TOKEN: &str = "ghs_secret_token_value";
const OTHER_USER: &str = "someone-else";

async fn insert_agent(pool: &PgPool, deployment_hash: &str, status: &str) {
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

async fn insert_project_app(pool: &PgPool, project_id: i32, code: &str) {
    let app = stacker::models::ProjectApp::new(
        project_id,
        code.to_string(),
        code.to_string(),
        "nginx:stable".to_string(),
    );
    stacker::db::project_app::insert(pool, &app)
        .await
        .expect("insert app");
}

/// A project + deployment owned by `user`, with an agent in `agent_status`
/// (`None` = no agent).
async fn deployment(pool: &PgPool, user: &str, hash: &str, agent_status: Option<&str>) {
    let project = create_test_project(pool, user).await;
    create_test_deployment(pool, user, project, hash).await;
    if let Some(status) = agent_status {
        insert_agent(pool, hash, status).await;
    }
}

fn body(user: &str, hash: &str) -> Value {
    json!({
        "user_id": user,
        "deployment_hash": hash,
        "app_code": "shop",
        "repo_url": "https://github.com/acme/shop",
        "commit": SHA,
        "git_token": TOKEN,
        "files": [{"path": "Dockerfile", "content": "FROM node:22@sha256:abc\n"}],
        "compose_file": ".stacker/docker-compose.yml"
    })
}

async fn post(address: &str, body: &Value, key: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{address}/api/internal/build-release"))
        .json(body);
    if let Some(key) = key {
        req = req.header("x-internal-key", key);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn get_state(address: &str, command_id: &str, user: &str, key: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .get(format!("{address}/api/internal/build-release/{command_id}"))
        .query(&[("user_id", user)]);
    if let Some(key) = key {
        req = req.header("x-internal-key", key);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn command_count(pool: &PgPool, hash: &str) -> i64 {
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
async fn without_the_internal_key_the_answer_is_401_and_nothing_is_queued() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-nokey", Some("online")).await;
    for k in [None, Some("wrong-key")] {
        let (status, _) = post(&app.address, &body(USER_A_ID, "br-nokey"), k).await;
        assert_eq!(status, 401, "{k:?}");
    }
    assert_eq!(command_count(&app.db_pool, "br-nokey").await, 0);
}

#[tokio::test]
async fn the_owner_with_an_online_agent_gets_a_queued_build_release() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-ok", Some("online")).await;

    let (status, resp) = post(&app.address, &body(USER_A_ID, "br-ok"), key()).await;
    assert_eq!(status, 201, "{resp}");
    let command_id = resp["command_id"].as_str().expect("command_id").to_string();
    assert!(!resp.to_string().contains(TOKEN), "{resp}");

    let (kind, created_by, params): (String, String, Value) =
        sqlx::query_as("SELECT type, created_by, parameters FROM commands WHERE command_id = $1")
            .bind(&command_id)
            .fetch_one(&app.db_pool)
            .await
            .expect("command row");
    assert_eq!(
        (kind.as_str(), created_by.as_str()),
        ("build_release", USER_A_ID)
    );
    assert_eq!(params["commit"], SHA);
    assert_eq!(params["app_code"], "shop");
    assert_eq!(params["files"][0]["path"], "Dockerfile");
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM command_queue WHERE command_id = $1")
            .bind(&command_id)
            .fetch_one(&app.db_pool)
            .await
            .expect("queue");
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn another_users_deployment_is_not_found_and_nothing_is_queued() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, OTHER_USER, "br-foreign", Some("online")).await;
    let (status, _) = post(&app.address, &body(USER_A_ID, "br-foreign"), key()).await;
    assert_eq!(status, 404);
    assert_eq!(command_count(&app.db_pool, "br-foreign").await, 0);
}

#[tokio::test]
async fn an_offline_or_missing_agent_is_a_conflict() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-offline", Some("offline")).await;
    deployment(&app.db_pool, USER_A_ID, "br-noagent", None).await;
    for hash in ["br-offline", "br-noagent"] {
        let (status, resp) = post(&app.address, &body(USER_A_ID, hash), key()).await;
        assert_eq!(status, 409, "{hash}: {resp}");
        assert_eq!(resp["error"], "agent_offline", "{resp}");
        assert_eq!(command_count(&app.db_pool, hash).await, 0);
    }
}

#[tokio::test]
async fn invalid_requests_are_refused_before_anything_is_queued() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-bad", Some("online")).await;
    let cases: Vec<(&str, Value)> = vec![
        ("commit", json!("main")),
        ("repo_url", json!("git@github.com:acme/shop.git")),
        ("repo_url", json!("https://user:pass@github.com/acme/shop")), // pragma: allowlist secret (a refused example, not a credential)
        ("git_token", json!("")),
        ("files", json!([{"path": "../etc/passwd", "content": "x"}])),
        ("compose_file", json!("/etc/compose.yml")),
        ("app_code", json!("../x")),
        // Production env comes from the deployment's secrets, never the caller.
        ("env_vars", json!({"STRIPE_KEY": "sk_live_value"})),
    ];
    for (field, value) in cases {
        let mut request = body(USER_A_ID, "br-bad");
        request[field] = value.clone();
        let (status, resp) = post(&app.address, &request, key()).await;
        assert_eq!(status, 400, "{field}={value}: {resp}");
        assert!(!resp.to_string().contains(TOKEN), "{resp}");
    }
    assert_eq!(command_count(&app.db_pool, "br-bad").await, 0);
}

#[tokio::test]
async fn users_cannot_queue_build_release_through_the_user_route() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    deployment(&app.db_pool, USER_A_ID, "br-user", Some("online")).await;
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/agent/commands/enqueue", app.address))
        .header("Authorization", format!("Bearer {USER_A_TOKEN}"))
        .json(&json!({
            "deployment_hash": "br-user",
            "command_type": "build_release",
            "parameters": body(USER_A_ID, "br-user"),
        }))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 400);
    assert_eq!(command_count(&app.db_pool, "br-user").await, 0);
}

#[tokio::test]
async fn the_state_is_read_by_the_owner_only_and_never_shows_the_token() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-state", Some("online")).await;
    let (_, resp) = post(&app.address, &body(USER_A_ID, "br-state"), key()).await;
    let command_id = resp["command_id"].as_str().unwrap().to_string();

    let (status, state) = get_state(&app.address, &command_id, USER_A_ID, key()).await;
    assert_eq!(status, 200, "{state}");
    assert_eq!(state["status"], "queued", "{state}");
    assert_eq!(state["command_id"], command_id.as_str());
    assert!(!state.to_string().contains(TOKEN), "{state}");

    let (status, _) = get_state(&app.address, &command_id, OTHER_USER, key()).await;
    assert_eq!(status, 404, "another user's command is not found");
    let (status, _) = get_state(&app.address, &command_id, USER_A_ID, None).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn the_token_is_removed_from_the_stored_command_once_it_finished() {
    let Some(app) = spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    deployment(&app.db_pool, USER_A_ID, "br-scrub", Some("online")).await;
    let (_, resp) = post(&app.address, &body(USER_A_ID, "br-scrub"), key()).await;
    let command_id = resp["command_id"].as_str().unwrap().to_string();

    stacker::db::command::scrub_finished_build_release_token(&app.db_pool, &command_id)
        .await
        .expect("scrub");
    let params: Value = sqlx::query_scalar("SELECT parameters FROM commands WHERE command_id = $1")
        .bind(&command_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert!(params.get("git_token").is_none(), "{params}");
    assert_eq!(params["commit"], SHA, "the rest of the record stays");
}

#[tokio::test]
async fn the_env_carries_the_service_secrets_of_every_enabled_app() {
    let Some(app) = common::spawn_app_with_vault().await else {
        return;
    };
    common::set_test_internal_key();
    let project_id = create_test_project(&app.db_pool, USER_A_ID).await;
    create_test_deployment(&app.db_pool, USER_A_ID, project_id, "br-env").await;
    insert_agent(&app.db_pool, "br-env", "online").await;

    // Two enabled apps: "shop" is the request's app_code, "db" is another
    // service of the same project.
    for code in ["shop", "db"] {
        insert_project_app(&app.db_pool, project_id, code).await;
    }

    // One service secret per app, the normal way: `remote_secret` metadata
    // plus the value in Vault.
    let secrets = [
        ("shop", "SHOP_API_KEY", "shop-secret-value"),
        ("db", "DB_PASSWORD", "db-secret-value"),
    ];
    for (code, name, value) in secrets {
        let vault_path = format!(
            "agent/users/{}/projects/{}/apps/{}/secrets/{}",
            USER_A_ID, project_id, code, name
        );
        stacker::db::remote_secret::upsert_service_secret(
            &app.db_pool,
            USER_A_ID,
            project_id,
            code,
            name,
            &vault_path,
            USER_A_ID,
            "synced",
        )
        .await
        .expect("service secret metadata insert failed");
        Mock::given(method("GET"))
            .and(path_regex(format!(r"/v1/{}", vault_path)))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "data": {
                        "value": value
                    }
                }
            })))
            .mount(&app.vault_server)
            .await;
    }

    let (status, resp) = post(&app.address, &body(USER_A_ID, "br-env"), key()).await;
    assert_eq!(status, 201, "{resp}");
    let command_id = resp["command_id"].as_str().expect("command_id").to_string();

    let params: Value = sqlx::query_scalar("SELECT parameters FROM commands WHERE command_id = $1")
        .bind(&command_id)
        .fetch_one(&app.db_pool)
        .await
        .expect("command row");
    // The build env carries every enabled app's service secrets, not just
    // the request's app_code: one .env feeds the whole compose file.
    assert_eq!(
        params["env_vars"]["SHOP_API_KEY"], "shop-secret-value",
        "{params}"
    );
    assert_eq!(
        params["env_vars"]["DB_PASSWORD"], "db-secret-value",
        "{params}"
    );
}
