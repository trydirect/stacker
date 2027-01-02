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

/// The storage auth provider's OAuth2 token endpoint and the scope the token
/// is requested with. The scope decides the token's audience: the storage
/// service rejects a token whose audience is not its own (ZITADEL needs
/// `openid urn:zitadel:iam:org:project:id:<project>:aud`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenEndpoint {
    pub url: String,
    pub scope: String,
}

impl TokenEndpoint {
    /// `BACKUP_TOKEN_URL` and `BACKUP_TOKEN_SCOPE`, both required.
    pub fn from_env() -> Result<Self, String> {
        Self::from_values(
            std::env::var("BACKUP_TOKEN_URL").ok(),
            std::env::var("BACKUP_TOKEN_SCOPE").ok(),
        )
    }

    pub fn from_values(url: Option<String>, scope: Option<String>) -> Result<Self, String> {
        let url = url.map(|v| v.trim().to_string()).unwrap_or_default();
        if url.is_empty() {
            return Err("backup token endpoint is not configured (BACKUP_TOKEN_URL)".to_string());
        }
        let scope = scope.map(|v| v.trim().to_string()).unwrap_or_default();
        if scope.is_empty() {
            return Err("backup token scope is not configured (BACKUP_TOKEN_SCOPE)".to_string());
        }
        Ok(Self { url, scope })
    }
}

/// A bare token URL with the plain `openid` scope (the shape before
/// `BACKUP_TOKEN_SCOPE`; production paths use [`TokenEndpoint::from_env`]).
impl From<&str> for TokenEndpoint {
    fn from(url: &str) -> Self {
        Self {
            url: url.to_string(),
            scope: "openid".to_string(),
        }
    }
}

impl From<&TokenEndpoint> for TokenEndpoint {
    fn from(token: &TokenEndpoint) -> Self {
        token.clone()
    }
}

/// Env-var name the agent resolves the per-run token into (decision B4,
/// `config/PLAN-backups.md`: Stacker mints a short-lived token per run; the
/// server never holds the long-lived storage credentials).
pub const BACKUP_TOKEN_ENV: &str = "BACKUP_TOKEN";
/// Command parameter carrying the per-run token. A secret: scrubbed from the
/// stored parameters in every final state (`db::command::SECRET_PARAMETER_KEYS`)
/// and masked in command views (`_token` suffix).
pub const BACKUP_TOKEN_PARAM: &str = "backup_token";

/// How the agent authenticates to storage in a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAuth {
    /// The agent fetches its own token with credentials from its environment
    /// (the shape before B4; kept for the bare-URL call form).
    ClientCredentials(TokenEndpoint),
    /// B4: the token arrives in the command (`backup_token`) and the agent
    /// sends it as `Authorization: Bearer` from `$BACKUP_TOKEN`.
    PerRunToken,
}

impl From<&str> for PlanAuth {
    fn from(url: &str) -> Self {
        PlanAuth::ClientCredentials(TokenEndpoint::from(url))
    }
}

impl From<&TokenEndpoint> for PlanAuth {
    fn from(token: &TokenEndpoint) -> Self {
        PlanAuth::ClientCredentials(token.clone())
    }
}

impl PlanAuth {
    fn auth(&self) -> Auth {
        match self {
            PlanAuth::ClientCredentials(token) => Auth::ClientCredentials {
                token_url: token.url.clone(),
                client_id_env: "BACKUP_CLIENT_ID".to_string(),
                client_secret_env: "BACKUP_CLIENT_SECRET".to_string(),
                scope: Some(token.scope.clone()),
            },
            PlanAuth::PerRunToken => Auth::Bearer {
                token_env: BACKUP_TOKEN_ENV.to_string(),
            },
        }
    }
}

/// Add the per-run token to `backup` command parameters.
pub fn with_backup_token(mut params: Value, token: &str) -> Value {
    params[BACKUP_TOKEN_PARAM] = json!(token);
    params
}

