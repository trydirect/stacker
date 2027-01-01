//! Pure backup logic for TryDirect Stacker (WS-1).
//!
//! Plan: config/PLAN-backups.md. Contract:
//! config/shared-fixtures/api-contracts/backups-storage.json.
//!
//! The dump and restore legs run on the target server through the agent
//! command queue. This crate turns a backup spec into a typed execution plan:
//! a process `argv` plus an [`UploadTarget`]/[`DownloadTarget`] that
//! *describes the storage protocol* (body encoding + auth + headers). The
//! agent interprets the plan: it runs the process and streams the archive to
//! the backend with its native HTTP client. Nothing vendor-specific is
//! hardcoded — the protocol is data, so the backend is pluggable (a REST
//! backup-storage service today, a restic or S3 target tomorrow).
//!
//! Secrets never appear in a plan: auth references environment-variable
//! *names* (e.g. `BACKUP_TOKEN`, `AGENT_ID`, client-secret env vars), and the
//! agent resolves them at run time.

use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};

pub mod stack;

/// Where the dump comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DumpSource {
    Postgres,
    Mysql,
    Mongo,
    Volume,
    /// Files of a directory on the host (the stack's project directory),
    /// without `.env` files: secrets come back from Vault on deploy.
    #[serde(rename = "project_files")]
    ProjectFiles,
    /// A local docker image (`docker save` / `docker load`), for images that
    /// exist only on the server.
    Image,
}

impl DumpSource {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "postgres" => Ok(Self::Postgres),
            "mysql" => Ok(Self::Mysql),
            "mongo" => Ok(Self::Mongo),
            "volume" => Ok(Self::Volume),
            "project_files" => Ok(Self::ProjectFiles),
            "image" => Ok(Self::Image),
            other => Err(format!("unsupported backup source: {}", other)),
        }
    }
}

/// How the archive is encoded into the upload request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UploadBody {
    /// The archive stream is the request body.
    Raw,
    /// `multipart/form-data`: the archive rides in `file_field`, plus literal
    /// form fields (values may reference environment variables).
    Multipart {
        file_field: String,
        fields: Vec<FormField>,
    },
}

/// A literal form field; `value` may reference an env var (`$AGENT_ID`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

/// How a request is authenticated. Every credential is referenced by env-var
/// name — never carried as a value in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Auth {
    /// No authentication.
    None,
    /// `Authorization: Bearer <token>`; the token is read from `token_env`.
    Bearer { token_env: String },
    /// OAuth2 client_credentials: POST `token_url` → `access_token` → Bearer.
    /// Suits service accounts (e.g. ZITADEL). Client id/secret come from env.
    ClientCredentials {
        token_url: String,
        client_id_env: String,
        client_secret_env: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    /// HTTP Basic; credentials come from env.
    Basic {
        username_env: String,
        password_env: String,
    },
}

/// The upload leg of a storage backend: where to POST the archive and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadTarget {
    /// Full upload URL.
    pub url: String,
    pub body: UploadBody,
    pub auth: Auth,
    /// Extra headers; values may reference env vars.
    pub headers: Vec<(String, String)>,
}

/// The download leg (restore): where to GET a stored archive and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadTarget {
    /// Full file URL (the caller embeds the remote file id).
    pub url: String,
    pub auth: Auth,
    pub headers: Vec<(String, String)>,
}

/// What to dump (the storage protocol is supplied separately).
#[derive(Debug, Clone)]
pub struct BackupSpec {
    pub source: DumpSource,
    /// Container name for database sources; volume name for `Volume`;
    /// absolute host directory for `ProjectFiles`; image reference for
    /// `Image`.
    pub target: String,
    /// Database name (postgres/mysql/mongo; ignored for `Volume`); empty uses
    /// the engine default: postgres `$POSTGRES_DB`, mysql and mongo every
    /// database.
    pub database: String,
}

/// Typed execution plan for a dump: run `argv`, stream stdout to `upload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpPlan {
    pub argv: Vec<String>,
    pub upload: UploadTarget,
}

/// Typed execution plan for a restore: stream `download` into stdin of `argv`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePlan {
    pub argv: Vec<String>,
    pub download: DownloadTarget,
}

/// Check a job's target for its source before the job is stored, with the
/// same rules the plans apply at run time.
pub fn validate_target(source: DumpSource, target: &str) -> Result<(), String> {
    validate_spec(&BackupSpec {
        source,
        target: target.to_string(),
        database: String::new(),
    })
}

