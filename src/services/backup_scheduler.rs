//! Backup scheduler (WS-1 1.4): periodically enqueue due backup runs and
//! apply the retention policy.
//!
//! Due-detection is data-driven: a job fires when the next cron time after its
//! last run has arrived. The enqueue reuses the WS-1 1.2 path (typed plan →
//! `backup` agent command). Retention (B2: 7 daily + 4 weekly) marks pruned
//! runs; deleting the archives from storage is the connector's job (WS-1 1.3).

use crate::db;
use crate::models::BackupJob;
use crate::services::backup as backup_service;
use backup_core::runs_to_prune;
use chrono::{DateTime, Utc};
use cron::Schedule;
use sqlx::PgPool;
use std::str::FromStr;
use std::time::Duration;

/// How often the scheduler looks for due jobs.
const TICK: Duration = Duration::from_secs(60);

pub fn spawn(pg_pool: PgPool) {
    tokio::spawn(async move {
        tracing::info!("backup_scheduler started (tick={:?})", TICK);
        loop {
            // Sleep first: startup is busy, and nothing here is urgent.
            tokio::time::sleep(TICK).await;
            if let Err(err) = tick(&pg_pool).await {
                tracing::warn!("backup_scheduler tick error: {}", err);
            }
        }
    });
}

/// Is the job's schedule due at `now`, given it last produced a run at
/// `last_run`? True when the next cron time after `last_run` has arrived.
fn is_due(schedule: &str, last_run: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    match parse_schedule(schedule) {
        Ok(sched) => sched
            .after(&last_run)
            .next()
            .map(|next| next <= now)
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Parse a cron schedule. The `cron` crate expects a seconds-first expression
/// (`sec min hour dom month dow [year]`); standard 5-field schedules
/// (`min hour dom month dow`) are accepted by defaulting seconds to 0.
fn parse_schedule(schedule: &str) -> Result<Schedule, cron::error::Error> {
    let fields = schedule.split_whitespace().count();
    let normalized = if fields == 5 {
        format!("0 {}", schedule)
    } else {
        schedule.to_string()
    };
    Schedule::from_str(&normalized)
}

async fn tick(pool: &PgPool) -> Result<(), String> {
    let jobs = db::backup::list_enabled_jobs(pool).await?;
    let now = Utc::now();
    let token = backup_service::TokenEndpoint::from_env();

    for job in jobs {
        // Retention runs every tick regardless of whether the job fires.
        apply_retention(pool, &job).await;

        // Due? The next cron time after the last run must have arrived.
        let last_run = db::backup::last_run_at(pool, job.id)
            .await?
            .unwrap_or(job.created_at);
        if !is_due(&job.schedule, last_run, now) {
            continue;
        }
        let token = match &token {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(job_id = job.id, %error, "skipping due backup");
                continue;
            }
        };
        // Address the agent via the project's deployment.
        let deployments = db::deployment::fetch_by_project_id(pool, job.project_id)
            .await
            .unwrap_or_default();
        let Some(deployment) = deployments.into_iter().next() else {
            tracing::warn!(
                job_id = job.id,
                "project has no deployment; skipping backup"
            );
            continue;
        };
        let Some(dest) = db::backup::fetch_destination(pool, job.destination_id)
            .await
            .unwrap_or(None)
        else {
            tracing::warn!(job_id = job.id, "destination missing; skipping backup");
            continue;
        };

        // B4: a short-lived token for this run, minted per job run.
        let run_token = match backup_service::mint_run_token(&dest, token).await {
            Ok(run_token) => run_token,
            Err(err) => {
                tracing::warn!(job_id = job.id, "skipping due backup: {}", err);
                continue;
            }
        };
        match backup_service::enqueue_backup_run(pool, deployment.id, &job, &dest, &run_token).await
        {
            Ok((run_id, command_id)) => tracing::info!(
                job_id = job.id,
                run_id,
                command_id,
                "scheduled backup run queued"
            ),
            Err(err) => tracing::warn!(job_id = job.id, "failed to queue backup: {}", err),
        }
    }

    tick_project_backups(pool, now, token.as_ref().ok()).await?;
    Ok(())
}

/// Whole-stack backups (S2b): retention per project backup run, then a new project backup run
/// when the stack's schedule is due. Item jobs are disabled, so the loop
/// above never runs or prunes them on their own.
async fn tick_project_backups(
    pool: &PgPool,
    now: DateTime<Utc>,
    token: Option<&backup_service::TokenEndpoint>,
) -> Result<(), String> {
    let stacks = db::backup::list_enabled_project_backups(pool).await?;
    for stack in stacks {
        apply_project_backup_retention(pool, &stack).await;
        upload_pending_manifests(pool, &stack).await;

        let last_run = db::backup::last_project_backup_run_at(pool, stack.id)
            .await?
            .unwrap_or(stack.created_at);
        if !is_due(&stack.schedule, last_run, now) {
            continue;
        }
        let Some(token) = token else {
            tracing::warn!(
                project_backup_id = stack.id,
                "backup token endpoint not configured; skipping due stack backup"
            );
            continue;
        };
        let deployments = db::deployment::fetch_by_project_id(pool, stack.project_id)
            .await
            .unwrap_or_default();
        let Some(deployment) = deployments.into_iter().next() else {
            tracing::warn!(
                project_backup_id = stack.id,
                "project has no deployment; skipping stack backup"
            );
            continue;
        };
        let Some(dest) = db::backup::fetch_destination(pool, stack.destination_id)
            .await
            .unwrap_or(None)
        else {
            tracing::warn!(
                project_backup_id = stack.id,
                "destination missing; skipping stack backup"
            );
            continue;
        };
        let mint = || backup_service::mint_run_token(&dest, token);
        match crate::services::project_backup::start_project_backup_run(
            pool,
            &stack,
            deployment.id,
            &deployment.deployment_hash,
            &dest,
            mint,
        )
        .await
        {
            Ok(run) => tracing::info!(
                project_backup_id = stack.id,
                project_backup_run_id = run.id,
                "scheduled stack backup queued"
            ),
            Err(err) => {
                tracing::warn!(
                    project_backup_id = stack.id,
                    "failed to queue stack backup: {}",
                    err
                )
            }
        }
    }
    Ok(())
}

/// Retention for a stack (B2 rules, applied to whole project backup runs): a pruned
/// project backup run takes all its item runs and their archives with it.
async fn apply_project_backup_retention(pool: &PgPool, stack: &crate::models::ProjectBackup) {
    let runs = match db::backup::list_finished_project_backup_runs(pool, stack.id).await {
        Ok(runs) => runs,
        Err(err) => {
            tracing::warn!(
                project_backup_id = stack.id,
                "stack retention listing failed: {}",
                err
            );
            return;
        }
    };
    let to_prune = runs_to_prune(
        &runs,
        stack.retention_daily as usize,
        stack.retention_weekly as usize,
    );
    if to_prune.is_empty() {
        return;
    }

    let mut file_ids = Vec::new();
    for project_backup_run_id in &to_prune {
        if let Ok(items) =
            db::backup::list_runs_of_project_backup_run(pool, *project_backup_run_id).await
        {
            file_ids.extend(items.into_iter().filter_map(|r| r.remote_file_id));
        }
        // The run's manifest in the storage goes with its archives.
        if let Ok(Some(run)) =
            db::backup::fetch_project_backup_run(pool, *project_backup_run_id).await
        {
            file_ids.extend(run.manifest_file_id);
        }
    }
    delete_archives(pool, stack.destination_id, &file_ids).await;

    match db::backup::mark_project_backup_runs_pruned(pool, &to_prune).await {
        Ok(()) => tracing::info!(
            project_backup_id = stack.id,
            pruned = to_prune.len(),
            "stack retention applied"
        ),
        Err(err) => tracing::warn!(
            project_backup_id = stack.id,
            "stack retention prune failed: {}",
            err
        ),
    }
}

/// Upload the manifests of finished runs that are not in the storage yet.
/// Retried on every tick until it works (recent runs only); a failure is
/// logged and never blocks the schedule.
async fn upload_pending_manifests(pool: &PgPool, stack: &crate::models::ProjectBackup) {
    let runs =
        match db::backup::list_project_backup_runs_without_manifest_file(pool, stack.id).await {
            Ok(runs) if !runs.is_empty() => runs,
            Ok(_) => return,
            Err(err) => {
                tracing::warn!(
                    project_backup_id = stack.id,
                    "manifest listing failed: {}",
                    err
                );
                return;
            }
        };
    let Some(mut client) = storage_client(pool, stack.destination_id).await else {
        return;
    };
    for run in runs {
        match crate::services::project_backup::upload_manifest(pool, &mut client, &run).await {
            Ok(file_id) => tracing::info!(
                project_backup_run_id = run.id,
                file_id,
                "project backup manifest stored"
            ),
            Err(err) => tracing::warn!(
                project_backup_run_id = run.id,
                "project backup manifest not stored: {}",
                err
            ),
        }
    }
}

/// A storage client for a destination with Stacker's storage credentials
/// (the ones archives are uploaded with), or `None` when not configured.
async fn storage_client(
    pool: &PgPool,
    destination_id: i32,
) -> Option<crate::services::storage::StorageClient> {
    let token = backup_service::TokenEndpoint::from_env().ok()?;
    let client_id = std::env::var("BACKUP_CLIENT_ID").unwrap_or_default();
    let client_secret = std::env::var("BACKUP_CLIENT_SECRET").unwrap_or_default();
    if client_id.is_empty() || client_secret.is_empty() {
        return None;
    }
    let dest = db::backup::fetch_destination(pool, destination_id)
        .await
        .ok()??;
    Some(
        crate::services::storage::StorageClient::new(
            &dest.endpoint,
            &token.url,
            &client_id,
            &client_secret,
        )
        .with_scope(&token.scope),
    )
}

/// Delete archives from storage, best-effort (the runs are marked pruned
/// regardless, so retention stays idempotent).
async fn delete_archives(pool: &PgPool, destination_id: i32, file_ids: &[String]) {
    if file_ids.is_empty() {
        return;
    }
    let Some(mut client) = storage_client(pool, destination_id).await else {
        return;
    };
    for file_id in file_ids {
        if let Err(err) = client.delete_file(file_id).await {
            tracing::warn!(file_id, "failed to delete pruned archive: {}", err);
        }
    }
}

/// Apply the retention policy to a job's finished runs (B2). Pruned archives
/// are deleted from storage by the connector (WS-1 1.3); here runs are marked
/// pruned.
async fn apply_retention(pool: &PgPool, job: &BackupJob) {
    let runs = match db::backup::list_finished_runs(pool, job.id).await {
        Ok(runs) => runs,
        Err(err) => {
            tracing::warn!(job_id = job.id, "retention listing failed: {}", err);
            return;
        }
    };
    let to_prune = runs_to_prune(
        &runs,
        job.retention_daily as usize,
        job.retention_weekly as usize,
    );
    if to_prune.is_empty() {
        return;
    }

    // Delete the pruned archives from storage (best-effort; the run is marked
    // pruned regardless so retention is idempotent).
    let token = backup_service::TokenEndpoint::from_env();
    let client_id = std::env::var("BACKUP_CLIENT_ID").unwrap_or_default();
    let client_secret = std::env::var("BACKUP_CLIENT_SECRET").unwrap_or_default();
    if let (Ok(token), false) = (&token, client_id.is_empty()) {
        if let Ok(Some(dest)) = db::backup::fetch_destination(pool, job.destination_id).await {
            let mut client = crate::services::storage::StorageClient::new(
                &dest.endpoint,
                &token.url,
                &client_id,
                &client_secret,
            )
            .with_scope(&token.scope);
            for run in &runs {
                if !to_prune.contains(&run.id) {
                    continue;
                }
                if let Some(file_id) = &run.remote_file_id {
                    match client.delete_file(file_id).await {
                        Ok(()) => {
                            tracing::debug!(job_id = job.id, file_id, "pruned archive deleted")
                        }
                        Err(err) => tracing::warn!(
                            job_id = job.id,
                            file_id,
                            "failed to delete pruned archive: {}",
                            err
                        ),
                    }
                }
            }
        }
    }

    match db::backup::mark_runs_pruned(pool, &to_prune).await {
        Ok(()) => tracing::info!(
            job_id = job.id,
            pruned = to_prune.len(),
            "retention applied"
        ),
        Err(err) => tracing::warn!(job_id = job.id, "retention prune failed: {}", err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_is_due_daily_schedule() {
        let last = Utc.with_ymd_and_hms(2026, 11, 25, 3, 0, 0).unwrap();
        // Not due a minute before the next 03:00.
        let before = Utc.with_ymd_and_hms(2026, 11, 26, 2, 59, 0).unwrap();
        assert!(!is_due("0 3 * * *", last, before));
        // Due at/after the next 03:00.
        let after = Utc.with_ymd_and_hms(2026, 11, 26, 3, 0, 0).unwrap();
        assert!(is_due("0 3 * * *", last, after));
    }

    #[test]
    fn test_is_due_invalid_schedule_is_never_due() {
        let now = Utc.with_ymd_and_hms(2026, 11, 26, 3, 0, 0).unwrap();
        assert!(!is_due("not a cron", now, now));
    }
}
