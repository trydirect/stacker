use crate::configuration::Settings;
use crate::connectors::{
    app_service_catalog, install_service::InstallServiceConnector,
    user_service::UserServiceConnector,
};
use crate::db;
use crate::forms;
use crate::helpers::project::builder::DcBuilder;
use crate::helpers::{JsonResponse, MqManager, VaultClient};
use crate::models;
use crate::routes::project::access::{self, Need};
use crate::services;
use actix_web::{post, web, web::Data, Responder, Result};
use serde::Deserialize;
use serde_json;
use serde_valid::Validate;
use sqlx::PgPool;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const MANAGED_NGINX_PROXY_MANAGER_FEATURE: &str = "nginx_proxy_manager";
const STATUS_PANEL_FEATURE: &str = "statuspanel";
const STATUS_PANEL_CONNECTION_MODE: &str = "status_panel";
const STATUS_PANEL_NPM_CREDENTIALS_SECRET: &str = "npm_credentials";
const DEFAULT_STATUS_PANEL_NPM_HOST: &str = "http://nginx-proxy-manager:81";
const DEFAULT_STATUS_PANEL_NPM_EMAIL: &str = "admin@example.com";
const DEFAULT_STATUS_PANEL_NPM_PASSWORD: &str = "changeme";
const DEFAULT_STATUS_PANEL_NPM_AUTH_MODE: &str = "email_password";

fn parse_template_requirements(
    template: &models::StackTemplate,
) -> Result<models::InfrastructureRequirements, String> {
    serde_json::from_value(template.infrastructure_requirements.clone()).map_err(|err| {
        tracing::error!(
            "Failed to parse infrastructure requirements for template {}: {}",
            template.id,
            err
        );
        "Template infrastructure requirements are invalid".to_string()
    })
}

fn map_marketplace_access_error(err: services::MarketplaceAccessError) -> actix_web::Error {
    // Shared mapping lives with the gate so every deploy path answers alike.
    services::map_access_error(err)
}

fn validate_template_target_requirements(
    template: &models::StackTemplate,
    requirements: &models::InfrastructureRequirements,
    provider: &str,
    os: Option<&str>,
) -> Result<(), String> {
    let mut mismatches = Vec::new();

    if !requirements.supported_clouds.is_empty() {
        let supported: HashSet<String> = requirements
            .supported_clouds
            .iter()
            .map(|cloud| cloud.to_ascii_lowercase())
            .collect();
        if !supported.contains(&provider.to_ascii_lowercase()) {
            mismatches.push(format!(
                "cloud provider '{}' is not supported (allowed: {})",
                provider,
                requirements.supported_clouds.join(", ")
            ));
        }
    }

    if !requirements.supported_os.is_empty() {
        match os {
            Some(target_os)
                if requirements
                    .supported_os
                    .iter()
                    .any(|supported_os| supported_os.eq_ignore_ascii_case(target_os)) => {}
            Some(target_os) => mismatches.push(format!(
                "operating system '{}' is not supported (allowed: {})",
                target_os,
                requirements.supported_os.join(", ")
            )),
            None => mismatches.push(format!(
                "operating system is required (allowed: {})",
                requirements.supported_os.join(", ")
            )),
        }
    }

    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Template '{}' cannot be deployed to this target: {}",
            template.slug,
            mismatches.join("; ")
        ))
    }
}

fn validate_min_ram_requirement(
    template: &models::StackTemplate,
    server_slug: &str,
    minimum_ram_mb: i32,
    server_capacity: &app_service_catalog::ServerCapacity,
) -> Result<(), String> {
    match server_capacity.ram_mb {
        Some(available_ram_mb) if available_ram_mb >= minimum_ram_mb => Ok(()),
        Some(available_ram_mb) => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' does not meet minimum RAM requirement (required: {} MB, available: {} MB)",
            template.slug, server_slug, minimum_ram_mb, available_ram_mb
        )),
        None => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' is missing RAM metadata",
            template.slug, server_slug
        )),
    }
}

fn validate_min_disk_requirement(
    template: &models::StackTemplate,
    server_slug: &str,
    minimum_disk_gb: i32,
    server_capacity: &app_service_catalog::ServerCapacity,
) -> Result<(), String> {
    match server_capacity.disk_gb {
        Some(available_disk_gb) if available_disk_gb >= minimum_disk_gb => Ok(()),
        Some(available_disk_gb) => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' does not meet minimum disk requirement (required: {} GB, available: {} GB)",
            template.slug, server_slug, minimum_disk_gb, available_disk_gb
        )),
        None => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' is missing disk metadata",
            template.slug, server_slug
        )),
    }
}

fn validate_min_cpu_requirement(
    template: &models::StackTemplate,
    server_slug: &str,
    minimum_cpu_cores: i32,
    server_capacity: &app_service_catalog::ServerCapacity,
) -> Result<(), String> {
    match server_capacity.cpu_cores {
        Some(available_cpu_cores) if available_cpu_cores >= minimum_cpu_cores => Ok(()),
        Some(available_cpu_cores) => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' does not meet minimum CPU requirement (required: {} cores, available: {} cores)",
            template.slug, server_slug, minimum_cpu_cores, available_cpu_cores
        )),
        None => Err(format!(
            "Template '{}' cannot be deployed to this target: selected server '{}' is missing CPU metadata",
            template.slug, server_slug
        )),
    }
}

fn project_locked_cloud_provider(project: &models::Project) -> Option<&str> {
    project
        .request_json
        .get("custom")
        .and_then(|custom| custom.get("locked_cloud_provider"))
        .and_then(|provider| provider.as_str())
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
}

fn validate_project_locked_cloud_provider(
    project: &models::Project,
    provider: &str,
) -> Result<(), String> {
    let provider = provider.trim();
    let Some(locked_provider) = project_locked_cloud_provider(project) else {
        return Ok(());
    };

    if locked_provider.eq_ignore_ascii_case(provider) {
        return Ok(());
    }

    Err(format!(
        "This project is locked to cloud provider '{}'. Deploying with '{}' is not allowed.",
        locked_provider, provider
    ))
}

fn normalized_provider(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

fn is_hetzner_provider(provider: &str) -> bool {
    matches!(normalized_provider(provider).as_str(), "htz" | "hetzner")
}

fn cloud_credentials_missing(cloud: &crate::forms::CloudForm) -> bool {
    let token_empty = cloud.cloud_token.as_ref().map_or(true, |t| t.is_empty());
    let key_empty = cloud.cloud_key.as_ref().map_or(true, |k| k.is_empty());
    let secret_empty = cloud.cloud_secret.as_ref().map_or(true, |s| s.is_empty());
    token_empty && key_empty && secret_empty
}

async fn resolve_saved_cloud_for_user(
    pg_pool: &PgPool,
    user_id: &str,
    name: &str,
) -> Result<Option<models::Cloud>, String> {
    let clouds = db::cloud::fetch_by_user(pg_pool, user_id).await?;
    let needle = name.to_ascii_lowercase();
    Ok(clouds
        .into_iter()
        .find(|cloud| cloud.name.to_ascii_lowercase() == needle))
}

fn server_display_name(server: &models::Server) -> String {
    server
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| server.srv_ip.clone())
        .unwrap_or_else(|| format!("server #{}", server.id))
}

fn reveal_cloud_credentials(cloud: &models::Cloud) -> models::Cloud {
    if cloud.save_token == Some(true) {
        forms::cloud::CloudForm::decode_model(cloud.clone(), true)
    } else {
        cloud.clone()
    }
}

#[derive(Debug, Deserialize)]
struct HetznerServersResponse {
    #[serde(default)]
    servers: Vec<HetznerServer>,
}

#[derive(Debug, Deserialize)]
struct HetznerServer {
    id: i64,
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    public_net: Option<HetznerPublicNet>,
}

#[derive(Debug, Deserialize)]
struct HetznerPublicNet {
    #[serde(default)]
    ipv4: Option<HetznerIpv4>,
}

#[derive(Debug, Deserialize)]
struct HetznerIpv4 {
    ip: String,
}

fn hetzner_api_base_url() -> String {
    std::env::var("STACKER_HETZNER_API_URL")
        .unwrap_or_else(|_| "https://api.hetzner.cloud/v1".to_string())
        .trim_end_matches('/')
        .to_string()
}

fn hetzner_server_ip(server: &HetznerServer) -> Option<&str> {
    server
        .public_net
        .as_ref()?
        .ipv4
        .as_ref()
        .map(|ipv4| ipv4.ip.as_str())
}

fn find_matching_hetzner_server<'a>(
    servers: &'a [HetznerServer],
    stacker_server: &models::Server,
) -> Option<&'a HetznerServer> {
    // Identity is the provider's: a stored provider id is exact, name/IP
    // matching remains only for rows created before the column existed.
    if let Some(expected_id) = stacker_server.provider_server_id {
        return servers.iter().find(|server| server.id == expected_id);
    }

    let expected_name = stacker_server
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let expected_ip = stacker_server
        .srv_ip
        .as_deref()
        .map(str::trim)
        .filter(|ip| !ip.is_empty());

    let matched = servers.iter().find(|server| {
        expected_name.is_some_and(|name| server.name == name)
            || expected_ip.is_some_and(|ip| hetzner_server_ip(server) == Some(ip))
    });
    if matched.is_some() {
        tracing::warn!(
            "matched Hetzner server '{}' by name/IP fallback (server row has no \
             provider_server_id); storing the id now",
            stacker_server.id
        );
    }
    matched
}

async fn verify_tcp_reachable(host: &str, port: i32, timeout_secs: u64) -> Result<(), String> {
    let port = u16::try_from(port).map_err(|_| format!("invalid SSH port {}", port))?;
    let address = (host, port);

    match tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        tokio::net::TcpStream::connect(address),
    )
    .await
    {
        Ok(Ok(_stream)) => Ok(()),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("connection timed out after {}s", timeout_secs)),
    }
}

async fn validate_hetzner_reused_server(
    cloud: &models::Cloud,
    server: &models::Server,
) -> Result<Option<i64>, String> {
    let display_name = server_display_name(server);
    let cloud = reveal_cloud_credentials(cloud);
    let token = cloud
        .cloud_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            "Could not verify connected Hetzner server because cloud credentials are unavailable. Re-add the cloud credential and retry.".to_string()
        })?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|err| format!("Could not initialize Hetzner API client: {}", err))?;
    let response = client
        .get(format!("{}/servers", hetzner_api_base_url()))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| {
            format!(
                "Could not verify connected Hetzner server '{}': {}",
                display_name, err
            )
        })?;

    if !response.status().is_success() {
        return Err(format!(
            "Could not verify connected Hetzner server '{}': Hetzner API returned HTTP {}. Check the saved cloud credential and retry.",
            display_name,
            response.status().as_u16()
        ));
    }

    let body = response
        .json::<HetznerServersResponse>()
        .await
        .map_err(|err| {
            format!(
                "Could not verify connected Hetzner server '{}': invalid Hetzner API response ({})",
                display_name, err
            )
        })?;

    let provider_server = find_matching_hetzner_server(&body.servers, server).ok_or_else(|| {
        format!(
            "Connected cloud server '{}' no longer exists in Hetzner. Run `stacker deploy --force-new` to provision a new server, or remove/reconnect the stale server in Stacker.",
            display_name
        )
    })?;

    if let Some(status) = provider_server.status.as_deref() {
        if status != "running" {
            return Err(format!(
                "Connected cloud server '{}' exists in Hetzner but is '{}'. Start the server or run `stacker deploy --force-new` to provision a new one.",
                display_name, status
            ));
        }
    }

    if let Some(ip) = server
        .srv_ip
        .as_deref()
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
    {
        let ssh_port = server.ssh_port.unwrap_or(22);
        verify_tcp_reachable(ip, ssh_port, 4)
            .await
            .map_err(|err| {
                format!(
                    "Connected cloud server '{}' exists in Hetzner but SSH is not reachable at {}:{} ({}). Fix the server/firewall or run `stacker deploy --force-new` to provision a new server.",
                    display_name, ip, ssh_port, err
                )
            })?;
    }

    // Hand the provider identity back to the caller: it is what later provider
    // actions (delete, bake) must key on.
    Ok(Some(provider_server.id))
}

async fn validate_reused_cloud_server(
    cloud: &models::Cloud,
    server: &models::Server,
) -> Result<Option<i64>, String> {
    let provider = normalized_provider(&cloud.provider);
    let has_existing_ip = server
        .srv_ip
        .as_deref()
        .map(str::trim)
        .is_some_and(|ip| !ip.is_empty());

    if provider == "own" || !has_existing_ip {
        return Ok(None);
    }

    if is_hetzner_provider(&provider) {
        return validate_hetzner_reused_server(cloud, server).await;
    }

    tracing::warn!(
        "Reused cloud server validation is not implemented for provider '{}'; proceeding with existing behavior",
        cloud.provider
    );
    Ok(None)
}

/// A deploy that fails validation right after creating its server row must not
/// leave the row behind: rows orphaned that way are how a project accumulates
/// servers whose recorded IPs belong to other machines.
async fn cleanup_server_row_after_failed_validation(
    pg_pool: &PgPool,
    user_id: &str,
    server: &models::Server,
    created_here: bool,
) {
    if !created_here {
        return;
    }
    match db::server::delete(pg_pool, server.id, user_id).await {
        Ok(_) => tracing::info!(
            "removed server row {} created by a deploy that failed validation",
            server.id
        ),
        Err(err) => tracing::error!(
            "failed to remove server row {} after failed validation: {}",
            server.id,
            err
        ),
    }
}