fn validate_spec(spec: &BackupSpec) -> Result<(), String> {
    if spec.target.trim().is_empty() {
        return Err("backup target must not be empty".to_string());
    }
    // The target is a positional argv element of `docker exec` / `docker run
    // -v`; one starting with `-` would be read as a docker flag
    // (`--privileged`, `-u root`, ...). Container and volume names never start
    // with `-`.
    if spec.target.starts_with('-') {
        return Err("backup target must not start with '-'".to_string());
    }
    match spec.source {
        DumpSource::ProjectFiles => validate_host_dir(&spec.target),
        DumpSource::Volume => validate_volume_name(&spec.target),
        DumpSource::Image => validate_image_ref(&spec.target),
        _ => Ok(()),
    }
}

/// A `ProjectFiles` target: an absolute, plain host directory. It is bind
/// mounted into a helper container, so `..`, `.` components, the root
/// directory and a `:` (which would split the `-v` spec) are refused.
fn validate_host_dir(dir: &str) -> Result<(), String> {
    if !dir.starts_with('/') {
        return Err("project files target must be an absolute directory".to_string());
    }
    if dir.contains(':') || dir.contains(',') || dir.chars().any(char::is_control) {
        return Err(
            "project files target must not contain ':', ',' or control characters".to_string(),
        );
    }
    let parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err("project files target must not be the root directory".to_string());
    }
    if parts.iter().any(|p| *p == "." || *p == "..") {
        return Err("project files target must not contain '.' or '..'".to_string());
    }
    Ok(())
}

/// An `Image` target: a docker image reference (`name[:tag][@digest]`).
fn validate_image_ref(reference: &str) -> Result<(), String> {
    let ok = reference
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '@'));
    if !ok {
        return Err("image target must be a docker image reference".to_string());
    }
    Ok(())
}

/// A `Volume` target: a docker volume name (`[A-Za-z0-9][A-Za-z0-9_.-]*`).
/// It is the source of a `-v <name>:/data` spec, so a `:` or `/` would turn
/// it into another mount.
fn validate_volume_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !first_ok || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
        return Err("volume target must be a docker volume name".to_string());
    }
    Ok(())
}

/// A volume dump refuses an empty volume: `docker run -v <name>:/data` creates
/// a volume that does not exist, so a wrong name would otherwise "succeed"
/// with an empty archive.
const VOLUME_DUMP_SCRIPT: &str = concat!(
    r#"[ -n "$(ls -A /data)" ] || "#,
    r#"{ echo "backup: the volume is empty or does not exist" >&2; exit 3; }; "#,
    r#"exec tar -C /data -cf - ."#
);

/// `.env` files stay out of a project files archive: runtime env is rendered
/// from Vault on deploy, and a backup must not copy secrets off the server.
const PROJECT_FILES_EXCLUDES: [&str; 2] = [".env", ".env.*"];

