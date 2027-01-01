//! `stacker backup` CLI (WS-1 1.5): destinations, jobs, runs and restores.
//!
//! `destination add|delete` and `job add|show|update|enable|disable|delete`
//! wrap the owner-gated REST API (`/api/v1/backups/*`). `job add` takes the
//! project from the current deployment lock and, with `--service`, resolves
//! the container name from the agent the same way `stacker agent status`
//! matches containers to services.

use crate::cli::error::CliError;
use crate::cli::stacker_client::StackerClient;
use crate::console::commands::cli::status::resolve_stacker_base_url;
use crate::console::commands::CallableTrait;

#[derive(Debug, Clone)]
pub enum BackupAction {
    /// List backup jobs (optionally for a project).
    List { project: Option<i32> },
    /// Trigger a backup run for a job.
    Run { id: i32 },
    /// List backup destinations.
    Destinations,
    /// List runs for a job.
    Runs { job: i32 },
    /// Restore a specific run's archive.
    Restore { run: i32 },
    /// Create a backup destination.
    DestinationAdd {
        name: String,
        endpoint: String,
        vault_path: Option<String>,
    },
    /// Delete a backup destination.
    DestinationDelete { id: i32 },
    /// Create a backup job.
    JobAdd(JobAddArgs),
    /// Show one job.
    JobShow { id: i32 },
    /// Change a job's fields.
    JobUpdate(JobUpdateArgs),
    /// Enable or disable a job's schedule.
    JobEnabled { id: i32, enabled: bool },
    /// Delete a job.
    JobDelete { id: i32 },
}

/// `stacker backup job add` arguments.
#[derive(Debug, Clone, Default)]
pub struct JobAddArgs {
    /// Destination id or name.
    pub destination: String,
    /// `postgres` | `mysql` | `mongo` | `volume` | `project_files` | `image`.
    pub source: String,
    /// Compose service whose container to back up (resolved via the agent).
    pub service: Option<String>,
    /// Container name (databases), volume name, absolute host directory
    /// (`project_files`) or image reference (`image`), as is.
    pub target: Option<String>,
    pub database: Option<String>,
    pub name: Option<String>,
    pub schedule: Option<String>,
    pub retention_daily: Option<i32>,
    pub retention_weekly: Option<i32>,
    /// Project id; default: the current deployment lock.
    pub project: Option<i32>,
    /// Deployment hash for `--service` resolution; default: the current one.
    pub deployment: Option<String>,
}

/// `stacker backup job update` arguments.
#[derive(Debug, Clone, Default)]
pub struct JobUpdateArgs {
    pub id: i32,
    pub name: Option<String>,
    pub target: Option<String>,
    pub database: Option<String>,
    pub schedule: Option<String>,
    pub retention_daily: Option<i32>,
    pub retention_weekly: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct BackupCommand {
    action: BackupAction,
}

impl BackupCommand {
    pub fn list(project: Option<i32>) -> Self {
        Self {
            action: BackupAction::List { project },
        }
    }

    pub fn trigger(id: i32) -> Self {
        Self {
            action: BackupAction::Run { id },
        }
    }

    pub fn destinations() -> Self {
        Self {
            action: BackupAction::Destinations,
        }
    }

    pub fn runs(job: i32) -> Self {
        Self {
            action: BackupAction::Runs { job },
        }
    }

    pub fn restore(run: i32) -> Self {
        Self {
            action: BackupAction::Restore { run },
        }
    }

    pub fn destination_add(name: String, endpoint: String, vault_path: Option<String>) -> Self {
        Self {
            action: BackupAction::DestinationAdd {
                name,
                endpoint,
                vault_path,
            },
        }
    }

    pub fn destination_delete(id: i32) -> Self {
        Self {
            action: BackupAction::DestinationDelete { id },
        }
    }

    pub fn job_add(args: JobAddArgs) -> Self {
        Self {
            action: BackupAction::JobAdd(args),
        }
    }

    pub fn job_show(id: i32) -> Self {
        Self {
            action: BackupAction::JobShow { id },
        }
    }

    pub fn job_update(args: JobUpdateArgs) -> Self {
        Self {
            action: BackupAction::JobUpdate(args),
        }
    }

    pub fn job_enabled(id: i32, enabled: bool) -> Self {
        Self {
            action: BackupAction::JobEnabled { id, enabled },
        }
    }

    pub fn job_delete(id: i32) -> Self {
        Self {
            action: BackupAction::JobDelete { id },
        }
    }