async fn validate_hetzner_server_type(
    cloud: &models::Cloud,
    server_type: &str,
    region: Option<&str>,
) -> Result<(), String> {
    let server_type = server_type.trim();
    if server_type.is_empty() || !is_hetzner_provider(&cloud.provider) {
        return Ok(());
    }

    let cloud = reveal_cloud_credentials(cloud);
    let token = match cloud
        .cloud_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(t) => t.to_string(),
        None => return Ok(()),
    };

    // Delegate to the shared connector so the route handler and the CLI
    // local-orchestrator path enforce identical rules. See
    // `crate::connectors::hetzner::validate_server_type_availability`.
    crate::connectors::hetzner::validate_server_type_availability(
        &hetzner_api_base_url(),
        &token,
        server_type,
        region,
    )
    .await
}

async fn validate_template_server_capacity_requirements(
    template: &models::StackTemplate,
    requirements: &models::InfrastructureRequirements,
    provider: &str,
    cloud_id: Option<i32>,
    server_slug: Option<&str>,
    access_token: Option<&str>,
) -> Result<(), String> {
    if requirements.min_ram_mb.is_none()
        && requirements.min_disk_gb.is_none()
        && requirements.min_cpu_cores.is_none()
    {
        return Ok(());
    }

    if !app_service_catalog::is_supported_cloud_provider(provider) {
        return Ok(());
    }

    let server_slug = server_slug.ok_or_else(|| {
        format!(
            "Template '{}' cannot be deployed to this target: selected server is required for minimum RAM validation",
            template.slug
        )
    })?;

    let payload = app_service_catalog::fetch_catalog(provider, "servers", cloud_id, access_token)
        .await
        .map_err(|err| {
            format!(
                "Template '{}' cannot be deployed to this target: failed to load server catalog: {}",
                template.slug, err
            )
        })?;

    let server_capacity = app_service_catalog::resolve_server_capacity(&payload, server_slug)
        .ok_or_else(|| {
            format!(
                "Template '{}' cannot be deployed to this target: selected server '{}' was not found in the provider catalog",
                template.slug, server_slug
            )
        })?;

    if let Some(minimum_ram_mb) = requirements.min_ram_mb {
        validate_min_ram_requirement(template, server_slug, minimum_ram_mb, &server_capacity)?;
    }

    if let Some(minimum_disk_gb) = requirements.min_disk_gb {
        validate_min_disk_requirement(template, server_slug, minimum_disk_gb, &server_capacity)?;
    }

    if let Some(minimum_cpu_cores) = requirements.min_cpu_cores {
        validate_min_cpu_requirement(template, server_slug, minimum_cpu_cores, &server_capacity)?;
    }

    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct RollbackRequest {
    pub version: String,
}

fn build_rollback_project_payload(
    stack_definition: serde_json::Value,
) -> Result<(serde_json::Value, String), String> {
    let form: forms::project::ProjectForm = serde_json::from_value(stack_definition.clone())
        .map_err(|err| format!("Invalid marketplace template definition: {}", err))?;
    let stack_code = form.custom.custom_stack_code.clone();
    let metadata = serde_json::to_value(form).map_err(|err| {
        format!(
            "Failed to normalize marketplace template definition: {}",
            err
        )
    })?;
    Ok((metadata, stack_code))
}

fn build_rollback_deploy_form(template_stack_code: String) -> forms::project::Deploy {
    forms::project::Deploy {
        stack: forms::project::Stack {
            stack_code: Some(template_stack_code),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn deploy_features_contain(features: Option<&Vec<serde_json::Value>>, expected: &str) -> bool {
    features.is_some_and(|items| {
        items.iter().any(|feature| {
            feature
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(expected))
        })
    })
}

/// The seeding decision for the default status-panel npm credentials: the
/// stack runs a managed Nginx Proxy Manager AND a Status Panel. Shared by the
/// regular deploy (its `forms::project::Deploy` carries these fields) and the
/// one-click clone (C4), which reads the same fields off its stored
/// composition - one condition for both, not two.
pub fn should_seed_status_panel_npm_credentials(
    extended_features: Option<&Vec<serde_json::Value>>,
    connection_mode: Option<&str>,
    integrated_features: Option<&Vec<serde_json::Value>>,
) -> bool {
    let managed_npm =
        deploy_features_contain(extended_features, MANAGED_NGINX_PROXY_MANAGER_FEATURE);
    let status_panel = connection_mode == Some(STATUS_PANEL_CONNECTION_MODE)
        || deploy_features_contain(integrated_features, STATUS_PANEL_FEATURE);
    managed_npm && status_panel
}

fn should_seed_default_status_panel_npm_credentials(form: &forms::project::Deploy) -> bool {
    should_seed_status_panel_npm_credentials(
        form.stack.extended_features.as_ref(),
        form.server.connection_mode.as_deref(),
        form.stack.integrated_features.as_ref(),
    )
}

fn default_status_panel_npm_credentials() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "host": DEFAULT_STATUS_PANEL_NPM_HOST,
        "email": DEFAULT_STATUS_PANEL_NPM_EMAIL,
        "password": DEFAULT_STATUS_PANEL_NPM_PASSWORD,
        "auth_mode": DEFAULT_STATUS_PANEL_NPM_AUTH_MODE
    })
}

/// Seed the server's default status-panel npm credentials. `should_seed`
/// carries the shared condition (see
/// [`should_seed_status_panel_npm_credentials`]); the caller supplies it so
/// the deploy form and the one-click clone run the very same write under the
/// very same rule.
pub async fn ensure_default_status_panel_npm_credentials(
    user: &models::User,
    should_seed: bool,
    pg_pool: &PgPool,
    settings: &Settings,
    server: &models::Server,
) -> Result<bool, String> {
    if !should_seed {
        return Ok(false);
    }

    if db::remote_secret::fetch_server_secret(
        pg_pool,
        &user.id,
        server.id,
        STATUS_PANEL_NPM_CREDENTIALS_SECRET,
    )
    .await?
    .is_some()
    {
        return Ok(false);
    }

    let vault = services::VaultService::from_settings(&settings.vault)
        .map_err(|error| error.to_string())?;
    let vault_path = vault.status_panel_npm_credentials_path(server.id);
    let default_credentials = default_status_panel_npm_credentials();

    vault
        .store_structured_secret_value(&vault_path, &default_credentials)
        .await
        .map_err(|error| error.to_string())?;

    db::remote_secret::upsert_server_secret(
        pg_pool,
        &user.id,
        server.id,
        STATUS_PANEL_NPM_CREDENTIALS_SECRET,
        &vault_path,
        &user.id,
        "synced",
    )
    .await?;

    tracing::info!(
        "Seeded default Nginx Proxy Manager credentials for server {} at {}",
        server.id,
        vault_path
    );

    Ok(true)
}

fn is_non_empty_json(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(map) => !map.is_empty(),
        serde_json::Value::String(value) => !value.trim().is_empty(),
        _ => true,
    }
}

fn normalize_optional_secret(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_provided_ssh_keypair(
    form: &forms::server::ServerForm,
) -> Result<Option<(String, String)>, String> {
    let private_key = match normalize_optional_secret(&form.ssh_private_key) {
        Some(key) => key,
        None => return Ok(None),
    };

    let public_key = match normalize_optional_secret(&form.public_key) {
        Some(key) => key,
        None => {
            let private = ssh_key::PrivateKey::from_openssh(&private_key)
                .map_err(|err| format!("Invalid SSH private key: {}", err))?;
            private
                .public_key()
                .to_openssh()
                .map_err(|err| format!("Failed to derive SSH public key: {}", err))?
        }
    };

    // BUGFIX (2026-07-08) — DO NOT REMOVE.
    // OpenSSH's key loader (libcrypto) rejects a private-key file that does not
    // end in a newline, failing with `Load key "...": error in libcrypto` and
    // then `Permission denied (publickey)`. `normalize_optional_secret` above
    // trims surrounding whitespace (needed for the empty check), which strips
    // the trailing "\n". The install service writes this value verbatim to
    // /var/tmp/own_<id>.pem, so we must restore exactly one trailing newline
    // before it leaves this service. This is NOT a key-format problem — do not
    // "fix" it by converting to PKCS8.
    let private_key = ensure_trailing_newline(private_key);

    Ok(Some((public_key, private_key)))
}

/// Ensure a PEM/OpenSSH private key ends with exactly one trailing newline.
/// See the bugfix note in `resolve_provided_ssh_keypair` — OpenSSH refuses to
/// load a key file without a final newline (`error in libcrypto`).
fn ensure_trailing_newline(mut key: String) -> String {
    if !key.ends_with('\n') {
        key.push('\n');
    }
    key
}

fn ensure_root_object(
    value: &mut serde_json::Value,
) -> &mut serde_json::Map<String, serde_json::Value> {
    if !value.is_object() {
        *value = serde_json::json!({});
    }

    value
        .as_object_mut()
        .expect("root value should be normalized to object")
}

fn ensure_custom_object(
    value: &mut serde_json::Value,
) -> &mut serde_json::Map<String, serde_json::Value> {
    let root = ensure_root_object(value);
    let custom = root
        .entry("custom".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !custom.is_object() {
        *custom = serde_json::json!({});
    }

    custom
        .as_object_mut()
        .expect("custom value should be normalized to object")
}

fn custom_field(value: &serde_json::Value, field: &str) -> Option<serde_json::Value> {
    value
        .get("custom")
        .and_then(|custom| custom.get(field))
        .cloned()
}

/// Cloud-firewall public ports implied by the stack's own app definitions.
///
/// Stack Builder (the web UI) stores an app's "public port" as a `shared_ports`
/// entry that carries a `host_port`. docker-compose publishes those on the host,
/// but the cloud provider firewall has to be opened separately or the app is
/// unreachable — only SSH/22 is open by default. Historically only the CLI's
/// top-level `public_ports` (from `deploy.cloud.public_ports` in stacker.yml)
/// reached the firewall, so ports configured through the web UI were silently
/// never published at the provider edge. We therefore derive firewall rules from
/// every host-published `shared_ports` entry across the stack's web/service/
/// feature apps.
///
/// Loopback-bound mappings (host_ip `127.0.0.1` / `::1` / `localhost`) are
/// excluded on purpose: those are intentionally host-local (e.g. a database
/// bound to localhost) and must never be exposed at the provider edge.
///
/// Returned specs are canonical `"port/protocol"` strings, de-duplicated.
/// The ports the cloud firewall opens, as canonical de-duplicated
/// `"port/protocol"` strings (`None` when there are none). Two sources:
///   1. explicit `public_ports` from the client — the CLI sends
///      `deploy.cloud.public_ports` from stacker.yml;
///   2. host-published `shared_ports` of the stack's apps (Stack Builder).
///
/// A non-empty explicit list is the whole answer: the user named the public
/// ports, so a service's `ports:` mapping (an ollama `11434:11434`, an n8n
/// `5678:5678`) does not open the provider edge on top of it. Without an
/// explicit list (the web UI), the derived ports are used. An invalid
/// explicit entry is an error; derived ones come from validated Port forms.
fn firewall_public_ports(
    explicit: Option<&[String]>,
    metadata: &serde_json::Value,
) -> Result<Option<Vec<String>>, String> {
    let mut normalized: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let explicit = explicit.unwrap_or_default();

    if explicit.is_empty() {
        for port in derive_public_ports_from_metadata(metadata) {
            if let Ok(canonical) = crate::forms::firewall::normalize_public_port(&port) {
                if seen.insert(canonical.clone()) {
                    normalized.push(canonical);
                }
            }
        }
    } else {
        for port in explicit {
            let canonical = crate::forms::firewall::normalize_public_port(port)?;
            if seen.insert(canonical.clone()) {
                normalized.push(canonical);
            }
        }
    }

    Ok((!normalized.is_empty()).then_some(normalized))
}

fn derive_public_ports_from_metadata(metadata: &serde_json::Value) -> Vec<String> {
    const APP_GROUPS: [&str; 3] = ["web", "service", "feature"];

    let Some(custom) = metadata.get("custom") else {
        return Vec::new();
    };

    let mut ports: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for group in APP_GROUPS {
        let Some(apps) = custom.get(group).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for app in apps {
            let Some(shared_ports) = app
                .get("shared_ports")
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for raw in shared_ports {
                // Reuse the validated Port form + its docker-compose conversion so
                // host_ip / host_port / protocol are parsed exactly as they are for
                // the generated compose file (host_ip may be embedded in the
                // container_port field, e.g. "127.0.0.1:1025:25").
                let Ok(port) = serde_json::from_value::<forms::project::Port>(raw.clone()) else {
                    continue;
                };
                let dc_port: docker_compose_types::Port = match (&port).try_into() {
                    Ok(dc) => dc,
                    Err(_) => continue,
                };
                // Only ports actually published to the host reach the edge.
                let host_port = match dc_port.published {
                    Some(docker_compose_types::PublishedPort::Single(p)) => p,
                    _ => continue,
                };
                // Skip loopback-bound mappings — intentionally host-local.
                if let Some(ip) = dc_port.host_ip.as_deref() {
                    if matches!(ip, "127.0.0.1" | "::1" | "localhost") {
                        continue;
                    }
                }
                let protocol = dc_port.protocol.as_deref().unwrap_or("tcp");
                let spec = format!("{host_port}/{protocol}");
                if seen.insert(spec.clone()) {
                    ports.push(spec);
                }
            }
        }
    }

    ports
}

fn template_version_field(
    template_version: &models::StackTemplateVersion,
    field: &str,
) -> Option<serde_json::Value> {
    let value = match field {
        "marketplace_config_files" => &template_version.config_files,
        "marketplace_assets" => &template_version.assets,
        "marketplace_seed_jobs" => &template_version.seed_jobs,
        "marketplace_post_deploy_hooks" => &template_version.post_deploy_hooks,
        _ => &serde_json::Value::Null,
    };

    is_non_empty_json(value).then(|| value.clone())
}

fn upsert_custom_field(target: &mut serde_json::Value, field: &str, value: &serde_json::Value) {
    let custom = ensure_custom_object(target);
    if !custom.contains_key(field) {
        custom.insert(field.to_string(), value.clone());
    }
}

fn sanitize_runtime_bundle_filename(raw_filename: &str) -> Option<String> {
    let normalized = raw_filename.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }

    Path::new(&normalized)
        .file_name()
        .and_then(|filename| filename.to_str())
        .map(str::trim)
        .filter(|filename| !filename.is_empty() && *filename != "." && *filename != "..")
        .map(|filename| filename.to_string())
}

fn select_runtime_bundle_asset(custom: &serde_json::Value) -> Option<models::MarketplaceAsset> {
    custom
        .get("marketplace_assets")
        .and_then(|assets| assets.as_array())
        .and_then(|assets| {
            assets.iter().find_map(|asset| {
                let parsed =
                    serde_json::from_value::<models::MarketplaceAsset>(asset.clone()).ok()?;
                let filename = parsed.filename.to_ascii_lowercase();
                let content_type = parsed.content_type.to_ascii_lowercase();
                if filename.ends_with(".tgz")
                    || filename.ends_with(".tar.gz")
                    || content_type == "application/gzip"
                    || content_type == "application/x-gzip"
                    || content_type == "application/x-tar"
                {
                    Some(parsed)
                } else {
                    None
                }
            })
        })
}

fn preserve_marketplace_runtime_artifacts(
    project: &mut models::Project,
    template_version: Option<&models::StackTemplateVersion>,
) -> Result<(), String> {
    for field in [
        "marketplace_config_files",
        "marketplace_assets",
        "marketplace_seed_jobs",
        "marketplace_post_deploy_hooks",
    ] {
        let value = custom_field(&project.metadata, field)
            .or_else(|| custom_field(&project.request_json, field))
            .or_else(|| {
                template_version.and_then(|version| template_version_field(version, field))
            });

        if let Some(value) = value {
            upsert_custom_field(&mut project.metadata, field, &value);
            upsert_custom_field(&mut project.request_json, field, &value);
        }
    }

    Ok(())
}

fn build_runtime_artifact_bundle(
    settings: &Settings,
    custom: &serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let config_files = custom
        .get("marketplace_config_files")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    let assets = custom
        .get("marketplace_assets")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    let seed_jobs = custom
        .get("marketplace_seed_jobs")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    let post_deploy_hooks = custom
        .get("marketplace_post_deploy_hooks")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));

    if !is_non_empty_json(&config_files)
        && !is_non_empty_json(&assets)
        && !is_non_empty_json(&seed_jobs)
        && !is_non_empty_json(&post_deploy_hooks)
    {
        return Ok(None);
    }

    let mut bundle = serde_json::json!({
        "archive_format": "tar.gz",
        "config_files_count": config_files.as_array().map(|items| items.len()).unwrap_or(0),
        "asset_count": assets.as_array().map(|items| items.len()).unwrap_or(0),
        "seed_jobs_count": seed_jobs.as_array().map(|items| items.len()).unwrap_or(0),
        "post_deploy_hooks_count": post_deploy_hooks.as_array().map(|items| items.len()).unwrap_or(0),
        "seed_jobs_execution": "deferred",
        "post_deploy_execution": "deferred",
    });

    if let Some(asset) = select_runtime_bundle_asset(custom) {
        let safe_filename = sanitize_runtime_bundle_filename(&asset.filename)
            .unwrap_or_else(|| "runtime-artifacts.tar.gz".to_string());
        if let Some(bundle_object) = bundle.as_object_mut() {
            bundle_object.insert("filename".to_string(), serde_json::json!(safe_filename));
            bundle_object.insert("sha256".to_string(), serde_json::json!(asset.sha256));
            bundle_object.insert("size".to_string(), serde_json::json!(asset.size));
            bundle_object.insert(
                "content_type".to_string(),
                serde_json::json!(asset.content_type),
            );
            bundle_object.insert(
                "decompress".to_string(),
                serde_json::json!(asset.decompress),
            );
            if let Some(fetch_target) = asset.fetch_target.clone() {
                bundle_object.insert("fetch_target".to_string(), serde_json::json!(fetch_target));
            }
            if let Some(mount_path) = asset.mount_path.clone() {
                bundle_object.insert("mount_path".to_string(), serde_json::json!(mount_path));
            }
        }

        match services::presign_asset_download(&settings.marketplace_assets, &asset) {
            Ok(presigned) => {
                if let Some(bundle_object) = bundle.as_object_mut() {
                    bundle_object
                        .insert("download_url".to_string(), serde_json::json!(presigned.url));
                    bundle_object.insert(
                        "download_method".to_string(),
                        serde_json::json!(presigned.method),
                    );
                    bundle_object.insert(
                        "expires_in_seconds".to_string(),
                        serde_json::json!(presigned.expires_in_seconds),
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    "Failed to presign runtime artifact bundle download: {}",
                    err
                );
                if let Some(bundle_object) = bundle.as_object_mut() {
                    bundle_object.insert(
                        "download_url_error".to_string(),
                        serde_json::json!(err.to_string()),
                    );
                }
            }
        }
    }

    Ok(Some(bundle))
}

