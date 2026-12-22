//! ConfigRenderer Service - Unified Configuration Management
//!
//! This service converts ProjectApp records from the database into deployable
//! configuration files (docker-compose.yml, .env files) using Tera templates.
//!
//! It serves as the single source of truth for generating configs that are:
//! 1. Stored in Vault for Status Panel to fetch
//! 2. Used during initial deployment via Ansible
//! 3. Applied for runtime configuration updates

use crate::configuration::DeploymentSettings;
use crate::db;
use crate::helpers::env_path::{compose_env_file_reference, remote_runtime_env_path_for};
use crate::models::project::sanitize_project_name;
use crate::models::{Project, ProjectApp};
use crate::services::env_model::{
    normalize_optional_json_env, reconcile_env_layers, EnvLayer, ReconciledEnv,
};
use crate::services::vault_service::{AppConfig, VaultError, VaultService};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};
use tera::{Context as TeraContext, Tera};

const RESERVED_ENV_PREFIXES: &[&str] = &["STACKER_", "DOCKER_", "VAULT_", "AGENT_"];

/// Keys that Stacker injects into the runtime `.env` itself (bookkeeping, not
/// user config). Drift confined to these keys must NOT block a redeploy —
/// otherwise a freshly stamped `DEPLOYMENT_HASH` alone trips the drift guard on
/// every deploy even though no user-meaningful config changed.
const STACKER_OWNED_ENV_KEYS: &[&str] = &["DEPLOYMENT_HASH"];

fn is_stacker_owned_env_key(key: &str) -> bool {
    STACKER_OWNED_ENV_KEYS.contains(&key)
        || RESERVED_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Hash of an env body for drift detection. Comment/blank lines and
/// Stacker-owned keys are dropped and the remaining keys sorted, so the hash
/// reflects only user-meaningful runtime config. Used for both the stamped
/// render hash and the on-disk comparison, keeping them consistent.
fn hash_env_body_semantic(body: &str) -> String {
    let mut entries: BTreeMap<&str, &str> = BTreeMap::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if is_stacker_owned_env_key(key) {
            continue;
        }
        entries.insert(key, value);
    }
    let mut normalized = String::new();
    for (key, value) in &entries {
        normalized.push_str(key);
        normalized.push('=');
        normalized.push_str(value);
        normalized.push('\n');
    }
    sha256_hex(normalized.as_bytes())
}

