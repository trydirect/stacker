//! Whole-stack backup runs (S2b): a stack run queues one ordinary backup run
//! per item job, records a manifest, and derives its status from the item
//! runs. Retention keeps or prunes stack runs as a whole.

use crate::db;
use crate::models::{BackupDestination, BackupJob, BackupStack, BackupStackRun};
use crate::services::agent_dispatcher::AgentDispatcher;
use crate::services::backup::{dump_command_params, dump_plan_for, with_backup_token, PlanAuth};
use serde_json::{json, Value};
use sqlx::PgPool;

/// Manifest format version; bumped when the shape changes.
pub const MANIFEST_FORMAT: u32 = 1;

/// What the volume dump script prints when `/data` is empty
/// (`backup-core`, `VOLUME_DUMP_SCRIPT`). The agent puts the child's stderr
/// into the run's error.
pub const EMPTY_VOLUME_MARKER: &str = "the volume is empty or does not exist";

/// A failed dump whose error says the volume had nothing in it.
pub fn is_empty_volume_error(error: &str) -> bool {
    error.contains(EMPTY_VOLUME_MARKER)
}

/// The manifest of a stack run: which item is which run, in layout order.
/// Archive ids, sizes and checksums live on the item runs; restore (S3)
/// reads both.
pub fn manifest(
    stack: &BackupStack,
    deployment_hash: &str,
    items: &[(BackupJob, Option<String>, Option<i32>)],
) -> Value {
    json!({
        "format": MANIFEST_FORMAT,
        "stack": { "id": stack.id, "name": stack.name },
        "projectId": stack.project_id,
        "deploymentHash": deployment_hash,
        "items": items
            .iter()
            .map(|(job, item, run_id)| json!({
                "id": item,
                "source": job.source,
                "target": job.target,
                "database": job.database,
                "jobId": job.id,
                "runId": run_id,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Start a run of `stack` on `deployment`: one pending item run per item job,
/// each queued as a `backup` dump with its own short-lived storage token
/// (`mint_token` is called once per item, as for single runs). An item that
/// cannot be queued is marked failed with the reason; the others still run.
pub async fn start_stack_run<F, Fut>(
    pool: &PgPool,
    stack: &BackupStack,
    deployment_id: i32,
    deployment_hash: &str,
    destination: &BackupDestination,
    mint_token: F,
) -> Result<BackupStackRun, String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let jobs = db::backup::list_stack_jobs(pool, stack.id).await?;
    if jobs.is_empty() {
        return Err("backup stack has no items".to_string());
    }
    let item_ids = db::backup::list_stack_item_jobs(pool, stack.id).await?;
    let item_of = |job_id: i32| {
        item_ids
            .iter()
            .find(|i| i.id == job_id)
            .and_then(|i| i.stack_item.clone())
    };

    let pending: Vec<(BackupJob, Option<String>, Option<i32>)> = jobs
        .iter()
        .map(|job| (job.clone(), item_of(job.id), None))
        .collect();
    let stack_run = db::backup::insert_stack_run(
        pool,
        stack.id,
        stack.project_id,
        &manifest(stack, deployment_hash, &pending),
    )
    .await?;

    let dispatcher = AgentDispatcher::new(pool);
    let mut recorded = Vec::with_capacity(jobs.len());
    for job in jobs {
        let run =
            db::backup::insert_run_in_stack(pool, job.id, job.project_id, stack_run.id).await?;
        let queued = async {
            let plan = dump_plan_for(&job, destination, PlanAuth::PerRunToken)?;
            let token = mint_token().await?;
            let params = with_backup_token(dump_command_params(run.id, &plan), &token);
            dispatcher
                .queue_command(deployment_id, "backup", params)
                .await
                .map_err(|e| format!("Failed to queue backup command: {}", e))
        }
        .await;
        if let Err(error) = queued {
            tracing::warn!(run_id = run.id, stack_run_id = stack_run.id, %error, "stack item not queued");
            db::backup::mark_run_failed(pool, run.id, &error).await?;
        }
        let item = item_of(job.id);
        recorded.push((job, item, Some(run.id)));
    }

    let manifest = manifest(stack, deployment_hash, &recorded);
    db::backup::set_stack_run_manifest(pool, stack_run.id, &manifest).await?;
    db::backup::refresh_stack_run_status(pool, stack_run.id).await?;
    db::backup::fetch_stack_run(pool, stack_run.id)
        .await?
        .ok_or_else(|| "backup stack run vanished".to_string())
}

/// After an item run reached a final state: refresh its stack run, if any.
pub async fn on_item_run_final(pool: &PgPool, run_id: i32) {
    match db::backup::run_stack_run_id(pool, run_id).await {
        Ok(Some(stack_run_id)) => {
            if let Err(e) = db::backup::refresh_stack_run_status(pool, stack_run_id).await {
                tracing::warn!(run_id, stack_run_id, error = %e, "failed to refresh backup stack run");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(run_id, error = %e, "failed to look up backup stack run"),
    }
}

/// `BackupStackRun` feeds the retention policy in `backup-core`.
impl backup_core::RetentionRun for BackupStackRun {
    type Id = i32;
    fn id(&self) -> i32 {
        self.id
    }
    fn finished_at(&self) -> chrono::DateTime<chrono::Utc> {
        self.finished_at.unwrap_or(self.created_at)
    }
    fn key(&self) -> i64 {
        i64::from(self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};

    fn stack() -> BackupStack {
        let t = Utc.with_ymd_and_hms(2027, 1, 1, 3, 0, 0).unwrap();
        BackupStack {
            id: 7,
            user_id: "u".to_string(),
            project_id: 892,
            destination_id: 1,
            name: "nightly".to_string(),
            schedule: "0 3 * * *".to_string(),
            retention_daily: 7,
            retention_weekly: 4,
            enabled: true,
            created_at: t,
            updated_at: t,
        }
    }

    fn job(id: i32, source: &str, target: &str) -> BackupJob {
        let t = Utc.with_ymd_and_hms(2027, 1, 1, 3, 0, 0).unwrap();
        BackupJob {
            id,
            user_id: "u".to_string(),
            project_id: 892,
            destination_id: 1,
            name: format!("nightly/{id}"),
            source: source.to_string(),
            target: target.to_string(),
            database: None,
            schedule: "0 3 * * *".to_string(),
            retention_daily: 7,
            retention_weekly: 4,
            enabled: false,
            created_at: t,
            updated_at: t,
        }
    }

    #[test]
    fn test_empty_volume_error_is_recognised_in_the_agent_message() {
        // The agent's message: exit status, then the captured stderr.
        assert!(is_empty_volume_error(
            "dump process exited with exit status: 3: backup: the volume is empty or does not exist"
        ));
        assert!(!is_empty_volume_error(
            "dump process exited with exit status: 1: tar: short read"
        ));
    }

    #[test]
    fn test_manifest_names_each_item_and_its_run() {
        let items = vec![
            (
                job(11, "postgres", "project-db-1"),
                Some("db:db".to_string()),
                Some(101),
            ),
            (
                job(12, "project_files", "/home/trydirect/project"),
                Some("files".to_string()),
                Some(102),
            ),
        ];
        let m = manifest(&stack(), "deployment_abc", &items);
        assert_eq!(m["format"], MANIFEST_FORMAT);
        assert_eq!(m["stack"]["name"], "nightly");
        assert_eq!(m["deploymentHash"], "deployment_abc");
        assert_eq!(m["items"][0]["id"], "db:db");
        assert_eq!(m["items"][0]["runId"], 101);
        assert_eq!(m["items"][1]["source"], "project_files");
        assert_eq!(m["items"][1]["jobId"], 12);
    }

    #[test]
    fn test_stack_runs_feed_retention_one_per_day() {
        let t = Utc.with_ymd_and_hms(2027, 1, 10, 3, 0, 0).unwrap();
        let runs: Vec<BackupStackRun> = (0..3)
            .map(|d| BackupStackRun {
                id: d + 1,
                stack_id: 7,
                project_id: 892,
                status: "completed".to_string(),
                manifest: json!({}),
                created_at: t - Duration::days(i64::from(d)),
                finished_at: Some(t - Duration::days(i64::from(d))),
            })
            .collect();
        // Keep 2 days, no weeks: the oldest stack run goes.
        assert_eq!(backup_core::runs_to_prune(&runs, 2, 0), vec![3]);
    }
}