    /// Resolve what `job add` needs from the local deployment and the agent
    /// before the async REST part: project id and target name.
    fn resolve_job_add(&self, args: &JobAddArgs) -> Result<(i32, String), CliError> {
        let source = parse_source(&args.source)?;
        let project = match args.project {
            Some(id) => id,
            None => {
                let dir = std::env::current_dir().map_err(CliError::Io)?;
                let lock = crate::cli::deployment_lock::DeploymentLock::load_active(&dir)?;
                project_from_lock(lock.and_then(|l| l.project_id))?
            }
        };
        let target = match (&args.service, &args.target) {
            (Some(_), Some(_)) => {
                return Err(CliError::ConfigValidation(
                    "Pass either --service or --target, not both".to_string(),
                ))
            }
            (None, None) => {
                return Err(CliError::ConfigValidation(
                    "Pass --service <compose service> (container resolved via the agent) or --target <container or volume name>".to_string(),
                ))
            }
            (None, Some(target)) => target.clone(),
            (Some(service), None) => {
                let needs_target = match source {
                    backup_core::DumpSource::Volume => Some("the volume: --target <volume name>"),
                    backup_core::DumpSource::ProjectFiles => {
                        Some("the host directory: --target <absolute directory>")
                    }
                    backup_core::DumpSource::Image => Some("the image: --target <image reference>"),
                    _ => None,
                };
                if let Some(what) = needs_target {
                    return Err(CliError::ConfigValidation(format!(
                        "A {} backup names {}",
                        args.source.trim(),
                        what
                    )));
                }
                resolve_service_container(service, &args.deployment)?
            }
        };
        Ok((project, target))
    }

    async fn run(&self) -> Result<(), Box<dyn std::error::Error>> {
        let cred_manager = crate::cli::credentials::CredentialsManager::with_default_store();
        let creds = cred_manager.require_valid_token("backup")?;
        let base_url = resolve_stacker_base_url(&creds);
        let client = StackerClient::new(&base_url, &creds.access_token);

        match &self.action {
            BackupAction::List { project } => {
                let response = client.list_backup_jobs(*project).await?;
                print_result(response, "Server rejected the listing").await?;
            }
            BackupAction::Run { id } => {
                let response = client.trigger_backup_run(*id).await?;
                print_result(response, "Server rejected the backup trigger").await?;
            }
            BackupAction::Destinations => {
                let response = client.list_backup_destinations().await?;
                print_result(response, "Server rejected the listing").await?;
            }
            BackupAction::Runs { job } => {
                let response = client.list_backup_runs(*job).await?;
                print_result(response, "Server rejected the listing").await?;
            }
            BackupAction::Restore { run } => {
                let response = client.trigger_backup_restore(*run).await?;
                print_result(response, "Server rejected the restore trigger").await?;
            }
            BackupAction::DestinationAdd {
                name,
                endpoint,
                vault_path,
            } => {
                let body = destination_body(name, endpoint, vault_path.as_deref())?;
                let response = client.create_backup_destination(&body).await?;
                print_result(response, "Server rejected the destination").await?;
            }
            BackupAction::DestinationDelete { id } => {
                let response = client.delete_backup_destination(*id).await?;
                print_result(response, "Server rejected the delete").await?;
            }
            BackupAction::JobAdd(_) => {
                unreachable!("job add is resolved in call() before the async part")
            }
            BackupAction::JobShow { id } => {
                let response = client.get_backup_job(*id).await?;
                print_result(response, "Server rejected the request").await?;
            }
            BackupAction::JobUpdate(args) => {
                let body = job_update_body(args)?;
                let response = client.update_backup_job(args.id, &body).await?;
                print_result(response, "Server rejected the update").await?;
            }
            BackupAction::JobEnabled { id, enabled } => {
                let body = serde_json::json!({ "enabled": enabled });
                let response = client.update_backup_job(*id, &body).await?;
                print_result(response, "Server rejected the update").await?;
            }
            BackupAction::JobDelete { id } => {
                let response = client.delete_backup_job(*id).await?;
                print_result(response, "Server rejected the delete").await?;
            }
        }
        Ok(())
    }
}

async fn print_result(
    response: reqwest::Response,
    error_prefix: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(Box::new(CliError::ConfigValidation(format!(
            "{} ({}): {}",
            error_prefix, status, text
        ))));
    }
    // Pretty-print the JSON payload when possible.
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(value) => println!("{}", serde_json::to_string_pretty(&value).unwrap_or(text)),
        Err(_) => println!("{}", text),
    }
    Ok(())
}

