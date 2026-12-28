//! The project cleanup never removes the source project of a marketplace
//! template (migration 20261228130000). Each test runs on its own database.
mod common;

use sqlx::PgPool;

/// An idle (120 days), unprotected project with no deployment and no server.
async fn idle_project(pool: &PgPool) -> i32 {
    sqlx::query_scalar(
        "INSERT INTO project (stack_id, name, user_id, metadata, created_at, updated_at)
         VALUES ($1, $2, 'mp-user', '{}', NOW() - INTERVAL '120 days', NOW() - INTERVAL '120 days')
         RETURNING id",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(format!("mp-{}", uuid::Uuid::new_v4().simple()))
    .fetch_one(pool)
    .await
    .expect("project")
}

/// A marketplace template whose version was made from `project`.
async fn template_from(pool: &PgPool, project: i32, status: &str) {
    let template: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO stack_template (creator_user_id, name, slug, status)
         VALUES ('mp-user', 'tpl', $1, $2) RETURNING id",
    )
    .bind(format!("tpl-{}", uuid::Uuid::new_v4().simple()))
    .bind(status)
    .fetch_one(pool)
    .await
    .expect("template");
    sqlx::query(
        "INSERT INTO stack_template_version (template_id, version, stack_definition, is_latest, source_project_id)
         VALUES ($1, '1.0.0', '{}', true, $2)",
    )
    .bind(template)
    .bind(project)
    .execute(pool)
    .await
    .expect("version");
}

async fn marked(pool: &PgPool) -> Vec<i32> {
    let mut ids: Vec<i32> = sqlx::query_scalar(
        "SELECT project_id FROM stacker_mark_stale_projects(INTERVAL '90 days', INTERVAL '30 days', false)",
    )
    .fetch_all(pool)
    .await
    .expect("mark");
    ids.sort_unstable();
    ids
}

async fn exists(pool: &PgPool, id: i32) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM project WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("exists")
}

#[tokio::test]
async fn a_template_source_is_not_marked_but_an_idle_project_is() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let plain = idle_project(pool).await;
    let published = idle_project(pool).await;
    template_from(pool, published, "approved").await;
    let draft = idle_project(pool).await;
    template_from(pool, draft, "draft").await;

    assert_eq!(marked(pool).await, vec![plain]);
}

#[tokio::test]
async fn a_marked_project_that_became_a_template_source_is_kept_and_unmarked() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let plain = idle_project(pool).await;
    let published = idle_project(pool).await;
    // Both were marked more than 30 days ago (an old mark).
    sqlx::query(
        "UPDATE project SET deletion_scheduled_at = NOW() - INTERVAL '1 day' WHERE id = ANY($1)",
    )
    .bind(vec![plain, published])
    .execute(pool)
    .await
    .unwrap();
    template_from(pool, published, "submitted").await;

    sqlx::query("SELECT stacker_cleanup_expired_projects(false)")
        .execute(pool)
        .await
        .expect("cleanup");

    assert!(
        !exists(pool, plain).await,
        "an idle project goes after the grace"
    );
    assert!(exists(pool, published).await, "a template source stays");
    let mark: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT deletion_scheduled_at FROM project WHERE id = $1")
            .bind(published)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(mark.is_none(), "and its mark is cleared");
}

#[tokio::test]
async fn the_sweep_skips_a_template_source() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let plain = idle_project(pool).await;
    let published = idle_project(pool).await;
    template_from(pool, published, "approved").await;

    sqlx::query("SELECT stacker_cleanup_stale_projects(INTERVAL '90 days', false)")
        .execute(pool)
        .await
        .expect("sweep");

    assert!(!exists(pool, plain).await);
    assert!(exists(pool, published).await);
}