fn sync_runtime_artifact_bundle(
    settings: &Settings,
    project: &mut models::Project,
) -> Result<(), String> {
    match build_runtime_artifact_bundle(settings, &project.metadata["custom"])? {
        Some(runtime_bundle) => {
            ensure_root_object(&mut project.metadata).insert(
                "runtime_artifact_bundle".to_string(),
                runtime_bundle.clone(),
            );
            ensure_root_object(&mut project.request_json)
                .insert("runtime_artifact_bundle".to_string(), runtime_bundle);
        }
        None => {
            ensure_root_object(&mut project.metadata).remove("runtime_artifact_bundle");
            ensure_root_object(&mut project.request_json).remove("runtime_artifact_bundle");
        }
    }

    Ok(())
}

fn upsert_root_field(target: &mut serde_json::Value, field: &str, value: &serde_json::Value) {
    ensure_root_object(target).insert(field.to_string(), value.clone());
}

fn upsert_deployment_artifact(
    target: &mut serde_json::Value,
    field: &str,
    value: &serde_json::Value,
) {
    let custom = ensure_custom_object(target);
    let deployment_artifacts = custom
        .entry("deployment_artifacts".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !deployment_artifacts.is_object() {
        *deployment_artifacts = serde_json::json!({});
    }

    deployment_artifacts
        .as_object_mut()
        .expect("deployment_artifacts should be normalized to an object")
        .insert(field.to_string(), value.clone());
}

fn basename_from_path(path: &str) -> Option<&str> {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn compose_content_from_config_files(
    config_files: &serde_json::Value,
) -> Result<Option<String>, String> {
    let files = config_files
        .as_array()
        .ok_or_else(|| "config_files must be an array".to_string())?;

    for file in files {
        let file_name = file
            .get("name")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                file.get("destination_path")
                    .and_then(|value| value.as_str())
                    .and_then(basename_from_path)
            });

        if let Some(file_name) = file_name {
            if crate::project_app::is_compose_filename(file_name) {
                let content = file
                    .get("content")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        format!(
                            "compose config file '{}' is missing string content",
                            file_name
                        )
                    })?;
                return Ok(Some(content.to_string()));
            }
        }
    }

    Ok(None)
}

fn runtime_config_files_from_deploy_config_files(
    config_files: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let files = config_files
        .as_array()
        .ok_or_else(|| "config_files must be an array".to_string())?;
    let mut runtime_files = Vec::new();

    for file in files {
        let file_name = file
            .get("name")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                file.get("destination_path")
                    .and_then(|value| value.as_str())
                    .and_then(basename_from_path)
            });

        if file_name.is_some_and(crate::project_app::is_compose_filename) {
            continue;
        }

        let path = file
            .get("destination_path")
            .or_else(|| file.get("path"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "config file is missing destination_path".to_string())?;
        let content = file
            .get("content")
            .and_then(|value| value.as_str())
            .ok_or_else(|| format!("config file '{}' is missing string content", path))?;

        let mut runtime_file = serde_json::json!({
            "path": path,
            "content": content,
        });
        if let Some(mode) = file
            .get("file_mode")
            .or_else(|| file.get("mode"))
            .and_then(|value| value.as_str())
        {
            runtime_file["mode"] = serde_json::json!(mode);
        }
        runtime_files.push(runtime_file);
    }

    Ok(serde_json::Value::Array(runtime_files))
}

fn merge_marketplace_config_files(target: &mut serde_json::Value, generated: &serde_json::Value) {
    let Some(generated_files) = generated.as_array().filter(|files| !files.is_empty()) else {
        return;
    };

    let custom = ensure_custom_object(target);
    let existing = custom
        .entry("marketplace_config_files".to_string())
        .or_insert_with(|| serde_json::json!([]));
    if !existing.is_array() {
        *existing = serde_json::json!([]);
    }

    let existing_files = existing
        .as_array_mut()
        .expect("marketplace_config_files should be normalized to an array");
    for generated_file in generated_files {
        let generated_path = generated_file.get("path").and_then(|value| value.as_str());
        if let Some(path) = generated_path {
            existing_files
                .retain(|file| file.get("path").and_then(|value| value.as_str()) != Some(path));
        }
        existing_files.push(generated_file.clone());
    }
}

fn apply_deploy_bundle(
    project: &mut models::Project,
    form: &forms::project::Deploy,
) -> Result<Option<String>, String> {
    if let Some(environment) = form
        .environment
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let environment_value = serde_json::Value::String(environment.to_string());
        upsert_root_field(&mut project.metadata, "environment", &environment_value);
        upsert_root_field(&mut project.request_json, "environment", &environment_value);
    }

    let compose_content = match form
        .config_files
        .as_ref()
        .filter(|value| is_non_empty_json(value))
    {
        Some(config_files) => {
            upsert_root_field(&mut project.metadata, "config_files", config_files);
            upsert_root_field(&mut project.request_json, "config_files", config_files);
            let runtime_config_files = runtime_config_files_from_deploy_config_files(config_files)?;
            merge_marketplace_config_files(&mut project.metadata, &runtime_config_files);
            merge_marketplace_config_files(&mut project.request_json, &runtime_config_files);
            compose_content_from_config_files(config_files)?
        }
        None => None,
    };

    if let Some(config_bundle) = form
        .config_bundle
        .as_ref()
        .filter(|value| is_non_empty_json(value))
    {
        upsert_root_field(&mut project.metadata, "config_bundle", config_bundle);
        upsert_root_field(&mut project.request_json, "config_bundle", config_bundle);

        let artifact_metadata = config_bundle
            .get("manifest")
            .cloned()
            .unwrap_or_else(|| config_bundle.clone());
        upsert_deployment_artifact(&mut project.metadata, "config_bundle", &artifact_metadata);
        upsert_deployment_artifact(
            &mut project.request_json,
            "config_bundle",
            &artifact_metadata,
        );
    }

    Ok(compose_content)
}

/// Extract a compose file from `custom.marketplace_config_files` if present.
///
/// Marketplace templates with YAML-embed definitions (ComposeYaml, StackerConfig)
/// store their compose YAML here rather than in the structured web/service/feature
/// arrays that `DcBuilder` reads.  This helper lets `execute_deployment` fall
/// back to the embedded compose before resorting to `DcBuilder::build()`.
fn embedded_marketplace_compose(metadata: &serde_json::Value) -> Option<String> {
    let cf = metadata
        .get("custom")
        .and_then(|c| c.get("marketplace_config_files"))
        .filter(|v| is_non_empty_json(v))?;
    compose_content_from_config_files(cf).ok().flatten()
}

/// The project env file (the `.env` config file a CLI deploy ships next to the
/// compose) with the project's Vault service secrets layered in, so the remote
/// `docker compose up` can interpolate `${VAR:?}`. `None` — the deploy ships
/// exactly what it did before — when there is no project env file or no
/// service secret. Contacts Vault only if the project has service secrets;
/// fails when it has them and Vault cannot be read, instead of shipping a
/// `.env` that silently omits them.
async fn render_full_deploy_env_file(
    pg_pool: &PgPool,
    settings: &Settings,
    project: &models::Project,
) -> Result<Option<String>, String> {
    use services::config_renderer::project_env_file_content;

    let Some(project_env_file) = project
        .metadata
        .get("config_files")
        .and_then(project_env_file_content)
    else {
        return Ok(None);
    };
    let renderer = match services::VaultService::from_settings(&settings.vault) {
        Ok(vault) => services::ConfigRenderer::with_vault(vault),
        Err(_) => services::ConfigRenderer::new(),
    }
    .map_err(|error| format!("Failed to initialize the config renderer: {error}"))?;
    let secrets = renderer
        .resolve_project_service_secrets(pg_pool, project)
        .await
        .map_err(|error| format!("Failed to render service secrets for the deploy: {error}"))?;
    Ok(env_file_for_dispatch(project_env_file, &secrets))
}

/// `None` when there is nothing to add, so a project without service secrets
/// keeps its `.env` (content and file mode) exactly as the CLI sent it.
fn env_file_for_dispatch(
    project_env_file: &str,
    secrets: &std::collections::HashMap<String, String>,
) -> Option<String> {
    if secrets.is_empty() {
        return None;
    }
    Some(services::config_renderer::layer_secrets_into_env_file(
        project_env_file,
        secrets,
    ))
}