/// Rendered configuration bundle for a deployment
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigBundle {
    /// The project/deployment identifier
    pub deployment_hash: String,
    /// Version of this configuration bundle (incrementing)
    pub version: u64,
    /// Docker Compose file content (YAML)
    pub compose_content: String,
    /// Per-app configuration files (.env, config files)
    pub app_configs: HashMap<String, AppConfig>,
    /// Timestamp when bundle was generated
    pub generated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RenderedEnv {
    pub content: String,
    pub hash: String,
    pub inputs: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvRenderInput {
    pub version: u64,
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub base: HashMap<String, String>,
    pub generated: HashMap<String, String>,
    pub server: HashMap<String, String>,
    pub inherit_server_secrets: bool,
    pub service: HashMap<String, String>,
    pub compose_environment: HashMap<String, String>,
}

impl Default for EnvRenderInput {
    fn default() -> Self {
        Self {
            version: 1,
            generated_at: chrono::Utc::now(),
            base: HashMap::new(),
            generated: HashMap::new(),
            server: HashMap::new(),
            inherit_server_secrets: false,
            service: HashMap::new(),
            compose_environment: HashMap::new(),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EnvRenderError {
    #[error("Invalid env key '{key}': must match ^[A-Z_][A-Z0-9_]*$")]
    InvalidKey { key: String },
    #[error(
        "Reserved env key '{key}': prefixes STACKER_, DOCKER_, VAULT_, and AGENT_ are not allowed"
    )]
    ReservedKey { key: String },
    #[error("Invalid env value for '{key}': multiline values are not supported")]
    MultilineValue { key: String },
    #[error("Runtime env drift detected: expected hash {expected_hash}, found {actual_hash}; rerun with --force to overwrite")]
    DriftDetected {
        expected_hash: String,
        actual_hash: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvDriftCheck {
    pub can_write: bool,
    pub actual_hash: Option<String>,
    pub forced: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EnvRenderAuditEvent {
    pub user_id: String,
    pub project_id: i32,
    pub app_code: String,
    pub version: u64,
    pub hash: String,
    pub inputs: Vec<String>,
    pub forced: bool,
    pub prior_hash: Option<String>,
}

pub fn render_env(input: EnvRenderInput) -> std::result::Result<RenderedEnv, EnvRenderError> {
    // Reserved prefixes are rejected only for user-authored (base) env. Vault
    // service secrets may legitimately carry reserved keys (e.g.
    // VAULT_DEV_ROOT_TOKEN_ID) that must reach the app env_file, so the merged
    // environment (which folds in the service layer) is validated without the
    // reserved guard. The project runtime env union drops reserved keys
    // separately (see `strip_reserved_env_keys`).
    for key in input.base.keys() {
        if RESERVED_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        {
            return Err(EnvRenderError::ReservedKey { key: key.clone() });
        }
    }
    let ReconciledEnv { entries, inputs } = reconcile_render_input(&input);
    let environment = entries;
    validate_env(&environment)?;

    let body = format_env_body(&environment);
    let hash = hash_env_body_semantic(&body);
    let header = format_header_stamp(input.version, &hash, input.generated_at, &inputs);

    Ok(RenderedEnv {
        content: format!("{header}\n{body}"),
        hash,
        inputs,
    })
}

pub fn format_header_stamp(
    version: u64,
    hash: &str,
    generated_at: chrono::DateTime<chrono::Utc>,
    inputs: &[&'static str],
) -> String {
    format!(
        "# stacker-render version={} hash={} generated_at={} inputs={}",
        version,
        hash,
        generated_at.to_rfc3339(),
        inputs.join(",")
    )
}

pub fn check_env_drift(
    current_content: Option<&str>,
    expected_hash: Option<&str>,
    force: bool,
) -> std::result::Result<EnvDriftCheck, EnvRenderError> {
    let Some(current_content) = current_content else {
        return Ok(EnvDriftCheck {
            can_write: true,
            actual_hash: None,
            forced: force,
        });
    };
    let Some(expected_hash) = expected_hash else {
        return Ok(EnvDriftCheck {
            can_write: true,
            actual_hash: Some(env_body_hash(current_content)),
            forced: force,
        });
    };

    let actual_hash = env_body_hash(current_content);
    if actual_hash == expected_hash || force {
        let forced = force && actual_hash != expected_hash;
        return Ok(EnvDriftCheck {
            can_write: true,
            actual_hash: Some(actual_hash),
            forced,
        });
    }

    Err(EnvRenderError::DriftDetected {
        expected_hash: expected_hash.to_string(),
        actual_hash,
    })
}

pub fn build_env_render_audit_event(
    user_id: &str,
    project_id: i32,
    app_code: &str,
    rendered: &RenderedEnv,
    forced: bool,
    prior_hash: Option<String>,
) -> EnvRenderAuditEvent {
    EnvRenderAuditEvent {
        user_id: user_id.to_string(),
        project_id,
        app_code: app_code.to_string(),
        version: rendered
            .content
            .lines()
            .next()
            .and_then(parse_header_version)
            .unwrap_or_default(),
        hash: rendered.hash.clone(),
        inputs: rendered
            .inputs
            .iter()
            .map(|input| input.to_string())
            .collect(),
        forced,
        prior_hash,
    }
}

pub fn emit_env_render_audit(event: &EnvRenderAuditEvent) {
    tracing::info!(
        user_id = %event.user_id,
        project_id = event.project_id,
        app_code = %event.app_code,
        version = event.version,
        hash = %event.hash,
        inputs = ?event.inputs,
        forced = event.forced,
        prior_hash = ?event.prior_hash,
        "Rendered runtime env file"
    );
}

fn reconcile_render_input(input: &EnvRenderInput) -> ReconciledEnv {
    let mut layers = vec![
        EnvLayer {
            name: "base",
            entries: &input.base,
            include_in_inputs: true,
        },
        EnvLayer {
            name: "generated",
            entries: &input.generated,
            include_in_inputs: false,
        },
    ];

    if input.inherit_server_secrets {
        layers.push(EnvLayer {
            name: "server",
            entries: &input.server,
            include_in_inputs: true,
        });
    }

    layers.push(EnvLayer {
        name: "service",
        entries: &input.service,
        include_in_inputs: true,
    });
    layers.push(EnvLayer {
        name: "compose",
        entries: &input.compose_environment,
        include_in_inputs: true,
    });

    reconcile_env_layers(&layers)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ResolvedAppEnvironment {
    authored: HashMap<String, String>,
    service: HashMap<String, String>,
}

impl ResolvedAppEnvironment {
    fn effective(&self) -> HashMap<String, String> {
        reconcile_env_layers(&[
            EnvLayer {
                name: "base",
                entries: &self.authored,
                include_in_inputs: false,
            },
            EnvLayer {
                name: "service",
                entries: &self.service,
                include_in_inputs: false,
            },
        ])
        .entries
        .into_iter()
        .collect()
    }
}

fn validate_env(environment: &BTreeMap<String, String>) -> std::result::Result<(), EnvRenderError> {
    for (key, value) in environment {
        if !is_valid_env_key(key) {
            return Err(EnvRenderError::InvalidKey { key: key.clone() });
        }
        if value.contains('\n') || value.contains('\r') {
            return Err(EnvRenderError::MultilineValue { key: key.clone() });
        }
    }

    Ok(())
}

/// Drop reserved-prefix keys (`STACKER_`/`DOCKER_`/`VAULT_`/`AGENT_`) from an
/// env file body. Used for the project-level runtime env union (`project/.env`),
/// which must not carry infra reserved keys; the per-app `env_file` merge keeps
/// them (e.g. `VAULT_DEV_ROOT_TOKEN_ID` must reach `vault/docker/prod/.env`).
/// The stamped render hash is unaffected — `hash_env_body_semantic` already
/// ignores these keys — so stripping does not trip the drift guard.
pub fn strip_reserved_env_keys(content: &str) -> String {
    let mut out = String::new();
    for line in content.lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        if RESERVED_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Content of the project env file (`environments.<env>.env_file`), which the
/// CLI ships as the config file with `destination_path: ".env"` — the `.env`
/// next to the compose. Used both for a deploy_app's own `config_files` and
/// for the copy stored in `project.metadata.config_files` by `stacker deploy`.
pub fn project_env_file_content(config_files: &Value) -> Option<&str> {
    config_files
        .as_array()?
        .iter()
        .find(|file| file.get("destination_path").and_then(Value::as_str) == Some(".env"))?
        .get("content")?
        .as_str()
}

/// Drop entries a `.env` line cannot carry — multiline values, invalid key
/// names — and name them (keys only) in a warning. A full deploy shipped no
/// secrets before, so such a secret is left out instead of failing the deploy.
fn drop_unrepresentable_env_entries(entries: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut dropped = Vec::new();
    let mut kept = BTreeMap::new();
    for (key, value) in entries {
        if is_valid_env_key(&key) && !value.contains('\n') && !value.contains('\r') {
            kept.insert(key, value);
        } else {
            dropped.push(key);
        }
    }
    if !dropped.is_empty() {
        tracing::warn!(
            ?dropped,
            "Leaving service secrets a .env line cannot carry out of the deploy .env"
        );
    }
    kept
}

/// The project env file with Vault service `secrets` layered in: a line whose
/// key a secret sets is replaced, missing keys are appended, everything else
/// (other keys, comments) is kept. What a full `stacker deploy` ships as the
/// `.env` next to the compose, so `${VAR:?}` interpolation finds the secrets.
pub fn layer_secrets_into_env_file(
    project_env_file: &str,
    secrets: &HashMap<String, String>,
) -> String {
    if secrets.is_empty() {
        return project_env_file.to_string();
    }
    let ordered: BTreeMap<String, String> = secrets
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    crate::services::env_model::reconcile_env_file_content(
        project_env_file,
        &format_env_body(&ordered),
    )
}

/// Layer the project runtime env union, lowest precedence first: env authored
/// on the apps (`stacker.yml`), then the project env file the user maintains,
/// then Vault service secrets. The union replaces `project/.env` wholesale, so
/// keys that only the project env file sets must be part of it.
fn layer_project_runtime_env(
    authored: &HashMap<String, String>,
    project_env_file: Option<&str>,
    service: &HashMap<String, String>,
) -> BTreeMap<String, String> {
    let project_env: HashMap<String, String> = project_env_file
        .map(crate::services::env_model::parse_env_assignments)
        .unwrap_or_default()
        .into_iter()
        .collect();
    reconcile_env_layers(&[
        EnvLayer {
            name: "base",
            entries: authored,
            include_in_inputs: false,
        },
        EnvLayer {
            name: "project_env_file",
            entries: &project_env,
            include_in_inputs: false,
        },
        EnvLayer {
            name: "service",
            entries: service,
            include_in_inputs: false,
        },
    ])
    .entries
}

/// Validate a project runtime env union before it is delivered to a deploy.
/// The union feeds the shared `<compose-dir>/.env`, so a malformed value in
/// any one app must fail loudly here instead of injecting lines into it.
fn validated_runtime_env_union(
    merged: BTreeMap<String, String>,
) -> Result<HashMap<String, String>> {
    // Reserved/stacker-owned keys (STACKER_/DOCKER_/VAULT_/AGENT_ prefixes,
    // DEPLOYMENT_HASH) can never be legal rendered env keys — but they
    // legitimately live in infra services' environments (e.g.
    // VAULT_DEV_LISTEN_ADDRESS for the vault container). One such key must
    // not poison the union and fail deploy_app/secrets push for every
    // service in the project: drop them from the union instead. They are set
    // literally under `environment:` in the compose, so nothing is lost.
    let mut reserved_keys: Vec<String> = Vec::new();
    let mut user = BTreeMap::new();
    for (key, value) in merged {
        if is_stacker_owned_env_key(&key) {
            reserved_keys.push(key);
        } else {
            user.insert(key, value);
        }
    }
    if !reserved_keys.is_empty() {
        tracing::warn!(
            ?reserved_keys,
            "Dropping reserved/stacker-owned keys from the project runtime env union"
        );
    }
    validate_env(&user)?;
    Ok(user.into_iter().collect())
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_uppercase() => {}
        _ => return false,
    }

    chars.all(|char| char == '_' || char.is_ascii_uppercase() || char.is_ascii_digit())
}

fn format_env_body(environment: &BTreeMap<String, String>) -> String {
    let mut body = String::new();
    for (key, value) in environment {
        body.push_str(key);
        body.push('=');
        body.push_str(value);
        body.push('\n');
    }
    body
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("{:x}", digest)
}

fn project_target(project: &Project) -> Option<String> {
    ["target", "deployment_target", "deploy_target"]
        .iter()
        .find_map(|key| {
            project
                .metadata
                .get(*key)
                .or_else(|| project.request_json.get(*key))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(ToOwned::to_owned)
        })
}

pub fn env_body_hash(content: &str) -> String {
    let body = content
        .strip_prefix("# stacker-render ")
        .and_then(|_| content.split_once('\n').map(|(_, body)| body))
        .unwrap_or(content);
    hash_env_body_semantic(body)
}

fn parse_header_version(header: &str) -> Option<u64> {
    header
        .split_whitespace()
        .find_map(|part| part.strip_prefix("version="))
        .and_then(|version| version.parse::<u64>().ok())
}

/// App environment rendering context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRenderContext {
    /// App code (e.g., "nginx", "postgres")
    pub code: String,
    /// App name
    pub name: String,
    /// Docker image
    pub image: String,
    /// Environment variables
    pub environment: HashMap<String, String>,
    /// Port mappings
    pub ports: Vec<PortMapping>,
    /// Volume mounts
    pub volumes: Vec<VolumeMount>,
    /// Domain configuration
    pub domain: Option<String>,
    /// SSL enabled
    pub ssl_enabled: bool,
    /// Network names
    pub networks: Vec<String>,
    /// Depends on (other app codes)
    pub depends_on: Vec<String>,
    /// Restart policy
    pub restart_policy: String,
    /// Resource limits
    pub resources: ResourceLimits,
    /// Labels
    pub labels: HashMap<String, String>,
    /// Healthcheck configuration
    pub healthcheck: Option<HealthCheck>,
    /// Container runtime override (e.g., "kata" for hardware isolation)
    pub runtime: Option<String>,
    /// command, entrypoint and the settings in `project_app.runtime`.
    #[serde(flatten)]
    pub run: AppRunSettings,
}

/// What the app runs and how, beyond image and wiring. See
/// shared-fixtures/api-contracts/stack-service-runtime-fields.json.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppRunSettings {
    pub command: Option<String>,
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub cap_add: Vec<String>,
    #[serde(default)]
    pub cap_drop: Vec<String>,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub replicas: Option<u32>,
    /// `deploy.resources.reservations.devices` entries, as stored.
    #[serde(default)]
    pub gpu_devices: Vec<Value>,
}

impl AppRunSettings {
    fn from_app(app: &ProjectApp) -> Self {
        let runtime = app.runtime.as_ref();
        let strings = |key: &str| -> Vec<String> {
            runtime
                .and_then(|r| r.get(key))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let deploy = runtime.and_then(|r| r.get("deploy"));
        Self {
            command: app.command.clone().filter(|c| !c.is_empty()),
            entrypoint: app.entrypoint.clone().filter(|e| !e.is_empty()),
            cap_add: strings("cap_add"),
            cap_drop: strings("cap_drop"),
            devices: strings("devices"),
            profiles: strings("profiles"),
            aliases: strings("aliases"),
            replicas: deploy
                .and_then(|d| d.get("replicas"))
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            gpu_devices: deploy
                .and_then(|d| d.pointer("/resources/reservations/devices"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortMapping {
    pub host: u16,
    pub container: u16,
    pub protocol: String,
}

/// True for a Compose named-volume reference (e.g. "postgres_data"), false
/// for a bind mount (paths starting with `.`, `/`, or `~`), which Compose
/// does not declare under top-level `volumes:`.
fn is_named_volume(source: &str) -> bool {
    !source.starts_with('.') && !source.starts_with('/') && !source.starts_with('~')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResourceLimits {
    pub cpu_limit: Option<String>,
    pub memory_limit: Option<String>,
    pub cpu_reservation: Option<String>,
    pub memory_reservation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheck {
    pub test: Vec<String>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<u32>,
    pub start_period: Option<String>,
}

/// ConfigRenderer - Renders and syncs app configurations
pub struct ConfigRenderer {
    tera: Tera,
    vault_service: Option<VaultService>,
    deployment_settings: DeploymentSettings,
}

impl ConfigRenderer {
    /// Create a new ConfigRenderer with embedded templates
    pub fn new() -> Result<Self> {
        let mut tera = Tera::default();

        // Register embedded templates
        tera.add_raw_template("docker-compose.yml.tera", DOCKER_COMPOSE_TEMPLATE)
            .context("Failed to add docker-compose template")?;
        tera.add_raw_template("service.tera", SERVICE_TEMPLATE)
            .context("Failed to add service template")?;

        // Env values are arbitrary user text and were interpolated raw into
        // the compose, so a value containing ": ", "#", a quote or a newline
        // produced a broken or silently re-parsed document. Quoting is done
        // by a filter rather than in the template because it has to escape,
        // not just wrap.
        tera.register_filter("yaml_quote", yaml_quote_filter);

        // Initialize Vault service if configured
        let vault_service =
            VaultService::from_env().map_err(|e| anyhow::anyhow!("Vault init error: {}", e))?;

        // Load deployment settings
        let deployment_settings = DeploymentSettings::default();

        Ok(Self {
            tera,
            vault_service,
            deployment_settings,
        })
    }

    /// Create ConfigRenderer with custom deployment settings
    pub fn with_settings(deployment_settings: DeploymentSettings) -> Result<Self> {
        let mut renderer = Self::new()?;
        renderer.deployment_settings = deployment_settings;
        Ok(renderer)
    }

    /// Get the base path for deployments
    pub fn base_path(&self) -> &str {
        self.deployment_settings.base_path()
    }

    /// Get the full deploy directory for a deployment hash
    pub fn deploy_dir(&self, deployment_hash: &str) -> String {
        self.deployment_settings.deploy_dir(deployment_hash)
    }

    /// Create ConfigRenderer with a custom Vault service (for testing)
    pub fn with_vault(vault_service: VaultService) -> Result<Self> {
        let mut renderer = Self::new()?;
        renderer.vault_service = Some(vault_service);
        Ok(renderer)
    }

    /// Render a full configuration bundle for a project
    pub async fn render_bundle(
        &self,
        pool: &PgPool,
        project: &Project,
        apps: &[ProjectApp],
        deployment_hash: &str,
    ) -> Result<ConfigBundle> {
        let mut app_contexts = Vec::new();
        let mut app_configs = HashMap::new();

        for app in apps.iter().filter(|a| a.is_enabled()) {
            let environment = self.resolve_app_environment(pool, project, app).await?;
            let mut context = self.project_app_to_context(app, environment.effective())?;
            crate::helpers::stacker_labels::insert_runtime_labels(
                &mut context.labels,
                Some(project.id),
                project_target(project).as_deref(),
                crate::helpers::stacker_labels::SCOPE_PROJECT,
                &app.code,
                &app.code,
            );
            app_contexts.push(context);

            let rendered_env = self.render_env_file(app, deployment_hash, &environment)?;
            let stack_code = format!("{}-{}", sanitize_project_name(&project.name), project.id);
            let config = AppConfig {
                content: rendered_env.content,
                content_type: "env".to_string(),
                destination_path: remote_runtime_env_path_for(&stack_code),
                file_mode: "0600".to_string(),
                owner: Some("trydirect".to_string()),
                group: Some("docker".to_string()),
            };
            app_configs.insert(app.code.clone(), config);
        }

        let compose_content = self.render_compose(&app_contexts, project)?;

        Ok(ConfigBundle {
            deployment_hash: deployment_hash.to_string(),
            version: 1,
            compose_content,
            app_configs,
            generated_at: chrono::Utc::now(),
        })
    }

    /// Convert a ProjectApp to a renderable context
    fn project_app_to_context(
        &self,
        app: &ProjectApp,
        environment: HashMap<String, String>,
    ) -> Result<AppRenderContext> {
        // Validate that the app has a non-empty image to prevent generating
        // `image: ` in docker-compose.yml (Docker interprets this as `:latest`
        // with no name, producing "invalid reference format" error)
        if app.image.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "App '{}' has no Docker image specified. Cannot generate docker-compose.yml \
                 with an empty image field.",
                app.code
            ));
        }

        // Parse ports from JSON
        let ports = self.parse_ports(&app.ports)?;

        // Parse volumes from JSON
        let volumes = self.parse_volumes(&app.volumes)?;

        // Parse networks from JSON
        let networks = self.parse_string_array(&app.networks)?;

        // Parse depends_on from JSON
        let depends_on = self.parse_string_array(&app.depends_on)?;

        // Parse resources from JSON
        let resources = self.parse_resources(&app.resources)?;

        // Parse labels from JSON
        let labels = self.parse_labels(&app.labels)?;

        // Parse healthcheck from JSON
        let healthcheck = self.parse_healthcheck(&app.healthcheck)?;

        Ok(AppRenderContext {
            code: app.code.clone(),
            name: app.name.clone(),
            image: app.image.clone(),
            environment,
            ports,
            volumes,
            domain: app.domain.clone(),
            ssl_enabled: app.ssl_enabled.unwrap_or(false),
            networks,
            depends_on,
            restart_policy: app
                .restart_policy
                .clone()
                .unwrap_or_else(|| "unless-stopped".to_string()),
            resources,
            labels,
            healthcheck,
            runtime: None,
            run: AppRunSettings::from_app(app),
        })
    }

    async fn resolve_app_environment(
        &self,
        pool: &PgPool,
        project: &Project,
        app: &ProjectApp,
    ) -> Result<ResolvedAppEnvironment> {
        Ok(ResolvedAppEnvironment {
            authored: self.parse_environment(&app.environment)?,
            service: self.load_service_secrets(pool, project, app).await?,
        })
    }

    async fn load_service_secrets(
        &self,
        pool: &PgPool,
        project: &Project,
        app: &ProjectApp,
    ) -> Result<HashMap<String, String>> {
        let secrets =
            db::remote_secret::list_service_secrets(pool, &project.user_id, project.id, &app.code)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Failed to load service secret metadata: {}", error)
                })?;

        if secrets.is_empty() {
            return Ok(HashMap::new());
        }

        let vault = self.vault_service.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Vault is required to render service secrets for app '{}'",
                app.code
            )
        })?;

        let mut service_secrets = HashMap::new();
        for secret in secrets {
            let value = vault
                .fetch_secret_value(&secret.vault_path)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to fetch service secret '{}' for app '{}': {}",
                        secret.name,
                        app.code,
                        error
                    )
                })?;
            service_secrets.insert(secret.name, value);
        }

        Ok(service_secrets)
    }

    /// Parse environment JSON to HashMap
    fn parse_environment(&self, env: &Option<Value>) -> Result<HashMap<String, String>> {
        Ok(normalize_optional_json_env(env.as_ref())
            .into_iter()
            .collect())
    }

    /// Parse ports JSON to Vec<PortMapping>
    fn parse_ports(&self, ports: &Option<Value>) -> Result<Vec<PortMapping>> {
        match ports {
            Some(Value::Array(arr)) => {
                let mut result = Vec::new();
                for item in arr {
                    if let Value::Object(map) = item {
                        let host = map.get("host").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                        let container =
                            map.get("container").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                        let protocol = map
                            .get("protocol")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tcp")
                            .to_string();
                        if host > 0 && container > 0 {
                            result.push(PortMapping {
                                host,
                                container,
                                protocol,
                            });
                        }
                    } else if let Value::String(s) = item {
                        // Handle string format: "8080:80" or "8080:80/tcp"
                        if let Some((host_str, rest)) = s.split_once(':') {
                            let (container_str, protocol) = rest
                                .split_once('/')
                                .map(|(c, p)| (c, p.to_string()))
                                .unwrap_or((rest, "tcp".to_string()));
                            if let (Ok(host), Ok(container)) =
                                (host_str.parse::<u16>(), container_str.parse::<u16>())
                            {
                                result.push(PortMapping {
                                    host,
                                    container,
                                    protocol,
                                });
                            }
                        }
                    }
                }
                Ok(result)
            }
            None => Ok(Vec::new()),
            _ => Ok(Vec::new()),
        }
    }

    /// Parse volumes JSON to Vec<VolumeMount>
    fn parse_volumes(&self, volumes: &Option<Value>) -> Result<Vec<VolumeMount>> {
        match volumes {
            Some(Value::Array(arr)) => {
                let mut result = Vec::new();
                for item in arr {
                    if let Value::Object(map) = item {
                        // Support both "source"/"target" and "host_path"/"container_path" keys
                        let source = map
                            .get("source")
                            .or_else(|| map.get("host_path"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let raw_target = map
                            .get("target")
                            .or_else(|| map.get("container_path"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        // Strip `:ro` / `:rw` suffix that may be embedded in the target path
                        let (target, suffix_ro) = if raw_target.ends_with(":ro") {
                            (raw_target.trim_end_matches(":ro").to_string(), true)
                        } else if raw_target.ends_with(":rw") {
                            (raw_target.trim_end_matches(":rw").to_string(), false)
                        } else {
                            (raw_target, false)
                        };

                        let read_only = map
                            .get("read_only")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(suffix_ro);
                        if !source.is_empty() && !target.is_empty() {
                            result.push(VolumeMount {
                                source,
                                target,
                                read_only,
                            });
                        }
                    } else if let Value::String(s) = item {
                        // Handle string format: "/host:/container" or "/host:/container:ro"
                        let parts: Vec<&str> = s.split(':').collect();
                        if parts.len() >= 2 {
                            result.push(VolumeMount {
                                source: parts[0].to_string(),
                                target: parts[1].to_string(),
                                read_only: parts.get(2).map(|p| *p == "ro").unwrap_or(false),
                            });
                        }
                    }
                }
                Ok(result)
            }
            None => Ok(Vec::new()),
            _ => Ok(Vec::new()),
        }
    }

    /// Parse JSON array to Vec<String>
    fn parse_string_array(&self, value: &Option<Value>) -> Result<Vec<String>> {
        match value {
            Some(Value::Array(arr)) => Ok(arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()),
            None => Ok(Vec::new()),
            _ => Ok(Vec::new()),
        }
    }

    /// Parse resources JSON to ResourceLimits
    fn parse_resources(&self, resources: &Option<Value>) -> Result<ResourceLimits> {
        match resources {
            Some(Value::Object(map)) => Ok(ResourceLimits {
                cpu_limit: map
                    .get("cpu_limit")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                memory_limit: map
                    .get("memory_limit")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                cpu_reservation: map
                    .get("cpu_reservation")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                memory_reservation: map
                    .get("memory_reservation")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            }),
            None => Ok(ResourceLimits::default()),
            _ => Ok(ResourceLimits::default()),
        }
    }

    /// Parse labels JSON to HashMap
    fn parse_labels(&self, labels: &Option<Value>) -> Result<HashMap<String, String>> {
        match labels {
            Some(Value::Object(map)) => {
                let mut result = HashMap::new();
                for (k, v) in map {
                    if let Value::String(s) = v {
                        result.insert(k.clone(), s.clone());
                    }
                }
                Ok(result)
            }
            None => Ok(HashMap::new()),
            _ => Ok(HashMap::new()),
        }
    }

    /// Parse healthcheck JSON
    fn parse_healthcheck(&self, healthcheck: &Option<Value>) -> Result<Option<HealthCheck>> {
        match healthcheck {
            Some(Value::Object(map)) => {
                let test: Vec<String> = map
                    .get("test")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();

                if test.is_empty() {
                    return Ok(None);
                }

                Ok(Some(HealthCheck {
                    test,
                    interval: map
                        .get("interval")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    timeout: map
                        .get("timeout")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    retries: map
                        .get("retries")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    start_period: map
                        .get("start_period")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                }))
            }
            None => Ok(None),
            _ => Ok(None),
        }
    }

    /// Render docker-compose.yml from app contexts
    fn render_compose(&self, apps: &[AppRenderContext], project: &Project) -> Result<String> {
        let mut context = TeraContext::new();
        context.insert("apps", apps);
        context.insert("project_name", &project.name);
        context.insert("project_id", &project.stack_id.to_string());
        context.insert("env_file", compose_env_file_reference());

        // The top-level `networks:` block must declare whatever name the
        // per-app `networks:` list actually references (usually
        // "default_network", resolved from the project's own network
        // config — see `ProjectAppService::default_network_from_project`).
        // `project.metadata["network"]` is an unrelated, never-populated
        // field; falling back to it (or to the "trydirect_network" literal)
        // when apps already carry a real network name produced a top-level
        // declaration that didn't match any app's `networks:` entry —
        // "service X refers to undefined network default_network".
        let default_network = apps
            .iter()
            .find_map(|app| app.networks.first().cloned())
            .or_else(|| {
                project
                    .metadata
                    .get("network")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "trydirect_network".to_string());
        // "default_network" is the platform's shared external network — the
        // agent/status-panel and every project's containers all attach to
        // the *same*, pre-existing host network by that literal name (see
        // `forms::project::network::Network::default()` and
        // `compose_service_sync::upsert_external_network`, which both
        // always mark it `external: true`). Declaring it here as a plain
        // `driver: bridge` network instead makes `docker compose -p
        // <project> up` create a brand new project-scoped network
        // (`<project>_default_network`) rather than joining the real
        // shared one — the redeployed container ends up isolated from the
        // rest of the stack (DNS lookups for sibling services fail). See
        // GH #237. Any other network name (the "trydirect_network"
        // fallback) keeps its own project-scoped bridge network, matching
        // `Network::into()`'s `is_default` check.
        let default_network_is_external = default_network == "default_network";
        context.insert("default_network", &default_network);
        context.insert("default_network_is_external", &default_network_is_external);

        // Same class of bug as the network mismatch above (GH #211): the
        // per-service `volumes:` list can reference a named volume (e.g.
        // "postgres_data"), but nothing declared it at the top level, so
        // `docker compose` rejected the file with "service X refers to
        // undefined volume postgres_data". Declare every named volume
        // actually referenced by a service — bind mounts (paths starting
        // with `.`, `/`, or `~`) are left alone, since those aren't
        // declared under top-level `volumes:` at all.
        let mut named_volumes: Vec<String> = Vec::new();
        for app in apps {
            for vol in &app.volumes {
                if is_named_volume(&vol.source) && !named_volumes.contains(&vol.source) {
                    named_volumes.push(vol.source.clone());
                }
            }
        }
        context.insert("named_volumes", &named_volumes);

        self.tera
            .render("docker-compose.yml.tera", &context)
            .context("Failed to render docker-compose.yml template")
    }

    /// Render .env file for a specific app
    fn render_env_file(
        &self,
        app: &ProjectApp,
        deployment_hash: &str,
        environment: &ResolvedAppEnvironment,
    ) -> Result<RenderedEnv> {
        let mut generated =
            HashMap::from([("DEPLOYMENT_HASH".to_string(), deployment_hash.to_string())]);

        if let Some(domain) = &app.domain {
            generated.insert("APP_DOMAIN".to_string(), domain.clone());
        }
        if app.ssl_enabled.unwrap_or(false) {
            generated.insert("SSL_ENABLED".to_string(), "true".to_string());
        }

        render_env(EnvRenderInput {
            base: environment.authored.clone(),
            generated,
            service: environment.service.clone(),
            generated_at: chrono::Utc::now(),
            ..EnvRenderInput::default()
        })
        .context("Failed to render env file")
    }

    /// Render a single app runtime env config without storing it.
    pub async fn render_app_env_config(
        &self,
        pool: &PgPool,
        app: &ProjectApp,
        project: &Project,
        deployment_hash: &str,
    ) -> Result<(AppConfig, String)> {
        let environment = self.resolve_app_environment(pool, project, app).await?;
        let rendered_env = self.render_env_file(app, deployment_hash, &environment)?;
        let stack_code = format!("{}-{}", sanitize_project_name(&project.name), project.id);
        let config = AppConfig {
            content: rendered_env.content,
            content_type: "env".to_string(),
            destination_path: remote_runtime_env_path_for(&stack_code),
            file_mode: "0600".to_string(),
            owner: Some("trydirect".to_string()),
            group: Some("docker".to_string()),
        };

        Ok((config, rendered_env.hash))
    }

    /// Union runtime env across the project's enabled apps.
    ///
    /// Compose `${VAR}` interpolation resolves the single `.env` next to the
    /// compose file for the whole file at once, so an aggregated compose
    /// cannot be fed one service at a time: the deploy payload must carry
    /// every service's environment. Layers, lowest first (see
    /// [`layer_project_runtime_env`]): env authored on the apps, the project
    /// env file (`project_env_file`, the content shipped as `.env`), Vault
    /// service secrets. Within a layer apps are merged in `deploy_order`
    /// (later wins). The union is validated like any rendered env so a
    /// malformed value in one app cannot inject lines into the shared
    /// runtime `.env`.
    pub async fn resolve_project_runtime_env(
        &self,
        pool: &PgPool,
        project: &Project,
        project_env_file: Option<&str>,
    ) -> Result<HashMap<String, String>> {
        let apps = db::project_app::fetch_by_project(pool, project.id)
            .await
            .map_err(|error| {
                anyhow::anyhow!("Failed to load project apps for runtime env: {error}")
            })?;
        let mut authored = HashMap::new();
        let mut service = HashMap::new();
        for app in apps.iter().filter(|app| app.is_enabled()) {
            let environment = self.resolve_app_environment(pool, project, app).await?;
            authored.extend(environment.authored);
            service.extend(environment.service);
        }
        validated_runtime_env_union(layer_project_runtime_env(
            &authored,
            project_env_file,
            &service,
        ))
    }

    /// Vault service secrets of the project's enabled apps (later app in
    /// `deploy_order` wins), validated like the runtime env union and without
    /// reserved keys. A full `stacker deploy` layers them over the project env
    /// file (see [`layer_secrets_into_env_file`]); Vault is only contacted when
    /// the project has service secrets at all.
    pub async fn resolve_project_service_secrets(
        &self,
        pool: &PgPool,
        project: &Project,
    ) -> Result<HashMap<String, String>> {
        let apps = db::project_app::fetch_by_project(pool, project.id)
            .await
            .map_err(|error| {
                anyhow::anyhow!("Failed to load project apps for service secrets: {error}")
            })?;
        let mut service = BTreeMap::new();
        for app in apps.iter().filter(|app| app.is_enabled()) {
            service.extend(self.load_service_secrets(pool, project, app).await?);
        }
        validated_runtime_env_union(drop_unrepresentable_env_entries(service))
    }

    /// Vault service secrets stored for `app_code` of the project
    /// (`stacker secrets set --scope service --service <app_code>`), validated
    /// like [`Self::resolve_project_service_secrets`]. Unlike that one it
    /// does not need a `project_app` row: a project linked to a repository
    /// may have none, and its secrets are keyed by the app code alone. Vault
    /// is contacted only when such secrets exist.
    pub async fn resolve_service_secrets_for_app_code(
        &self,
        pool: &PgPool,
        project: &Project,
        app_code: &str,
    ) -> Result<HashMap<String, String>> {
        let secrets =
            db::remote_secret::list_service_secrets(pool, &project.user_id, project.id, app_code)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Failed to load service secret metadata: {}", error)
                })?;
        if secrets.is_empty() {
            return Ok(HashMap::new());
        }
        let vault = self.vault_service.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Vault is required to render service secrets for app '{}'",
                app_code
            )
        })?;
        let mut service = BTreeMap::new();
        for secret in secrets {
            let value = vault
                .fetch_secret_value(&secret.vault_path)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to fetch service secret '{}' for app '{}': {}",
                        secret.name,
                        app_code,
                        error
                    )
                })?;
            service.insert(secret.name, value);
        }
        validated_runtime_env_union(drop_unrepresentable_env_entries(service))
    }

    /// Sync all app configs to Vault
    pub async fn sync_to_vault(&self, bundle: &ConfigBundle) -> Result<SyncResult, VaultError> {
        let vault = match &self.vault_service {
            Some(v) => v,
            None => return Err(VaultError::NotConfigured),
        };

        let mut synced = Vec::new();
        let mut failed = Vec::new();

        // Store docker-compose.yml as a special config
        let compose_config = AppConfig {
            content: bundle.compose_content.clone(),
            content_type: "yaml".to_string(),
            destination_path: format!(
                "{}/docker-compose.yml",
                self.deploy_dir(&bundle.deployment_hash)
            ),
            file_mode: "0644".to_string(),
            owner: Some("trydirect".to_string()),
            group: Some("docker".to_string()),
        };

        match vault
            .store_app_config(&bundle.deployment_hash, "_compose", &compose_config)
            .await
        {
            Ok(()) => synced.push("_compose".to_string()),
            Err(e) => {
                tracing::error!("Failed to sync compose config: {}", e);
                failed.push(("_compose".to_string(), e.to_string()));
            }
        }

        // Store per-app .env configs - use {app_code}_env key to separate from compose
        for (app_code, config) in &bundle.app_configs {
            let env_key = format!("{}_env", app_code);
            match vault
                .store_app_config(&bundle.deployment_hash, &env_key, config)
                .await
            {
                Ok(()) => synced.push(env_key),
                Err(e) => {
                    tracing::error!("Failed to sync .env config for {}: {}", app_code, e);
                    failed.push((app_code.clone(), e.to_string()));
                }
            }
        }

        Ok(SyncResult {
            synced,
            failed,
            version: bundle.version,
            synced_at: chrono::Utc::now(),
        })
    }

    /// Sync a single app config to Vault (for incremental updates)
    pub async fn sync_app_to_vault(
        &self,
        pool: &PgPool,
        app: &ProjectApp,
        project: &Project,
        deployment_hash: &str,
    ) -> Result<String, VaultError> {
        tracing::debug!(
            "Syncing config for app {} (deployment {}) to Vault",
            app.code,
            deployment_hash
        );
        let vault = match &self.vault_service {
            Some(v) => v,
            None => return Err(VaultError::NotConfigured),
        };

        let (config, config_hash) = self
            .render_app_env_config(pool, app, project, deployment_hash)
            .await
            .map_err(|e| VaultError::Other(format!("Render failed: {}", e)))?;

        tracing::debug!(
            "Storing .env config for app {} at path {} in Vault",
            app.code,
            config.destination_path
        );
        // Use {app_code}_env key to store .env files separately from compose
        let env_key = format!("{}_env", app.code);
        vault
            .store_app_config(deployment_hash, &env_key, &config)
            .await?;

        Ok(config_hash)
    }
}

