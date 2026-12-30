//! Nightly cleanup of stale server records (pg_cron jobs
//! `stacker_mark_stale_servers` and `stacker_cleanup_expired_servers`): only
//! a LIVE deployment - not deleted, updated within 90 days - keeps a stale
//! record; an old failed or paused deployment does not (migration
//! 20261228120000). Each test runs on its own database.
mod common;

use sqlx::PgPool;

/// A project with one server record last touched `server_days` ago and, when
/// `deployment_days` is set, one non-deleted deployment last touched then.
async fn record(pool: &PgPool, server_days: i32, deployment_days: Option<i32>) -> i32 {
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO project (stack_id, name, user_id, metadata, created_at, updated_at)
         VALUES ($1, $2, 'cleanup-user', '{}', NOW(), NOW()) RETURNING id",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(format!("cleanup-{}", uuid::Uuid::new_v4().simple()))
    .fetch_one(pool)
    .await
    .expect("project");
    if let Some(days) = deployment_days {
        sqlx::query(
            "INSERT INTO deployment (project_id, deployment_hash, user_id, metadata, status, created_at, updated_at)
             VALUES ($1, $2, 'cleanup-user', '{}', 'paused', NOW() - make_interval(days => $3), NOW() - make_interval(days => $3))",
        )
        .bind(project_id)
        .bind(format!("deployment_{}", uuid::Uuid::new_v4()))
        .bind(days)
        .execute(pool)
        .await
        .expect("deployment");
    }
    sqlx::query_scalar(
        "INSERT INTO server (user_id, project_id, connection_mode, key_status, created_at, updated_at)
         VALUES ('cleanup-user', $1, 'ssh', 'none', NOW() - make_interval(days => $2), NOW() - make_interval(days => $2))
         RETURNING id",
    )
    .bind(project_id)
    .bind(server_days)
    .fetch_one(pool)
    .await
    .expect("server")
}

async fn marked(pool: &PgPool) -> Vec<i32> {
    let mut ids: Vec<i32> = sqlx::query_scalar(
        "SELECT server_id FROM stacker_mark_stale_servers(INTERVAL '90 days', INTERVAL '30 days', false)",
    )
    .fetch_all(pool)
    .await
    .expect("mark");
    ids.sort_unstable();
    ids
}

async fn scheduled(pool: &PgPool, id: i32) -> bool {
    sqlx::query_scalar("SELECT deletion_scheduled_at IS NOT NULL FROM server WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("server row")
}

async fn exists(pool: &PgPool, id: i32) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM server WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("exists")
}

#[tokio::test]
async fn an_old_record_whose_project_has_only_an_old_deployment_is_marked() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let old_paused = record(pool, 120, Some(200)).await;
    let no_deployment = record(pool, 120, None).await;
    let live = record(pool, 120, Some(10)).await;
    let recent_record = record(pool, 5, Some(200)).await;

    assert_eq!(marked(pool).await, {
        let mut ids = vec![old_paused, no_deployment];
        ids.sort_unstable();
        ids
    });
    assert!(scheduled(pool, old_paused).await);
    assert!(!scheduled(pool, live).await, "a live deployment keeps it");
    assert!(
        !scheduled(pool, recent_record).await,
        "touched within 90 days"
    );
}

#[tokio::test]
async fn a_marked_record_is_deleted_after_the_grace_unless_a_deployment_came_alive() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let expired = record(pool, 150, Some(200)).await;
    let revived = record(pool, 150, Some(200)).await;
    // Both were marked more than 30 days ago (the grace is over).
    sqlx::query(
        "UPDATE server SET deletion_scheduled_at = NOW() - INTERVAL '1 day' WHERE id = ANY($1)",
    )
    .bind(vec![expired, revived])
    .execute(pool)
    .await
    .unwrap();
    // The revived record's project deployed again yesterday.
    sqlx::query(
        "UPDATE deployment SET updated_at = NOW() - INTERVAL '1 day'
         WHERE project_id = (SELECT project_id FROM server WHERE id = $1)",
    )
    .bind(revived)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query("SELECT stacker_cleanup_expired_servers(false)")
        .execute(pool)
        .await
        .expect("cleanup");

    assert!(!exists(pool, expired).await, "deleted after the grace");
    assert!(exists(pool, revived).await, "a live deployment keeps it");
    assert!(!scheduled(pool, revived).await, "and clears its mark");
}

#[tokio::test]
async fn a_dry_run_marks_nothing() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let old = record(pool, 120, Some(200)).await;
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT server_id FROM stacker_mark_stale_servers(INTERVAL '90 days', INTERVAL '30 days', true)",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(ids, vec![old], "reported");
    assert!(!scheduled(pool, old).await, "but not marked");
}