/// A copy of `project` for the install payload whose `.env` config file
/// carries `env_file`. Only this copy may hold secrets: the original project's
/// metadata is what the deployment record stores.
fn dispatch_project_with_env_file(
    project: &models::Project,
    env_file: Option<&str>,
) -> models::Project {
    let mut dispatch = project.clone();
    let Some(env_file) = env_file else {
        return dispatch;
    };
    // The install service stages `config_files` and also archives
    // `custom.marketplace_config_files` (where `apply_deploy_bundle` copied the
    // same `.env`); update both so neither writes the secret-less copy last.
    // The file now carries secrets: owner-only, like the agent writes it.
    let targets = [
        (&["config_files"][..], "destination_path", "file_mode"),
        (&["custom", "marketplace_config_files"][..], "path", "mode"),
    ];
    for (location, path_key, mode_key) in targets {
        let mut files = Some(&mut dispatch.metadata);
        for key in location {
            files = files.and_then(|value| value.get_mut(*key));
        }
        let Some(files) = files.and_then(serde_json::Value::as_array_mut) else {
            continue;
        };
        for file in files
            .iter_mut()
            .filter(|file| file.get(path_key).and_then(serde_json::Value::as_str) == Some(".env"))
        {
            file["content"] = serde_json::Value::String(env_file.to_string());
            file[mode_key] = serde_json::Value::String("0600".to_string());
        }
    }
    dispatch
}

async fn load_project_template_version(
    pg_pool: &PgPool,
    project: &models::Project,
) -> Result<Option<models::StackTemplateVersion>, String> {
    let Some(template_id) = project.source_template_id else {
        return Ok(None);
    };

    let versions = db::marketplace::list_versions_by_template(pg_pool, template_id).await?;
    if let Some(target_version) = project.template_version.as_deref() {
        Ok(versions
            .into_iter()
            .find(|version| version.version == target_version))
    } else {
        Ok(versions
            .into_iter()
            .find(|version| version.is_latest.unwrap_or(false)))
    }
}

async fn execute_deployment(
    user: &models::User,
    mut project: models::Project,
    form: &forms::project::Deploy,
    pg_pool: &PgPool,
    mq_manager: &MqManager,
    install_service: &Arc<dyn InstallServiceConnector>,
    vault_client: &VaultClient,
    settings: &Settings,
    cloud: models::Cloud,
    server: models::Server,
) -> Result<(i32, i32)> {
    let deploy_compose = apply_deploy_bundle(&mut project, form)
        .map_err(|err| JsonResponse::<models::Project>::build().bad_request(err))?;
    let template_version = load_project_template_version(pg_pool, &project)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;
    preserve_marketplace_runtime_artifacts(&mut project, template_version.as_ref())
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;
    sync_runtime_artifact_bundle(settings, &mut project)
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

    // For marketplace templates with YAML-embed definitions (ComposeYaml,
    // StackerConfig), the compose is stored in custom.marketplace_config_files
    // rather than the structured web/service/feature arrays.  Extract it
    // before DcBuilder::new() moves `project`.
    let marketplace_compose = embedded_marketplace_compose(&project.metadata);

    let id = project.id;
    let dc = DcBuilder::new(project);
    let fc = deploy_compose
        .or(marketplace_compose)
        .map(Ok)
        .unwrap_or_else(|| {
            dc.build()
                .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))
        })?;

    let mut new_public_key: Option<String> = None;
    let mut bootstrap_private_key: Option<String> = None;
    let provided_keypair = resolve_provided_ssh_keypair(&form.server)
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    if let Some((_, private_key)) = provided_keypair.as_ref() {
        bootstrap_private_key = Some(private_key.clone());
        tracing::info!(
            "Using provided SSH private key transiently for bootstrap on server {}",
            server.id
        );
    }

    let server = if server.key_status != "active" {
        match VaultClient::generate_ssh_keypair() {
            Ok((public_key, private_key)) => {
                match vault_client
                    .store_ssh_key(&user.id, server.id, &public_key, &private_key)
                    .await
                {
                    Ok(vault_path) => {
                        tracing::info!(
                            "Auto-generated SSH key for server {} (vault_key_path: {})",
                            server.id,
                            vault_path
                        );
                        new_public_key = Some(public_key);
                        db::server::update_ssh_key_status(
                            pg_pool,
                            server.id,
                            Some(vault_path),
                            "active",
                        )
                        .await
                        .unwrap_or_else(|e| {
                            tracing::warn!("Failed to update SSH key status: {}", e);
                            server
                        })
                    }
                    Err(e) => {
                        // Hard-fail rather than warn: without this key the row
                        // keeps key_status="none", nothing is ever authorized
                        // on the box, and the deploy would still report
                        // success. The loss only surfaces hours later as
                        // "Permission denied (publickey)".
                        tracing::error!(
                            "Failed to store auto-generated SSH key in Vault for server {}: {}",
                            server.id,
                            e
                        );
                        return Err(JsonResponse::<models::Project>::build()
                            .internal_server_error(format!(
                                "Could not store the SSH key for server {} in Vault, so no key \
                                 would be installed on the machine and you would have no SSH \
                                 access to it. Deploy aborted before creating anything. \
                                 Vault error: {}",
                                server.id, e
                            )));
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    "Failed to auto-generate SSH keypair for server {}: {}",
                    server.id,
                    e
                );
                return Err(
                    JsonResponse::<models::Project>::build().internal_server_error(format!(
                        "Could not generate an SSH keypair for server {}, so no key would be \
                         installed on the machine and you would have no SSH access to it. \
                         Deploy aborted before creating anything. Error: {}",
                        server.id, e
                    )),
                );
            }
        }
    } else {
        match vault_client.fetch_ssh_public_key(&user.id, server.id).await {
            Ok(pk) => {
                tracing::info!(
                    "Fetched existing public key from Vault for server {}",
                    server.id
                );
                new_public_key = Some(pk);
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to fetch public key from Vault for server {}: {}",
                    server.id,
                    e
                );
            }
        }
        server
    };

    // NOTE: the user's own key from deploy.cloud.ssh_key is deliberately NOT
    // merged into new_public_key. That value is single-valued the whole way
    // down — one provider ssh_key object, one TF_VAR_public_key_content — so a
    // newline-joined list collapsed onto a single authorized_keys line and only
    // the first key stayed usable. The CLI now authorizes each extra key
    // separately via POST /server/{id}/ssh-key/authorize-public-key.
    let has_existing_ip = server.srv_ip.as_ref().map_or(false, |ip| !ip.is_empty());
    if has_existing_ip && new_public_key.is_none() && server.vault_key_path.is_none() {
        tracing::error!(
            "Cannot deploy to existing server {} (IP: {:?}): SSH key is not available. \
             vault_key_path is None and key generation failed.",
            server.id,
            server.srv_ip,
        );
        return Err(JsonResponse::<models::Project>::build().bad_request(
            "SSH key is not available for this server. \
             Please generate an SSH key first with `stacker ssh-key generate` \
             or re-add your server with SSH credentials.",
        ));
    }

    // Render before the deployment record exists, so a Vault failure stops the
    // deploy without leaving a pending record. The result goes only into the
    // install payload copy below — never into `json_request`/`dc.project`.
    let dispatch_env_file = render_full_deploy_env_file(pg_pool, settings, &dc.project)
        .await
        .map_err(|error| JsonResponse::<models::Project>::build().internal_server_error(error))?;

    let mut json_request = dc.project.metadata.clone();
    // Firewall public ports: the explicit list wins (see `firewall_public_ports`).
    let normalized_public_ports = firewall_public_ports(
        form.public_ports.as_deref(),
        &dc.project.metadata,
    )
    .map_err(|err| {
        JsonResponse::<models::Project>::build().bad_request(format!("Invalid public_ports: {err}"))
    })?;

    if let Some(ref public_ports) = normalized_public_ports {
        if let Some(obj) = json_request.as_object_mut() {
            obj.insert(
                "public_ports".to_string(),
                serde_json::Value::Array(
                    public_ports
                        .iter()
                        .map(|p| serde_json::Value::String(p.clone()))
                        .collect(),
                ),
            );
        }
    }

    // Record reverse-proxy routing domains on the deployment's request_json for
    // audit/rollback. NOTE: this stored record is NOT what reaches the Install
    // Service — the MQ payload is built from the project + form in
    // `install_service.deploy()`, so actual delivery is via `payload.proxy_domains`
    // (threaded through the deploy call below). AppVarsMapper reads it as the
    // `stacker_proxy_domains` extra var.
    if let Some(ref proxy_domains) = form.proxy_domains {
        if let Some(obj) = json_request.as_object_mut() {
            obj.insert("proxy_domains".to_string(), proxy_domains.clone());
        }
    }
    let deployment_hash = format!("deployment_{}", Uuid::new_v4());
    let deployment = models::Deployment::new(
        dc.project.id,
        Some(user.id.clone()),
        deployment_hash.clone(),
        String::from("pending"),
        "runc".to_string(),
        json_request,
    );

    let saved_deployment = db::deployment::insert(pg_pool, deployment)
        .await
        .map_err(|_| {
            JsonResponse::<models::Project>::build().internal_server_error("Internal Server Error")
        })?;

    let deployment_id = saved_deployment.id;

    let new_private_key = if let Some(pk) = bootstrap_private_key {
        Some(pk)
    } else if server.vault_key_path.is_some() {
        match vault_client.fetch_ssh_key(&user.id, server.id).await {
            Ok(pk) => {
                tracing::info!(
                    "Fetched SSH private key from Vault for server {}",
                    server.id
                );
                Some(pk)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to fetch SSH private key from Vault for server {}: {}",
                    server.id,
                    e
                );
                None
            }
        }
    } else {
        None
    };

    // Capture server and cloud references before they move into deploy().
    let has_server_ip = server
        .srv_ip
        .as_ref()
        .map_or(false, |ip| !ip.trim().is_empty());
    let should_configure_firewall = has_server_ip
        && normalized_public_ports
            .as_ref()
            .map_or(false, |p| !p.is_empty());
    let firewall_server = server.clone();
    let firewall_cloud = cloud.clone();
    let dispatch_project =
        dispatch_project_with_env_file(&dc.project, dispatch_env_file.as_deref());

    let deploy_result = install_service
        .deploy(
            user.id.clone(),
            user.email.clone(),
            id,
            deployment_id,
            deployment_hash.clone(),
            &dispatch_project,
            cloud,
            server,
            &form.stack,
            form.registry.clone(),
            fc,
            mq_manager,
            new_public_key,
            new_private_key,
            form.proxy_domains.clone(),
            form.initiator_email.clone(),
        )
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

    if let Some(registry) = form.registry.as_ref() {
        crate::project_app::store_registry_auth_to_vault(
            &deployment_hash,
            registry,
            &settings.vault,
        )
        .await;
    }

    // When deploying to an existing server (has IP), configure cloud firewall immediately.
    if should_configure_firewall {
        if let Some(ref ports) = normalized_public_ports {
            if let Err(e) = crate::forms::cloud_firewall::publish_public_firewall_rules(
                mq_manager,
                &firewall_server,
                &firewall_cloud,
                ports,
                &deployment_hash,
                &user.id,
            )
            .await
            {
                tracing::warn!(
                    "Failed to auto-configure cloud firewall for deployment {}: {}",
                    deployment_hash,
                    e
                );
            }
        }
    }

    Ok((deploy_result, deployment_id))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn deploy_project(
    user: &models::User,
    project: models::Project,
    mut form: forms::project::Deploy,
    pg_pool: &PgPool,
    mq_manager: &MqManager,
    settings: &Settings,
    user_service: &Arc<dyn UserServiceConnector>,
    install_service: &Arc<dyn InstallServiceConnector>,
    vault_client: &VaultClient,
    trusted_webhook: bool,
) -> Result<(i32, i32)> {
    form.cloud.provider = form.cloud.provider.trim().to_string();

    // Plan numeric limits (plan-numeric-limits contract): refuse before any
    // deployment/server row is created.
    if trusted_webhook {
        services::ensure_webhook_deployment_allowed(pg_pool, settings, user)
            .await
            .map_err(services::map_plan_limit_error)?;
    } else {
        services::ensure_customer_deployment_allowed(pg_pool, settings, user)
            .await
            .map_err(services::map_plan_limit_error)?;
    }

    if !form.validate().is_ok() {
        let errors = form.validate().unwrap_err().to_string();
        let err_msg = format!("Invalid form data received {:?}", errors);
        tracing::debug!(err_msg);

        return Err(JsonResponse::<models::Project>::build().form_error(errors));
    }

    validate_project_locked_cloud_provider(&project, &form.cloud.provider)
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

    let marketplace_template = if let Some(template_id) = project.source_template_id {
        let template = db::marketplace::get_by_id(pg_pool, template_id)
            .await
            .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

        if let Some(template) = template {
            services::validate_marketplace_template_access(user_service, user, &template)
                .await
                .map_err(map_marketplace_access_error)?;

            Some(template)
        } else {
            None
        }
    } else {
        None
    };

    let id = project.id;

    form.cloud.user_id = Some(user.id.clone());
    form.cloud.project_id = Some(id);

    // Resolve saved cloud credentials by name when the inbound form did not
    // carry inline credentials. This makes the install/catalog flow honor
    // `deploy.cloud.key` / `deploy.cloud.name` just like the explicit
    // `POST /project/{id}/deploy/{cloud_id}` route honors its path param.
    // We hold on to the resolved saved cloud so the new server gets linked
    // back to the saved cloud's DB id (otherwise `server.cloud_id` would
    // stay NULL and the Install Service has no credentials to use).
    let mut resolved_saved_cloud: Option<models::Cloud> = None;
    if form.cloud.provider != "own" && cloud_credentials_missing(&form.cloud) {
        if let Some(name) = form
            .cloud
            .name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            match resolve_saved_cloud_for_user(pg_pool, &user.id, name).await {
                Ok(Some(saved)) => {
                    let decoded = forms::cloud::CloudForm::decode_model(saved.clone(), true);
                    form.cloud.cloud_token = decoded.cloud_token;
                    form.cloud.cloud_key = decoded.cloud_key;
                    form.cloud.cloud_secret = decoded.cloud_secret;
                    form.cloud.save_token = Some(false);
                    resolved_saved_cloud = Some(saved);
                }
                Ok(None) => {
                    return Err(JsonResponse::<models::Project>::build().bad_request(
                        format!(
                            "Saved cloud credential '{}' was not found. Run `stacker list clouds` to see available names or omit `deploy.cloud.key` to attach a new one.",
                            name
                        ),
                    ));
                }
                Err(err) => {
                    tracing::error!(
                        "Failed to load saved cloud credential '{}' for user {}: {}",
                        name,
                        user.id,
                        err
                    );
                    return Err(JsonResponse::<models::Project>::build()
                        .internal_server_error("Failed to load saved cloud credentials"));
                }
            }
        }
    }

    // Validate cloud credentials before encrypting/saving.
    // For cloud providers ("htz", "do", "lin", "aws", etc.) we need valid credentials.
    if form.cloud.provider != "own" {
        let token_empty = form
            .cloud
            .cloud_token
            .as_ref()
            .map_or(true, |t| t.is_empty());
        let key_empty = form.cloud.cloud_key.as_ref().map_or(true, |k| k.is_empty());
        let secret_empty = form
            .cloud
            .cloud_secret
            .as_ref()
            .map_or(true, |s| s.is_empty());

        if token_empty && (key_empty || secret_empty) {
            tracing::error!(
                "Deploy rejected: cloud provider '{}' requires credentials but none provided",
                form.cloud.provider
            );
            return Err(JsonResponse::<models::Project>::build().bad_request(
                "Cloud API credentials are required for cloud deployments. \
                 Please provide your cloud provider API token, or set `deploy.cloud.key` to the name of a saved credential (see `stacker list clouds`).",
            ));
        }
    }

    // Save cloud credentials if requested, capturing the returned cloud with its DB id.
    // When the user is reusing a saved cloud (resolved above by name), keep
    // that cloud's DB id so `server.cloud_id` is set correctly downstream.
    let cloud_creds: models::Cloud = if let Some(saved) = resolved_saved_cloud.take() {
        saved
    } else {
        let cloud_creds: models::Cloud = (&form.cloud).into();
        if Some(true) == cloud_creds.save_token {
            db::cloud::insert(pg_pool, cloud_creds.clone())
                .await
                .map_err(|_| {
                    JsonResponse::<models::Cloud>::build()
                        .internal_server_error("Internal Server Error")
                })?
        } else {
            cloud_creds
        }
    };

    // Handle server: if server_id provided, update existing; otherwise create new
    let (server, created_here) = if let Some(server_id) = form.server.server_id {
        // Update existing server
        let existing = db::server::fetch(pg_pool, server_id)
            .await
            .map_err(|_| {
                JsonResponse::<models::Server>::build()
                    .internal_server_error("Failed to fetch server")
            })?
            .ok_or_else(|| JsonResponse::<models::Server>::build().not_found("Server not found"))?;

        // Verify ownership
        if existing.user_id != user.id {
            return Err(JsonResponse::<models::Server>::build().not_found("Server not found"));
        }

        let mut server = existing;
        server.disk_type = form.server.disk_type.clone();
        server.region = form.server.region.clone();
        server.server = form.server.server.clone();
        server.zone = form.server.zone.clone().or(server.zone);
        server.os = form.server.os.clone();
        server.project_id = id;
        // Preserve existing srv_ip if form doesn't provide one
        server.srv_ip = form.server.srv_ip.clone().or(server.srv_ip);
        server.ssh_user = form.server.ssh_user.clone().or(server.ssh_user);
        server.ssh_port = form.server.ssh_port.or(server.ssh_port);
        server.name = form.server.name.clone().or(server.name);
        if form.server.connection_mode.is_some() {
            server.connection_mode = form.server.connection_mode.clone().unwrap();
        }

        let row = db::server::update(pg_pool, server).await.map_err(|_| {
            JsonResponse::<models::Server>::build().internal_server_error("Failed to update server")
        })?;
        (row, false)
    } else {
        // Create new server
        let mut server: models::Server = (&form.server).into();
        server.user_id = user.id.clone();
        server.project_id = id;
        // Set cloud_id from saved cloud credentials (if cloud was saved, it has a DB id)
        if cloud_creds.id != 0 {
            server.cloud_id = Some(cloud_creds.id);
        }

        let row = db::server::insert(pg_pool, server).await.map_err(|_| {
            JsonResponse::<models::Server>::build().internal_server_error("Internal Server Error")
        })?;
        (row, true)
    };

    let reused_provider_id = match validate_reused_cloud_server(&cloud_creds, &server).await {
        Ok(provider_id) => provider_id,
        Err(msg) => {
            cleanup_server_row_after_failed_validation(pg_pool, &user.id, &server, created_here)
                .await;
            return Err(JsonResponse::<models::Project>::build().bad_request(msg));
        }
    };

    if let Err(msg) = validate_hetzner_server_type(
        &cloud_creds,
        server.server.as_deref().unwrap_or(""),
        server.region.as_deref(),
    )
    .await
    {
        cleanup_server_row_after_failed_validation(pg_pool, &user.id, &server, created_here).await;
        return Err(JsonResponse::<models::Project>::build().bad_request(msg));
    }

    // Store the provider identity while the provider confirms it: later
    // provider actions (delete, bake) key on the stored id instead of IP/name.
    if let Some(provider_server_id) = reused_provider_id {
        if server.provider_server_id != Some(provider_server_id) {
            if let Err(err) =
                db::server::update_provider_server_id(pg_pool, server.id, provider_server_id).await
            {
                tracing::warn!(
                    "could not store provider server id {} for server {}: {}",
                    provider_server_id,
                    server.id,
                    err
                );
            }
        }
    }

    ensure_default_status_panel_npm_credentials(
        user,
        should_seed_default_status_panel_npm_credentials(&form),
        pg_pool,
        settings,
        &server,
    )
    .await
    .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

    if let Some(template) = marketplace_template.as_ref() {
        let requirements = parse_template_requirements(template)
            .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

        validate_template_target_requirements(
            template,
            &requirements,
            &form.cloud.provider,
            server.os.as_deref(),
        )
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

        validate_template_server_capacity_requirements(
            template,
            &requirements,
            &form.cloud.provider,
            if cloud_creds.id != 0 {
                Some(cloud_creds.id)
            } else {
                None
            },
            server.server.as_deref(),
            user.access_token.as_deref(),
        )
        .await
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    }

    execute_deployment(
        user,
        project,
        &form,
        pg_pool,
        mq_manager,
        install_service,
        vault_client,
        settings,
        cloud_creds,
        server,
    )
    .await
}