impl CallableTrait for BackupCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        // Agent lookups run on their own runtime (CliRuntime), so they happen
        // before the REST runtime below starts.
        let job_add = match &self.action {
            BackupAction::JobAdd(args) => Some((args.clone(), self.resolve_job_add(args)?)),
            _ => None,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                CliError::ConfigValidation(format!("Failed to initialize runtime: {}", e))
            })?;
        match job_add {
            Some((args, (project, target))) => rt.block_on(create_job(&args, project, &target)),
            None => rt.block_on(self.run()),
        }
    }
}

async fn create_job(
    args: &JobAddArgs,
    project: i32,
    target: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let cred_manager = crate::cli::credentials::CredentialsManager::with_default_store();
    let creds = cred_manager.require_valid_token("backup")?;
    let base_url = resolve_stacker_base_url(&creds);
    let client = StackerClient::new(&base_url, &creds.access_token);

    let destination_id = match args.destination.trim().parse::<i32>() {
        Ok(id) => id,
        Err(_) => {
            let response = client.list_backup_destinations().await?;
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(Box::new(CliError::ConfigValidation(format!(
                    "Server rejected the listing ({}): {}",
                    status, text
                ))));
            }
            let listing: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            destination_id_by_name(&listing, &args.destination)?
        }
    };
    let body = job_body(args, project, destination_id, target)?;
    let response = client.create_backup_job(&body).await?;
    print_result(response, "Server rejected the job").await
}

fn parse_source(source: &str) -> Result<backup_core::DumpSource, CliError> {
    backup_core::DumpSource::parse(source.trim()).map_err(|_| {
        CliError::ConfigValidation(
            "--source must be one of: postgres, mysql, mongo, volume, project_files, image"
                .to_string(),
        )
    })
}

fn project_from_lock(project_id: Option<i64>) -> Result<i32, CliError> {
    project_id
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| {
            CliError::ConfigValidation(
                "No project for this directory: run it where `stacker deploy` wrote .stacker/deployment-*.lock, or pass --project <id> (see `stacker list projects`)".to_string(),
            )
        })
}

