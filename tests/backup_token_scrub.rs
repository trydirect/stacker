//! Decision B4 (`config/PLAN-backups.md`): the per-run storage token travels
//! in the `backup` command as `backup_token` and must not stay in the stored
//! parameters once the command is final.

mod common;

use serde_json::json;
use stacker::db;
use stacker::models::{Command, CommandPriority};

async fn queued_backup(pool: &sqlx::PgPool, deployment_hash: &str) -> String {
    let command_id = format!("cmd_{}", uuid::Uuid::new_v4());
    let params = stacker::services::backup::with_backup_token(
        json!({"action": "dump", "run_id": 7, "plan": {}}),
        "eyJ-per-run-token",
    );
    let command = Command::new(
        command_id.clone(),
        deployment_hash.to_string(),
        "backup".to_string(),
        "test_user_id".to_string(),
    )
    .with_priority(CommandPriority::Normal)
    .with_parameters(params);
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

async fn has_token(pool: &sqlx::PgPool, command_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT parameters ? 'backup_token' FROM commands WHERE command_id = $1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .expect("read parameters")
}

#[tokio::test]
async fn a_finished_backup_command_loses_its_token_and_keeps_the_rest() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let hash = format!("backup-token-{}", uuid::Uuid::new_v4());
    let project_id = common::create_test_project(pool, "test_user_id").await;
    common::create_test_deployment(pool, "test_user_id", project_id, &hash).await;

    let command_id = queued_backup(pool, &hash).await;
    // Still queued: the agent needs the token.
    assert!(has_token(pool, &command_id).await);

    db::command::scrub_secret_parameters(pool, &command_id, &hash)
        .await
        .expect("scrub");

    assert!(!has_token(pool, &command_id).await);
    let run_id = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT (parameters->>'run_id')::bigint FROM commands WHERE command_id = $1",
    )
    .bind(&command_id)
    .fetch_one(pool)
    .await
    .expect("read run_id");
    assert_eq!(run_id, Some(7));
}

#[tokio::test]
async fn a_cancelled_backup_command_loses_its_token() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let hash = format!("backup-token-cancel-{}", uuid::Uuid::new_v4());
    let project_id = common::create_test_project(pool, "test_user_id").await;
    common::create_test_deployment(pool, "test_user_id", project_id, &hash).await;

    let command_id = queued_backup(pool, &hash).await;
    let cancelled = db::command::cancel(pool, &command_id)
        .await
        .expect("cancel");
    assert_eq!(cancelled.status, "cancelled");
    assert!(cancelled
        .parameters
        .expect("parameters")
        .get("backup_token")
        .is_none());
    assert!(!has_token(pool, &command_id).await);
}