#[tracing::instrument(name = "Deploy for every user", skip_all)]
#[post("/{id}/deploy")]
pub async fn item(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32,)>,
    form: web::Json<forms::project::Deploy>,
    pg_pool: Data<PgPool>,
    mq_manager: Data<MqManager>,
    sets: Data<Settings>,
    user_service: Data<Arc<dyn UserServiceConnector>>,
    install_service: Data<Arc<dyn InstallServiceConnector>>,
    vault_client: Data<VaultClient>,
) -> Result<impl Responder> {
    let id = path.0;
    tracing::debug!("User {} is deploying project: {}", user.id, id);

    // Validate project
    let project = db::project::fetch(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))
        .and_then(|project| match project {
            Some(project) => Ok(project),
            None => Err(JsonResponse::<models::Project>::build().not_found("not found")),
        })?;
    let access = access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "not found",
    )
    .await?;
    let mut form = form.into_inner();
    form.initiator_email =
        access::report_initiator(pg_pool.get_ref(), &project, &user, access).await;
    let user = Arc::new(
        access::acting_user(&project, user.as_ref(), access, &sets.user_service_url).await?,
    );

    let (project_id, deployment_id) = deploy_project(
        user.as_ref(),
        project,
        form,
        pg_pool.get_ref(),
        mq_manager.get_ref(),
        sets.get_ref(),
        user_service.get_ref(),
        install_service.get_ref(),
        vault_client.get_ref(),
        false,
    )
    .await?;

    Ok(JsonResponse::<models::Project>::build()
        .set_id(project_id)
        .set_meta(serde_json::json!({ "deployment_id": deployment_id }))
        .ok("Success"))
}
#[tracing::instrument(name = "Deploy, when cloud token is saved", skip_all)]
#[post("/{id}/deploy/{cloud_id}")]
pub async fn saved_item(
    user: web::ReqData<Arc<models::User>>,
    mut form: web::Json<forms::project::Deploy>,
    path: web::Path<(i32, i32)>,
    pg_pool: Data<PgPool>,
    mq_manager: Data<MqManager>,
    sets: Data<Settings>,
    user_service: Data<Arc<dyn UserServiceConnector>>,
    install_service: Data<Arc<dyn InstallServiceConnector>>,
    vault_client: Data<VaultClient>,
) -> Result<impl Responder> {
    let id = path.0;
    let cloud_id = path.1;

    tracing::debug!(
        "User {} is deploying project: {} to cloud: {}",
        user.id,
        id,
        cloud_id
    );

    // Validate project
    let project = db::project::fetch(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))
        .and_then(|project| match project {
            Some(project) => Ok(project),
            None => Err(JsonResponse::<models::Project>::build().not_found("Project not found")),
        })?;
    let access = access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;
    form.initiator_email =
        access::report_initiator(pg_pool.get_ref(), &project, &user, access).await;
    let user = Arc::new(
        access::acting_user(&project, user.as_ref(), access, &sets.user_service_url).await?,
    );

    // Plan numeric limits (plan-numeric-limits contract): refuse before any
    // deployment/server row is created (this path creates its own server
    // record and calls execute_deployment directly).
    services::ensure_customer_deployment_allowed(pg_pool.get_ref(), sets.get_ref(), user.as_ref())
        .await
        .map_err(services::map_plan_limit_error)?;

    let marketplace_template = if let Some(template_id) = project.source_template_id {
        let template = db::marketplace::get_by_id(pg_pool.get_ref(), template_id)
            .await
            .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

        if let Some(template) = template {
            services::validate_marketplace_template_access(
                user_service.get_ref(),
                user.as_ref(),
                &template,
            )
            .await
            .map_err(map_marketplace_access_error)?;

            Some(template)
        } else {
            None
        }
    } else {
        None
    };

    let id = project.id;

    let cloud = match db::cloud::fetch(pg_pool.get_ref(), cloud_id).await {
        Ok(cloud) => match cloud {
            Some(cloud) if cloud.user_id == user.id => cloud,
            _ => {
                return Err(
                    JsonResponse::<models::Project>::build().not_found("No cloud configured")
                );
            }
        },
        Err(_e) => {
            return Err(JsonResponse::<models::Project>::build().not_found("No cloud configured"));
        }
    };

    validate_project_locked_cloud_provider(&project, &cloud.provider)
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

    form.cloud.provider = cloud.provider.trim().to_string();

    if !form.validate().is_ok() {
        let errors = form.validate().unwrap_err().to_string();
        let err_msg = format!("Invalid form data received {:?}", errors);
        tracing::debug!(err_msg);

        return Err(JsonResponse::<models::Project>::build().form_error(errors));
    }

    // Validate that saved cloud credentials can be decrypted before proceeding.
    // When SECURITY_KEY changed or encryption is corrupted, decode() silently
    // returns "" which causes a 401 deep inside the Install Service. Catch it early.
    if cloud.provider != "own" {
        let test_cloud = forms::cloud::CloudForm::decode_model(cloud.clone(), true);
        let token_empty = test_cloud
            .cloud_token
            .as_ref()
            .map_or(true, |t| t.is_empty());
        let key_empty = test_cloud.cloud_key.as_ref().map_or(true, |k| k.is_empty());
        let secret_empty = test_cloud
            .cloud_secret
            .as_ref()
            .map_or(true, |s| s.is_empty());

        // Most providers need cloud_token; AWS needs cloud_key + cloud_secret
        if token_empty && (key_empty || secret_empty) {
            tracing::error!(
                "Cloud credentials for cloud_id={} (provider={}) could not be decrypted. \
                 Token empty: {}, Key empty: {}, Secret empty: {}",
                cloud_id,
                cloud.provider,
                token_empty,
                key_empty,
                secret_empty,
            );
            return Err(JsonResponse::<models::Project>::build().bad_request(
                "Cloud API credentials could not be decrypted. \
                 Please delete and re-add your cloud credentials in Settings → Cloud Providers.",
            ));
        }
    }

    // Handle server: if server_id provided, update existing; otherwise create new
    let (server, created_here) = if let Some(server_id) = form.server.server_id {
        // Update existing server
        let existing = db::server::fetch(pg_pool.get_ref(), server_id)
            .await
            .map_err(|_| {
                JsonResponse::<models::Server>::build()
                    .internal_server_error("Failed to fetch server")
            })?
            .ok_or_else(|| JsonResponse::<models::Server>::build().not_found("Server not found"))?;

        // Verify ownership
        if existing.user_id != user.id {
            return Err(JsonResponse::<models::Server>::build().not_found("Server not found"));
        }

        let mut server = existing;
        server.disk_type = form.server.disk_type.clone();
        server.region = form.server.region.clone();
        server.server = form.server.server.clone();
        server.zone = form.server.zone.clone().or(server.zone);
        server.os = form.server.os.clone();
        server.project_id = id;
        // Preserve existing srv_ip if form doesn't provide one
        server.srv_ip = form.server.srv_ip.clone().or(server.srv_ip);
        server.ssh_user = form.server.ssh_user.clone().or(server.ssh_user);
        server.ssh_port = form.server.ssh_port.or(server.ssh_port);
        server.name = form.server.name.clone().or(server.name);
        if form.server.connection_mode.is_some() {
            server.connection_mode = form.server.connection_mode.clone().unwrap();
        }
        server.cloud_id = Some(cloud_id);

        let row = db::server::update(pg_pool.get_ref(), server)
            .await
            .map_err(|_| {
                JsonResponse::<models::Server>::build()
                    .internal_server_error("Failed to update server")
            })?;
        (row, false)
    } else {
        // Create new server
        let mut server: models::Server = (&form.server).into();
        server.user_id = user.id.clone();
        server.project_id = id;
        server.cloud_id = Some(cloud_id);

        let row = db::server::insert(pg_pool.get_ref(), server)
            .await
            .map_err(|_| {
                JsonResponse::<models::Server>::build()
                    .internal_server_error("Failed to create server")
            })?;
        (row, true)
    };

    let reused_provider_id = match validate_reused_cloud_server(&cloud, &server).await {
        Ok(provider_id) => provider_id,
        Err(msg) => {
            cleanup_server_row_after_failed_validation(
                pg_pool.get_ref(),
                &user.id,
                &server,
                created_here,
            )
            .await;
            return Err(JsonResponse::<models::Project>::build().bad_request(msg));
        }
    };

    if let Err(msg) = validate_hetzner_server_type(
        &cloud,
        server.server.as_deref().unwrap_or(""),
        server.region.as_deref(),
    )
    .await
    {
        cleanup_server_row_after_failed_validation(
            pg_pool.get_ref(),
            &user.id,
            &server,
            created_here,
        )
        .await;
        return Err(JsonResponse::<models::Project>::build().bad_request(msg));
    }

    // Store the provider identity while the provider confirms it: later
    // provider actions (delete, bake) key on the stored id instead of IP/name.
    if let Some(provider_server_id) = reused_provider_id {
        if server.provider_server_id != Some(provider_server_id) {
            if let Err(err) = db::server::update_provider_server_id(
                pg_pool.get_ref(),
                server.id,
                provider_server_id,
            )
            .await
            {
                tracing::warn!(
                    "could not store provider server id {} for server {}: {}",
                    provider_server_id,
                    server.id,
                    err
                );
            }
        }
    }

    ensure_default_status_panel_npm_credentials(
        user.as_ref(),
        should_seed_default_status_panel_npm_credentials(&form),
        pg_pool.get_ref(),
        sets.get_ref(),
        &server,
    )
    .await
    .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

    if let Some(template) = marketplace_template.as_ref() {
        let requirements = parse_template_requirements(template)
            .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

        validate_template_target_requirements(
            template,
            &requirements,
            &cloud.provider,
            server.os.as_deref(),
        )
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

        validate_template_server_capacity_requirements(
            template,
            &requirements,
            &cloud.provider,
            Some(cloud_id),
            server.server.as_deref(),
            user.access_token.as_deref(),
        )
        .await
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    }

    let (project_id, deployment_id) = execute_deployment(
        user.as_ref(),
        project,
        &form,
        pg_pool.get_ref(),
        mq_manager.get_ref(),
        install_service.get_ref(),
        vault_client.get_ref(),
        sets.get_ref(),
        cloud,
        server,
    )
    .await?;

    Ok(JsonResponse::<models::Project>::build()
        .set_id(project_id)
        .set_meta(serde_json::json!({ "deployment_id": deployment_id }))
        .ok("Success"))
}

