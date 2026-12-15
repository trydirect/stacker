use std::path::Path;

use crate::cli::config_parser::StackerConfig;
use crate::cli::credentials::CredentialsManager;
use crate::cli::deployment_context::resolve_deploy_placement;
use crate::cli::deployment_lock::DeploymentLock;
use crate::cli::error::CliError;
use crate::cli::stacker_client::StackerClient;
use crate::console::commands::cli::status::{
    missing_remote_project_reason, resolve_project_name, resolve_stacker_base_url,
};
use crate::console::commands::CallableTrait;
use crate::services::{
    DeployPlan, DeployPlanOperation, DeploymentEventFeed, DeploymentState, TypedErrorEnvelope,
};

const DEFAULT_CONFIG_FILE: &str = "stacker.yml";

/// `stacker deployment state [--json] [--deployment <hash>]`
///
/// Queries the canonical deployment state payload from the Stacker API.
pub struct DeploymentStateCommand {
    pub json: bool,
    pub deployment: Option<String>,
    pub pinned: bool,
}

/// `stacker deployment events [--json] [--deployment <hash>]`
///
/// Queries the structured deployment event feed from the Stacker API.
pub struct DeploymentEventsCommand {
    pub json: bool,
    pub deployment: Option<String>,
    pub pinned: bool,
}

/// `stacker deployment rollback --to <target> [--plan] [--apply-plan <fingerprint>] --confirm`
pub struct DeploymentRollbackCommand {
    pub to: String,
    pub plan: bool,
    pub apply_plan: Option<String>,
    pub confirm: bool,
    pub deployment: Option<String>,
}

impl DeploymentRollbackCommand {
    pub fn new(
        to: String,
        plan: bool,
        apply_plan: Option<String>,
        confirm: bool,
        deployment: Option<String>,
    ) -> Self {
        Self {
            to,
            plan,
            apply_plan,
            confirm,
            deployment,
        }
    }
}

/// `stacker deployment use <hash>` / `stacker deployment use --clear`
///
/// Pins — or with `--clear`, unpins — `deploy.deployment_hash` in stacker.yml:
/// the deliberate act that says which deployment this directory works with
/// (BUGS.md #55). Every command prefers the pin, so "what we are holding" is
/// an act rather than a side effect of whichever deploy ran last.
pub struct DeploymentUseCommand {
    pub hash: Option<String>,
    pub clear: bool,
    pub file: Option<String>,
}

impl DeploymentUseCommand {
    pub fn new(hash: Option<String>, clear: bool, file: Option<String>) -> Self {
        Self { hash, clear, file }
    }
}

impl CallableTrait for DeploymentUseCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        let project_dir = std::env::current_dir()?;
        let config_path = project_dir.join(self.file.as_deref().unwrap_or(DEFAULT_CONFIG_FILE));
        if !config_path.exists() {
            return Err(Box::new(CliError::ConfigValidation(
                "No stacker.yml found. Run `stacker init` first.".to_string(),
            )));
        }

        if self.clear {
            DeploymentLock::set_deploy_deployment_hash(&config_path, None)?;
            eprintln!(
                "✓ Cleared deploy.deployment_hash in {}",
                config_path.display()
            );
            eprintln!("  Commands resolve the deployment from the locks again.");
            return Ok(());
        }

        let hash = self
            .hash
            .as_deref()
            .map(str::trim)
            .filter(|hash| !hash.is_empty())
            .ok_or_else(|| {
                CliError::ConfigValidation(
                    "Pass a deployment hash to pin, or --clear to unpin.".to_string(),
                )
            })?;

        DeploymentLock::set_deploy_deployment_hash(&config_path, Some(hash))?;
        eprintln!(
            "✓ Pinned deployment {} in {} (deploy.deployment_hash)",
            hash,
            config_path.display()
        );
        eprintln!(
            "  Commands resolve this deployment now; unpin with `stacker deployment use --clear`."
        );
        Ok(())
    }
}

impl DeploymentEventsCommand {
    pub fn new(json: bool, deployment: Option<String>, pinned: bool) -> Self {
        Self {
            json,
            deployment,
            pinned,
        }
    }
}

impl DeploymentStateCommand {
    pub fn new(json: bool, deployment: Option<String>, pinned: bool) -> Self {
        Self {
            json,
            deployment,
            pinned,
        }
    }
}

/// First entry of a compose label that lists files comma-separated
/// (`com.docker.compose.project.config_files`, `...environment_files`).
fn first_label_file(value: Option<&serde_json::Value>) -> Option<String> {
    let raw = value?.as_str()?;
    raw.split(',')
        .map(str::trim)
        .find(|entry| !entry.is_empty())
        .map(str::to_string)
}