/// Mint the per-run storage token (B4). Transitional: Stacker's own
/// `BACKUP_CLIENT_ID`/`BACKUP_CLIENT_SECRET` (one service account, no
/// isolation between users - not for customer stacks until per-user
/// accounts exist, `config/PLAN-backups.md` "Переходный шаг").
pub async fn mint_run_token(
    destination: &BackupDestination,
    token: &TokenEndpoint,
) -> Result<String, String> {
    let client_id = std::env::var("BACKUP_CLIENT_ID").unwrap_or_default();
    let client_secret = std::env::var("BACKUP_CLIENT_SECRET").unwrap_or_default();
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return Err(
            "backup storage credentials are not configured (BACKUP_CLIENT_ID / BACKUP_CLIENT_SECRET)"
                .to_string(),
        );
    }
    let mut client = crate::services::storage::StorageClient::new(
        &destination.endpoint,
        &token.url,
        client_id,
        client_secret,
    )
    .with_scope(&token.scope);
    client.access_token().await
}

/// The upload protocol for a destination. The form/auth shape is data, so a
/// different backend (e.g. a restic or S3 target) swaps this builder without
/// touching the dump logic.
///
/// `auth` decides how the agent authenticates: production uses
/// [`PlanAuth::PerRunToken`] (B4); the agent's device id is referenced by
/// env-var name and resolved by the agent at run time.
pub fn upload_target_for(
    destination: &BackupDestination,
    auth: impl Into<PlanAuth>,
) -> UploadTarget {
    let auth = auth.into();
    UploadTarget {
        url: format!("{}/upload", destination.endpoint.trim_end_matches('/')),
        body: UploadBody::Multipart {
            file_field: "file".to_string(),
            fields: vec![FormField {
                name: "device_id".to_string(),
                value: "$AGENT_ID".to_string(),
            }],
        },
        auth: auth.auth(),
        headers: Vec::new(),
    }
}

/// URL of one stored file. The storage returns ids like
/// `<account>/<device>/archives/<name>`; the id is one path segment
/// (`/upload/files/{file_id}`), so it is percent-encoded (`/` -> `%2F`) -
/// a raw `/` would not reach the route.
pub fn storage_file_url(endpoint: &str, remote_file_id: &str) -> String {
    format!(
        "{}/upload/files/{}",
        endpoint.trim_end_matches('/'),
        urlencoding::encode(remote_file_id)
    )
}

/// The download leg (restore) for a stored file.
pub fn download_target_for(
    destination: &BackupDestination,
    remote_file_id: &str,
    auth: impl Into<PlanAuth>,
) -> DownloadTarget {
    let auth = auth.into();
    DownloadTarget {
        url: storage_file_url(&destination.endpoint, remote_file_id),
        auth: auth.auth(),
        headers: Vec::new(),
    }
}

/// Build the dump plan for a job + destination (pure).
pub fn dump_plan_for(
    job: &BackupJob,
    destination: &BackupDestination,
    auth: impl Into<PlanAuth>,
) -> Result<DumpPlan, String> {
    let spec = spec_for(job)?;
    build_dump_plan(&spec, upload_target_for(destination, auth))
}

