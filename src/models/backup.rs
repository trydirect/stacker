use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Where backups are stored. Credentials (device secret, per-run token) live
/// only in Vault under `vault_path` — never here, never serialized out.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct BackupDestination {
    pub id: i32,
    pub user_id: String,
    pub name: String,
    /// Upload endpoint of the storage backend (masked in API responses).
    pub endpoint: String,
    /// Vault path holding the device credentials for this destination.
    pub vault_path: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A scheduled backup: what to dump, where to send it, and how long to keep it.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct BackupJob {
    pub id: i32,
    pub user_id: String,
    pub project_id: i32,
    pub destination_id: i32,
    pub name: String,
    /// Dump source: `postgres` | `mysql` | `mongo` | `volume`.
    pub source: String,
    /// Container name for database sources; volume name for `volume`.
    pub target: String,
    /// Database name (postgres/mysql); empty uses the engine default.
    pub database: Option<String>,
    /// Cron expression for the schedule.
    pub schedule: String,
    pub retention_daily: i32,
    pub retention_weekly: i32,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One backup attempt for a job.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct BackupRun {
    pub id: i32,
    pub job_id: i32,
    pub project_id: i32,
    /// `pending` | `running` | `uploaded` | `failed` | `pruned` | `restored`.
    pub status: String,
    pub size_bytes: Option<i64>,
    pub checksum: Option<String>,
    /// File id in the storage backend (used for restore and retention).
    pub remote_file_id: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// A whole-stack backup: a set of item jobs (`backup_job.project_backup_id`), run and
/// pruned together on the stack's schedule.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ProjectBackup {
    pub id: i32,
    pub user_id: String,
    pub project_id: i32,
    pub destination_id: i32,
    pub name: String,
    pub schedule: String,
    pub retention_daily: i32,
    pub retention_weekly: i32,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One run of a stack: its manifest and the aggregate status of its item
/// runs (`backup_run.project_backup_run_id`).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ProjectBackupRun {
    pub id: i32,
    pub project_backup_id: i32,
    pub project_id: i32,
    /// `running` | `completed` | `partial` | `failed` | `pruned`.
    pub status: String,
    pub manifest: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// The manifest's file in the backup storage, once uploaded.
    pub manifest_file_id: Option<String>,
}

/// An item job of a stack with its layout id.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ProjectBackupItemJob {
    pub id: i32,
    pub item: Option<String>,
    pub source: String,
    pub target: String,
    pub database: Option<String>,
}