/// The paths docker itself reports (BUGS.md #53): the agent forwards each
/// container's labels, and compose labels every container with
/// `com.docker.compose.project.config_files` / `...environment_files` — the
/// files it actually read. The synthesized `<project>-<id>` guess the state
/// used to print matched nothing on the host.
fn runtime_paths_from_snapshot(snapshot: &serde_json::Value) -> (Option<String>, Option<String>) {
    let mut compose_path = None;
    let mut env_path = None;
    let mut take = |container: &serde_json::Value| {
        let Some(labels) = container
            .get("labels")
            .and_then(serde_json::Value::as_object)
        else {
            return;
        };
        if compose_path.is_none() {
            compose_path = first_label_file(labels.get("com.docker.compose.project.config_files"));
        }
        if env_path.is_none() {
            env_path = first_label_file(labels.get("com.docker.compose.project.environment_files"));
        }
    };

    if let Some(containers) = snapshot
        .get("containers")
        .and_then(serde_json::Value::as_array)
    {
        for container in containers {
            take(container);
        }
    }
    // Raw agent reports keep the labels inside the command result — read both
    // the aggregate and the single-app shapes.
    if let Some(commands) = snapshot
        .get("commands")
        .and_then(serde_json::Value::as_array)
    {
        for command in commands {
            let Some(result) = command.get("result") else {
                continue;
            };
            for key in ["containers", "system_containers"] {
                if let Some(containers) = result.get(key).and_then(serde_json::Value::as_array) {
                    for container in containers {
                        take(container);
                    }
                }
            }
        }
    }

    (compose_path, env_path)
}

fn print_state(state: &DeploymentState, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(state).expect("deployment state should serialize")
        );
        return;
    }

    println!("Deployment: {}", state.deployment.deployment_hash);
    println!("Status:     {}", state.deployment.status);
    println!("Runtime:    {}", state.deployment.runtime);
    println!("Project:    {}", state.project.name);
    println!("Agent:      {}", state.agent.status);
    println!("Compose:    {}", state.runtime.compose_path);
    println!("Env:        {}", state.runtime.env_path);
    // BUGS.md #53: the two live in different directories on a marketplace
    // deploy — say so instead of letting one path imply the other.
    let compose_dir = std::path::Path::new(&state.runtime.compose_path).parent();
    let env_dir = std::path::Path::new(&state.runtime.env_path).parent();
    if compose_dir != env_dir {
        println!("  (compose and env live in different directories on the host)");
    }

    if !state.apps.is_empty() {
        println!("\nApps:");
        for app in &state.apps {
            println!(
                "  - {} ({}) cfg={} vault_sync={}",
                app.name, app.code, app.config_version, app.vault_sync_version
            );
        }
    }

    if let Some(last_command) = &state.last_command {
        println!(
            "\nLast command: {} [{}] at {}",
            last_command.r#type, last_command.status, last_command.finished_at
        );
    }
}

fn print_plan(plan: &DeployPlan) -> Result<(), CliError> {
    println!(
        "{}",
        serde_json::to_string_pretty(plan).map_err(|err| CliError::ConfigValidation(format!(
            "Failed to serialize deployment plan: {err}"
        )))?,
    );
    Ok(())
}

fn print_events(feed: &DeploymentEventFeed, json: bool) -> Result<(), CliError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(feed).map_err(|err| CliError::ConfigValidation(
                format!("Failed to serialize deployment events: {err}")
            ))?
        );
        return Ok(());
    }

    println!("Deployment: {}", feed.deployment_hash);
    if feed.events.is_empty() {
        println!("No deployment events recorded.");
        return Ok(());
    }

    for event in &feed.events {
        let status = event.status.as_deref().unwrap_or("-");
        println!(
            "{:>2}. {} [{} / {}] {}",
            event.sequence,
            event.occurred_at,
            serde_json::to_string(&event.kind)
                .unwrap_or_default()
                .trim_matches('"'),
            status,
            event.summary
        );
    }

    Ok(())
}