/// Build the restore plan for a job + destination and a stored file id.
pub fn restore_plan_for(
    job: &BackupJob,
    destination: &BackupDestination,
    remote_file_id: &str,
    auth: impl Into<PlanAuth>,
) -> Result<RestorePlan, String> {
    let spec = spec_for(job)?;
    build_restore_plan(
        &spec,
        download_target_for(destination, remote_file_id, auth),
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

/// The run a `backup` dump command fills, `None` for a restore or a command
/// without a `run_id`. A restore leaves its run's status as it is.
pub fn dump_run_id(parameters: Option<&Value>) -> Option<i32> {
    let params = parameters?;
    if params.get("action").and_then(|v| v.as_str()) != Some("dump") {
        return None;
    }
    i32::try_from(params.get("run_id")?.as_i64()?).ok()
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

/// Header the storage keeps verbatim next to each stored file and returns
/// with its info; it never parses the value (an opaque, client-owned string).
pub const STORAGE_METADATA_HEADER: &str = "X-Syncopia-Metadata";
/// The storage refuses longer metadata values (printable ASCII only).
pub const STORAGE_METADATA_MAX_BYTES: usize = 8 * 1024;
/// Format of the metadata Stacker attaches to a backup archive.
pub const ARCHIVE_METADATA_SCHEMA: &str = "stacker.backup/v1";
/// Format of the metadata Stacker attaches to a project backup manifest.
pub const MANIFEST_METADATA_SCHEMA: &str = "stacker.project-backup-manifest/v1";

/// What an archive is, for the storage's metadata header. Identifiers only:
/// the storage keeps it unencrypted, so never a secret, an env value or file
/// contents.
pub fn archive_metadata(
    job: &BackupJob,
    run_id: i32,
    project_backup_run_id: Option<i32>,
    item: Option<&str>,
) -> Value {
    json!({
        "schema": ARCHIVE_METADATA_SCHEMA,
        "runId": run_id,
        "jobId": job.id,
        "projectId": job.project_id,
        "projectBackupRunId": project_backup_run_id,
        "item": item,
        "source": job.source,
        "target": job.target,
        "database": job.database,
    })
}

/// The header value for metadata: base64 of compact JSON (printable ASCII,
/// as the storage requires). Refuses a value the storage would refuse.
pub fn encode_storage_metadata(metadata: &Value) -> Result<String, String> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(metadata.to_string());
    if encoded.len() > STORAGE_METADATA_MAX_BYTES {
        return Err(format!(
            "storage metadata is {} bytes, the storage keeps at most {}",
            encoded.len(),
            STORAGE_METADATA_MAX_BYTES
        ));
    }
    Ok(encoded)
}

/// Attach the archive's metadata to a dump plan's upload. Best effort: a
/// value the storage would refuse is left out (the upload itself matters
/// more), with a warning.
pub fn with_archive_metadata(mut plan: DumpPlan, metadata: &Value) -> DumpPlan {
    match encode_storage_metadata(metadata) {
        Ok(value) => plan
            .upload
            .headers
            .push((STORAGE_METADATA_HEADER.to_string(), value)),
        Err(error) => tracing::warn!(%error, "archive metadata left out"),
    }
    plan
}

/// Create a pending run for `job` and queue the dump command to the agent on
/// `deployment_id`. Returns the run id and the queued command id.
pub async fn enqueue_backup_run(
    pool: &PgPool,
    deployment_id: i32,
    job: &BackupJob,
    destination: &BackupDestination,
    run_token: &str,
) -> Result<(i32, String), String> {
    let plan = dump_plan_for(job, destination, PlanAuth::PerRunToken)?;
    let run = db::backup::insert_run(pool, job.id, job.project_id).await?;
    let plan = with_archive_metadata(plan, &archive_metadata(job, run.id, None, None));
    let params = with_backup_token(dump_command_params(run.id, &plan), run_token);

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
    run_token: &str,
) -> Result<String, String> {
    let plan = restore_plan_for(job, destination, remote_file_id, PlanAuth::PerRunToken)?;
    let params = with_backup_token(restore_command_params(run_id, &plan), run_token);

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
    fn test_dump_plan_for_named_database_passes_it_as_env() {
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
                "-e",
                "BACKUP_DB=shop",
                "shop-postgres-1",
                "sh",
                "-c",
                r#"pg_dump -U "${POSTGRES_USER:-postgres}" -Fc "${BACKUP_DB:-${POSTGRES_DB:-${POSTGRES_USER:-postgres}}}""#,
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
    fn test_restore_plan_encodes_the_full_storage_file_id() {
        // The storage returns `<account>/<device>/archives/<name>`; it is one
        // path segment, so `/` must arrive as %2F.
        let plan = restore_plan_for(
            &job("postgres", "shop-postgres-1", Some("shop")),
            &destination(),
            "2/agent-1/archives/20261229T194341.221Z-ab57-f18f874d.bin",
            "https://login.example/token",
        )
        .unwrap();
        assert_eq!(
            plan.download.url,
            "https://backup.example/upload/files/2%2Fagent-1%2Farchives%2F20261229T194341.221Z-ab57-f18f874d.bin"
        );
    }

    #[test]
    fn test_storage_file_url_trims_the_endpoint_slash() {
        assert_eq!(
            storage_file_url("https://backup.example/", "a/b"),
            "https://backup.example/upload/files/a%2Fb"
        );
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
                "-e",
                "BACKUP_DB=shop",
                "shop-postgres-1",
                "sh",
                "-c",
                r#"pg_restore -U "${POSTGRES_USER:-postgres}" --clean --if-exists -d "${BACKUP_DB:-${POSTGRES_DB:-${POSTGRES_USER:-postgres}}}""#,
            ]
        );
    }

    #[test]
    fn test_unknown_source_is_rejected() {
        assert!(spec_for(&job("oracle", "x", None)).is_err());
    }

    #[test]
    fn test_dump_run_id_only_for_dumps() {
        let plan = build_dump_plan(
            &BackupSpec {
                source: DumpSource::Postgres,
                target: "db".to_string(),
                database: String::new(),
            },
            UploadTarget {
                url: "https://backup.example/upload".to_string(),
                body: UploadBody::Raw,
                auth: Auth::None,
                headers: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(dump_run_id(Some(&dump_command_params(42, &plan))), Some(42));
        assert_eq!(
            dump_run_id(Some(&json!({"action": "restore", "run_id": 42}))),
            None
        );
        assert_eq!(dump_run_id(Some(&json!({"action": "dump"}))), None);
        assert_eq!(dump_run_id(None), None);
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
    fn test_token_endpoint_requires_url_and_scope() {
        let aud = "openid urn:zitadel:iam:org:project:id:42:aud";
        assert_eq!(
            TokenEndpoint::from_values(Some("https://login/token".into()), Some(aud.into())),
            Ok(TokenEndpoint {
                url: "https://login/token".into(),
                scope: aud.into()
            })
        );
        assert!(TokenEndpoint::from_values(None, Some(aud.into()))
            .unwrap_err()
            .contains("BACKUP_TOKEN_URL"));
        assert!(
            TokenEndpoint::from_values(Some("https://login/token".into()), Some("  ".into()))
                .unwrap_err()
                .contains("BACKUP_TOKEN_SCOPE")
        );
    }

    #[test]
    fn test_upload_and_download_use_the_configured_scope() {
        let token = TokenEndpoint {
            url: "https://login/token".into(),
            scope: "openid urn:zitadel:iam:org:project:id:42:aud".into(),
        };
        let scope_of = |auth: &Auth| match auth {
            Auth::ClientCredentials { scope, .. } => scope.clone(),
            _ => panic!("expected client_credentials"),
        };
        let upload = upload_target_for(&destination(), &token);
        assert_eq!(
            scope_of(&upload.auth).as_deref(),
            Some(token.scope.as_str())
        );
        let download = download_target_for(&destination(), "f-1", &token);
        assert_eq!(
            scope_of(&download.auth).as_deref(),
            Some(token.scope.as_str())
        );
    }

    #[test]
    fn test_per_run_token_plan_uses_bearer_from_backup_token_env() {
        let job = job("postgres", "shop-postgres-1", Some("shop"));
        let dump = dump_plan_for(&job, &destination(), PlanAuth::PerRunToken).unwrap();
        assert_eq!(
            dump.upload.auth,
            Auth::Bearer {
                token_env: "BACKUP_TOKEN".to_string()
            }
        );
        let restore = restore_plan_for(&job, &destination(), "f-1", PlanAuth::PerRunToken).unwrap();
        assert_eq!(
            restore.download.auth,
            Auth::Bearer {
                token_env: "BACKUP_TOKEN".to_string()
            }
        );
        // The plan itself never carries a credential.
        let serialized = serde_json::to_string(&dump).unwrap();
        assert!(!serialized.contains("BACKUP_CLIENT_SECRET"));
    }

    #[test]
    fn test_backup_token_rides_next_to_the_plan_and_is_masked_in_views() {
        let job = job("postgres", "shop-postgres-1", Some("shop"));
        let plan = dump_plan_for(&job, &destination(), PlanAuth::PerRunToken).unwrap();
        let params = with_backup_token(dump_command_params(42, &plan), "eyJ-run-token");
        assert_eq!(params["backup_token"], "eyJ-run-token");
        assert_eq!(params["run_id"], 42);
        assert!(!params["plan"].to_string().contains("eyJ-run-token"));

        let view = crate::models::Command::new(
            "cmd-1".to_string(),
            "hash".to_string(),
            "backup".to_string(),
            "user".to_string(),
        )
        .with_parameters(params)
        .redacted_for_view()
        .parameters
        .expect("parameters");
        assert_ne!(view["backup_token"], "eyJ-run-token");
        assert!(!view.to_string().contains("eyJ-run-token"));
    }

    #[test]
    fn test_backup_token_is_a_scrubbed_secret_parameter() {
        assert!(crate::db::command::SECRET_PARAMETER_KEYS.contains(&BACKUP_TOKEN_PARAM));
    }

    #[test]
    fn test_backup_report_without_run_id_is_ignored() {
        let params = json!({"action": "restore"});
        assert_eq!(backup_report(Some(&params), true, None), None);
        assert_eq!(backup_report(None, true, None), None);
    }

    fn decode(value: &str) -> Value {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value)
            .expect("base64");
        serde_json::from_slice(&bytes).expect("json")
    }

    #[test]
    fn test_archive_metadata_names_the_run_and_item_and_nothing_else() {
        let meta = archive_metadata(
            &job("postgres", "shop-db-1", Some("shop")),
            41,
            Some(9),
            Some("db:db"),
        );
        assert_eq!(meta["schema"], ARCHIVE_METADATA_SCHEMA);
        assert_eq!(meta["runId"], 41);
        assert_eq!(meta["jobId"], 7);
        assert_eq!(meta["projectBackupRunId"], 9);
        assert_eq!(meta["item"], "db:db");
        assert_eq!(meta["target"], "shop-db-1");
        let keys: Vec<_> = meta.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys.len(),
            9,
            "identifiers only; a new field needs a look at what it leaks: {keys:?}"
        );
    }

    #[test]
    fn test_the_dump_upload_carries_the_metadata_as_printable_base64() {
        let job = job("volume", "shop_uploads", None);
        let plan = dump_plan_for(&job, &destination(), PlanAuth::PerRunToken).unwrap();
        let plan = with_archive_metadata(plan, &archive_metadata(&job, 41, None, None));
        let (name, value) = plan.upload.headers.last().expect("metadata header");
        assert_eq!(name, STORAGE_METADATA_HEADER);
        // The storage keeps printable ASCII only; the agent expands `$VAR`.
        assert!(value.bytes().all(|b| (0x20..=0x7e).contains(&b)));
        assert!(!value.contains('$'));
        assert_eq!(decode(value)["source"], "volume");
        assert_eq!(decode(value)["projectBackupRunId"], Value::Null);
    }

    #[test]
    fn test_metadata_the_storage_would_refuse_is_left_out() {
        let big = json!({ "x": "a".repeat(STORAGE_METADATA_MAX_BYTES) });
        assert!(encode_storage_metadata(&big).is_err());
        let job = job("volume", "shop_uploads", None);
        let plan = dump_plan_for(&job, &destination(), PlanAuth::PerRunToken).unwrap();
        let before = plan.upload.headers.len();
        let plan = with_archive_metadata(plan, &big);
        assert_eq!(
            plan.upload.headers.len(),
            before,
            "the upload goes without it"
        );
    }
}