/// Result of syncing configs to Vault
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub synced: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub version: u64,
    pub synced_at: chrono::DateTime<chrono::Utc>,
}

impl SyncResult {
    pub fn is_success(&self) -> bool {
        self.failed.is_empty()
    }
}

// ============================================================================
// Embedded Templates
// ============================================================================

/// Docker Compose template using Tera syntax
/// Tera filter: render a value as a double-quoted YAML scalar with escapes.
///
/// Shares [`crate::cli::generator::compose::yaml_quote`] with the CLI
/// generator so both renderers escape identically — the CLI-side half of this
/// was GH #251, and this template had the same defect.
fn yaml_quote_filter(
    value: &tera::Value,
    _args: &HashMap<String, tera::Value>,
) -> tera::Result<tera::Value> {
    let raw = value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    Ok(tera::Value::String(
        crate::cli::generator::compose::yaml_quote(&raw),
    ))
}

const DOCKER_COMPOSE_TEMPLATE: &str = r#"# Generated by TryDirect ConfigRenderer
# Project: {{ project_name }}
# Generated at: {{ now() | date(format="%Y-%m-%d %H:%M:%S UTC") }}

version: '3.8'

services:
{% for app in apps %}
  {{ app.code }}:
    image: {{ app.image }}
    container_name: {{ app.code }}
    env_file:
      - {{ env_file }}
{% if app.runtime %}
    runtime: {{ app.runtime }}
{% endif %}
{% if app.command %}
    command: {{ app.command | yaml_quote }}
{% endif %}
{% if app.entrypoint %}
    entrypoint: {{ app.entrypoint | yaml_quote }}
{% endif %}
    restart: {{ app.restart_policy | yaml_quote }}
{% if app.profiles | length > 0 %}
    profiles: {{ app.profiles | json_encode() }}
{% endif %}
{% if app.cap_add | length > 0 %}
    cap_add: {{ app.cap_add | json_encode() }}
{% endif %}
{% if app.cap_drop | length > 0 %}
    cap_drop: {{ app.cap_drop | json_encode() }}
{% endif %}
{% if app.devices | length > 0 %}
    devices: {{ app.devices | json_encode() }}
{% endif %}
{% if app.environment | length > 0 %}
    environment:
{% for key, value in app.environment %}{% set entry = key ~ "=" ~ value %}
      - {{ entry | yaml_quote }}
{% endfor %}
{% endif %}
{% if app.ports | length > 0 %}
    ports:
{% for port in app.ports %}
      - "{{ port.host }}:{{ port.container }}{% if port.protocol != 'tcp' %}/{{ port.protocol }}{% endif %}"
{% endfor %}
{% endif %}
{% if app.volumes | length > 0 %}
    volumes:
{% for vol in app.volumes %}
      - {{ vol.source }}:{{ vol.target }}{% if vol.read_only %}:ro{% endif %}