/// `--mount type=bind` fails on a directory that does not exist, where `-v`
/// would create it (empty, owned by root) and back up nothing.
fn project_files_dump_argv(dir: &str) -> Vec<String> {
    let mut argv: Vec<String> = ["docker", "run", "--rm", "--mount"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    argv.push(format!("type=bind,src={dir},dst=/data,readonly"));
    argv.extend(
        ["alpine", "tar", "-C", "/data"]
            .iter()
            .map(|s| s.to_string()),
    );
    for pattern in PROJECT_FILES_EXCLUDES {
        argv.push(format!("--exclude={pattern}"));
    }
    argv.extend(["-cf", "-", "."].iter().map(|s| s.to_string()));
    argv
}

fn project_files_restore_argv(dir: &str) -> Vec<String> {
    let mut argv: Vec<String> = ["docker", "run", "--rm", "-i", "--mount"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    argv.push(format!("type=bind,src={dir},dst=/data"));
    argv.extend(
        ["alpine", "tar", "-C", "/data", "-xf", "-"]
            .iter()
            .map(|s| s.to_string()),
    );
    argv
}

fn validate_headers(headers: &[(String, String)]) -> Result<(), String> {
    for (name, value) in headers {
        if name.trim().is_empty() {
            return Err("header name must not be empty".to_string());
        }
        // Reject CR/LF so a configured value cannot inject extra headers.
        if name.contains('\r')
            || name.contains('\n')
            || value.contains('\r')
            || value.contains('\n')
        {
            return Err("header must not contain CR or LF".to_string());
        }
    }
    Ok(())
}

/// In-container script form: when the engine default database or a password
/// from the container environment is needed, the command runs through
/// `sh -c` inside the target container. The script is passed as a single argv
/// element — there is no host shell, so no escaping is involved. With
/// `interactive`, stdin is attached (restore leg).
fn container_script(target: &str, script: &str, interactive: bool) -> Vec<String> {
    let mut argv = vec!["docker".to_string(), "exec".to_string()];
    if interactive {
        argv.push("-i".to_string());
    }
    argv.push(target.to_string());
    argv.extend(["sh".to_string(), "-c".to_string(), script.to_string()]);
    argv
}

/// Postgres runs through an in-container script so it can authenticate as
/// the image's superuser: `docker exec` runs as the OS user `root`, and the
/// official image has no `root` role, so a bare `pg_dump` fails with
/// `role "root" does not exist`. `-U` takes `$POSTGRES_USER` (image default
/// `postgres`). The job's database, when set, is passed as the `BACKUP_DB`
/// environment variable of the exec, never spliced into the script; else
/// `$POSTGRES_DB` (image default: the user name).
const PG_USER: &str = r#""${POSTGRES_USER:-postgres}""#;
const PG_DATABASE: &str = r#""${BACKUP_DB:-${POSTGRES_DB:-${POSTGRES_USER:-postgres}}}""#;

/// MySQL: the image's root password (`$MYSQL_ROOT_PASSWORD`). A job with a
/// database dumps only it (`--databases`, so the dump recreates and selects
/// it on restore); without one, every database.
fn mysql_dump_script() -> String {
    concat!(
        r#"if [ -n "$BACKUP_DB" ]; then set -- --databases "$BACKUP_DB"; "#,
        r#"else set -- --all-databases; fi; "#,
        r#"exec mysqldump -uroot -p"$MYSQL_ROOT_PASSWORD" "$@""#
    )
    .to_string()
}

/// MongoDB: the official image enables auth when
/// `MONGO_INITDB_ROOT_USERNAME` is set, and a bare `mongodump` then fails with
/// `listDatabases requires authentication`; authenticate as that root user
/// when it is set. A job with a database dumps only it (`--db`).
const MONGO_AUTH: &str = concat!(
    r#"set --; if [ -n "$MONGO_INITDB_ROOT_USERNAME" ]; then "#,
    r#"set -- -u "$MONGO_INITDB_ROOT_USERNAME" -p "$MONGO_INITDB_ROOT_PASSWORD" "#,
    r#"--authenticationDatabase admin; fi; "#
);

fn mongo_dump_script() -> String {
    format!(
        r#"{MONGO_AUTH}if [ -n "$BACKUP_DB" ]; then set -- "$@" --db "$BACKUP_DB"; fi; exec mongodump --archive --quiet "$@""#
    )
}

fn mongo_restore_script() -> String {
    format!(r#"{MONGO_AUTH}exec mongorestore --archive --quiet --drop "$@""#)
}

/// `docker exec [-i] [-e BACKUP_DB=<database>] <target> sh -c <script>`. The
/// job's database travels as an environment variable of the exec, never
/// spliced into the script.
fn db_script(spec: &BackupSpec, script: &str, interactive: bool) -> Vec<String> {
    let mut argv = vec!["docker".to_string(), "exec".to_string()];
    if interactive {
        argv.push("-i".to_string());
    }
    if !spec.database.is_empty() {
        argv.push("-e".to_string());
        argv.push(format!("BACKUP_DB={}", spec.database));
    }
    argv.push(spec.target.clone());
    argv.extend(["sh".to_string(), "-c".to_string(), script.to_string()]);
    argv
}

fn pg_dump_script() -> String {
    format!("pg_dump -U {PG_USER} -Fc {PG_DATABASE}")
}

fn pg_restore_script() -> String {
    format!("pg_restore -U {PG_USER} --clean --if-exists -d {PG_DATABASE}")
}

fn dump_argv(spec: &BackupSpec) -> Result<Vec<String>, String> {
    validate_spec(spec)?;
    Ok(match spec.source {
        DumpSource::Postgres => db_script(spec, &pg_dump_script(), false),
        DumpSource::Mysql => db_script(spec, &mysql_dump_script(), false),
        DumpSource::Mongo => db_script(spec, &mongo_dump_script(), false),
        DumpSource::Volume => vec![
            "docker".to_string(),
            "run".to_string(),
            "--rm".to_string(),
            "-v".to_string(),
            format!("{}:/data:ro", spec.target),
            "alpine".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            VOLUME_DUMP_SCRIPT.to_string(),
        ],
        DumpSource::ProjectFiles => project_files_dump_argv(&spec.target),
        DumpSource::Image => vec![
            "docker".to_string(),
            "save".to_string(),
            spec.target.clone(),
        ],
    })
}

fn restore_argv(spec: &BackupSpec) -> Result<Vec<String>, String> {
    validate_spec(spec)?;
    Ok(match spec.source {
        DumpSource::Postgres => db_script(spec, &pg_restore_script(), true),
        DumpSource::Mysql => container_script(
            &spec.target,
            r#"mysql -uroot -p"$MYSQL_ROOT_PASSWORD""#,
            true,
        ),
        DumpSource::Mongo => db_script(spec, &mongo_restore_script(), true),
        DumpSource::Volume => vec![
            "docker".to_string(),
            "run".to_string(),
            "--rm".to_string(),
            "-i".to_string(),
            "-v".to_string(),
            format!("{}:/data", spec.target),
            "alpine".to_string(),
            "tar".to_string(),
            "-C".to_string(),
            "/data".to_string(),
            "-xf".to_string(),
            "-".to_string(),
        ],
        DumpSource::ProjectFiles => project_files_restore_argv(&spec.target),
        // The archive names its own image and tags.
        DumpSource::Image => vec!["docker".to_string(), "load".to_string()],
    })
}

/// Build the dump plan: run `argv`, stream its stdout to `upload`.
pub fn build_dump_plan(spec: &BackupSpec, upload: UploadTarget) -> Result<DumpPlan, String> {
    if upload.url.trim().is_empty() {
        return Err("upload url must not be empty".to_string());
    }
    validate_headers(&upload.headers)?;
    if let UploadBody::Multipart { fields, .. } = &upload.body {
        for field in fields {
            if field.name.trim().is_empty() {
                return Err("multipart field name must not be empty".to_string());
            }
        }
    }
    Ok(DumpPlan {
        argv: dump_argv(spec)?,
        upload,
    })
}

/// Build the restore plan: stream `download` into stdin of `argv`.
pub fn build_restore_plan(
    spec: &BackupSpec,
    download: DownloadTarget,
) -> Result<RestorePlan, String> {
    if download.url.trim().is_empty() {
        return Err("download url must not be empty".to_string());
    }
    validate_headers(&download.headers)?;
    Ok(RestorePlan {
        argv: restore_argv(spec)?,
        download,
    })
}

/// Retention decision (B2): keep the newest `daily` runs of distinct days
/// plus the newest run of each of the newest `weekly` distinct ISO weeks.
/// Everything else is pruned. Newest-first; ties break by run id.
pub fn runs_to_prune<T: RetentionRun>(runs: &[T], daily: usize, weekly: usize) -> Vec<T::Id> {
    let mut sorted: Vec<&T> = runs.iter().collect();
    sorted.sort_by(|a, b| {
        b.finished_at()
            .cmp(&a.finished_at())
            .then(b.key().cmp(&a.key()))
    });

    let mut keep: Vec<bool> = vec![false; sorted.len()];
    let mut days_kept = 0usize;
    let mut weeks_kept = 0usize;
    let mut last_day: Option<(i32, u32)> = None;
    let mut last_week: Option<(i32, u32)> = None;

    for (index, run) in sorted.iter().enumerate() {
        let at = run.finished_at();
        let day = (at.year(), at.ordinal());
        let week = (at.iso_week().year(), at.iso_week().week());

        if last_day != Some(day) && days_kept < daily {
            keep[index] = true;
            days_kept += 1;
            last_day = Some(day);
        }
        if last_week != Some(week) && weeks_kept < weekly {
            keep[index] = true;
            weeks_kept += 1;
            last_week = Some(week);
        }
    }

    sorted
        .iter()
        .zip(keep)
        .filter(|(_, keep)| !keep)
        .map(|(run, _)| run.id())
        .collect()
}

/// Minimal surface `runs_to_prune` needs from a backup run.
pub trait RetentionRun {
    type Id: Copy;
    fn id(&self) -> Self::Id;
    fn finished_at(&self) -> DateTime<Utc>;
    /// Tie-breaker (newest first); the run id is fine.
    fn key(&self) -> i64;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    #[derive(Clone)]
    struct Run {
        id: i32,
        at: DateTime<Utc>,
    }

    impl RetentionRun for Run {
        type Id = i32;
        fn id(&self) -> i32 {
            self.id
        }
        fn finished_at(&self) -> DateTime<Utc> {
            self.at
        }
        fn key(&self) -> i64 {
            i64::from(self.id)
        }
    }

    fn daily_runs(count: i64) -> Vec<Run> {
        let start = Utc.with_ymd_and_hms(2026, 11, 1, 3, 0, 0).unwrap();
        (0..count)
            .map(|i| Run {
                id: i as i32,
                at: start + Duration::days(i),
            })
            .collect()
    }

    fn spec(source: DumpSource, target: &str, database: &str) -> BackupSpec {
        BackupSpec {
            source,
            target: target.to_string(),
            database: database.to_string(),
        }
    }

    fn raw_upload() -> UploadTarget {
        UploadTarget {
            url: "https://backup.example/upload".to_string(),
            body: UploadBody::Raw,
            auth: Auth::Bearer {
                token_env: "BACKUP_TOKEN".to_string(),
            },
            headers: Vec::new(),
        }
    }

    #[test]
    fn test_dump_plan_postgres_named_database_passes_it_as_env() {
        let plan = build_dump_plan(
            &spec(DumpSource::Postgres, "shop-postgres-1", "shop"),
            raw_upload(),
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
    fn test_dump_plan_postgres_default_database_uses_container_env() {
        let plan = build_dump_plan(
            &spec(DumpSource::Postgres, "shop-postgres-1", ""),
            raw_upload(),
        )
        .unwrap();
        assert_eq!(plan.argv[3], "sh");
        assert_eq!(
            plan.argv[5],
            r#"pg_dump -U "${POSTGRES_USER:-postgres}" -Fc "${BACKUP_DB:-${POSTGRES_DB:-${POSTGRES_USER:-postgres}}}""#
        );
        assert!(!plan.argv.iter().any(|a| a.starts_with("BACKUP_DB=")));
    }

    #[test]
    fn test_multipart_upload_describes_syncopia_protocol() {
        // The pluggable protocol: multipart body, ZITADEL-style client_credentials
        // auth, and a device-id form field referencing the agent env.
        let upload = UploadTarget {
            url: "https://backup.example/upload".to_string(),
            body: UploadBody::Multipart {
                file_field: "file".to_string(),
                fields: vec![FormField {
                    name: "device_id".to_string(),
                    value: "$AGENT_ID".to_string(),
                }],
            },
            auth: Auth::ClientCredentials {
                token_url: "https://login.example/oauth/v2/token".to_string(),
                client_id_env: "BACKUP_CLIENT_ID".to_string(),
                client_secret_env: "BACKUP_CLIENT_SECRET".to_string(),
                scope: Some("openid".to_string()),
            },
            headers: vec![(
                "X-Backup-Filename".to_string(),
                "$BACKUP_FILENAME".to_string(),
            )],
        };
        let plan = build_dump_plan(&spec(DumpSource::Mongo, "shop-mongo-1", ""), upload).unwrap();

        // The plan is pure data: it describes the protocol, carries no secret.
        let serialized = serde_json::to_string(&plan).unwrap();
        assert!(serialized.contains("client_credentials"));
        assert!(serialized.contains("multipart"));
        assert!(serialized.contains("$AGENT_ID"));
        assert!(!serialized.contains("secret-value"));

        match &plan.upload.body {
            UploadBody::Multipart { file_field, fields } => {
                assert_eq!(file_field, "file");
                assert_eq!(fields[0].value, "$AGENT_ID");
            }
            _ => panic!("expected multipart"),
        }
    }

    #[test]
    fn test_header_with_crlf_is_rejected() {
        let mut upload = raw_upload();
        upload
            .headers
            .push(("X-Bad".to_string(), "value\r\nInjected: 1".to_string()));
        assert!(build_dump_plan(&spec(DumpSource::Postgres, "db", "x"), upload).is_err());
    }

    #[test]
    fn test_dump_plan_rejects_empty_target_and_url() {
        assert!(build_dump_plan(&spec(DumpSource::Postgres, "  ", ""), raw_upload()).is_err());
        let mut upload = raw_upload();
        upload.url = "  ".to_string();
        assert!(build_dump_plan(&spec(DumpSource::Postgres, "db", "x"), upload).is_err());
    }

    #[test]
    fn test_restore_plan_targets_file_and_service() {
        let download = DownloadTarget {
            url: "https://backup.example/upload/files/f-1".to_string(),
            auth: Auth::Bearer {
                token_env: "BACKUP_TOKEN".to_string(),
            },
            headers: Vec::new(),
        };
        let plan = build_restore_plan(
            &spec(DumpSource::Postgres, "shop-postgres-1", "shop"),
            download,
        )
        .unwrap();
        assert_eq!(plan.download.url, "https://backup.example/upload/files/f-1");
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
    fn test_volume_target_must_be_a_volume_name_and_empty_fails() {
        for bad in ["a:b", "a/b", "_x", ".x", "a b"] {
            assert!(
                build_dump_plan(&spec(DumpSource::Volume, bad, ""), raw_upload()).is_err(),
                "{bad} must be rejected"
            );
        }
        let plan = build_dump_plan(
            &spec(DumpSource::Volume, "project_data.v1", ""),
            raw_upload(),
        )
        .unwrap();
        assert_eq!(plan.argv.last().unwrap(), VOLUME_DUMP_SCRIPT);
        assert!(VOLUME_DUMP_SCRIPT.contains("exit 3"));
    }

    #[test]
    fn test_new_sources_parse_by_their_job_names() {
        assert_eq!(
            DumpSource::parse("project_files").unwrap(),
            DumpSource::ProjectFiles
        );
        assert_eq!(DumpSource::parse("image").unwrap(), DumpSource::Image);
        assert_eq!(
            serde_json::to_value(DumpSource::ProjectFiles).unwrap(),
            "project_files"
        );
    }

    #[test]
    fn test_project_files_plan_excludes_env_files_and_mounts_read_only() {
        let plan = build_dump_plan(
            &spec(DumpSource::ProjectFiles, "/home/trydirect/project", ""),
            raw_upload(),
        )
        .unwrap();
        assert!(plan
            .argv
            .contains(&"type=bind,src=/home/trydirect/project,dst=/data,readonly".to_string()));
        assert!(plan.argv.contains(&"--exclude=.env".to_string()));
        assert!(plan.argv.contains(&"--exclude=.env.*".to_string()));
        let restore = build_restore_plan(
            &spec(DumpSource::ProjectFiles, "/home/trydirect/project", ""),
            DownloadTarget {
                url: "https://backup.example/f".to_string(),
                auth: Auth::None,
                headers: Vec::new(),
            },
        )
        .unwrap();
        assert!(restore
            .argv
            .contains(&"type=bind,src=/home/trydirect/project,dst=/data".to_string()));
    }

    #[test]
    fn test_project_files_target_must_be_a_plain_absolute_dir() {
        for bad in [
            "home/trydirect/project",
            "/",
            "//",
            "/home/../etc",
            "/home/./x",
            "/data:/etc",
            "/a,b",
        ] {
            assert!(
                build_dump_plan(&spec(DumpSource::ProjectFiles, bad, ""), raw_upload()).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn test_image_plan_saves_and_loads_the_reference() {
        let plan = build_dump_plan(
            &spec(
                DumpSource::Image,
                "registry.example/shop/api:1.2@sha256:ab12",
                "",
            ),
            raw_upload(),
        )
        .unwrap();
        assert_eq!(
            plan.argv,
            vec![
                "docker",
                "save",
                "registry.example/shop/api:1.2@sha256:ab12"
            ]
        );
        for bad in ["shop api", "shop;rm", "shop$(x)"] {
            assert!(build_dump_plan(&spec(DumpSource::Image, bad, ""), raw_upload()).is_err());
        }
        let restore = build_restore_plan(
            &spec(DumpSource::Image, "shop/api:1.2", ""),
            DownloadTarget {
                url: "https://backup.example/f".to_string(),
                auth: Auth::None,
                headers: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(restore.argv, vec!["docker", "load"]);
    }

    #[test]
    fn test_target_starting_with_a_dash_is_rejected() {
        let download = || DownloadTarget {
            url: "https://backup.example/f".to_string(),
            auth: Auth::None,
            headers: Vec::new(),
        };
        for source in [
            DumpSource::Postgres,
            DumpSource::Mysql,
            DumpSource::Mongo,
            DumpSource::Volume,
        ] {
            for target in ["--privileged", "-u"] {
                assert!(build_dump_plan(&spec(source, target, ""), raw_upload()).is_err());
                assert!(build_restore_plan(&spec(source, target, ""), download()).is_err());
            }
            assert!(build_dump_plan(&spec(source, "shop-db-1", ""), raw_upload()).is_ok());
        }
    }

    #[test]
    fn test_mysql_and_mongo_database_name_never_enters_the_script() {
        let evil = r#"x"; rm -f /tmp/y; echo ""#;
        for (source, script) in [
            (DumpSource::Mysql, mysql_dump_script()),
            (DumpSource::Mongo, mongo_dump_script()),
        ] {
            let plan = build_dump_plan(&spec(source, "db-1", evil), raw_upload()).unwrap();
            assert_eq!(
                plan.argv,
                vec![
                    "docker",
                    "exec",
                    "-e",
                    &format!("BACKUP_DB={evil}"),
                    "db-1",
                    "sh",
                    "-c",
                    &script
                ]
            );
            assert!(!script.contains("rm -f"));
        }
    }

    #[test]
    fn test_mysql_and_mongo_without_database_pass_no_backup_db() {
        for source in [DumpSource::Mysql, DumpSource::Mongo] {
            let plan = build_dump_plan(&spec(source, "db-1", ""), raw_upload()).unwrap();
            assert!(!plan.argv.iter().any(|a| a.starts_with("BACKUP_DB")));
        }
        assert!(mysql_dump_script().contains("--all-databases"));
    }

    #[test]
    fn test_mongo_authenticates_as_the_image_root_user() {
        for script in [mongo_dump_script(), mongo_restore_script()] {
            assert!(script.contains(r#"-u "$MONGO_INITDB_ROOT_USERNAME""#));
            assert!(script.contains("--authenticationDatabase admin"));
        }
        let plan = build_restore_plan(
            &spec(DumpSource::Mongo, "db-1", ""),
            DownloadTarget {
                url: "https://backup.example/f".to_string(),
                auth: Auth::None,
                headers: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(plan.argv[..4], ["docker", "exec", "-i", "db-1"]);
    }

    #[test]
    fn test_postgres_database_name_never_enters_the_script() {
        let plan = build_dump_plan(
            &spec(DumpSource::Postgres, "db-1", r#"x"; rm -f /tmp/y; echo ""#),
            raw_upload(),
        )
        .unwrap();
        assert_eq!(plan.argv[3], r#"BACKUP_DB=x"; rm -f /tmp/y; echo ""#);
        assert_eq!(plan.argv[7], pg_dump_script());
    }

    #[test]
    fn test_restore_plan_rejects_empty_download_url() {
        let download = DownloadTarget {
            url: " ".to_string(),
            auth: Auth::None,
            headers: Vec::new(),
        };
        assert!(
            build_restore_plan(&spec(DumpSource::Mysql, "shop-mysql-1", ""), download).is_err()
        );
    }

    #[test]
    fn test_retention_keeps_recent_days() {
        let runs = daily_runs(5);
        assert!(runs_to_prune(&runs, 7, 4).is_empty());
    }

    #[test]
    fn test_retention_prunes_old_runs() {
        let runs = daily_runs(30);
        let pruned = runs_to_prune(&runs, 7, 4);
        for id in 23..30 {
            assert!(!pruned.contains(&id), "run {} must stay", id);
        }
        for id in 0..3 {
            assert!(pruned.contains(&id), "run {} must be pruned", id);
        }
        let kept = 30 - pruned.len();
        assert!((7..=11).contains(&kept), "kept {} runs", kept);
    }

    #[test]
    fn test_retention_zero_budgets_prunes_everything() {
        let runs = daily_runs(3);
        assert_eq!(runs_to_prune(&runs, 0, 0).len(), 3);
    }

    #[test]
    fn test_retention_empty() {
        assert!(runs_to_prune::<Run>(&[], 7, 4).is_empty());
    }
}