pub(crate) async fn fetch_remote_deployment_plan(
    project_dir: &Path,
    config: &StackerConfig,
    base_url: &str,
    client: &StackerClient,
    requested_hash: Option<&str>,
    operation: DeployPlanOperation,
    app_code: Option<&str>,
    rollback_target: Option<&str>,
    expected_fingerprint: Option<&str>,
) -> Result<DeployPlan, CliError> {
    let deployment_hash =
        resolve_deployment_hash(project_dir, config, base_url, client, requested_hash, true)
            .await?;
    client
        .get_deployment_plan_by_hash(
            &deployment_hash,
            operation,
            &config.deploy.target.to_string(),
            app_code,
            rollback_target,
            expected_fingerprint,
        )
        .await?
        .ok_or_else(|| {
            CliError::from(
                TypedErrorEnvelope::deployment_not_found(format!(
                    "No deployment plan found for hash '{}'",
                    deployment_hash
                ))
                .with_context("deploymentHash", deployment_hash),
            )
        })
}

/// Resolve the deployment hash for `deployment state|events` and the
/// plan/rollback fetches.
///
/// Order: explicit `--deployment`, then — when `pinned` — the
/// `deploy.deployment_hash` read raw from stacker.yml (no `${VAR}`
/// substitution; BUGS.md #70), then the newest deployment of the project on
/// the API. Deployment locks are deliberately not consulted here; `--pinned`
/// without a pin falls back to the newest deployment (documented in
/// docs/DEPLOYMENT_LIFECYCLE.md). Every implicit choice prints what was
/// resolved and from where.
async fn resolve_deployment_hash(
    project_dir: &Path,
    config: &StackerConfig,
    base_url: &str,
    client: &StackerClient,
    requested_hash: Option<&str>,
    pinned: bool,
) -> Result<String, CliError> {
    if let Some(hash) = requested_hash
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .map(ToOwned::to_owned)
    {
        return Ok(hash);
    }

    if pinned {
        if let Some(hash) = DeploymentLock::read_pinned_hash(project_dir)? {
            if let Some(warning) =
                crate::cli::deployment_context::pin_lock_mismatch_warning(project_dir, None, &hash)
            {
                eprintln!("{}", warning);
            }
            crate::cli::deployment_context::report_resolved_deployment(
                &hash,
                "stacker.yml deploy.deployment_hash",
            );
            return Ok(hash);
        }
        eprintln!(
            "warning: --pinned given but stacker.yml has no deploy.deployment_hash — using the \
             newest deployment of the project"
        );
    }

    let project_name = resolve_project_name(config);
    let deploy_target = config.deploy.target;
    let project = client.find_project_by_name(&project_name).await?;
    let project = project.ok_or_else(|| CliError::DeployFailed {
        target: deploy_target,
        reason: missing_remote_project_reason(&project_name, base_url, deploy_target),
    })?;

    let latest = client.get_deployment_status_by_project(project.id).await?;
    let hash = latest
        .map(|deployment| deployment.deployment_hash)
        .ok_or_else(|| CliError::DeployFailed {
            target: deploy_target,
            reason: format!(
                "No deployments found for project '{}' on {}",
                project_name, base_url
            ),
        })?;
    crate::cli::deployment_context::report_resolved_deployment(
        &hash,
        "API: newest deployment of project",
    );
    Ok(hash)
}

fn run_remote_deployment_state(
    json: bool,
    requested_hash: Option<&str>,
    pinned: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let project_dir = std::env::current_dir()?;
    let config_path = project_dir.join(DEFAULT_CONFIG_FILE);

    if !config_path.exists() {
        return Err(Box::new(CliError::ConfigValidation(
            "No stacker.yml found. Run 'stacker init' first.".to_string(),
        )));
    }

    let config = StackerConfig::from_file_env_tolerant(&config_path)?
        .with_resolved_deploy_target(None)
        .map_err(|e| CliError::ConfigValidation(format!("Invalid stacker.yml: {}", e)))?;
    let deploy_target = config.deploy.target;

    let cred_manager = CredentialsManager::with_default_store();
    let creds = cred_manager.require_valid_token("deployment state")?;
    let base_url = resolve_stacker_base_url(&creds);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::DeployFailed {
            target: deploy_target,
            reason: format!("Failed to initialize async runtime: {}", e),
        })?;

    rt.block_on(async {
        let client = StackerClient::new(&base_url, &creds.access_token);
        let deployment_hash = resolve_deployment_hash(
            &project_dir,
            &config,
            &base_url,
            &client,
            requested_hash,
            pinned,
        )
        .await?;
        let state = client
            .get_deployment_state_by_hash(&deployment_hash)
            .await?
            .ok_or_else(|| {
                CliError::from(
                    TypedErrorEnvelope::deployment_not_found(format!(
                        "No deployment state found for hash '{}'",
                        deployment_hash
                    ))
                    .with_context("deploymentHash", deployment_hash.clone()),
                )
            })?;

        // BUGS.md #53: prefer the paths docker reports over the synthesized
        // guess — the agent forwards each container's labels, and compose
        // labels every container with the files it actually read.
        let state = match client.agent_snapshot_by_project(state.project.id).await {
            Ok((snapshot, _)) => {
                let mut state = state;
                let (compose_path, env_path) = runtime_paths_from_snapshot(&snapshot);
                if let Some(compose_path) = compose_path {
                    state.runtime.compose_path = compose_path;
                }
                if let Some(env_path) = env_path {
                    state.runtime.env_path = env_path;
                }
                state
            }
            Err(_) => state,
        };

        print_state(&state, json);
        Ok(())
    })
}

