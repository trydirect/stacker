//! Secrets in stored command parameters (`git_token`, `env_vars`,
//! `registry_auth`) are removed on every transition to a final state: the
//! agent's report (accepted or refused), a cancel, and the stale-command
//! sweep. A command that has not reached a final state keeps them, since the
//! agent still needs them.

mod common;

use serde_json::{json, Value};
use stacker::db;
use stacker::models::{Command, CommandPriority};
use tokio::sync::OnceCell;

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();
static VAULT_MOCK_READY: OnceCell<()> = OnceCell::const_new();

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

async fn app() -> common::TestAppWithVaultFresh {
    // Agent authentication reads the token back from Vault (same setup as
    // `agent_command_flow`).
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

async fn create_deployment(pool: &sqlx::PgPool, deployment_hash: &str) {
    let project_id = common::create_test_project(pool, "test_user_id").await;
    common::create_test_deployment(pool, "test_user_id", project_id, deployment_hash).await;
}

async fn register_agent(
    app: &common::TestAppWithVaultFresh,
    deployment_hash: &str,
) -> (String, String) {
    let resp: Value = reqwest::Client::new()
        .post(format!("{}/api/v1/agent/register", app.address))
        .header("X-Internal-Key", common::TEST_INTERNAL_KEY)
        .json(&json!({
            "deployment_hash": deployment_hash,
            "agent_version": "1.0.0",
            "capabilities": ["docker", "compose"],
            "system_info": {"os": "linux", "arch": "x86_64", "memory_gb": 8}
        }))
        .send()
        .await
        .expect("register request")
        .json()
        .await
        .expect("register response");
    let item = &resp["data"]["item"];
    (
        item["agent_id"].as_str().expect("agent_id").to_string(),
        item["agent_token"]
            .as_str()
            .expect("agent_token")
            .to_string(),
    )
}

/// Parameters as a release command carries them, secrets included.
fn secret_parameters() -> Value {
    json!({
        "app_code": "shop",
        "commit": SHA,
        "git_token": "ghs_secret_token_value",
        "env_vars": {"STRIPE_KEY": "sk_live_value"},
        "registry_auth": {"registry": "docker.io", "username": "bot", "password": "registry-secret"}, // pragma: allowlist secret (test fixture)
    })
}

async fn queue(pool: &sqlx::PgPool, deployment_hash: &str, command_type: &str) -> String {
    let command_id = format!("cmd_{}", uuid::Uuid::new_v4());
    let command = Command::new(
        command_id.clone(),
        deployment_hash.to_string(),
        command_type.to_string(),
        "test_user_id".to_string(),
    )
    .with_priority(CommandPriority::Normal)
    .with_parameters(secret_parameters());
    let saved = db::command::insert(pool, &command).await.expect("insert");
    db::command::add_to_queue(
        pool,
        &saved.command_id,
        &saved.deployment_hash,
        &CommandPriority::Normal,
    )
    .await
    .expect("queue");
    command_id
}

/// `(has git_token, has env_vars, has registry_auth)`, asked of Postgres.
async fn secret_keys(pool: &sqlx::PgPool, command_id: &str) -> (bool, bool, bool) {
    sqlx::query_as(
        "SELECT parameters ? 'git_token', parameters ? 'env_vars', parameters ? 'registry_auth'
         FROM commands WHERE command_id = $1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .expect("command row")
}

async fn status_and_commit(pool: &sqlx::PgPool, command_id: &str) -> (String, Value) {
    sqlx::query_as("SELECT status, parameters->'commit' FROM commands WHERE command_id = $1")
        .bind(command_id)
        .fetch_one(pool)
        .await
        .expect("command row")
}

async fn report(
    app: &common::TestAppWithVaultFresh,
    agent: &(String, String),
    deployment_hash: &str,
    command_id: &str,
    command_status: &str,
) -> u16 {
    reqwest::Client::new()
        .post(format!("{}/api/v1/agent/commands/report", app.address))
        .header("X-Agent-Id", &agent.0)
        .header("Authorization", format!("Bearer {}", agent.1))
        .json(&json!({
            "command_id": command_id,
            "deployment_hash": deployment_hash,
            "status": "completed",
            "command_status": command_status,
            "result": {"status": "ok"},
            "completed_at": chrono::Utc::now(),
        }))
        .send()
        .await
        .expect("report request")
        .status()
        .as_u16()
}

#[tokio::test]
async fn an_agent_report_scrubs_the_secrets_whether_accepted_or_refused() {
    let app = app().await;
    let hash = format!("scrub-report-{}", uuid::Uuid::new_v4());
    create_deployment(&app.db_pool, &hash).await;
    let agent = register_agent(&app, &hash).await;

    for (command_type, command_status, expected) in [
        ("build_release", "completed", 200),
        ("build_release", "failed", 200),
        ("deploy_app", "completed", 200),
        // Refused report (invalid command_status): the agent is done with the
        // command all the same.
        ("build_release", "bogus", 400),
        ("deploy_app", "bogus", 400),
    ] {
        let command_id = queue(&app.db_pool, &hash, command_type).await;
        assert_eq!(
            secret_keys(&app.db_pool, &command_id).await,
            (true, true, true),
            "secrets are kept until a final state"
        );
        let status = report(&app, &agent, &hash, &command_id, command_status).await;
        assert_eq!(status, expected, "{command_type} {command_status}");
        assert_eq!(
            secret_keys(&app.db_pool, &command_id).await,
            (false, false, false),
            "{command_type} {command_status}: secrets must be gone"
        );
        let (_, commit) = status_and_commit(&app.db_pool, &command_id).await;
        assert_eq!(commit, SHA, "the rest of the record stays");
    }
}

#[tokio::test]
async fn an_agent_cannot_scrub_another_deployments_command() {
    let app = app().await;
    let own = format!("scrub-own-{}", uuid::Uuid::new_v4());
    let other = format!("scrub-other-{}", uuid::Uuid::new_v4());
    create_deployment(&app.db_pool, &own).await;
    create_deployment(&app.db_pool, &other).await;
    let agent = register_agent(&app, &own).await;
    let foreign = queue(&app.db_pool, &other, "build_release").await;

    // Claims its own deployment but names the other one's command.
    let status = report(&app, &agent, &own, &foreign, "completed").await;
    assert_eq!(status, 404);
    assert_eq!(
        secret_keys(&app.db_pool, &foreign).await,
        (true, true, true),
        "a queued command of another deployment keeps what its agent needs"
    );
}

#[tokio::test]
async fn a_cancel_scrubs_the_secrets() {
    let app = app().await;
    let hash = format!("scrub-cancel-{}", uuid::Uuid::new_v4());
    create_deployment(&app.db_pool, &hash).await;
    for command_type in ["build_release", "deploy_app"] {
        let command_id = queue(&app.db_pool, &hash, command_type).await;
        let cancelled = db::command::cancel(&app.db_pool, &command_id)
            .await
            .expect("cancel");
        assert_eq!(cancelled.status, "cancelled");
        let returned = cancelled.parameters.expect("parameters");
        for key in db::command::SECRET_PARAMETER_KEYS {
            assert!(
                returned.get(key).is_none(),
                "{command_type}: returned {key}"
            );
        }
        assert_eq!(
            secret_keys(&app.db_pool, &command_id).await,
            (false, false, false),
            "{command_type}"
        );
    }
}

#[tokio::test]
async fn the_sweeper_fails_stale_release_commands_and_scrubs_them() {
    let app = app().await;
    let hash = format!("scrub-sweep-{}", uuid::Uuid::new_v4());
    create_deployment(&app.db_pool, &hash).await;
    let minutes = stacker::services::command_sweeper::STALE_AFTER_MINUTES;

    let stale_queued = queue(&app.db_pool, &hash, "build_release").await;
    let stale_sent = queue(&app.db_pool, &hash, "deploy_app").await;
    let fresh_sent = queue(&app.db_pool, &hash, "build_release").await;
    let stale_other_type = queue(&app.db_pool, &hash, "health").await;
    for id in [&stale_sent, &fresh_sent] {
        sqlx::query("UPDATE commands SET status = 'sent' WHERE command_id = $1")
            .bind(id)
            .execute(&app.db_pool)
            .await
            .unwrap();
    }
    for id in [&stale_queued, &stale_sent, &stale_other_type] {
        sqlx::query(
            "UPDATE commands SET updated_at = NOW() - make_interval(mins => $2 + 1) WHERE command_id = $1",
        )
        .bind(id)
        .bind(minutes)
        .execute(&app.db_pool)
        .await
        .unwrap();
    }

    let expired = db::command::expire_stale_release_commands(&app.db_pool, minutes)
        .await
        .expect("sweep");
    for id in [&stale_queued, &stale_sent] {
        assert!(expired.contains(id), "{id} expired");
        let (status, commit) = status_and_commit(&app.db_pool, id).await;
        assert_eq!(status, "failed");
        assert_eq!(commit, SHA, "the rest of the record stays");
        assert_eq!(
            secret_keys(&app.db_pool, id).await,
            (false, false, false),
            "{id}"
        );
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM command_queue WHERE command_id = $1")
                .bind(id)
                .fetch_one(&app.db_pool)
                .await
                .unwrap();
        assert_eq!(queued, 0, "{id} left the queue");
    }
    // A recent one is still running on the agent, and other command types
    // are not this sweeper's business.
    for id in [&fresh_sent, &stale_other_type] {
        assert!(!expired.contains(id), "{id} not expired");
        assert_eq!(secret_keys(&app.db_pool, id).await, (true, true, true));
    }
    assert_eq!(status_and_commit(&app.db_pool, &fresh_sent).await.0, "sent");
}
