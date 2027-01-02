//! Whole-stack backup runs (S2b): a project backup run queues one ordinary backup run
//! per item job, records a manifest, and derives its status from the item
//! runs. Retention keeps or prunes project backup runs as a whole.

use crate::db;
use crate::models::{BackupDestination, BackupJob, BackupRun, ProjectBackup, ProjectBackupRun};
use crate::services::agent_dispatcher::AgentDispatcher;
use crate::services::backup::{
    archive_metadata, dump_command_params, dump_plan_for, with_archive_metadata, with_backup_token,
    PlanAuth,
};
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

/// The manifest of a project backup run: which item is which run, in layout order.
/// Archive ids, sizes and checksums live on the item runs; restore (S3)
/// reads both.
pub fn manifest(
    stack: &ProjectBackup,
    deployment_hash: &str,
    items: &[(BackupJob, Option<String>, Option<i32>)],
) -> Value {
    json!({
        "format": MANIFEST_FORMAT,
        "projectBackup": { "id": stack.id, "name": stack.name },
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
pub async fn start_project_backup_run<F, Fut>(
    pool: &PgPool,
    stack: &ProjectBackup,
    deployment_id: i32,
    deployment_hash: &str,
    destination: &BackupDestination,
    mint_token: F,
) -> Result<ProjectBackupRun, String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let jobs = db::backup::list_project_backup_jobs(pool, stack.id).await?;
    if jobs.is_empty() {
        return Err("project backup has no items".to_string());
    }
    let item_ids = db::backup::list_project_backup_item_jobs(pool, stack.id).await?;
    let item_of = |job_id: i32| {
        item_ids
            .iter()
            .find(|i| i.id == job_id)
            .and_then(|i| i.item.clone())
    };

    let pending: Vec<(BackupJob, Option<String>, Option<i32>)> = jobs
        .iter()
        .map(|job| (job.clone(), item_of(job.id), None))
        .collect();
    let project_backup_run = db::backup::insert_project_backup_run(
        pool,
        stack.id,
        stack.project_id,
        &manifest(stack, deployment_hash, &pending),
    )
    .await?;

    let dispatcher = AgentDispatcher::new(pool);
    let mut recorded = Vec::with_capacity(jobs.len());
    for job in jobs {
        let run = db::backup::insert_run_in_project_backup(
            pool,
            job.id,
            job.project_id,
            project_backup_run.id,
        )
        .await?;
        let item = item_of(job.id);
        let queued = async {
            let plan = dump_plan_for(&job, destination, PlanAuth::PerRunToken)?;
            let plan = with_archive_metadata(
                plan,
                &archive_metadata(&job, run.id, Some(project_backup_run.id), item.as_deref()),
            );
            let token = mint_token().await?;
            let params = with_backup_token(dump_command_params(run.id, &plan), &token);
            dispatcher
                .queue_command(deployment_id, "backup", params)
                .await
                .map_err(|e| format!("Failed to queue backup command: {}", e))
        }
        .await;
        if let Err(error) = queued {
            tracing::warn!(run_id = run.id, project_backup_run_id = project_backup_run.id, %error, "project backup item not queued");
            db::backup::mark_run_failed(pool, run.id, &error).await?;
        }
        recorded.push((job, item, Some(run.id)));
    }

    let manifest = manifest(stack, deployment_hash, &recorded);
    db::backup::set_project_backup_run_manifest(pool, project_backup_run.id, &manifest).await?;
    db::backup::refresh_project_backup_run_status(pool, project_backup_run.id).await?;
    db::backup::fetch_project_backup_run(pool, project_backup_run.id)
        .await?
        .ok_or_else(|| "project backup run vanished".to_string())
}

/// The manifest as stored in the backup storage: the run's manifest with
/// each item's outcome (status, archive id, checksum, size) from its run.
pub fn final_manifest(run: &ProjectBackupRun, items: &[BackupRun]) -> Value {
    let mut manifest = run.manifest.clone();
    if let Some(list) = manifest.get_mut("items").and_then(|v| v.as_array_mut()) {
        for entry in list.iter_mut() {
            let run_id = entry.get("runId").and_then(|v| v.as_i64());
            let Some(item_run) = items.iter().find(|r| Some(i64::from(r.id)) == run_id) else {
                continue;
            };
            entry["status"] = json!(item_run.status);
            entry["remoteFileId"] = json!(item_run.remote_file_id);
            entry["checksum"] = json!(item_run.checksum);
            entry["sizeBytes"] = json!(item_run.size_bytes);
        }
    }
    manifest["projectBackupRunId"] = json!(run.id);
    manifest["status"] = json!(run.status);
    manifest["createdAt"] = json!(run.created_at);
    manifest["finishedAt"] = json!(run.finished_at);
    manifest
}

/// Name of a run's manifest file in the storage (Stacker's own charset).
pub fn manifest_filename(run_id: i32) -> String {
    format!("project-backup-manifest-{run_id}.json")
}

/// Upload a finished run's manifest next to its archives (same storage
/// account, same `device_id` = the stack's agent) and record its file id.
pub async fn upload_manifest(
    pool: &PgPool,
    client: &mut crate::services::storage::StorageClient,
    run: &ProjectBackupRun,
) -> Result<String, String> {
    let items = db::backup::list_runs_of_project_backup_run(pool, run.id).await?;
    let manifest = final_manifest(run, &items);
    let hash = manifest
        .get("deploymentHash")
        .and_then(|v| v.as_str())
        .ok_or("the manifest names no deployment")?;
    let agent = db::agent::fetch_by_deployment_hash(pool, hash)
        .await?
        .ok_or("the deployment has no agent")?;
    let metadata = crate::services::backup::encode_storage_metadata(&json!({
        "schema": crate::services::backup::MANIFEST_METADATA_SCHEMA,
        "projectBackupRunId": run.id,
        "projectBackupId": run.project_backup_id,
        "projectId": run.project_id,
    }))?;
    let bytes = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
    let file_id = client
        .upload_file(
            &manifest_filename(run.id),
            &bytes,
            &agent.id.to_string(),
            Some(&metadata),
        )
        .await?;
    db::backup::set_project_backup_run_manifest_file(pool, run.id, &manifest, &file_id).await?;
    Ok(file_id)
}

/// After an item run reached a final state: refresh its project backup run, if any.
pub async fn on_item_run_final(pool: &PgPool, run_id: i32) {
    match db::backup::run_project_backup_run_id(pool, run_id).await {
        Ok(Some(project_backup_run_id)) => {
            if let Err(e) =
                db::backup::refresh_project_backup_run_status(pool, project_backup_run_id).await
            {
                tracing::warn!(run_id, project_backup_run_id, error = %e, "failed to refresh project backup run");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(run_id, error = %e, "failed to look up project backup run"),
    }
}

/// `ProjectBackupRun` feeds the retention policy in `backup-core`.
impl backup_core::RetentionRun for ProjectBackupRun {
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

    fn stack() -> ProjectBackup {
        let t = Utc.with_ymd_and_hms(2027, 1, 1, 3, 0, 0).unwrap();
        ProjectBackup {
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
        assert_eq!(m["projectBackup"]["name"], "nightly");
        assert_eq!(m["deploymentHash"], "deployment_abc");
        assert_eq!(m["items"][0]["id"], "db:db");
        assert_eq!(m["items"][0]["runId"], 101);
        assert_eq!(m["items"][1]["source"], "project_files");
        assert_eq!(m["items"][1]["jobId"], 12);
    }

    #[test]
    fn test_project_backup_runs_feed_retention_one_per_day() {
        let t = Utc.with_ymd_and_hms(2027, 1, 10, 3, 0, 0).unwrap();
        let runs: Vec<ProjectBackupRun> = (0..3)
            .map(|d| ProjectBackupRun {
                id: d + 1,
                project_backup_id: 7,
                project_id: 892,
                status: "completed".to_string(),
                manifest: json!({}),
                created_at: t - Duration::days(i64::from(d)),
                finished_at: Some(t - Duration::days(i64::from(d))),
                manifest_file_id: None,
            })
            .collect();
        // Keep 2 days, no weeks: the oldest project backup run goes.
        assert_eq!(backup_core::runs_to_prune(&runs, 2, 0), vec![3]);
    }

    #[test]
    fn test_final_manifest_adds_each_item_outcome() {
        let t = Utc.with_ymd_and_hms(2027, 1, 1, 3, 0, 0).unwrap();
        let items = vec![
            (
                job(11, "postgres", "shop-db-1"),
                Some("db:db".to_string()),
                Some(101),
            ),
            (
                job(12, "volume", "shop_uploads"),
                Some("volume:shop_uploads".to_string()),
                Some(102),
            ),
        ];
        let run = ProjectBackupRun {
            id: 5,
            project_backup_id: 7,
            project_id: 892,
            status: "completed".to_string(),
            manifest: manifest(&stack(), "deployment_abc", &items),
            created_at: t,
            finished_at: Some(t),
            manifest_file_id: None,
        };
        let item_run = |id: i32, status: &str, file: Option<&str>| BackupRun {
            id,
            job_id: 0,
            project_id: 892,
            status: status.to_string(),
            size_bytes: file.map(|_| 10),
            checksum: file.map(|_| "sha256:ab".to_string()),
            remote_file_id: file.map(str::to_string),
            error: None,
            started_at: Some(t),
            finished_at: Some(t),
            created_at: t,
        };
        let runs = vec![
            item_run(101, "uploaded", Some("f-101")),
            item_run(102, "empty", None),
        ];
        let m = final_manifest(&run, &runs);
        assert_eq!(m["projectBackupRunId"], 5);
        assert_eq!(m["status"], "completed");
        assert_eq!(m["items"][0]["remoteFileId"], "f-101");
        assert_eq!(m["items"][0]["checksum"], "sha256:ab");
        assert_eq!(m["items"][1]["status"], "empty");
        assert_eq!(m["items"][1]["remoteFileId"], Value::Null);
        assert_eq!(manifest_filename(5), "project-backup-manifest-5.json");
    }
}