#[tracing::instrument(name = "Rollback marketplace deployment", skip_all)]
#[post("/{id}/rollback")]
pub async fn rollback(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32,)>,
    request: web::Json<RollbackRequest>,
    pg_pool: Data<PgPool>,
    mq_manager: Data<MqManager>,
    sets: Data<Settings>,
    install_service: Data<Arc<dyn InstallServiceConnector>>,
    user_service: Data<Arc<dyn UserServiceConnector>>,
    vault_client: Data<VaultClient>,
) -> Result<impl Responder> {
    let id = path.0;

    let mut project = db::project::fetch(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))
        .and_then(|project| match project {
            Some(project) => Ok(project),
            None => Err(JsonResponse::<models::Project>::build().not_found("Project not found")),
        })?;
    let access = access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;
    let initiator_email =
        access::report_initiator(pg_pool.get_ref(), &project, &user, access).await;
    let user = Arc::new(
        access::acting_user(&project, user.as_ref(), access, &sets.user_service_url).await?,
    );

    let template_id = project.source_template_id.ok_or_else(|| {
        JsonResponse::<models::Project>::build()
            .bad_request("Rollback is only available for marketplace projects")
    })?;
    let template = db::marketplace::get_by_id(pg_pool.get_ref(), template_id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?
        .ok_or_else(|| JsonResponse::<models::Project>::build().not_found("Template not found"))?;
    services::validate_marketplace_template_access(
        user_service.get_ref(),
        user.as_ref(),
        &template,
    )
    .await
    .map_err(map_marketplace_access_error)?;

    let target_version = db::marketplace::list_versions_by_template(pg_pool.get_ref(), template_id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?
        .into_iter()
        .find(|version| version.version == request.version)
        .ok_or_else(|| {
            JsonResponse::<models::Project>::build().bad_request(format!(
                "Marketplace template version '{}' was not found",
                request.version
            ))
        })?;

    let servers = db::server::fetch_by_project(pg_pool.get_ref(), project.id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;
    if servers.len() != 1 {
        return Err(JsonResponse::<models::Project>::build()
            .bad_request("Rollback currently supports exactly one attached server"));
    }
    let server = servers.into_iter().next().expect("server count checked");
    let cloud_id = server.cloud_id.ok_or_else(|| {
        JsonResponse::<models::Project>::build()
            .bad_request("Rollback requires a saved cloud configuration on the attached server")
    })?;
    let cloud = db::cloud::fetch(pg_pool.get_ref(), cloud_id)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?
        .ok_or_else(|| JsonResponse::<models::Project>::build().not_found("No cloud configured"))?;

    let requirements = parse_template_requirements(&template)
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    validate_template_target_requirements(
        &template,
        &requirements,
        &cloud.provider,
        server.os.as_deref(),
    )
    .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    validate_template_server_capacity_requirements(
        &template,
        &requirements,
        &cloud.provider,
        Some(cloud_id),
        server.server.as_deref(),
        user.access_token.as_deref(),
    )
    .await
    .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

    let (metadata, template_stack_code) =
        build_rollback_project_payload(target_version.stack_definition.clone())
            .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;
    let mut deploy_form = build_rollback_deploy_form(template_stack_code);
    deploy_form.initiator_email = initiator_email;

    validate_reused_cloud_server(&cloud, &server)
        .await
        .map_err(|msg| JsonResponse::<models::Project>::build().bad_request(msg))?;

    project.metadata = metadata;
    project.request_json = target_version.stack_definition;
    project.template_version = Some(target_version.version.clone());

    let (project_id, deployment_id) = execute_deployment(
        user.as_ref(),
        project.clone(),
        &deploy_form,
        pg_pool.get_ref(),
        mq_manager.get_ref(),
        install_service.get_ref(),
        vault_client.get_ref(),
        sets.get_ref(),
        cloud,
        server,
    )
    .await?;

    db::project::update(pg_pool.get_ref(), project)
        .await
        .map_err(|err| JsonResponse::<models::Project>::build().internal_server_error(err))?;

    Ok(JsonResponse::<models::Project>::build()
        .set_id(project_id)
        .set_meta(serde_json::json!({ "deployment_id": deployment_id }))
        .ok("Success"))
}

#[cfg(test)]
mod tests {
    use super::{
        apply_deploy_bundle, build_runtime_artifact_bundle, compose_content_from_config_files,
        default_status_panel_npm_credentials, derive_public_ports_from_metadata,
        dispatch_project_with_env_file, embedded_marketplace_compose, ensure_trailing_newline,
        env_file_for_dispatch, find_matching_hetzner_server, firewall_public_ports,
        hetzner_server_ip, preserve_marketplace_runtime_artifacts, resolve_provided_ssh_keypair,
        should_seed_default_status_panel_npm_credentials, sync_runtime_artifact_bundle,
        validate_min_cpu_requirement, validate_min_disk_requirement, validate_min_ram_requirement,
        HetznerIpv4, HetznerPublicNet, HetznerServer,
    };
    use crate::configuration::Settings;
    use crate::connectors::app_service_catalog::ServerCapacity;
    use crate::forms;
    use crate::models::{self, StackTemplateVersion};
    use serde_json::json;
    use uuid::Uuid;

    fn build_template(slug: &str) -> models::StackTemplate {
        models::StackTemplate {
            id: Uuid::new_v4(),
            creator_user_id: "creator".to_string(),
            creator_name: None,
            name: "Test template".to_string(),
            slug: slug.to_string(),
            short_description: None,
            long_description: None,
            category_code: None,
            product_id: None,
            tags: json!([]),
            tech_stack: json!({}),
            status: "approved".to_string(),
            is_configurable: None,
            view_count: None,
            deploy_count: None,
            required_plan_name: None,
            price: None,
            billing_cycle: None,
            currency: None,
            daily_rate: None,
            monthly_cap: None,
            created_at: None,
            updated_at: None,
            approved_at: None,
            verifications: json!({}),
            infrastructure_requirements: json!({}),
            public_ports: None,
            vendor_url: None,
            vendor_slug: None,
            version: None,
            changelog: None,
            config_files: json!(null),
            assets: json!(null),
            seed_jobs: json!(null),
            post_deploy_hooks: json!(null),
            update_mode_capabilities: None,
            source_project_id: None,
        }
    }

    fn htz_server(name: &str, ip: &str) -> HetznerServer {
        htz_server_with_id(0, name, ip)
    }

    fn htz_server_with_id(id: i64, name: &str, ip: &str) -> HetznerServer {
        HetznerServer {
            id,
            name: name.to_string(),
            status: Some("running".to_string()),
            public_net: Some(HetznerPublicNet {
                ipv4: Some(HetznerIpv4 { ip: ip.to_string() }),
            }),
        }
    }

    #[test]
    fn status_panel_managed_proxy_deploy_seeds_default_npm_credentials() {
        let form = forms::project::Deploy {
            stack: forms::project::Stack {
                extended_features: Some(vec![json!("nginx_proxy_manager")]),
                ..Default::default()
            },
            server: forms::ServerForm {
                connection_mode: Some("status_panel".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(should_seed_default_status_panel_npm_credentials(&form));
    }

    #[test]
    fn deploy_without_status_panel_does_not_seed_default_npm_credentials() {
        let form = forms::project::Deploy {
            stack: forms::project::Stack {
                extended_features: Some(vec![json!("nginx_proxy_manager")]),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!should_seed_default_status_panel_npm_credentials(&form));
    }

    #[test]
    fn default_status_panel_npm_credentials_match_cli_status_defaults() {
        let credentials = default_status_panel_npm_credentials();

        assert_eq!(credentials["schema_version"], 1);
        assert_eq!(credentials["host"], "http://nginx-proxy-manager:81");
        assert_eq!(credentials["email"], "admin@example.com");
        assert_eq!(credentials["password"], "changeme");
        assert_eq!(credentials["auth_mode"], "email_password");
    }

    #[test]
    fn hetzner_server_matching_prefers_name_or_ip() {
        let provider_servers = vec![
            htz_server("old-server", "203.0.113.10"),
            htz_server("coolify-current", "203.0.113.42"),
        ];
        let stacker_server = models::Server {
            name: Some("coolify-current".to_string()),
            srv_ip: Some("198.51.100.5".to_string()),
            ..Default::default()
        };

        let matched = find_matching_hetzner_server(&provider_servers, &stacker_server)
            .expect("server should match by name");

        assert_eq!(matched.name, "coolify-current");
        assert_eq!(hetzner_server_ip(matched), Some("203.0.113.42"));
    }

    #[test]
    fn hetzner_server_matching_prefers_stored_provider_id() {
        // The row knows its machine by id; a name pointing at another machine
        // must not win.
        let provider_servers = vec![
            htz_server_with_id(111, "old-server", "203.0.113.10"),
            htz_server_with_id(222, "renamed-server", "203.0.113.42"),
        ];
        let stacker_server = models::Server {
            provider_server_id: Some(222),
            name: Some("old-server".to_string()),
            ..Default::default()
        };

        let matched = find_matching_hetzner_server(&provider_servers, &stacker_server)
            .expect("server should match by provider id");

        assert_eq!(matched.id, 222);
    }

    #[test]
    fn hetzner_server_matching_stored_id_beats_a_stale_ip() {
        // The G12 incident shape: a stale row's recorded IP now belongs to a
        // different machine. Identity follows the id, not the IP.
        let provider_servers = vec![
            htz_server_with_id(111, "live-box", "203.0.113.10"),
            htz_server_with_id(222, "the-box", "198.51.100.5"),
        ];
        let stacker_server = models::Server {
            provider_server_id: Some(222),
            name: Some("live-box".to_string()),
            srv_ip: Some("203.0.113.10".to_string()),
            ..Default::default()
        };

        let matched = find_matching_hetzner_server(&provider_servers, &stacker_server)
            .expect("server should match by provider id");

        assert_eq!(matched.id, 222);
        assert_eq!(hetzner_server_ip(matched), Some("198.51.100.5"));
    }

    #[test]
    fn hetzner_server_matching_falls_back_to_name_for_old_rows() {
        // Rows created before provider ids existed resolve by name; the
        // matcher logs the fallback.
        let provider_servers = vec![htz_server_with_id(111, "legacy-box", "203.0.113.10")];
        let stacker_server = models::Server {
            name: Some("legacy-box".to_string()),
            ..Default::default()
        };

        let matched = find_matching_hetzner_server(&provider_servers, &stacker_server)
            .expect("old rows match by name");

        assert_eq!(matched.id, 111);
    }

    #[test]
    fn hetzner_server_matching_returns_none_for_deleted_server() {
        let provider_servers = vec![htz_server("different", "203.0.113.10")];
        let stacker_server = models::Server {
            name: Some("deleted-server".to_string()),
            srv_ip: Some("203.0.113.42".to_string()),
            ..Default::default()
        };

        assert!(find_matching_hetzner_server(&provider_servers, &stacker_server).is_none());
    }

    #[test]
    fn min_ram_validation_allows_exact_capacity_match() {
        let template = build_template("exact-match");
        let server_capacity = ServerCapacity {
            id: "t3.medium".to_string(),
            ram_mb: Some(2048),
            cpu_cores: Some(2),
            disk_gb: Some(40),
        };

        assert_eq!(
            Ok(()),
            validate_min_ram_requirement(&template, "t3.medium", 2048, &server_capacity)
        );
    }

    #[test]
    fn min_ram_validation_rejects_lower_capacity() {
        let template = build_template("needs-more-ram");
        let server_capacity = ServerCapacity {
            id: "t3.small".to_string(),
            ram_mb: Some(1024),
            cpu_cores: Some(2),
            disk_gb: Some(20),
        };

        let err = validate_min_ram_requirement(&template, "t3.small", 2048, &server_capacity)
            .expect_err("lower RAM should be rejected");

        assert!(err.contains("minimum RAM requirement"));
        assert!(err.contains("2048"));
        assert!(err.contains("1024"));
    }

    #[test]
    fn min_disk_validation_allows_exact_capacity_match() {
        let template = build_template("disk-exact-match");
        let server_capacity = ServerCapacity {
            id: "t3.medium".to_string(),
            ram_mb: Some(2048),
            cpu_cores: Some(2),
            disk_gb: Some(40),
        };

        assert_eq!(
            Ok(()),
            validate_min_disk_requirement(&template, "t3.medium", 40, &server_capacity)
        );
    }

    #[test]
    fn min_disk_validation_rejects_lower_capacity() {
        let template = build_template("needs-more-disk");
        let server_capacity = ServerCapacity {
            id: "t3.small".to_string(),
            ram_mb: Some(2048),
            cpu_cores: Some(2),
            disk_gb: Some(20),
        };

        let err = validate_min_disk_requirement(&template, "t3.small", 40, &server_capacity)
            .expect_err("lower disk should be rejected");

        assert!(err.contains("minimum disk requirement"));
        assert!(err.contains("40"));
        assert!(err.contains("20"));
    }

    #[test]
    fn min_cpu_validation_allows_exact_capacity_match() {
        let template = build_template("cpu-exact-match");
        let server_capacity = ServerCapacity {
            id: "t3.medium".to_string(),
            ram_mb: Some(4096),
            cpu_cores: Some(4),
            disk_gb: Some(40),
        };

        assert_eq!(
            Ok(()),
            validate_min_cpu_requirement(&template, "t3.medium", 4, &server_capacity)
        );
    }

    #[test]
    fn min_cpu_validation_rejects_lower_capacity() {
        let template = build_template("needs-more-cpu");
        let server_capacity = ServerCapacity {
            id: "t3.small".to_string(),
            ram_mb: Some(4096),
            cpu_cores: Some(2),
            disk_gb: Some(80),
        };

        let err = validate_min_cpu_requirement(&template, "t3.small", 4, &server_capacity)
            .expect_err("lower CPU should be rejected");

        assert!(err.contains("minimum CPU requirement"));
        assert!(err.contains("4"));
        assert!(err.contains("2"));
    }

    #[test]
    fn compose_content_from_config_files_prefers_uploaded_compose() {
        let compose = compose_content_from_config_files(&json!([
            {
                "name": ".env",
                "content": "APP_ENV=production"
            },
            {
                "name": "docker-compose.yml",
                "content": "services:\n  website:\n    image: syncopiaapp/website:latest\n"
            }
        ]))
        .expect("config files should be valid")
        .expect("compose should be discovered");

        assert!(compose.contains("syncopiaapp/website:latest"));
    }

    fn project_with_env_file(env_content: &str) -> models::Project {
        models::Project::new(
            "user-1".to_string(),
            "syncopia".to_string(),
            json!({
                "config_files": [
                    {"name": "docker-compose.yml", "destination_path": "docker-compose.yml", "content": "services: {}\n"},
                    {"name": ".env", "destination_path": ".env", "content": env_content},
                    {"name": ".env", "destination_path": "upload/docker/prod/.env", "content": "APP=1\n"}
                ],
                "custom": {
                    "marketplace_config_files": [
                        {"path": ".env", "content": env_content, "mode": "0644"},
                        {"path": "upload/docker/prod/.env", "content": "APP=1\n"}
                    ]
                }
            }),
            json!({}),
        )
    }

    #[test]
    fn dispatch_project_carries_the_rendered_env_file_only_in_the_copy() {
        // The secrets must reach the install payload but never the project
        // whose metadata is written to the deployment record.
        let project = project_with_env_file("GRAFANA_ADMIN_PASSWORD=g\n");

        let dispatch = dispatch_project_with_env_file(
            &project,
            Some("GRAFANA_ADMIN_PASSWORD=g\nPOSTGRES_PASSWORD=s\n"),
        );

        let files = dispatch.metadata["config_files"].as_array().unwrap();
        assert_eq!(
            files[1]["content"],
            "GRAFANA_ADMIN_PASSWORD=g\nPOSTGRES_PASSWORD=s\n" // pragma: allowlist secret
        );
        assert_eq!(
            files[1]["file_mode"], "0600",
            "a .env with secrets is owner-only"
        );
        assert_eq!(
            files[2]["content"], "APP=1\n",
            "app env files are left alone"
        );
        let archived = dispatch.metadata["custom"]["marketplace_config_files"]
            .as_array()
            .unwrap();
        assert_eq!(
            archived[0]["content"],
            "GRAFANA_ADMIN_PASSWORD=g\nPOSTGRES_PASSWORD=s\n" // pragma: allowlist secret
        );
        assert_eq!(archived[0]["mode"], "0600");
        assert_eq!(archived[1]["content"], "APP=1\n");
        assert_eq!(
            project.metadata["config_files"][1]["content"], "GRAFANA_ADMIN_PASSWORD=g\n",
            "the original project must not carry secrets"
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"][0]["content"],
            "GRAFANA_ADMIN_PASSWORD=g\n"
        );
    }

    #[test]
    fn env_file_for_dispatch_is_none_without_service_secrets() {
        // No secrets: the deploy must ship exactly what it did before,
        // including the file mode of the CLI's `.env`.
        assert_eq!(
            env_file_for_dispatch("A=1\n", &std::collections::HashMap::new()),
            None
        );
    }

    #[test]
    fn env_file_for_dispatch_layers_service_secrets_over_the_project_env_file() {
        let secrets =
            std::collections::HashMap::from([("POSTGRES_PASSWORD".to_string(), "s".to_string())]);

        let env_file = env_file_for_dispatch("A=1\n", &secrets).expect("secrets to ship");

        assert!(env_file.contains("A=1"), "{env_file}");
        assert!(env_file.contains("POSTGRES_PASSWORD=s"), "{env_file}");
    }

    #[test]
    fn dispatch_project_without_a_rendered_env_file_is_unchanged() {
        let project = project_with_env_file("A=1\n");

        let dispatch = dispatch_project_with_env_file(&project, None);

        assert_eq!(dispatch.metadata, project.metadata);
    }

    #[test]
    fn apply_deploy_bundle_merges_runtime_fields_and_returns_compose() {
        let mut project = models::Project::new(
            "user-1".to_string(),
            "syncopia".to_string(),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "syncopia"
                }
            }),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "syncopia"
                }
            }),
        );
        let form = forms::project::Deploy {
            environment: Some("prod".to_string()),
            config_files: Some(json!([
                {
                    "name": "docker-compose.yml",
                    "content": "services:\n  website:\n    image: syncopiaapp/website:latest\n",
                    "destination_path": "docker-compose.yml"
                },
                {
                    "name": ".env",
                    "content": "WEBSITE_IMAGE=syncopiaapp/website:latest\n",
                    "destination_path": ".env",
                    "file_mode": "0644"
                }
            ])),
            config_bundle: Some(json!({
                "manifest": {
                    "environment": "prod",
                    "config_files": [
                        {
                            "destination_path": ".env"
                        }
                    ]
                }
            })),
            ..Default::default()
        };

        let compose = apply_deploy_bundle(&mut project, &form)
            .expect("bundle application should succeed")
            .expect("compose should be available");

        assert!(compose.contains("syncopiaapp/website:latest"));
        assert_eq!(project.metadata["environment"], json!("prod"));
        assert_eq!(project.request_json["environment"], json!("prod"));
        assert_eq!(
            project.metadata["config_files"][0]["name"],
            json!("docker-compose.yml")
        );
        assert_eq!(
            project.metadata["custom"]["deployment_artifacts"]["config_bundle"]["environment"],
            json!("prod")
        );
        assert_eq!(
            project.request_json["custom"]["deployment_artifacts"]["config_bundle"]["config_files"]
                [0]["destination_path"],
            json!(".env")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"][0]["path"],
            json!(".env")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"][0]["content"],
            json!("WEBSITE_IMAGE=syncopiaapp/website:latest\n")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"][0]["mode"],
            json!("0644")
        );
    }

    #[test]
    fn preserve_marketplace_runtime_artifacts_backfills_from_request_json_and_version() {
        let mut project = models::Project::new(
            "user-1".to_string(),
            "runtime-artifacts".to_string(),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts"
                }
            }),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts",
                    "marketplace_config_files": [
                        {"path": "config/app.env", "content": "APP_ENV=prod"}
                    ]
                }
            }),
        );
        let latest_version = StackTemplateVersion {
            config_files: json!([
                {"path": "config/app.env", "content": "APP_ENV=prod"}
            ]),
            assets: json!([
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "runtime-assets",
                    "key": "templates/runtime/runtime-bundle.tgz",
                    "filename": "runtime-bundle.tgz",
                    "sha256": "abc123",
                    "size": 42,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ]),
            seed_jobs: json!([{ "name": "seed-admin" }]),
            post_deploy_hooks: json!([{ "name": "notify" }]),
            ..StackTemplateVersion::default()
        };

        preserve_marketplace_runtime_artifacts(&mut project, Some(&latest_version))
            .expect("artifact preservation should succeed");

        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"][0]["path"],
            json!("config/app.env")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_assets"][0]["filename"],
            json!("runtime-bundle.tgz")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_seed_jobs"][0]["name"],
            json!("seed-admin")
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_post_deploy_hooks"][0]["name"],
            json!("notify")
        );
    }

    #[test]
    fn preserve_marketplace_runtime_artifacts_keeps_explicitly_cleared_fields() {
        let mut project = models::Project::new(
            "user-1".to_string(),
            "runtime-artifacts".to_string(),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts",
                    "marketplace_assets": [],
                    "marketplace_seed_jobs": [],
                    "marketplace_post_deploy_hooks": []
                }
            }),
            json!({
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts",
                    "marketplace_config_files": [],
                    "marketplace_assets": [],
                    "marketplace_seed_jobs": [],
                    "marketplace_post_deploy_hooks": []
                }
            }),
        );
        let latest_version = StackTemplateVersion {
            config_files: json!([
                {"path": "config/app.env", "content": "APP_ENV=prod"}
            ]),
            assets: json!([
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "runtime-assets",
                    "key": "templates/runtime/runtime-bundle.tgz",
                    "filename": "runtime-bundle.tgz",
                    "sha256": "abc123",
                    "size": 42,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ]),
            seed_jobs: json!([{ "name": "seed-admin" }]),
            post_deploy_hooks: json!([{ "name": "notify" }]),
            ..StackTemplateVersion::default()
        };

        preserve_marketplace_runtime_artifacts(&mut project, Some(&latest_version))
            .expect("artifact preservation should succeed");

        assert_eq!(
            project.metadata["custom"]["marketplace_config_files"],
            json!([])
        );
        assert_eq!(project.metadata["custom"]["marketplace_assets"], json!([]));
        assert_eq!(
            project.metadata["custom"]["marketplace_seed_jobs"],
            json!([])
        );
        assert_eq!(
            project.metadata["custom"]["marketplace_post_deploy_hooks"],
            json!([])
        );
    }

    #[test]
    fn build_runtime_artifact_bundle_selects_archive_and_defers_execution() {
        let mut settings = Settings::default();
        settings.marketplace_assets.enabled = true;
        settings.marketplace_assets.endpoint_url = "https://objects.trydirect.test".to_string();
        settings.marketplace_assets.region = "eu-central".to_string();
        settings.marketplace_assets.current_env = "test".to_string();
        settings.marketplace_assets.access_key_id = "marketplace-test-access".to_string();
        settings.marketplace_assets.secret_access_key = "marketplace-test-secret".to_string();
        settings.marketplace_assets.bucket_test = "marketplace-assets-test".to_string();

        let custom = json!({
            "marketplace_config_files": [
                {"path": "config/app.env", "content": "APP_ENV=prod"}
            ],
            "marketplace_assets": [
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/runtime/runtime-bundle.tgz",
                    "filename": "runtime-bundle.tgz",
                    "sha256": "abc123",
                    "size": 42,
                    "content_type": "application/gzip",
                    "decompress": true,
                    "fetch_target": "/opt/runtime"
                },
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/runtime/logo.png",
                    "filename": "logo.png",
                    "sha256": "def456",
                    "size": 7,
                    "content_type": "image/png",
                    "decompress": false
                }
            ],
            "marketplace_seed_jobs": [
                {"name": "seed-admin"}
            ],
            "marketplace_post_deploy_hooks": [
                {"name": "notify"}
            ]
        });

        let bundle = build_runtime_artifact_bundle(&settings, &custom)
            .expect("bundle build should succeed")
            .expect("bundle metadata should exist");

        assert_eq!(bundle["filename"], json!("runtime-bundle.tgz"));
        assert_eq!(bundle["config_files_count"], json!(1));
        assert_eq!(bundle["seed_jobs_execution"], json!("deferred"));
        assert_eq!(bundle["post_deploy_execution"], json!("deferred"));
        assert!(bundle["download_url"]
            .as_str()
            .expect("download url should exist")
            .contains("runtime-bundle.tgz"));
    }

    #[test]
    fn build_runtime_artifact_bundle_sanitizes_archive_filename() {
        let mut settings = Settings::default();
        settings.marketplace_assets.enabled = true;
        settings.marketplace_assets.endpoint_url = "https://objects.trydirect.test".to_string();
        settings.marketplace_assets.region = "eu-central".to_string();
        settings.marketplace_assets.current_env = "test".to_string();
        settings.marketplace_assets.access_key_id = "marketplace-test-access".to_string();
        settings.marketplace_assets.secret_access_key = "marketplace-test-secret".to_string();
        settings.marketplace_assets.bucket_test = "marketplace-assets-test".to_string();

        let custom = json!({
            "marketplace_assets": [
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/runtime/runtime-bundle.tgz",
                    "filename": "../../runtime-bundle.tgz",
                    "sha256": "abc123",
                    "size": 42,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ]
        });

        let bundle = build_runtime_artifact_bundle(&settings, &custom)
            .expect("bundle build should succeed")
            .expect("bundle metadata should exist");

        assert_eq!(bundle["filename"], json!("runtime-bundle.tgz"));
    }

    #[test]
    fn sync_runtime_artifact_bundle_removes_stale_bundle_when_artifacts_are_cleared() {
        let settings = Settings::default();
        let mut project = models::Project::new(
            "user-1".to_string(),
            "runtime-artifacts".to_string(),
            json!({
                "runtime_artifact_bundle": {
                    "filename": "stale-runtime-bundle.tgz"
                },
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts",
                    "marketplace_config_files": [],
                    "marketplace_assets": [],
                    "marketplace_seed_jobs": [],
                    "marketplace_post_deploy_hooks": []
                }
            }),
            json!({
                "runtime_artifact_bundle": {
                    "filename": "stale-runtime-bundle.tgz"
                },
                "custom": {
                    "web": [],
                    "custom_stack_code": "runtime-artifacts",
                    "marketplace_config_files": [],
                    "marketplace_assets": [],
                    "marketplace_seed_jobs": [],
                    "marketplace_post_deploy_hooks": []
                }
            }),
        );

        sync_runtime_artifact_bundle(&settings, &mut project)
            .expect("runtime artifact sync should succeed");

        assert!(project.metadata.get("runtime_artifact_bundle").is_none());
        assert!(project
            .request_json
            .get("runtime_artifact_bundle")
            .is_none());
    }

    #[test]
    fn resolve_provided_ssh_keypair_derives_public_key_when_missing() {
        let (public_key, private_key) =
            crate::helpers::vault::VaultClient::generate_ssh_keypair().expect("test keypair");
        let form = forms::server::ServerForm {
            ssh_private_key: Some(private_key.clone()),
            ..Default::default()
        };

        let resolved = resolve_provided_ssh_keypair(&form)
            .expect("valid keypair")
            .expect("keypair should be present");

        assert_eq!(resolved.0, public_key);
        assert_eq!(resolved.1.trim(), private_key.trim());
    }

    #[test]
    fn ensure_trailing_newline_appends_when_missing() {
        assert_eq!(ensure_trailing_newline("abc".to_string()), "abc\n");
    }

    #[test]
    fn ensure_trailing_newline_is_noop_when_present() {
        // Already terminated — must not double up the newline.
        assert_eq!(ensure_trailing_newline("abc\n".to_string()), "abc\n");
    }

    // BUGFIX (2026-07-08) regression guard — OpenSSH rejects a key file that
    // lacks a trailing newline (`error in libcrypto` → `Permission denied`).
    // A provided key whose newline was stripped upstream must be restored
    // before it leaves this service.
    #[test]
    fn resolve_provided_ssh_keypair_restores_trailing_newline() {
        let (_public_key, private_key) =
            crate::helpers::vault::VaultClient::generate_ssh_keypair().expect("test keypair");
        // Simulate the upstream trim that stripped the trailing newline.
        let trimmed = private_key.trim_end().to_string();
        assert!(
            !trimmed.ends_with('\n'),
            "precondition: key has no trailing newline"
        );
        let form = forms::server::ServerForm {
            ssh_private_key: Some(trimmed),
            ..Default::default()
        };

        let resolved = resolve_provided_ssh_keypair(&form)
            .expect("valid keypair")
            .expect("keypair should be present");

        assert!(
            resolved.1.ends_with('\n'),
            "resolved private key must end with a trailing newline"
        );
    }

    // ---- firewall_public_ports ---------------------------------------------

    fn metadata_with_service_ports() -> serde_json::Value {
        json!({
            "custom": {
                "web": [{ "shared_ports": [{"host_port": "8080", "container_port": "8080"}] }],
                "service": [
                    { "shared_ports": [{"host_port": "11434", "container_port": "11434"}] },
                    { "shared_ports": [{"host_port": "5678", "container_port": "5678"}] }
                ]
            }
        })
    }

    #[test]
    fn explicit_public_ports_are_the_only_firewall_ports() {
        let explicit = vec!["80".to_string(), "443".to_string(), "8080".to_string()];
        let ports = firewall_public_ports(Some(&explicit), &metadata_with_service_ports())
            .unwrap()
            .unwrap();
        assert_eq!(ports, vec!["80/tcp", "443/tcp", "8080/tcp"]);
    }

    #[test]
    fn without_explicit_public_ports_the_app_ports_open() {
        for explicit in [None, Some(&[][..])] {
            let ports = firewall_public_ports(explicit, &metadata_with_service_ports())
                .unwrap()
                .unwrap();
            assert_eq!(ports, vec!["8080/tcp", "11434/tcp", "5678/tcp"]);
        }
    }

    #[test]
    fn explicit_public_ports_are_deduplicated_and_validated() {
        let explicit = vec!["80".to_string(), "80/tcp".to_string()];
        assert_eq!(
            firewall_public_ports(Some(&explicit), &json!({})).unwrap(),
            Some(vec!["80/tcp".to_string()])
        );
        let bad = vec!["not-a-port".to_string()];
        assert!(firewall_public_ports(Some(&bad), &json!({})).is_err());
        assert_eq!(firewall_public_ports(None, &json!({})).unwrap(), None);
    }

    // ---- derive_public_ports_from_metadata --------------------------------
    // Regression guard: public ports set per-app in the web UI (Stack Builder)
    // are stored as host-published `shared_ports`; they must be surfaced as
    // cloud-firewall rules or the deployed app is unreachable at the provider.

    #[test]
    fn derive_public_ports_collects_host_published_ports_across_app_groups() {
        let metadata = json!({
            "custom": {
                "web": [{
                    "shared_ports": [
                        {"host_port": "80", "container_port": "8080"},
                        {"host_port": "443", "container_port": "8443", "protocol": "tcp"}
                    ]
                }],
                "service": [{
                    "shared_ports": [
                        {"host_port": "53", "container_port": "53", "protocol": "udp"}
                    ]
                }],
                "feature": [{
                    "shared_ports": [
                        {"host_port": "9000", "container_port": "9000"}
                    ]
                }]
            }
        });

        let ports = derive_public_ports_from_metadata(&metadata);

        assert_eq!(ports, vec!["80/tcp", "443/tcp", "53/udp", "9000/tcp"]);
    }

    #[test]
    fn derive_public_ports_excludes_loopback_bound_mappings() {
        // A database bound to 127.0.0.1 is intentionally host-local and must
        // never be opened at the provider edge. host_ip may be embedded in the
        // container_port field, exactly as the compose builder parses it.
        let metadata = json!({
            "custom": {
                "service": [{
                    "shared_ports": [
                        {"host_port": "", "container_port": "127.0.0.1:5432:5432"},
                        {"host_port": "127.0.0.1", "container_port": "6379:6379"},
                        {"host_port": "8000", "container_port": "8000"}
                    ]
                }]
            }
        });

        let ports = derive_public_ports_from_metadata(&metadata);

        // Only the genuinely public 8000 survives.
        assert_eq!(ports, vec!["8000/tcp"]);
    }

    #[test]
    fn derive_public_ports_skips_unpublished_ports() {
        // A shared_port without a host_port is internal-only (not published to
        // the host) and therefore never opens a firewall rule.
        let metadata = json!({
            "custom": {
                "service": [{
                    "shared_ports": [
                        {"host_port": "", "container_port": "6379"},
                        {"container_port": "5672"}
                    ]
                }]
            }
        });

        assert!(derive_public_ports_from_metadata(&metadata).is_empty());
    }

    #[test]
    fn derive_public_ports_dedupes_repeated_ports() {
        let metadata = json!({
            "custom": {
                "web": [{ "shared_ports": [{"host_port": "80", "container_port": "8080"}] }],
                "service": [{ "shared_ports": [{"host_port": "80", "container_port": "80"}] }]
            }
        });

        assert_eq!(derive_public_ports_from_metadata(&metadata), vec!["80/tcp"]);
    }

    #[test]
    fn derive_public_ports_handles_missing_or_empty_custom() {
        assert!(derive_public_ports_from_metadata(&json!({})).is_empty());
        assert!(derive_public_ports_from_metadata(&json!({"custom": {}})).is_empty());
        assert!(derive_public_ports_from_metadata(&json!({"custom": {"web": []}})).is_empty());
        // Malformed shared_ports entries are tolerated, not panicked on.
        let malformed = json!({
            "custom": {"web": [{"shared_ports": [{"container_port": "not-a-number"}, 42]}]}
        });
        assert!(derive_public_ports_from_metadata(&malformed).is_empty());
    }

    #[test]
    fn embedded_marketplace_compose_extracts_from_config_files() {
        let compose_yaml = "version: '3.8'\nservices:\n  ghost:\n    image: ghost:5-alpine\n";
        let metadata = json!({
            "custom": {
                "marketplace_config_files": [
                    {"name": "docker-compose.yml", "content": compose_yaml}
                ]
            }
        });
        let result = embedded_marketplace_compose(&metadata);
        assert_eq!(result.as_deref(), Some(compose_yaml));
    }

    #[test]
    fn embedded_marketplace_compose_returns_none_when_empty() {
        let metadata = json!({"custom": {"marketplace_config_files": []}});
        assert!(embedded_marketplace_compose(&metadata).is_none());

        let metadata = json!({"custom": {}});
        assert!(embedded_marketplace_compose(&metadata).is_none());

        let metadata = json!({});
        assert!(embedded_marketplace_compose(&metadata).is_none());
    }

    #[test]
    fn embedded_marketplace_compose_ignores_non_compose_files() {
        let metadata = json!({
            "custom": {
                "marketplace_config_files": [
                    {"name": ".env", "content": "KEY=value"},
                    {"name": "nginx.conf", "content": "server {}"}
                ]
            }
        });
        assert!(embedded_marketplace_compose(&metadata).is_none());
    }
}