/// Ask the agent which container runs `service`.
fn resolve_service_container(
    service: &str,
    deployment: &Option<String>,
) -> Result<String, CliError> {
    let ctx = crate::cli::runtime::CliRuntime::new("backup")?;
    let hash = crate::cli::deployment_context::resolve_agent_deployment_hash(deployment, &ctx)?;
    let codes: Vec<String> = ctx
        .block_on(ctx.client.agent_snapshot(&hash))
        .ok()
        .and_then(|snap| {
            super::agent::snapshot_item(&snap)
                .get("apps")
                .and_then(|v| v.as_array())
                .map(|apps| {
                    apps.iter()
                        .filter_map(|a| a.get("code").and_then(|v| v.as_str()))
                        .map(str::to_string)
                        .collect()
                })
        })
        .unwrap_or_default();
    let containers = super::agent::fetch_live_containers(&ctx, &hash)?.ok_or_else(|| {
        CliError::ConfigValidation(
            "The agent did not list containers (offline?): pass --target <container name> (see `stacker agent status`)".to_string(),
        )
    })?;
    let names: Vec<String> = containers
        .iter()
        .filter_map(|c| c.get("name").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    container_for_service(service, &codes, &names).map_err(CliError::ConfigValidation)
}

/// The one container that belongs to `service`: each container goes to its
/// best-matching app code (`agent::best_service_for_container`, as in
/// `stacker agent status`); `service` competes even when the agent does not
/// report it as an app.
pub(crate) fn container_for_service(
    service: &str,
    codes: &[String],
    containers: &[String],
) -> Result<String, String> {
    let mut all: Vec<&str> = codes.iter().map(String::as_str).collect();
    if !all.contains(&service) {
        all.push(service);
    }
    let matched: Vec<&String> = containers
        .iter()
        .filter(|name| super::agent::best_service_for_container(name, &all) == Some(service))
        .collect();
    match matched.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!(
            "No container for service '{}'. Containers: {}. Pass --target <container name>",
            service,
            if containers.is_empty() {
                "none".to_string()
            } else {
                containers.join(", ")
            }
        )),
        many => Err(format!(
            "Service '{}' has {} containers ({}): pass --target <container name>",
            service,
            many.len(),
            many.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn destination_id_by_name(listing: &serde_json::Value, name: &str) -> Result<i32, CliError> {
    let items = listing
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ids: Vec<i64> = items
        .iter()
        .filter(|d| d.get("name").and_then(|v| v.as_str()) == Some(name))
        .filter_map(|d| d.get("id").and_then(|v| v.as_i64()))
        .collect();
    match ids.as_slice() {
        [id] => i32::try_from(*id)
            .map_err(|_| CliError::ConfigValidation(format!("Bad destination id {}", id))),
        [] => Err(CliError::ConfigValidation(format!(
            "No backup destination named '{}' (see `stacker backup destinations`)",
            name
        ))),
        _ => Err(CliError::ConfigValidation(format!(
            "Several destinations are named '{}': pass its id",
            name
        ))),
    }
}

fn non_empty(flag: &str, value: &str) -> Result<(), CliError> {
    if value.trim().is_empty() {
        return Err(CliError::ConfigValidation(format!(
            "{} must not be empty",
            flag
        )));
    }
    Ok(())
}

/// `POST /destinations` body. `vault_path` defaults to `backup/<name>`.
pub(crate) fn destination_body(
    name: &str,
    endpoint: &str,
    vault_path: Option<&str>,
) -> Result<serde_json::Value, CliError> {
    non_empty("--name", name)?;
    non_empty("--endpoint", endpoint)?;
    let vault_path = match vault_path {
        Some(path) => {
            non_empty("--vault-path", path)?;
            path.to_string()
        }
        None => format!("backup/{}", name.trim()),
    };
    Ok(serde_json::json!({
        "name": name.trim(),
        "endpoint": endpoint.trim(),
        "vaultPath": vault_path,
    }))
}

/// `POST /jobs` body. Unset optional fields are left to the server defaults
/// (schedule `0 3 * * *`, retention 7 daily / 4 weekly).
pub(crate) fn job_body(
    args: &JobAddArgs,
    project: i32,
    destination_id: i32,
    target: &str,
) -> Result<serde_json::Value, CliError> {
    parse_source(&args.source)?;
    non_empty("target", target)?;
    let name = args
        .name
        .clone()
        .or_else(|| args.service.clone())
        .unwrap_or_else(|| target.to_string());
    let mut body = serde_json::json!({
        "projectId": project,
        "destinationId": destination_id,
        "name": name,
        "source": args.source.trim(),
        "target": target,
    });
    if let Some(db) = &args.database {
        body["database"] = serde_json::json!(db);
    }
    if let Some(schedule) = &args.schedule {
        non_empty("--schedule", schedule)?;
        body["schedule"] = serde_json::json!(schedule);
    }
    if let Some(days) = args.retention_daily {
        body["retentionDaily"] = serde_json::json!(days);
    }
    if let Some(weeks) = args.retention_weekly {
        body["retentionWeekly"] = serde_json::json!(weeks);
    }
    Ok(body)
}

/// `PATCH /jobs/{id}` body with only the fields given.
pub(crate) fn job_update_body(args: &JobUpdateArgs) -> Result<serde_json::Value, CliError> {
    let mut body = serde_json::Map::new();
    if let Some(v) = &args.name {
        body.insert("name".into(), serde_json::json!(v));
    }
    if let Some(v) = &args.target {
        non_empty("--target", v)?;
        body.insert("target".into(), serde_json::json!(v));
    }
    if let Some(v) = &args.database {
        body.insert("database".into(), serde_json::json!(v));
    }
    if let Some(v) = &args.schedule {
        non_empty("--schedule", v)?;
        body.insert("schedule".into(), serde_json::json!(v));
    }
    if let Some(v) = args.retention_daily {
        body.insert("retentionDaily".into(), serde_json::json!(v));
    }
    if let Some(v) = args.retention_weekly {
        body.insert("retentionWeekly".into(), serde_json::json!(v));
    }
    if body.is_empty() {
        return Err(CliError::ConfigValidation(
            "Nothing to update: pass at least one of --name, --target, --database, --schedule, --retention-daily, --retention-weekly".to_string(),
        ));
    }
    Ok(serde_json::Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn service_resolves_to_its_compose_container() {
        let codes = names(&["stackpilot", "stackpilot-db", "stackpilot-redis"]);
        let containers = names(&[
            "project-app-1",
            "project-stackpilot-db-1",
            "project-stackpilot-redis-1",
            "statuspanel_agent",
        ]);
        assert_eq!(
            container_for_service("stackpilot-db", &codes, &containers).unwrap(),
            "project-stackpilot-db-1"
        );
    }

    #[test]
    fn shorter_service_does_not_take_a_longer_services_container() {
        // `stackpilot` must not resolve to `project-stackpilot-db-1`.
        let codes = names(&["stackpilot", "stackpilot-db"]);
        let containers = names(&["project-stackpilot-db-1"]);
        let err = container_for_service("stackpilot", &codes, &containers).unwrap_err();
        assert!(
            err.contains("No container for service 'stackpilot'"),
            "{err}"
        );
    }

    #[test]
    fn service_unknown_to_the_agent_still_matches() {
        let containers = names(&["project-db-1", "project-app-1"]);
        assert_eq!(
            container_for_service("db", &[], &containers).unwrap(),
            "project-db-1"
        );
    }

    #[test]
    fn several_replicas_ask_for_an_explicit_target() {
        let containers = names(&["project-db-1", "project-db-2"]);
        let err = container_for_service("db", &names(&["db"]), &containers).unwrap_err();
        assert!(err.contains("has 2 containers"), "{err}");
        assert!(err.contains("--target"), "{err}");
    }

    #[test]
    fn missing_service_lists_the_containers() {
        let err = container_for_service("pg", &[], &names(&["project-app-1"])).unwrap_err();
        assert!(err.contains("project-app-1"), "{err}");
    }

    #[test]
    fn destination_body_defaults_vault_path_from_the_name() {
        let body = destination_body("storage", "https://storage.example.com", None).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "name": "storage",
                "endpoint": "https://storage.example.com",
                "vaultPath": "backup/storage"
            })
        );
        let body = destination_body("s", "https://x", Some("secret/s")).unwrap();
        assert_eq!(body["vaultPath"], "secret/s");
    }

    #[test]
    fn destination_body_rejects_empty_fields() {
        assert!(destination_body(" ", "https://x", None).is_err());
        assert!(destination_body("s", "", None).is_err());
        assert!(destination_body("s", "https://x", Some(" ")).is_err());
    }

    #[test]
    fn job_body_matches_the_rest_contract() {
        let args = JobAddArgs {
            destination: "storage".into(),
            source: "postgres".into(),
            service: Some("stackpilot-db".into()),
            database: Some("stackpilot".into()),
            ..Default::default()
        };
        let body = job_body(&args, 892, 1, "project-stackpilot-db-1").unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "projectId": 892,
                "destinationId": 1,
                "name": "stackpilot-db",
                "source": "postgres",
                "target": "project-stackpilot-db-1",
                "database": "stackpilot"
            })
        );
    }

    #[test]
    fn job_body_carries_schedule_and_retention_when_given() {
        let args = JobAddArgs {
            source: "volume".into(),
            target: Some("uploads".into()),
            name: Some("files".into()),
            schedule: Some("30 2 * * *".into()),
            retention_daily: Some(3),
            retention_weekly: Some(0),
            ..Default::default()
        };
        let body = job_body(&args, 1, 2, "uploads").unwrap();
        assert_eq!(body["name"], "files");
        assert_eq!(body["schedule"], "30 2 * * *");
        assert_eq!(body["retentionDaily"], 3);
        assert_eq!(body["retentionWeekly"], 0);
        assert!(body.get("database").is_none());
    }

    #[test]
    fn job_body_rejects_an_unknown_source() {
        let args = JobAddArgs {
            source: "redis".into(),
            ..Default::default()
        };
        assert!(job_body(&args, 1, 1, "x").is_err());
    }

    #[test]
    fn job_update_body_sends_only_given_fields() {
        let args = JobUpdateArgs {
            id: 1,
            schedule: Some("0 4 * * *".into()),
            retention_daily: Some(14),
            ..Default::default()
        };
        assert_eq!(
            job_update_body(&args).unwrap(),
            serde_json::json!({ "schedule": "0 4 * * *", "retentionDaily": 14 })
        );
    }

    #[test]
    fn job_update_body_needs_a_field() {
        let err = job_update_body(&JobUpdateArgs {
            id: 1,
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    #[test]
    fn destination_resolves_by_unique_name() {
        let listing = serde_json::json!({ "list": [
            { "id": 1, "name": "storage" },
            { "id": 2, "name": "other" }
        ]});
        assert_eq!(destination_id_by_name(&listing, "storage").unwrap(), 1);
        assert!(destination_id_by_name(&listing, "missing").is_err());
        let dup = serde_json::json!({ "list": [
            { "id": 1, "name": "s" }, { "id": 2, "name": "s" }
        ]});
        assert!(destination_id_by_name(&dup, "s")
            .unwrap_err()
            .to_string()
            .contains("Several"));
    }

    #[test]
    fn project_comes_from_the_lock_or_asks_for_the_flag() {
        assert_eq!(project_from_lock(Some(892)).unwrap(), 892);
        assert!(project_from_lock(None)
            .unwrap_err()
            .to_string()
            .contains("--project"));
    }
}