{% endfor %}
{% endif %}
    networks:
{% if app.networks | length > 0 %}
{% for network in app.networks %}
{% if app.aliases | length > 0 %}
      {{ network }}:
        aliases: {{ app.aliases | json_encode() }}
{% else %}
      - {{ network }}
{% endif %}
{% endfor %}
{% elif app.aliases | length > 0 %}
      {{ default_network }}:
        aliases: {{ app.aliases | json_encode() }}
{% else %}
      - {{ default_network }}
{% endif %}
{% if app.depends_on | length > 0 %}
    depends_on:
{% for dep in app.depends_on %}
      - {{ dep }}
{% endfor %}
{% endif %}
{% if app.labels | length > 0 %}
    labels:
{% for key, value in app.labels %}
      {{ key }}: "{{ value }}"
{% endfor %}
{% endif %}
{% if app.healthcheck %}
    healthcheck:
      test: {{ app.healthcheck.test | json_encode() }}
{% if app.healthcheck.interval %}
      interval: {{ app.healthcheck.interval }}
{% endif %}
{% if app.healthcheck.timeout %}
      timeout: {{ app.healthcheck.timeout }}
{% endif %}
{% if app.healthcheck.retries %}
      retries: {{ app.healthcheck.retries }}
{% endif %}
{% if app.healthcheck.start_period %}
      start_period: {{ app.healthcheck.start_period }}
{% endif %}
{% endif %}
{% set has_limits = app.resources.memory_limit or app.resources.cpu_limit %}
{% set has_gpu = app.gpu_devices | length > 0 %}
{% if has_limits or has_gpu or app.replicas is number %}
    deploy:
{% if app.replicas is number %}
      replicas: {{ app.replicas }}
{% endif %}
{% if has_limits or has_gpu %}
      resources:
{% if has_limits %}
        limits:
{% if app.resources.memory_limit %}
          memory: {{ app.resources.memory_limit }}
{% endif %}
{% if app.resources.cpu_limit %}
          cpus: '{{ app.resources.cpu_limit }}'
{% endif %}
{% endif %}
{% set limit_reservations = has_limits and (app.resources.memory_reservation or app.resources.cpu_reservation) %}
{% if limit_reservations or has_gpu %}
        reservations:
{% if limit_reservations and app.resources.memory_reservation %}
          memory: {{ app.resources.memory_reservation }}
{% endif %}
{% if limit_reservations and app.resources.cpu_reservation %}
          cpus: '{{ app.resources.cpu_reservation }}'
{% endif %}
{% if has_gpu %}
          devices: {{ app.gpu_devices | json_encode() }}
{% endif %}
{% endif %}
{% endif %}
{% endif %}