fn run_remote_deployment_events(
    json: bool,
    requested_hash: Option<&str>,
    pinned: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let project_dir = std::env::current_dir()?;
    let config_path = project_dir.join(DEFAULT_CONFIG_FILE);

    if !config_path.exists() {
        return Err(Box::new(CliError::ConfigValidation(
            "No stacker.yml found. Run 'stacker init' first.".to_string(),
        )));
    }

    let config = StackerConfig::from_file_env_tolerant(&config_path)?
        .with_resolved_deploy_target(None)
        .map_err(|e| CliError::ConfigValidation(format!("Invalid stacker.yml: {}", e)))?;
    let deploy_target = config.deploy.target;

    let cred_manager = CredentialsManager::with_default_store();
    let creds = cred_manager.require_valid_token("deployment events")?;
    let base_url = resolve_stacker_base_url(&creds);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::DeployFailed {
            target: deploy_target,
            reason: format!("Failed to initialize async runtime: {}", e),
        })?;

    rt.block_on(async {
        let client = StackerClient::new(&base_url, &creds.access_token);
        let deployment_hash = resolve_deployment_hash(
            &project_dir,
            &config,
            &base_url,
            &client,
            requested_hash,
            pinned,
        )
        .await?;
        let events = client
            .get_deployment_events_by_hash(&deployment_hash)
            .await?
            .ok_or_else(|| {
                CliError::from(
                    TypedErrorEnvelope::deployment_not_found(format!(
                        "No deployment events found for hash '{}'",
                        deployment_hash
                    ))
                    .with_context("deploymentHash", deployment_hash.clone()),
                )
            })?;

        print_events(&events, json)?;
        Ok(())
    })
}

pub(crate) fn run_remote_deployment_plan(
    requested_hash: Option<&str>,
    operation: DeployPlanOperation,
    app_code: Option<&str>,
    rollback_target: Option<&str>,
    expected_fingerprint: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let project_dir = std::env::current_dir()?;
    let config_path = project_dir.join(DEFAULT_CONFIG_FILE);

    if !config_path.exists() {
        return Err(Box::new(CliError::ConfigValidation(
            "No stacker.yml found. Run 'stacker init' first.".to_string(),
        )));
    }

    let config = StackerConfig::from_file(&config_path)?
        .with_resolved_deploy_target(None)
        .map_err(|e| CliError::ConfigValidation(format!("Invalid stacker.yml: {}", e)))?;
    let deploy_target = config.deploy.target;

    let cred_manager = CredentialsManager::with_default_store();
    let creds = cred_manager.require_valid_token("deployment plan")?;
    let base_url = resolve_stacker_base_url(&creds);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::DeployFailed {
            target: deploy_target,
            reason: format!("Failed to initialize async runtime: {}", e),
        })?;

    rt.block_on(async {
        let client = StackerClient::new(&base_url, &creds.access_token);
        let plan = fetch_remote_deployment_plan(
            &project_dir,
            &config,
            &base_url,
            &client,
            requested_hash,
            operation,
            app_code,
            rollback_target,
            expected_fingerprint,
        )
        .await?;
        print_plan(&plan)?;
        Ok(())
    })
}

impl CallableTrait for DeploymentStateCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        let project_dir = std::env::current_dir()?;
        if !resolve_deploy_placement(&project_dir)?.is_remote() {
            return Err(Box::new(CliError::ConfigValidation(
                "Deployment state is only available for cloud or server targets.".to_string(),
            )));
        }

        run_remote_deployment_state(self.json, self.deployment.as_deref(), self.pinned)
    }
}

impl CallableTrait for DeploymentEventsCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        let project_dir = std::env::current_dir()?;
        if !resolve_deploy_placement(&project_dir)?.is_remote() {
            return Err(Box::new(CliError::ConfigValidation(
                "Deployment events are only available for cloud or server targets.".to_string(),
            )));
        }

        run_remote_deployment_events(self.json, self.deployment.as_deref(), self.pinned)
    }
}