/// Contract across the CLI and the server for host-local ports.
///
/// The loopback handling broke more than once because each half was tested
/// alone: the CLI parser was pinned to drop the host IP (`127.0.0.1:1025:25` ->
/// `1025`), while the server expects the IP to arrive with the mapping and
/// skips such ports. Together they opened databases bound to 127.0.0.1 to the
/// internet: the firewall rule allowed 5432/6379 from anywhere and the compose
/// file published them on every interface. This test runs a stacker.yml
/// through the CLI's payload builder and then through what the server does
/// with it.
#[cfg(test)]
mod loopback_ports_contract {
    use super::derive_public_ports_from_metadata;
    use crate::cli::config_parser::StackerConfig;
    use crate::cli::stacker_client::build_project_body;

    const STACKER_YML: &str = r#"
name: loopback-contract
app:
  type: custom
  image: example/web:1.0
  ports:
    - "8000:8000"
    - "127.0.0.1:8025:8025"
services:
  - name: postgres
    image: postgres:16
    ports:
      - "127.0.0.1:5432:5432"
  - name: redis
    image: redis:7
    ports:
      - "127.0.0.1:6379:6379/tcp"
  - name: proxy
    image: nginx:alpine
    ports:
      - "443:443"
"#;

    fn shared_ports(body: &serde_json::Value) -> Vec<serde_json::Value> {
        ["web", "service", "feature"]
            .iter()
            .filter_map(|group| body["custom"][group].as_array())
            .flatten()
            .filter_map(|app| app["shared_ports"].as_array())
            .flatten()
            .cloned()
            .collect()
    }

