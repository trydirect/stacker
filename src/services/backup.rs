//! Backup orchestration (WS-1): turn a job + destination into a typed agent
//! command and queue it for the target server's agent.
//!
//! The command payload carries an execution plan (process argv + upload/
//! download target) built by `backup-core`. The storage protocol is *data*
//! (`UploadTarget`), so the backend is pluggable. No secrets are stored: auth
//! and form values reference environment-variable names that the agent
//! resolves at run time.

use crate::db;
use crate::models::{BackupDestination, BackupJob};
use crate::services::agent_dispatcher::AgentDispatcher;
use backup_core::{
    build_dump_plan, build_restore_plan, Auth, BackupSpec, DownloadTarget, DumpPlan, DumpSource,
    FormField, RestorePlan, UploadBody, UploadTarget,
};
use serde_json::{json, Value};
use sqlx::PgPool;

/// What to dump (source/target/database from the job).
pub fn spec_for(job: &BackupJob) -> Result<BackupSpec, String> {
    let source = DumpSource::parse(&job.source)?;
    Ok(BackupSpec {
        source,
        target: job.target.clone(),
        database: job.database.clone().unwrap_or_default(),
    })
}

/// The upload protocol for a destination. The form/auth shape is data, so a
/// different backend (e.g. a restic or S3 target) swaps this builder without
/// touching the dump logic.
///
/// `token_url` is the OAuth2 token endpoint of the auth provider; the client
/// id/secret and the agent's device id are referenced by env-var name and
/// resolved by the agent at run time.
pub fn upload_target_for(destination: &BackupDestination, token_url: &str) -> UploadTarget {
    UploadTarget {
        url: format!("{}/upload", destination.endpoint.trim_end_matches('/')),
        body: UploadBody::Multipart {
            file_field: "file".to_string(),
            fields: vec![FormField {
                name: "device_id".to_string(),
                value: "$AGENT_ID".to_string(),
            }],
        },
        auth: Auth::ClientCredentials {
            token_url: token_url.to_string(),
            client_id_env: "BACKUP_CLIENT_ID".to_string(),
            client_secret_env: "BACKUP_CLIENT_SECRET".to_string(),
            scope: Some("openid".to_string()),
        },
        headers: Vec::new(),
    }
}

/// The download leg (restore) for a stored file.
pub fn download_target_for(
    destination: &BackupDestination,
    remote_file_id: &str,
    token_url: &str,
) -> DownloadTarget {
    DownloadTarget {
        url: format!(
            "{}/upload/files/{}",
            destination.endpoint.trim_end_matches('/'),
            remote_file_id
        ),
        auth: Auth::ClientCredentials {
            token_url: token_url.to_string(),
            client_id_env: "BACKUP_CLIENT_ID".to_string(),
            client_secret_env: "BACKUP_CLIENT_SECRET".to_string(),
            scope: Some("openid".to_string()),
        },
        headers: Vec::new(),
    }
}

/// Build the dump plan for a job + destination (pure).
pub fn dump_plan_for(
    job: &BackupJob,
    destination: &BackupDestination,
    token_url: &str,
) -> Result<DumpPlan, String> {
    let spec = spec_for(job)?;
    build_dump_plan(&spec, upload_target_for(destination, token_url))
}

/// Build the restore plan for a job + destination and a stored file id.
pub fn restore_plan_for(
    job: &BackupJob,
    destination: &BackupDestination,
    remote_file_id: &str,
    token_url: &str,
) -> Result<RestorePlan, String> {
    let spec = spec_for(job)?;
    build_restore_plan(
        &spec,
        download_target_for(destination, remote_file_id, token_url),
    )
}

/// `backup` agent command payload for a dump.
pub fn dump_command_params(run_id: i32, plan: &DumpPlan) -> Value {
    json!({
        "action": "dump",
        "run_id": run_id,
        "plan": plan,
    })
}

/// `backup` agent command payload for a restore. `run_id` is the run whose
/// archive is restored, so the agent's report can be matched back to it.
pub fn restore_command_params(run_id: i32, plan: &RestorePlan) -> Value {
    json!({
        "action": "restore",
        "run_id": run_id,
        "plan": plan,
    })
}