impl CallableTrait for DeploymentRollbackCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        let project_dir = std::env::current_dir()?;
        if !resolve_deploy_placement(&project_dir)?.is_remote() {
            return Err(Box::new(CliError::ConfigValidation(
                "Deployment rollback is only available for cloud or server targets.".to_string(),
            )));
        }

        if self.plan {
            return run_remote_deployment_plan(
                self.deployment.as_deref(),
                DeployPlanOperation::RollbackDeploy,
                None,
                Some(&self.to),
                None,
            );
        }

        let fingerprint = self.apply_plan.as_deref().ok_or_else(|| {
            Box::new(CliError::ConfigValidation(
                "Use --plan to preview rollback or --apply-plan <fingerprint> to execute it."
                    .to_string(),
            )) as Box<dyn std::error::Error>
        })?;

        if !self.confirm {
            return Err(Box::new(CliError::ConfigValidation(
                "Rollback apply requires --confirm (-y).".to_string(),
            )));
        }

        let config_path = project_dir.join(DEFAULT_CONFIG_FILE);
        if !config_path.exists() {
            return Err(Box::new(CliError::ConfigValidation(
                "No stacker.yml found. Run 'stacker init' first.".to_string(),
            )));
        }

        let config = StackerConfig::from_file_env_tolerant(&config_path)?
            .with_resolved_deploy_target(None)
            .map_err(|e| CliError::ConfigValidation(format!("Invalid stacker.yml: {}", e)))?;
        let project_name = resolve_project_name(&config);
        let deploy_target = config.deploy.target;

        let cred_manager = CredentialsManager::with_default_store();
        let creds = cred_manager.require_valid_token("deployment rollback")?;
        let base_url = resolve_stacker_base_url(&creds);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::DeployFailed {
                target: deploy_target,
                reason: format!("Failed to initialize async runtime: {}", e),
            })?;

        rt.block_on(async {
            let client = StackerClient::new(&base_url, &creds.access_token);
            let plan = fetch_remote_deployment_plan(
                &project_dir,
                &config,
                &base_url,
                &client,
                self.deployment.as_deref(),
                DeployPlanOperation::RollbackDeploy,
                None,
                Some(&self.to),
                Some(fingerprint),
            )
            .await?;

            if !plan.has_changes {
                println!(
                    "Rollback already satisfied for {}. Nothing to apply.",
                    plan.deployment_hash
                );
                return Ok::<(), CliError>(());
            }

            let resolved_version = plan
                .rollback
                .as_ref()
                .map(|rollback| rollback.resolved_version.clone())
                .ok_or_else(|| {
                    CliError::from(TypedErrorEnvelope::internal_error(
                        "Rollback plan did not include a resolved target version",
                    ))
                })?;

            let project = client.find_project_by_name(&project_name).await?;
            let project = project.ok_or_else(|| CliError::DeployFailed {
                target: deploy_target,
                reason: format!("Project '{}' not found on server.", project_name),
            })?;

            eprintln!(
                "Rolling back deployment '{}' to version '{}'...",
                plan.deployment_hash, resolved_version
            );
            client
                .rollback_project(project.id, &resolved_version)
                .await?;
            Ok::<(), CliError>(())
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // BUGS.md #53: the reported compose path must be the one docker reports.
    // The agent forwards each container's labels, and compose labels them with
    // the files it actually read — the synthesized `<project>-<id>` guess
    // matched nothing on the host.
    #[test]
    fn runtime_paths_come_from_the_compose_labels_the_agent_forwards() {
        let snapshot = serde_json::json!({
            "commands": [{
                "result": {
                    "type": "all_health",
                    "containers": [{
                        "name": "project-n8n-1",
                        "labels": {
                            "com.docker.compose.project.config_files":
                                "/home/trydirect/project/docker-compose.yml",
                            "com.docker.compose.project.environment_files":
                                "/home/trydirect/project-123/.env",
                            "my.stacker.service": "n8n"
                        }
                    }]
                }
            }]
        });

        let (compose_path, env_path) = runtime_paths_from_snapshot(&snapshot);
        assert_eq!(
            compose_path.as_deref(),
            Some("/home/trydirect/project/docker-compose.yml")
        );
        assert_eq!(
            env_path.as_deref(),
            Some("/home/trydirect/project-123/.env")
        );
    }

    #[test]
    fn runtime_paths_absent_without_labels() {
        let snapshot = serde_json::json!({
            "containers": [{ "name": "x", "image": "nginx" }],
            "commands": [{ "result": { "containers": [{ "name": "y" }] } }]
        });
        assert_eq!(runtime_paths_from_snapshot(&snapshot), (None, None));
    }
}
