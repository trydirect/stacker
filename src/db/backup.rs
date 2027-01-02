use crate::models::{
    BackupDestination, BackupJob, BackupRun, ProjectBackup, ProjectBackupItemJob, ProjectBackupRun,
};
use sqlx::PgPool;

// ── Destinations ─────────────────────────────────────────────────────────

pub async fn insert_destination(
    pool: &PgPool,
    user_id: &str,
    name: &str,
    endpoint: &str,
    vault_path: &str,
) -> Result<BackupDestination, String> {
    sqlx::query_as::<_, BackupDestination>(
        r#"
        INSERT INTO backup_destination (user_id, name, endpoint, vault_path)
        VALUES ($1, $2, $3, $4)
        RETURNING *
        "#,
    )
    .bind(user_id)
    .bind(name)
    .bind(endpoint)
    .bind(vault_path)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to insert backup destination: {}", e))
}

pub async fn fetch_destination(
    pool: &PgPool,
    id: i32,
) -> Result<Option<BackupDestination>, String> {
    sqlx::query_as::<_, BackupDestination>(r#"SELECT * FROM backup_destination WHERE id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch backup destination: {}", e))
}

pub async fn list_destinations(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<BackupDestination>, String> {
    sqlx::query_as::<_, BackupDestination>(
        r#"SELECT * FROM backup_destination WHERE user_id = $1 ORDER BY id ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list backup destinations: {}", e))
}

pub async fn delete_destination(pool: &PgPool, id: i32) -> Result<(), String> {
    sqlx::query(r#"DELETE FROM backup_destination WHERE id = $1"#)
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to delete backup destination: {}", e))
}

// ── Jobs ────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn insert_job(
    pool: &PgPool,
    user_id: &str,
    project_id: i32,
    destination_id: i32,
    name: &str,
    source: &str,
    target: &str,
    database: Option<&str>,
    schedule: &str,
    retention_daily: i32,
    retention_weekly: i32,
) -> Result<BackupJob, String> {
    sqlx::query_as::<_, BackupJob>(
        r#"
        INSERT INTO backup_job (
            user_id, project_id, destination_id, name, source, target,
            database, schedule, retention_daily, retention_weekly
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        RETURNING *
        "#,
    )
    .bind(user_id)
    .bind(project_id)
    .bind(destination_id)
    .bind(name)
    .bind(source)
    .bind(target)
    .bind(database)
    .bind(schedule)
    .bind(retention_daily)
    .bind(retention_weekly)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to insert backup job: {}", e))
}

pub async fn fetch_job(pool: &PgPool, id: i32) -> Result<Option<BackupJob>, String> {
    sqlx::query_as::<_, BackupJob>(r#"SELECT * FROM backup_job WHERE id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch backup job: {}", e))
}

pub async fn list_jobs_by_project(
    pool: &PgPool,
    project_id: i32,
) -> Result<Vec<BackupJob>, String> {
    sqlx::query_as::<_, BackupJob>(
        r#"SELECT * FROM backup_job WHERE project_id = $1 ORDER BY id ASC"#,
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list backup jobs: {}", e))
}

/// Enabled jobs whose schedule is due (driven by the scheduler in WS-1 1.4).
/// Every job of one user, enabled or not (the job list without a project).
pub async fn list_jobs_by_user(pool: &PgPool, user_id: &str) -> Result<Vec<BackupJob>, String> {
    sqlx::query_as::<_, BackupJob>(r#"SELECT * FROM backup_job WHERE user_id = $1 ORDER BY id ASC"#)
        .bind(user_id)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("Failed to list backup jobs: {}", e))
}

pub async fn list_enabled_jobs(pool: &PgPool) -> Result<Vec<BackupJob>, String> {
    sqlx::query_as::<_, BackupJob>(r#"SELECT * FROM backup_job WHERE enabled ORDER BY id ASC"#)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("Failed to list enabled backup jobs: {}", e))
}

pub async fn delete_job(pool: &PgPool, id: i32) -> Result<(), String> {
    sqlx::query(r#"DELETE FROM backup_job WHERE id = $1"#)
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to delete backup job: {}", e))
}

/// Update only the provided fields (None leaves the column unchanged).
#[allow(clippy::too_many_arguments)]
pub async fn update_job(
    pool: &PgPool,
    id: i32,
    name: Option<&str>,
    target: Option<&str>,
    database: Option<&str>,
    schedule: Option<&str>,
    retention_daily: Option<i32>,
    retention_weekly: Option<i32>,
    enabled: Option<bool>,
) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_job SET
            name = COALESCE($2, name),
            target = COALESCE($3, target),
            database = COALESCE($4, database),
            schedule = COALESCE($5, schedule),
            retention_daily = COALESCE($6, retention_daily),
            retention_weekly = COALESCE($7, retention_weekly),
            enabled = COALESCE($8, enabled),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(target)
    .bind(database)
    .bind(schedule)
    .bind(retention_daily)
    .bind(retention_weekly)
    .bind(enabled)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to update backup job: {}", e))
}

// ── Runs ────────────────────────────────────────────────────────────────

pub async fn insert_run(pool: &PgPool, job_id: i32, project_id: i32) -> Result<BackupRun, String> {
    sqlx::query_as::<_, BackupRun>(
        r#"
        INSERT INTO backup_run (job_id, project_id, status)
        VALUES ($1, $2, 'pending')
        RETURNING *
        "#,
    )
    .bind(job_id)
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to insert backup run: {}", e))
}

pub async fn fetch_run(pool: &PgPool, id: i32) -> Result<Option<BackupRun>, String> {
    sqlx::query_as::<_, BackupRun>(r#"SELECT * FROM backup_run WHERE id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch backup run: {}", e))
}

pub async fn list_runs_by_job(pool: &PgPool, job_id: i32) -> Result<Vec<BackupRun>, String> {
    sqlx::query_as::<_, BackupRun>(
        r#"SELECT * FROM backup_run WHERE job_id = $1 ORDER BY created_at DESC"#,
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list backup runs: {}", e))
}

/// Finished runs of a job (input to the retention policy in `backup-core`).
pub async fn list_finished_runs(pool: &PgPool, job_id: i32) -> Result<Vec<BackupRun>, String> {
    sqlx::query_as::<_, BackupRun>(
        r#"
        SELECT * FROM backup_run
        WHERE job_id = $1 AND status IN ('uploaded', 'restored')
        ORDER BY finished_at DESC NULLS LAST
        "#,
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list finished backup runs: {}", e))
}

/// When the job last produced a run (for scheduler due-detection). Falls back
/// to the job's creation time when it has never run.
pub async fn last_run_at(
    pool: &PgPool,
    job_id: i32,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let row: Option<(Option<chrono::DateTime<chrono::Utc>>,)> =
        sqlx::query_as(r#"SELECT MAX(created_at) FROM backup_run WHERE job_id = $1"#)
            .bind(job_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("Failed to fetch last backup run: {}", e))?;
    Ok(row.and_then(|(ts,)| ts))
}

pub async fn mark_run_running(pool: &PgPool, id: i32) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_run
        SET status = 'running', started_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to mark backup run running: {}", e))
}

pub async fn mark_run_uploaded(
    pool: &PgPool,
    id: i32,
    size_bytes: i64,
    checksum: &str,
    remote_file_id: &str,
) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_run
        SET status = 'uploaded',
            size_bytes = $2,
            checksum = $3,
            remote_file_id = $4,
            finished_at = NOW(),
            error = NULL
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(size_bytes)
    .bind(checksum)
    .bind(remote_file_id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to mark backup run uploaded: {}", e))
}

pub async fn mark_run_failed(pool: &PgPool, id: i32, error: &str) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_run
        SET status = 'failed', error = $2, finished_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to mark backup run failed: {}", e))
}

/// Mark a run restored: its archive was streamed back into the target. The
/// archive, size and checksum stay as they are.
pub async fn mark_run_restored(pool: &PgPool, id: i32) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_run
        SET status = 'restored', error = NULL
        WHERE id = $1
        "#,
    )
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to mark backup run restored: {}", e))
}

/// Mark runs pruned by retention (they are deleted from storage by the
/// connector; this keeps the row as an audit trail).
pub async fn mark_runs_pruned(pool: &PgPool, ids: &[i32]) -> Result<(), String> {
    sqlx::query(r#"UPDATE backup_run SET status = 'pruned' WHERE id = ANY($1)"#)
        .bind(ids)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to mark backup runs pruned: {}", e))
}

// ── Stacks (whole-stack backup, S2b) ───────────────────────────────────

/// Create a stack and one disabled item job per layout item, atomically.
#[allow(clippy::too_many_arguments)]
pub async fn insert_project_backup_with_jobs(
    pool: &PgPool,
    user_id: &str,
    project_id: i32,
    destination_id: i32,
    name: &str,
    schedule: &str,
    retention_daily: i32,
    retention_weekly: i32,
    items: &[crate::forms::backup::ProjectBackupItemRequest],
) -> Result<ProjectBackup, String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start transaction: {}", e))?;
    let stack = sqlx::query_as::<_, ProjectBackup>(
        r#"
        INSERT INTO project_backup (
            user_id, project_id, destination_id, name, schedule,
            retention_daily, retention_weekly
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        RETURNING *
        "#,
    )
    .bind(user_id)
    .bind(project_id)
    .bind(destination_id)
    .bind(name)
    .bind(schedule)
    .bind(retention_daily)
    .bind(retention_weekly)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| format!("Failed to insert project backup: {}", e))?;

    for item in items {
        // Item jobs are disabled: the project backup runs them, the scheduler never
        // runs one on its own (and never prunes it on its own).
        let job_name: String = format!("{}/{}", name, item.id).chars().take(255).collect();
        sqlx::query(
            r#"
            INSERT INTO backup_job (
                user_id, project_id, destination_id, name, source, target,
                database, schedule, retention_daily, retention_weekly, enabled,
                project_backup_id, item
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, FALSE, $11, $12)
            "#,
        )
        .bind(user_id)
        .bind(project_id)
        .bind(destination_id)
        .bind(&job_name)
        .bind(&item.source)
        .bind(&item.target)
        .bind(item.database.as_deref())
        .bind(schedule)
        .bind(retention_daily)
        .bind(retention_weekly)
        .bind(stack.id)
        .bind(&item.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to insert project backup item {}: {}", item.id, e))?;
    }
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit project backup: {}", e))?;
    Ok(stack)
}

pub async fn fetch_project_backup(pool: &PgPool, id: i32) -> Result<Option<ProjectBackup>, String> {
    sqlx::query_as::<_, ProjectBackup>(r#"SELECT * FROM project_backup WHERE id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch project backup: {}", e))
}

pub async fn list_project_backups_by_user(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<ProjectBackup>, String> {
    sqlx::query_as::<_, ProjectBackup>(
        r#"SELECT * FROM project_backup WHERE user_id = $1 ORDER BY id ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list project backups: {}", e))
}

pub async fn list_enabled_project_backups(pool: &PgPool) -> Result<Vec<ProjectBackup>, String> {
    sqlx::query_as::<_, ProjectBackup>(
        r#"SELECT * FROM project_backup WHERE enabled ORDER BY id ASC"#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list enabled project backups: {}", e))
}

pub async fn delete_project_backup(pool: &PgPool, id: i32) -> Result<(), String> {
    sqlx::query(r#"DELETE FROM project_backup WHERE id = $1"#)
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to delete project backup: {}", e))
}

/// The stack's item jobs, in layout order.
pub async fn list_project_backup_jobs(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Vec<BackupJob>, String> {
    sqlx::query_as::<_, BackupJob>(
        r#"SELECT * FROM backup_job WHERE project_backup_id = $1 ORDER BY id ASC"#,
    )
    .bind(project_backup_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list project backup jobs: {}", e))
}

/// The layout id of each of the stack's item jobs.
pub async fn list_project_backup_item_jobs(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Vec<ProjectBackupItemJob>, String> {
    sqlx::query_as::<_, ProjectBackupItemJob>(
        r#"
        SELECT id, item, source, target, database
        FROM backup_job WHERE project_backup_id = $1 ORDER BY id ASC
        "#,
    )
    .bind(project_backup_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list project backup items: {}", e))
}

/// The stack a job belongs to, if it is an item job.
pub async fn job_project_backup_id(pool: &PgPool, job_id: i32) -> Result<Option<i32>, String> {
    let row: Option<(Option<i32>,)> =
        sqlx::query_as(r#"SELECT project_backup_id FROM backup_job WHERE id = $1"#)
            .bind(job_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("Failed to fetch backup job stack: {}", e))?;
    Ok(row.and_then(|(id,)| id))
}

pub async fn insert_project_backup_run(
    pool: &PgPool,
    project_backup_id: i32,
    project_id: i32,
    manifest: &serde_json::Value,
) -> Result<ProjectBackupRun, String> {
    sqlx::query_as::<_, ProjectBackupRun>(
        r#"
        INSERT INTO project_backup_run (project_backup_id, project_id, manifest)
        VALUES ($1, $2, $3)
        RETURNING *
        "#,
    )
    .bind(project_backup_id)
    .bind(project_id)
    .bind(manifest)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to insert project backup run: {}", e))
}

pub async fn set_project_backup_run_manifest(
    pool: &PgPool,
    id: i32,
    manifest: &serde_json::Value,
) -> Result<(), String> {
    sqlx::query(r#"UPDATE project_backup_run SET manifest = $2 WHERE id = $1"#)
        .bind(id)
        .bind(manifest)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to update project backup run manifest: {}", e))
}

pub async fn fetch_project_backup_run(
    pool: &PgPool,
    id: i32,
) -> Result<Option<ProjectBackupRun>, String> {
    sqlx::query_as::<_, ProjectBackupRun>(r#"SELECT * FROM project_backup_run WHERE id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch project backup run: {}", e))
}

pub async fn list_project_backup_runs(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Vec<ProjectBackupRun>, String> {
    sqlx::query_as::<_, ProjectBackupRun>(
        r#"SELECT * FROM project_backup_run WHERE project_backup_id = $1 ORDER BY created_at DESC, id DESC"#,
    )
    .bind(project_backup_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list project backup runs: {}", e))
}

/// Project backup runs retention may keep or prune: finished with at least one archive.
pub async fn list_finished_project_backup_runs(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Vec<ProjectBackupRun>, String> {
    sqlx::query_as::<_, ProjectBackupRun>(
        r#"
        SELECT * FROM project_backup_run
        WHERE project_backup_id = $1 AND status IN ('completed', 'partial')
        ORDER BY finished_at DESC NULLS LAST
        "#,
    )
    .bind(project_backup_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list finished project backup runs: {}", e))
}

pub async fn last_project_backup_run_at(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let row: Option<(Option<chrono::DateTime<chrono::Utc>>,)> = sqlx::query_as(
        r#"SELECT MAX(created_at) FROM project_backup_run WHERE project_backup_id = $1"#,
    )
    .bind(project_backup_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("Failed to fetch last project backup run: {}", e))?;
    Ok(row.and_then(|(ts,)| ts))
}

/// A pending item run of a project backup run.
pub async fn insert_run_in_project_backup(
    pool: &PgPool,
    job_id: i32,
    project_id: i32,
    project_backup_run_id: i32,
) -> Result<BackupRun, String> {
    sqlx::query_as::<_, BackupRun>(
        r#"
        INSERT INTO backup_run (job_id, project_id, status, project_backup_run_id)
        VALUES ($1, $2, 'pending', $3)
        RETURNING *
        "#,
    )
    .bind(job_id)
    .bind(project_id)
    .bind(project_backup_run_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to insert project backup item run: {}", e))
}

pub async fn list_runs_of_project_backup_run(
    pool: &PgPool,
    project_backup_run_id: i32,
) -> Result<Vec<BackupRun>, String> {
    sqlx::query_as::<_, BackupRun>(
        r#"SELECT * FROM backup_run WHERE project_backup_run_id = $1 ORDER BY id ASC"#,
    )
    .bind(project_backup_run_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list project backup item runs: {}", e))
}

/// The project backup run an item run belongs to.
pub async fn run_project_backup_run_id(pool: &PgPool, run_id: i32) -> Result<Option<i32>, String> {
    let row: Option<(Option<i32>,)> =
        sqlx::query_as(r#"SELECT project_backup_run_id FROM backup_run WHERE id = $1"#)
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("Failed to fetch backup run stack: {}", e))?;
    Ok(row.and_then(|(id,)| id))
}

/// A dump that found nothing to archive (an empty or missing volume): a
/// warning, not a failure.
pub async fn mark_run_empty(pool: &PgPool, id: i32, error: &str) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE backup_run
        SET status = 'empty', error = $2, finished_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to mark backup run empty: {}", e))
}

/// Recompute a project backup run's status from its item runs: `running` while any is
/// pending or running; then `failed` when none uploaded (and not every item
/// was empty), `partial` when some failed, else `completed`. `empty` items
/// are warnings and count as done. A pruned project backup run stays pruned.
pub async fn refresh_project_backup_run_status(
    pool: &PgPool,
    project_backup_run_id: i32,
) -> Result<(), String> {
    sqlx::query(
        r#"
        WITH counts AS (
            SELECT
                COUNT(*) FILTER (WHERE status IN ('pending', 'running')) AS open,
                COUNT(*) FILTER (WHERE status = 'failed') AS failed,
                COUNT(*) FILTER (WHERE status IN ('uploaded', 'restored')) AS stored,
                COUNT(*) AS total
            FROM backup_run WHERE project_backup_run_id = $1
        )
        UPDATE project_backup_run sr
        SET status = CASE
                WHEN c.open > 0 THEN 'running'
                WHEN c.failed > 0 AND c.stored = 0 THEN 'failed'
                WHEN c.failed > 0 THEN 'partial'
                ELSE 'completed'
            END,
            finished_at = CASE WHEN c.open > 0 THEN NULL ELSE COALESCE(sr.finished_at, NOW()) END
        FROM counts c
        WHERE sr.id = $1 AND sr.status <> 'pruned'
        "#,
    )
    .bind(project_backup_run_id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to refresh project backup run: {}", e))
}

/// Mark project backup runs and all their item runs pruned.
pub async fn mark_project_backup_runs_pruned(pool: &PgPool, ids: &[i32]) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start transaction: {}", e))?;
    sqlx::query(r#"UPDATE project_backup_run SET status = 'pruned' WHERE id = ANY($1)"#)
        .bind(ids)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to prune project backup runs: {}", e))?;
    sqlx::query(
        r#"UPDATE backup_run SET status = 'pruned' WHERE project_backup_run_id = ANY($1) AND status IN ('uploaded', 'restored', 'empty')"#,
    )
    .bind(ids)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to prune project backup item runs: {}", e))?;
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit prune: {}", e))
}

/// Finished project backup runs with archives whose manifest is not in the
/// storage yet (the scheduler uploads it; recent runs only).
pub async fn list_project_backup_runs_without_manifest_file(
    pool: &PgPool,
    project_backup_id: i32,
) -> Result<Vec<ProjectBackupRun>, String> {
    sqlx::query_as::<_, ProjectBackupRun>(
        r#"
        SELECT * FROM project_backup_run
        WHERE project_backup_id = $1
          AND status IN ('completed', 'partial')
          AND manifest_file_id IS NULL
          AND created_at > NOW() - INTERVAL '7 days'
        ORDER BY id ASC
        LIMIT 20
        "#,
    )
    .bind(project_backup_id)
    .fetch_all(pool)
    .await
    .map_err(|e| {
        format!(
            "Failed to list project backup runs without a manifest file: {}",
            e
        )
    })
}

/// Record the manifest as stored: its final content and its file id.
pub async fn set_project_backup_run_manifest_file(
    pool: &PgPool,
    id: i32,
    manifest: &serde_json::Value,
    manifest_file_id: &str,
) -> Result<(), String> {
    sqlx::query(
        r#"UPDATE project_backup_run SET manifest = $2, manifest_file_id = $3 WHERE id = $1"#,
    )
    .bind(id)
    .bind(manifest)
    .bind(manifest_file_id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("Failed to record the project backup manifest file: {}", e))
}