/// What an agent's report of a `backup` command means for its `backup_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupReport {
    /// A dump finished: the run now has a stored archive.
    Dumped {
        run_id: i32,
        size_bytes: i64,
        checksum: String,
        remote_file_id: String,
    },
    /// A dump failed: the run has no archive.
    DumpFailed { run_id: i32, error: String },
    /// A restore of the run's archive finished.
    Restored { run_id: i32 },
    /// A restore failed. The run's archive is still there and still valid,
    /// so the run itself is left as it is.
    RestoreFailed { run_id: i32, error: String },
}

/// Read a `backup` command report. `None` when the command carries no
/// `run_id` (nothing to update).
pub fn backup_report(
    parameters: Option<&Value>,
    success: bool,
    result: Option<&Value>,
) -> Option<BackupReport> {
    let params = parameters?;
    let run_id = i32::try_from(params.get("run_id")?.as_i64()?).ok()?;
    let is_restore = params.get("action").and_then(|v| v.as_str()) == Some("restore");
    let error = || {
        result
            .and_then(|r| r.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or(if is_restore {
                "restore failed"
            } else {
                "backup failed"
            })
            .to_string()
    };
    Some(match (is_restore, success) {
        (true, true) => BackupReport::Restored { run_id },
        (true, false) => BackupReport::RestoreFailed {
            run_id,
            error: error(),
        },
        (false, true) => {
            let str_field = |k: &str| {
                result
                    .and_then(|r| r.get(k))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            BackupReport::Dumped {
                run_id,
                size_bytes: result
                    .and_then(|r| r.get("size_bytes"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0),
                checksum: str_field("checksum"),
                remote_file_id: str_field("remote_file_id"),
            }
        }
        (false, false) => BackupReport::DumpFailed {
            run_id,
            error: error(),
        },
    })
}

/// Create a pending run for `job` and queue the dump command to the agent on
/// `deployment_id`. Returns the run id and the queued command id.
pub async fn enqueue_backup_run(
    pool: &PgPool,
    deployment_id: i32,
    job: &BackupJob,
    destination: &BackupDestination,
    token_url: &str,
) -> Result<(i32, String), String> {
    let plan = dump_plan_for(job, destination, token_url)?;
    let run = db::backup::insert_run(pool, job.id, job.project_id).await?;
    let params = dump_command_params(run.id, &plan);

    let dispatcher = AgentDispatcher::new(pool);
    let command_id = dispatcher
        .queue_command(deployment_id, "backup", params)
        .await
        .map_err(|e| format!("Failed to queue backup command: {}", e))?;

    Ok((run.id, command_id))
}

/// Queue a restore command for an existing run's stored file.
pub async fn enqueue_restore(
    pool: &PgPool,
    deployment_id: i32,
    run_id: i32,
    job: &BackupJob,
    destination: &BackupDestination,
    remote_file_id: &str,
    token_url: &str,
) -> Result<String, String> {
    let plan = restore_plan_for(job, destination, remote_file_id, token_url)?;
    let params = restore_command_params(run_id, &plan);

    let dispatcher = AgentDispatcher::new(pool);
    dispatcher
        .queue_command(deployment_id, "backup", params)
        .await
        .map_err(|e| format!("Failed to queue restore command: {}", e))
}

/// `BackupRun` feeds the retention policy in `backup-core`.
impl backup_core::RetentionRun for crate::models::BackupRun {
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
    use chrono::Utc;

    fn job(source: &str, target: &str, database: Option<&str>) -> BackupJob {
        BackupJob {
            id: 7,
            user_id: "user-a".to_string(),
            project_id: 3,
            destination_id: 2,
            name: "nightly".to_string(),
            source: source.to_string(),
            target: target.to_string(),
            database: database.map(|d| d.to_string()),
            schedule: "0 3 * * *".to_string(),
            retention_daily: 7,
            retention_weekly: 4,
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn destination() -> BackupDestination {
        BackupDestination {
            id: 2,
            user_id: "user-a".to_string(),
            name: "primary".to_string(),
            endpoint: "https://backup.example".to_string(),
            vault_path: "backup/primary".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn test_dump_plan_for_named_database_is_pure_argv() {
        let plan = dump_plan_for(
            &job("postgres", "shop-postgres-1", Some("shop")),
            &destination(),
            "https://login.example/token",
        )
        .unwrap();
        assert_eq!(
            plan.argv,
            vec![
                "docker",
                "exec",
                "shop-postgres-1",
                "pg_dump",
                "-Fc",
                "shop"
            ]
        );
        assert_eq!(plan.upload.url, "https://backup.example/upload");
    }

    #[test]
    fn test_upload_target_describes_multipart_and_client_credentials() {
        let upload = upload_target_for(&destination(), "https://login.example/token");
        match upload.body {
            UploadBody::Multipart { file_field, fields } => {
                assert_eq!(file_field, "file");
                assert_eq!(fields[0].name, "device_id");
                assert_eq!(fields[0].value, "$AGENT_ID");
            }
            _ => panic!("expected multipart"),
        }
        match upload.auth {
            Auth::ClientCredentials {
                token_url,
                client_secret_env,
                ..
            } => {
                assert_eq!(token_url, "https://login.example/token");
                assert_eq!(client_secret_env, "BACKUP_CLIENT_SECRET");
            }
            _ => panic!("expected client_credentials"),
        }
    }

    #[test]
    fn test_dump_command_params_reference_token_by_env_name_only() {
        let plan = dump_plan_for(
            &job("postgres", "shop-postgres-1", Some("shop")),
            &destination(),
            "https://login.example/token",
        )
        .unwrap();
        let params = dump_command_params(42, &plan);
        assert_eq!(params["action"], "dump");
        assert_eq!(params["run_id"], 42);
        // No secret value appears; only env-var *names* are referenced.
        let serialized = params.to_string();
        assert!(!serialized.contains("Bearer "));
        assert!(!serialized.contains("secret-value"));
        assert!(serialized.contains("BACKUP_CLIENT_SECRET"));
    }

    #[test]
    fn test_restore_plan_for_targets_file() {
        let plan = restore_plan_for(
            &job("postgres", "shop-postgres-1", Some("shop")),
            &destination(),
            "f-9",
            "https://login.example/token",
        )
        .unwrap();
        assert_eq!(plan.download.url, "https://backup.example/upload/files/f-9");
        assert_eq!(
            plan.argv,
            vec![
                "docker",
                "exec",
                "-i",
                "shop-postgres-1",
                "pg_restore",
                "--clean",
                "--if-exists",
                "-d",
                "shop"
            ]
        );
    }

    #[test]
    fn test_unknown_source_is_rejected() {
        assert!(spec_for(&job("oracle", "x", None)).is_err());
    }

    #[test]
    fn test_restore_command_params_carry_the_run_id() {
        let plan = restore_plan_for(
            &job("postgres", "db", Some("shop")),
            &destination(),
            "f-9",
            "https://auth/token",
        )
        .unwrap();
        let params = restore_command_params(42, &plan);
        assert_eq!(params["action"], "restore");
        assert_eq!(params["run_id"], 42);
    }

    #[test]
    fn test_backup_report_of_a_finished_restore_is_restored() {
        let params = json!({"action": "restore", "run_id": 5});
        assert_eq!(
            backup_report(Some(&params), true, Some(&json!({}))),
            Some(BackupReport::Restored { run_id: 5 })
        );
    }

    #[test]
    fn test_backup_report_of_a_failed_restore_keeps_the_error() {
        let params = json!({"action": "restore", "run_id": 5});
        assert_eq!(
            backup_report(
                Some(&params),
                false,
                Some(&json!({"error": "pg_restore: exit 1"}))
            ),
            Some(BackupReport::RestoreFailed {
                run_id: 5,
                error: "pg_restore: exit 1".to_string()
            })
        );
        assert_eq!(
            backup_report(Some(&params), false, None),
            Some(BackupReport::RestoreFailed {
                run_id: 5,
                error: "restore failed".to_string()
            })
        );
    }

    #[test]
    fn test_backup_report_of_a_dump_reads_the_stored_archive() {
        let params = json!({"action": "dump", "run_id": 3});
        let result = json!({"size_bytes": 2048, "checksum": "c1", "remote_file_id": "f-3"});
        assert_eq!(
            backup_report(Some(&params), true, Some(&result)),
            Some(BackupReport::Dumped {
                run_id: 3,
                size_bytes: 2048,
                checksum: "c1".to_string(),
                remote_file_id: "f-3".to_string()
            })
        );
        assert_eq!(
            backup_report(Some(&params), false, None),
            Some(BackupReport::DumpFailed {
                run_id: 3,
                error: "backup failed".to_string()
            })
        );
    }

    #[test]
    fn test_backup_report_without_run_id_is_ignored() {
        let params = json!({"action": "restore"});
        assert_eq!(backup_report(Some(&params), true, None), None);
        assert_eq!(backup_report(None, true, None), None);
    }
}