    #[test]
    fn ports_bound_to_loopback_in_stacker_yml_are_not_opened_to_the_internet() {
        let config = StackerConfig::from_str(STACKER_YML).expect("stacker.yml parses");
        let body = build_project_body(&config);

        let mut public = derive_public_ports_from_metadata(&body);
        public.sort();
        assert_eq!(
            public,
            vec!["443/tcp".to_string(), "8000/tcp".to_string()],
            "only the ports not bound to 127.0.0.1 may reach the firewall"
        );
    }

    #[test]
    fn ports_bound_to_loopback_in_stacker_yml_stay_on_loopback_in_compose() {
        let config = StackerConfig::from_str(STACKER_YML).expect("stacker.yml parses");
        let body = build_project_body(&config);

        let mut loopback_published = Vec::new();
        for raw in shared_ports(&body) {
            let port: crate::forms::project::Port =
                serde_json::from_value(raw.clone()).expect("shared port");
            let dc: docker_compose_types::Port = (&port).try_into().expect("compose port");
            if let Some(docker_compose_types::PublishedPort::Single(p)) = dc.published {
                if dc.host_ip.as_deref() == Some("127.0.0.1") {
                    loopback_published.push(p);
                }
            }
        }
        loopback_published.sort();
        assert_eq!(
            loopback_published,
            vec![5432, 6379, 8025],
            "compose must publish these on 127.0.0.1 only"
        );
    }
}