{% endfor %}
networks:
  {{ default_network }}:
{% if default_network_is_external %}
    external: true
{% else %}
    driver: bridge
{% endif %}
{% if named_volumes | length > 0 %}
volumes:
{% for vol in named_volumes %}
  {{ vol }}:
{% endfor %}
{% endif %}
"#;

/// Individual service template (for partial updates)
const SERVICE_TEMPLATE: &str = r#"
  {{ app.code }}:
    image: {{ app.image }}
    container_name: {{ app.code }}
    restart: {{ app.restart_policy }}
{% if app.environment | length > 0 %}
    environment:
{% for key, value in app.environment %}{% set entry = key ~ "=" ~ value %}
      - {{ entry | yaml_quote }}
{% endfor %}
{% endif %}
{% if app.ports | length > 0 %}
    ports:
{% for port in app.ports %}
      - "{{ port.host }}:{{ port.container }}"
{% endfor %}
{% endif %}
    networks:
      - {{ default_network }}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_environment_object() {
        let renderer = ConfigRenderer::new().unwrap();
        let env = Some(json!({
            "DATABASE_URL": "postgres://localhost/db",
            "PORT": 8080,
            "DEBUG": true
        }));
        let result = renderer.parse_environment(&env).unwrap();
        assert_eq!(
            result.get("DATABASE_URL").unwrap(),
            "postgres://localhost/db"
        );
        assert_eq!(result.get("PORT").unwrap(), "8080");
        assert_eq!(result.get("DEBUG").unwrap(), "true");
    }

    #[test]
    fn test_parse_environment_array() {
        let renderer = ConfigRenderer::new().unwrap();
        let env = Some(json!(["DATABASE_URL=postgres://localhost/db", "PORT=8080"]));
        let result = renderer.parse_environment(&env).unwrap();
        assert_eq!(
            result.get("DATABASE_URL").unwrap(),
            "postgres://localhost/db"
        );
        assert_eq!(result.get("PORT").unwrap(), "8080");
    }

    #[test]
    fn render_env_applies_precedence() {
        let generated_at = chrono::DateTime::parse_from_rfc3339("2026-05-13T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let rendered = render_env(EnvRenderInput {
            version: 7,
            generated_at,
            base: HashMap::from([
                ("SHARED".to_string(), "base".to_string()),
                ("BASE_ONLY".to_string(), "yes".to_string()),
            ]),
            generated: HashMap::new(),
            server: HashMap::from([("SHARED".to_string(), "server".to_string())]),
            inherit_server_secrets: true,
            service: HashMap::from([("SHARED".to_string(), "service".to_string())]),
            compose_environment: HashMap::from([("SHARED".to_string(), "compose".to_string())]),
        })
        .unwrap();

        assert!(rendered.content.contains("BASE_ONLY=yes\n"));
        assert!(rendered.content.contains("SHARED=compose\n"));
        assert_eq!(
            rendered.inputs,
            vec!["base", "server", "service", "compose"]
        );
    }

    #[test]
    fn render_env_skips_server_layer_without_opt_in() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("VALUE".to_string(), "base".to_string())]),
            server: HashMap::from([("VALUE".to_string(), "server".to_string())]),
            inherit_server_secrets: false,
            ..EnvRenderInput::default()
        })
        .unwrap();

        assert!(rendered.content.contains("VALUE=base\n"));
        assert_eq!(rendered.inputs, vec!["base"]);
    }

    #[test]
    fn render_env_deletion_removes_missing_service_key() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("KEEP".to_string(), "yes".to_string())]),
            service: HashMap::new(),
            ..EnvRenderInput::default()
        })
        .unwrap();

        assert!(rendered.content.contains("KEEP=yes\n"));
        assert!(!rendered.content.contains("S3_BUCKET="));
    }

    #[test]
    fn render_env_generated_layer_overrides_authored_value() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("DEPLOYMENT_HASH".to_string(), "stale".to_string())]),
            generated: HashMap::from([("DEPLOYMENT_HASH".to_string(), "fresh".to_string())]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        assert!(rendered.content.contains("DEPLOYMENT_HASH=fresh\n"));
        assert!(!rendered.inputs.contains(&"generated"));
    }

    #[test]
    fn render_env_rejects_reserved_prefix() {
        let result = render_env(EnvRenderInput {
            base: HashMap::from([("STACKER_TOKEN".to_string(), "secret".to_string())]),
            ..EnvRenderInput::default()
        });

        assert_eq!(
            result.unwrap_err(),
            EnvRenderError::ReservedKey {
                key: "STACKER_TOKEN".to_string()
            }
        );
    }

    #[test]
    fn render_env_allows_reserved_from_service_layer() {
        // Vault service secrets may carry reserved keys (e.g. VAULT_DEV_ROOT_TOKEN_ID)
        // that must reach the app env_file; only user-authored (base) is rejected.
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("RUST_LOG".to_string(), "info".to_string())]),
            service: HashMap::from([(
                "VAULT_DEV_ROOT_TOKEN_ID".to_string(),
                "root-token".to_string(),
            )]),
            ..EnvRenderInput::default()
        })
        .expect("service-layer reserved key must not fail the render");

        assert!(
            rendered
                .content
                .contains("VAULT_DEV_ROOT_TOKEN_ID=root-token"),
            "reserved service key must be rendered into the env body; got:\n{}",
            rendered.content
        );
    }

    #[test]
    fn render_env_still_rejects_reserved_in_base_with_service_layer() {
        // A reserved key in base is rejected even when a service layer is present.
        let result = render_env(EnvRenderInput {
            base: HashMap::from([("VAULT_TOKEN".to_string(), "x".to_string())]),
            service: HashMap::from([("RUST_LOG".to_string(), "info".to_string())]),
            ..EnvRenderInput::default()
        });

        assert_eq!(
            result.unwrap_err(),
            EnvRenderError::ReservedKey {
                key: "VAULT_TOKEN".to_string()
            }
        );
    }

    #[test]
    fn strip_reserved_env_keys_drops_reserved_prefixes_only() {
        let content = "\
# stacker-render version=1 hash=h generated_at=now inputs=service
RUST_LOG=info
VAULT_DEV_ROOT_TOKEN_ID=root-token
POSTGRES_PASSWORD=pw
AGENT_HOST=h
";
        let stripped = strip_reserved_env_keys(content);

        assert!(stripped.contains("RUST_LOG=info"));
        assert!(stripped.contains("POSTGRES_PASSWORD=pw"));
        assert!(!stripped.contains("VAULT_DEV_ROOT_TOKEN_ID"));
        assert!(!stripped.contains("AGENT_HOST"));
        // Header preserved.
        assert!(stripped.contains("# stacker-render "));
    }

    #[test]
    fn strip_reserved_env_keys_preserves_semantic_hash() {
        // hash_env_body_semantic ignores reserved keys, so stripping them must
        // not change the stamped hash (drift guard stays green).
        let with_reserved = "RUST_LOG=info\nVAULT_DEV_ROOT_TOKEN_ID=root\nPOSTGRES_PASSWORD=pw\n";
        let without_reserved = "RUST_LOG=info\nPOSTGRES_PASSWORD=pw\n";
        assert_eq!(
            hash_env_body_semantic(with_reserved),
            hash_env_body_semantic(without_reserved),
            "hash must be invariant to reserved keys"
        );
    }

    #[test]
    fn render_env_rejects_bad_key_name() {
        let result = render_env(EnvRenderInput {
            base: HashMap::from([("lowercase".to_string(), "value".to_string())]),
            ..EnvRenderInput::default()
        });

        assert_eq!(
            result.unwrap_err(),
            EnvRenderError::InvalidKey {
                key: "lowercase".to_string()
            }
        );
    }

    #[test]
    fn render_env_rejects_multiline_value() {
        let result = render_env(EnvRenderInput {
            base: HashMap::from([("SECRET".to_string(), "line1\nline2".to_string())]),
            ..EnvRenderInput::default()
        });

        assert_eq!(
            result.unwrap_err(),
            EnvRenderError::MultilineValue {
                key: "SECRET".to_string()
            }
        );
    }

    #[test]
    fn validated_runtime_env_union_rejects_newline_injection() {
        // Regression: the union feeds the shared <compose-dir>/.env as naive
        // KEY=VALUE lines — a multiline value in any one app would inject
        // extra keys into compose ${VAR} interpolation.
        let poisoned = BTreeMap::from([("GOOD".to_string(), "value\nINJECTED=evil".to_string())]);
        assert!(validated_runtime_env_union(poisoned).is_err());
    }

    #[test]
    fn validated_runtime_env_union_accepts_clean_secrets() {
        let merged = BTreeMap::from([
            ("S3_TEST_MARKER".to_string(), "test-123".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "pg-secret".to_string()),
        ]);
        let union = validated_runtime_env_union(merged).expect("clean union passes");
        assert_eq!(union.len(), 2);
        assert_eq!(union["POSTGRES_PASSWORD"], "pg-secret");
    }

    #[test]
    fn validated_runtime_env_union_skips_reserved_keys_instead_of_failing() {
        // Regression: one infra key (e.g. VAULT_DEV_LISTEN_ADDRESS from the
        // vault service environment) failed the whole render with "Reserved
        // env key ... not allowed", breaking deploy_app / secrets push for
        // every service in the project. Reserved/stacker-owned keys are
        // dropped from the union instead; user keys still validate.
        let merged = BTreeMap::from([
            (
                "VAULT_DEV_LISTEN_ADDRESS".to_string(),
                "0.0.0.0:8200".to_string(),
            ),
            ("S3_TEST_MARKER".to_string(), "test-123".to_string()),
        ]);
        let union = validated_runtime_env_union(merged).expect("reserved keys must be skipped");
        assert_eq!(union.len(), 1);
        assert_eq!(union["S3_TEST_MARKER"], "test-123");
        assert!(!union.contains_key("VAULT_DEV_LISTEN_ADDRESS"));
    }

    fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn project_runtime_env_keeps_keys_that_only_the_project_env_file_sets() {
        // Regression (syncopia, 2026-11-27): the union replaced project/.env
        // without the project env file, so GRAFANA_ADMIN_PASSWORD — set only
        // in docker/prod/.env — vanished and `${GRAFANA_ADMIN_PASSWORD:?}`
        // failed interpolation.
        let layered = layer_project_runtime_env(
            &env_map(&[("NODE_ENV", "production")]),
            Some("GRAFANA_ADMIN_PASSWORD=from-file\n# note\nWEBSITE_IMAGE=org/site\n"),
            &env_map(&[("POSTGRES_PASSWORD", "from-vault")]),
        );

        assert_eq!(layered["GRAFANA_ADMIN_PASSWORD"], "from-file");
        assert_eq!(layered["WEBSITE_IMAGE"], "org/site");
        assert_eq!(layered["NODE_ENV"], "production");
        assert_eq!(layered["POSTGRES_PASSWORD"], "from-vault");
    }

    #[test]
    fn project_runtime_env_precedence_is_authored_then_file_then_vault() {
        let layered = layer_project_runtime_env(
            &env_map(&[("A", "authored"), ("B", "authored")]),
            Some("A=file\nB=file\n"),
            &env_map(&[("B", "vault")]),
        );

        // Placeholder values authored in stacker.yml must not shadow the
        // project env file, and Vault secrets win over both.
        assert_eq!(layered["A"], "file");
        assert_eq!(layered["B"], "vault");
    }

    #[test]
    fn project_runtime_env_without_a_project_env_file_is_authored_then_vault() {
        let layered = layer_project_runtime_env(
            &env_map(&[("A", "authored"), ("B", "authored")]),
            None,
            &env_map(&[("B", "vault")]),
        );

        assert_eq!(layered["A"], "authored");
        assert_eq!(layered["B"], "vault");
    }

    #[test]
    fn layer_secrets_into_env_file_overrides_and_appends_keeping_the_rest() {
        // Full `stacker deploy` used to ship docker/prod/.env as-is, so
        // `${POSTGRES_PASSWORD:?}` failed although the secret was in Vault.
        let layered = layer_secrets_into_env_file(
            "# project env\nGRAFANA_ADMIN_PASSWORD=g\nPOSTGRES_PASSWORD=placeholder\nWEBSITE_IMAGE=org/site\n", // pragma: allowlist secret
            &env_map(&[
                ("POSTGRES_PASSWORD", "from-vault"),
                ("ZITADEL_MASTERKEY", "mk"),
            ]),
        );

        let parsed = crate::services::env_model::parse_env_assignments(&layered);
        assert_eq!(parsed["POSTGRES_PASSWORD"], "from-vault");
        assert_eq!(parsed["ZITADEL_MASTERKEY"], "mk");
        assert_eq!(parsed["GRAFANA_ADMIN_PASSWORD"], "g");
        assert_eq!(parsed["WEBSITE_IMAGE"], "org/site");
        assert!(layered.contains("# project env"), "{layered}");
        assert_eq!(
            layered.matches("POSTGRES_PASSWORD=").count(),
            1,
            "overridden key must appear once:\n{layered}"
        );
    }

    #[test]
    fn drop_unrepresentable_env_entries_leaves_out_what_a_env_line_cannot_carry() {
        let kept = drop_unrepresentable_env_entries(BTreeMap::from([
            ("PEM_KEY".to_string(), "line1\nline2".to_string()),
            ("CR_VALUE".to_string(), "a\rb".to_string()),
            ("BAD-KEY".to_string(), "x".to_string()),
            ("APP_SETTING".to_string(), "kept".to_string()),
        ]));

        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept["APP_SETTING"], "kept");
    }

    #[test]
    fn layer_secrets_into_env_file_without_secrets_is_unchanged() {
        let original = "A=1\n# c\nB=2\n";
        assert_eq!(
            layer_secrets_into_env_file(original, &HashMap::new()),
            original
        );
    }

    #[test]
    fn project_env_file_content_picks_the_compose_root_env_only() {
        let config_files = serde_json::json!([
            {"destination_path": "docker-compose.yml", "content": "services: {}\n"},
            {"destination_path": "upload/docker/prod/.env", "content": "APP=1\n"},
            {"destination_path": "/home/trydirect/project/.env", "content": "RENDERED=1\n"},
            {"destination_path": ".env", "content": "PROJECT=1\n"}
        ]);

        assert_eq!(project_env_file_content(&config_files), Some("PROJECT=1\n"));
        assert_eq!(project_env_file_content(&serde_json::json!([])), None);
        assert_eq!(project_env_file_content(&serde_json::Value::Null), None);
    }

    #[test]
    fn render_env_hash_is_stable_for_same_body() {
        let generated_at = chrono::DateTime::parse_from_rfc3339("2026-05-13T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let input = EnvRenderInput {
            version: 1,
            generated_at,
            base: HashMap::from([
                ("B".to_string(), "2".to_string()),
                ("A".to_string(), "1".to_string()),
            ]),
            ..EnvRenderInput::default()
        };

        let first = render_env(input.clone()).unwrap();
        let second = render_env(input).unwrap();

        assert_eq!(first.hash, second.hash);
        assert_eq!(first.content, second.content);
        assert!(first.content.ends_with("A=1\nB=2\n"));
    }

    #[test]
    fn project_target_reads_stable_target_metadata() {
        let project = Project {
            metadata: json!({"target": "cloud"}),
            request_json: json!({"target": "server"}),
            ..Project::default()
        };

        assert_eq!(project_target(&project).as_deref(), Some("cloud"));
    }

    #[test]
    fn format_header_stamp_is_deterministic() {
        let generated_at = chrono::DateTime::parse_from_rfc3339("2026-05-13T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let header = format_header_stamp(3, "abc123", generated_at, &["base", "service"]);

        assert_eq!(
            header,
            "# stacker-render version=3 hash=abc123 generated_at=2026-05-13T17:00:00+00:00 inputs=base,service"
        );
    }

    #[test]
    fn check_env_drift_allows_matching_hash() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("KEY".to_string(), "value".to_string())]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        let check = check_env_drift(Some(&rendered.content), Some(&rendered.hash), false).unwrap();

        assert!(check.can_write);
        assert_eq!(check.actual_hash.as_deref(), Some(rendered.hash.as_str()));
        assert!(!check.forced);
    }

    #[test]
    fn check_env_drift_refuses_mismatch_without_force() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("KEY".to_string(), "value".to_string())]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        let result = check_env_drift(Some(&rendered.content), Some("different"), false);

        assert!(matches!(
            result,
            Err(EnvRenderError::DriftDetected {
                expected_hash,
                actual_hash: _
            }) if expected_hash == "different"
        ));
    }

    #[test]
    fn drift_ignores_stacker_owned_keys() {
        // Two renders identical except for the Stacker-injected DEPLOYMENT_HASH
        // must hash the same, so a fresh deployment hash alone is not drift.
        let stale = render_env(EnvRenderInput {
            base: HashMap::from([
                ("KEY".to_string(), "value".to_string()),
                ("DEPLOYMENT_HASH".to_string(), "deployment_old".to_string()),
            ]),
            ..EnvRenderInput::default()
        })
        .unwrap();
        let fresh = render_env(EnvRenderInput {
            base: HashMap::from([
                ("KEY".to_string(), "value".to_string()),
                ("DEPLOYMENT_HASH".to_string(), "deployment_new".to_string()),
            ]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        // Bookkeeping key is still written to the file...
        assert!(stale.content.contains("DEPLOYMENT_HASH=deployment_old"));
        assert!(fresh.content.contains("DEPLOYMENT_HASH=deployment_new"));
        // ...but does not affect the drift hash.
        assert_eq!(stale.hash, fresh.hash);

        // On-disk (stale) content is accepted against the freshly rendered hash.
        let check = check_env_drift(Some(&stale.content), Some(&fresh.hash), false).unwrap();
        assert!(check.can_write);
        assert!(!check.forced);
    }

    #[test]
    fn drift_still_detects_user_key_changes() {
        // A real user-meaningful difference must still be flagged as drift.
        let on_disk = render_env(EnvRenderInput {
            base: HashMap::from([
                ("KEY".to_string(), "old".to_string()),
                ("DEPLOYMENT_HASH".to_string(), "deployment_old".to_string()),
            ]),
            ..EnvRenderInput::default()
        })
        .unwrap();
        let expected = render_env(EnvRenderInput {
            base: HashMap::from([
                ("KEY".to_string(), "new".to_string()),
                ("DEPLOYMENT_HASH".to_string(), "deployment_new".to_string()),
            ]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        assert_ne!(on_disk.hash, expected.hash);
        let result = check_env_drift(Some(&on_disk.content), Some(&expected.hash), false);
        assert!(matches!(result, Err(EnvRenderError::DriftDetected { .. })));
    }

    #[test]
    fn check_env_drift_allows_forced_mismatch() {
        let rendered = render_env(EnvRenderInput {
            base: HashMap::from([("KEY".to_string(), "value".to_string())]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        let check = check_env_drift(Some(&rendered.content), Some("different"), true).unwrap();

        assert!(check.can_write);
        assert!(check.forced);
        assert_eq!(check.actual_hash.as_deref(), Some(rendered.hash.as_str()));
    }

    #[test]
    fn build_env_render_audit_event_redacts_values() {
        let rendered = render_env(EnvRenderInput {
            version: 5,
            base: HashMap::from([("SECRET".to_string(), "supersecret".to_string())]),
            service: HashMap::from([("TOKEN".to_string(), "token-value".to_string())]),
            ..EnvRenderInput::default()
        })
        .unwrap();

        let event = build_env_render_audit_event(
            "user-1",
            42,
            "upload",
            &rendered,
            true,
            Some("old-hash".to_string()),
        );
        let serialized = serde_json::to_string(&event).unwrap();

        assert_eq!(event.version, 5);
        assert_eq!(event.hash, rendered.hash);
        assert_eq!(
            event.inputs,
            vec!["base".to_string(), "service".to_string()]
        );
        assert!(event.forced);
        assert_eq!(event.prior_hash.as_deref(), Some("old-hash"));
        assert!(!serialized.contains("supersecret"));
        assert!(!serialized.contains("token-value"));
    }

    #[test]
    fn test_parse_ports_object() {
        let renderer = ConfigRenderer::new().unwrap();
        let ports = Some(json!([
            {"host": 8080, "container": 80, "protocol": "tcp"},
            {"host": 443, "container": 443}
        ]));
        let result = renderer.parse_ports(&ports).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].host, 8080);
        assert_eq!(result[0].container, 80);
        assert_eq!(result[1].protocol, "tcp");
    }

    #[test]
    fn test_parse_ports_string() {
        let renderer = ConfigRenderer::new().unwrap();
        let ports = Some(json!(["8080:80", "443:443/tcp"]));
        let result = renderer.parse_ports(&ports).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].host, 8080);
        assert_eq!(result[0].container, 80);
    }

    #[test]
    fn test_parse_volumes() {
        let renderer = ConfigRenderer::new().unwrap();
        let volumes = Some(json!([
            {"source": "/data", "target": "/var/data", "read_only": true},
            "/config:/etc/config:ro"
        ]));
        let result = renderer.parse_volumes(&volumes).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].source, "/data");
        assert!(result[0].read_only);
        assert!(result[1].read_only);
    }

    // =========================================================================
    // Env File Storage Key Tests
    // =========================================================================

    #[test]
    fn test_env_vault_key_format() {
        // Test that .env files are stored with _env suffix
        let app_code = "komodo";
        let env_key = format!("{}_env", app_code);

        assert_eq!(env_key, "komodo_env");
        assert!(env_key.ends_with("_env"));

        // Ensure we can strip the suffix to get app_code back
        let extracted_app_code = env_key.strip_suffix("_env").unwrap();
        assert_eq!(extracted_app_code, app_code);
    }

    #[test]
    fn test_env_destination_path_format() {
        // Test that .env files have correct destination paths
        assert_eq!(
            remote_runtime_env_path_for("project"),
            "/home/trydirect/project/.env"
        );
    }

    #[test]
    fn test_app_config_struct_for_env() {
        // Test AppConfig struct construction for .env files
        let config = AppConfig {
            content: "FOO=bar\nBAZ=qux".to_string(),
            content_type: "env".to_string(),
            destination_path: remote_runtime_env_path_for("test-project"),
            file_mode: "0600".to_string(),
            owner: Some("trydirect".to_string()),
            group: Some("docker".to_string()),
        };

        assert_eq!(config.content_type, "env");
        assert_eq!(config.file_mode, "0600");
        assert_eq!(config.destination_path, "/home/trydirect/test-project/.env");
    }

    #[test]
    fn test_bundle_app_configs_use_env_key() {
        // Simulate the sync_to_vault behavior where app_configs are stored with _env key
        let app_codes = vec!["telegraf", "nginx", "komodo"];

        for app_code in app_codes {
            let env_key = format!("{}_env", app_code);

            // Verify key format
            assert!(env_key.ends_with("_env"));
            assert!(!env_key.ends_with("_config"));
            assert!(!env_key.ends_with("_compose"));

            // Verify we can identify this as an env config
            assert!(env_key.contains("_env"));
        }
    }

    #[test]
    fn test_config_bundle_structure() {
        // Test the structure of ConfigBundle
        // Simulated app_configs HashMap as created by render_bundle
        let mut app_configs: std::collections::HashMap<String, AppConfig> =
            std::collections::HashMap::new();

        app_configs.insert(
            "telegraf".to_string(),
            AppConfig {
                content: "INFLUX_TOKEN=xxx".to_string(),
                content_type: "env".to_string(),
                destination_path: remote_runtime_env_path_for("test-project"),
                file_mode: "0600".to_string(),
                owner: Some("trydirect".to_string()),
                group: Some("docker".to_string()),
            },
        );

        app_configs.insert(
            "nginx".to_string(),
            AppConfig {
                content: "DOMAIN=example.com".to_string(),
                content_type: "env".to_string(),
                destination_path: remote_runtime_env_path_for("test-project"),
                file_mode: "0600".to_string(),
                owner: Some("trydirect".to_string()),
                group: Some("docker".to_string()),
            },
        );

        assert_eq!(app_configs.len(), 2);
        assert!(app_configs.contains_key("telegraf"));
        assert!(app_configs.contains_key("nginx"));

        // When storing, each should be stored with _env suffix
        for (app_code, _config) in &app_configs {
            let env_key = format!("{}_env", app_code);
            assert!(env_key.ends_with("_env"));
        }
    }

    // =========================================================================
    // Empty image validation tests
    // =========================================================================

    #[test]
    fn test_empty_image_rejected() {
        use crate::models::project_app::ProjectApp;

        let renderer = ConfigRenderer::new().unwrap();
        let app = ProjectApp {
            code: "broken_app".to_string(),
            image: "".to_string(),
            ..ProjectApp::default()
        };

        let result = renderer.project_app_to_context(&app, HashMap::new());
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("broken_app"),
            "Error should mention the app code, got: {}",
            err_msg
        );
        assert!(
            err_msg.contains("no Docker image"),
            "Error should mention missing image, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_whitespace_only_image_rejected() {
        use crate::models::project_app::ProjectApp;

        let renderer = ConfigRenderer::new().unwrap();
        let app = ProjectApp {
            code: "spacey".to_string(),
            image: "   ".to_string(),
            ..ProjectApp::default()
        };

        let result = renderer.project_app_to_context(&app, HashMap::new());
        assert!(result.is_err());
    }

    #[test]
    fn test_valid_image_accepted() {
        use crate::models::project_app::ProjectApp;

        let renderer = ConfigRenderer::new().unwrap();
        let app = ProjectApp {
            code: "nginx".to_string(),
            name: "Nginx".to_string(),
            image: "nginx:latest".to_string(),
            ..ProjectApp::default()
        };

        let result = renderer.project_app_to_context(&app, HashMap::new());
        assert!(result.is_ok());
        let ctx = result.unwrap();
        assert_eq!(ctx.image, "nginx:latest");
    }

    /// Every key of `expected` is in `actual` with the same value;
    /// `networks_aliases`: every network the service joins carries them.
    fn assert_compose_subset(case: &str, actual: &serde_json::Value, expected: &serde_json::Value) {
        for (key, want) in expected.as_object().unwrap() {
            if key == "networks_aliases" {
                let networks = actual["networks"].as_object().unwrap_or_else(|| {
                    panic!(
                        "{case}: networks with aliases expected, got {}",
                        actual["networks"]
                    )
                });
                assert!(!networks.is_empty(), "{case}: no network");
                for (name, net) in networks {
                    assert_eq!(&net["aliases"], want, "{case}: aliases on {name}");
                }
            } else if want.is_object() {
                assert_compose_subset(case, &actual[key], want);
            } else {
                assert_eq!(&actual[key], want, "{case}: `{key}`\nservice: {actual}");
            }
        }
    }

    /// shared-fixtures/api-contracts/stack-service-runtime-fields.json, path
    /// agent_render: stacker.yml -> registered project app -> project_app row
    /// -> the compose the status-panel agent applies.
    #[test]
    fn agent_render_carries_every_declared_setting() {
        let contract: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/contracts/stack-service-runtime-fields.contract.json"
        ))
        .unwrap();
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "runtime-fields".to_string(),
            ..Project::default()
        };
        for case in contract["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let service = &case["stacker_yml"];
            let yml = json!({
                "name": "runtime-fields",
                "app": { "type": "custom", "image": "nginx:1.27" },
                "services": [service],
            });
            let config = crate::cli::config_parser::StackerConfig::from_str(
                &serde_yaml::to_string(&yml).unwrap(),
            )
            .unwrap();
            let body = crate::cli::stacker_client::build_project_body(&config);
            let form: crate::forms::project::ProjectForm =
                serde_json::from_value(json!({ "custom": body["custom"] })).unwrap();
            let apps = crate::project_app::sync::project_level_apps_from_form(1, &form);
            let code = service["name"].as_str().unwrap();
            let app = apps
                .iter()
                .find(|a| a.code == code)
                .unwrap_or_else(|| panic!("{name}: no project_app row"));
            let ctx = renderer
                .project_app_to_context(app, HashMap::new())
                .unwrap();
            let compose = renderer.render_compose(&[ctx], &project).unwrap();
            let doc: serde_json::Value = serde_yaml::from_str(&compose)
                .unwrap_or_else(|e| panic!("{name}: rendered compose is YAML: {e}\n{compose}"));
            assert_compose_subset(name, &doc["services"][code], &case["compose"]);
        }
    }

    #[test]
    fn render_compose_includes_kata_runtime() {
        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits {
                memory_limit: None,
                cpu_limit: None,
                cpu_reservation: None,
                memory_reservation: None,
            },
            labels: HashMap::new(),
            healthcheck: None,
            runtime: Some("kata".to_string()),
        };
        // Verify the struct accepts runtime and serializes correctly
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(json["runtime"], "kata");
    }

    #[test]
    fn render_compose_runtime_none_serializes_null() {
        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits {
                memory_limit: None,
                cpu_limit: None,
                cpu_reservation: None,
                memory_reservation: None,
            },
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };
        let json = serde_json::to_value(&ctx).unwrap();
        assert!(json.get("runtime").is_none() || json["runtime"].is_null());
    }

    // Regression test for GH issue #211: the rendered compose's top-level
    // `networks:` block must declare the same name each app's own
    // `networks:` list references. Before the fix, the top-level block
    // always used `project.metadata["network"]` (never populated in
    // practice) falling back to the unrelated literal "trydirect_network",
    // while apps carry the project's real network name (typically
    // "default_network", resolved via `custom.networks`) — producing
    // "service X refers to undefined network default_network: invalid
    // compose project" on every single-app deploy_app re-render.
    #[test]
    fn render_compose_top_level_network_matches_app_networks() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "miniflux".to_string(),
            ..Project::default()
        };
        let app_ctx = AppRenderContext {
            run: Default::default(),
            code: "app".to_string(),
            name: "app".to_string(),
            image: "miniflux/miniflux:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec!["default_network".to_string()],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };
        let db_ctx = AppRenderContext {
            code: "postgres".to_string(),
            networks: vec!["default_network".to_string()],
            ..app_ctx.clone()
        };

        let compose = renderer
            .render_compose(&[app_ctx, db_ctx], &project)
            .unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&compose).unwrap();

        for service in ["app", "postgres"] {
            let service_networks: Vec<&str> = doc["services"][service]["networks"]
                .as_sequence()
                .unwrap_or_else(|| panic!("{service} should declare networks:\n{compose}"))
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            for network in &service_networks {
                assert!(
                    doc["networks"]
                        .as_mapping()
                        .map(|m| m.contains_key(serde_yaml::Value::String(network.to_string())))
                        .unwrap_or(false),
                    "{service} references network '{network}' but top-level networks: \
                     never declares it:\n{compose}"
                );
            }
        }
    }

    // Regression test for GH issue #237: declaring `default_network` as a
    // plain `driver: bridge` network (rather than `external: true`) makes
    // `docker compose -p <project> up` create a brand new project-scoped
    // network instead of joining the shared external network the rest of
    // the stack (and the agent/status-panel) actually run on — the
    // redeployed container ends up isolated, unable to resolve sibling
    // services by hostname. `default_network` must always render as
    // `external: true`, matching `Network::default()` /
    // `upsert_external_network` elsewhere in the codebase.
    #[test]
    fn render_compose_declares_default_network_as_external() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "miniflux".to_string(),
            ..Project::default()
        };
        let app_ctx = AppRenderContext {
            run: Default::default(),
            code: "miniflux".to_string(),
            name: "miniflux".to_string(),
            image: "miniflux/miniflux:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec!["default_network".to_string()],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[app_ctx], &project).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&compose).unwrap();

        assert_eq!(
            doc["networks"]["default_network"]["external"],
            serde_yaml::Value::Bool(true),
            "default_network must be declared external: true so `docker compose -p <project>` \
             attaches to the real shared network instead of creating a project-scoped copy:\n{compose}"
        );
    }

    // Regression test for GH issue #236: same class of bug as #211, but for
    // volumes. A named volume referenced under a service's `volumes:` list
    // must also be declared under the top-level `volumes:` block, or
    // `docker compose` rejects the file with "service X refers to
    // undefined volume Y". Bind mounts (host paths) must NOT be declared.
    #[test]
    fn render_compose_declares_named_volumes_referenced_by_services() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "miniflux".to_string(),
            ..Project::default()
        };
        let postgres_ctx = AppRenderContext {
            run: Default::default(),
            code: "postgres".to_string(),
            name: "postgres".to_string(),
            image: "postgres:16-alpine".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![
                VolumeMount {
                    source: "postgres_data".to_string(),
                    target: "/var/lib/postgresql/data".to_string(),
                    read_only: false,
                },
                VolumeMount {
                    source: "./config".to_string(),
                    target: "/etc/postgres".to_string(),
                    read_only: true,
                },
            ],
            domain: None,
            ssl_enabled: false,
            networks: vec!["default_network".to_string()],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[postgres_ctx], &project).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&compose).unwrap();

        let service_volumes: Vec<&str> = doc["services"]["postgres"]["volumes"]
            .as_sequence()
            .expect("postgres should declare volumes")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(
            service_volumes
                .iter()
                .any(|v| v.starts_with("postgres_data:")),
            "expected postgres_data mount in {:?}",
            service_volumes
        );

        let top_level_volumes = doc
            .get("volumes")
            .and_then(|v| v.as_mapping())
            .cloned()
            .unwrap_or_default();
        assert!(
            top_level_volumes.contains_key(serde_yaml::Value::String("postgres_data".to_string())),
            "postgres references named volume 'postgres_data' but top-level volumes: \
             never declares it:\n{compose}"
        );
        assert!(
            !top_level_volumes.contains_key(serde_yaml::Value::String("./config".to_string())),
            "bind mounts must not be declared under top-level volumes::\n{compose}"
        );
    }

    /// Env values are arbitrary user text. Interpolated raw into the compose
    /// (`- {{ key }}={{ value }}`) a value carrying ": ", "#", a quote or a
    /// newline broke the document or was silently re-parsed into something
    /// else. This is the backend twin of GH #251, which fixed the CLI
    /// generator; this template had the identical defect.
    #[test]
    fn render_compose_quotes_hostile_env_values() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "demo".to_string(),
            ..Project::default()
        };

        let hostile = [
            // A bare ": " makes the list item parse as a nested mapping.
            ("DSN", "postgres://user:pw@host:5432/db?opt=a: b"),
            // " #" starts a comment and silently truncates the value.
            ("MOTD", "hello #not-a-comment"),
            ("QUOTED", "say \"hi\" and 'bye'"),
            (
                "MULTILINE",
                "external_url 'http://git.example.com'\nnginx['listen_port'] = 80",
            ),
            ("TRAILING", "value with trailing space "),
            ("BRACES", "{not: a, mapping: here}"),
        ];

        let mut environment = HashMap::new();
        for (key, value) in hostile {
            environment.insert(key.to_string(), value.to_string());
        }

        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment,
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[ctx], &project).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&compose)
            .unwrap_or_else(|err| panic!("rendered compose must parse: {err}\n{compose}"));

        let rendered_env = doc["services"]["web"]["environment"]
            .as_sequence()
            .unwrap_or_else(|| panic!("environment must be a list:\n{compose}"));

        // Every entry must come back as one string, exactly "KEY=value".
        let entries: Vec<&str> = rendered_env
            .iter()
            .map(|item| {
                item.as_str().unwrap_or_else(|| {
                    panic!("env entry re-parsed as {item:?} instead of a string:\n{compose}")
                })
            })
            .collect();

        for (key, value) in hostile {
            let expected = format!("{key}={value}");
            assert!(
                entries.contains(&expected.as_str()),
                "{key} did not round-trip; got {entries:?}\n{compose}"
            );
        }
    }

    #[test]
    fn render_compose_omits_volumes_block_when_no_named_volumes() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "demo".to_string(),
            ..Project::default()
        };
        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[ctx], &project).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&compose).unwrap();
        assert!(
            doc.get("volumes").is_none(),
            "no service declares a named volume, so volumes: should be omitted:\n{compose}"
        );
    }

    #[test]
    fn render_compose_references_relative_env_file() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "demo".to_string(),
            ..Project::default()
        };
        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels: HashMap::new(),
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[ctx], &project).unwrap();

        assert!(compose.contains("env_file:\n      - .env"));
    }

    #[test]
    fn render_compose_includes_stacker_runtime_labels() {
        let renderer = ConfigRenderer::new().unwrap();
        let project = Project {
            name: "demo".to_string(),
            ..Project::default()
        };
        let mut labels = HashMap::new();
        crate::helpers::stacker_labels::insert_runtime_labels(
            &mut labels,
            Some(42),
            Some("cloud"),
            crate::helpers::stacker_labels::SCOPE_PROJECT,
            "web",
            "web",
        );
        let ctx = AppRenderContext {
            run: Default::default(),
            code: "web".to_string(),
            name: "web".to_string(),
            image: "nginx:latest".to_string(),
            environment: HashMap::new(),
            ports: vec![],
            volumes: vec![],
            domain: None,
            ssl_enabled: false,
            networks: vec![],
            depends_on: vec![],
            restart_policy: "unless-stopped".to_string(),
            resources: ResourceLimits::default(),
            labels,
            healthcheck: None,
            runtime: None,
        };

        let compose = renderer.render_compose(&[ctx], &project).unwrap();

        assert!(compose.contains("my.stacker.project_id: \"42\""));
        assert!(compose.contains("my.stacker.target: \"cloud\""));
        assert!(compose.contains("my.stacker.scope: \"project\""));
        assert!(compose.contains("my.stacker.service: \"web\""));
        assert!(compose.contains("my.stacker.dns: \"web\""));
    }
}
