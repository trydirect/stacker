//! REST API routes for app configuration management.
//!
//! Endpoints for managing app configurations within projects:
//! - POST /project/{project_id}/apps - Create or update an app in a project
//! - GET /project/{project_id}/apps - List all apps in a project
//! - GET /project/{project_id}/apps/{code} - Get a specific app
//! - DELETE /project/{project_id}/apps/{code} - Delete a specific app
//! - GET /project/{project_id}/apps/{code}/config - Get app configuration
//! - PUT /project/{project_id}/apps/{code}/config - Update app configuration
//! - GET /project/{project_id}/apps/{code}/env - Get environment variables
//! - PUT /project/{project_id}/apps/{code}/env - Update environment variables
//! - DELETE /project/{project_id}/apps/{code}/env/{name} - Delete environment variable
//! - PUT /project/{project_id}/apps/{code}/ports - Update port mappings
//! - PUT /project/{project_id}/apps/{code}/domain - Update domain settings

use crate::db;
use crate::helpers::JsonResponse;
use crate::models::{self, Project};
use crate::routes::project::access::{self, Need};
use crate::services::{
    runtime_env_contract_response, ProjectAppService, RuntimeEnvContractResponse,
};
use actix_web::{delete, get, post, put, web, Responder, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use std::sync::Arc;

use crate::helpers::redact::{restore_env_map_values, restore_env_values_in_text};
use crate::project_app::hydration::{
    hydrate_project_app, hydrate_single_app, raw_config_material, redact_app_environment,
    HydratedProjectApp,
};

async fn hydrate_apps_with_metadata(
    pool: &PgPool,
    project: &Project,
    apps: Vec<models::ProjectApp>,
) -> Result<Vec<HydratedProjectApp>, actix_web::Error> {
    let mut hydrated = Vec::with_capacity(apps.len());
    for app in apps {
        hydrated.push(hydrate_project_app(pool, project, app).await?);
    }
    Ok(hydrated)
}

/// Put stored values back where incoming `config_files[].content` carries the
/// `[REDACTED]` marker the `GET .../apps` reads leave behind.
///
/// The app editor round-trips the masked content it displayed on save; left
/// alone, the save would overwrite real secrets with the marker. Only marker
/// values are restored — content the caller changed for real passes through
/// untouched — and the restore source is the same raw material the read
/// masked ([`raw_config_material`]), so masked and restored text line up
/// exactly. Nothing is fetched or rewritten when no marker is present.
async fn restore_masked_config_files(
    pool: &PgPool,
    project: &Project,
    code: &str,
    config_files: &Value,
) -> Result<Value, actix_web::Error> {
    let Some(files) = config_files.as_array() else {
        return Ok(config_files.clone());
    };
    let has_markers = files.iter().any(|file| {
        file.get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains("[REDACTED]"))
    });
    if !has_markers {
        return Ok(config_files.clone());
    }

    let Some(existing) = db::project_app::fetch_by_project_and_code(pool, project.id, code)
        .await
        .map_err(JsonResponse::internal_server_error)?
    else {
        return Ok(config_files.clone());
    };
    let material = raw_config_material(project, &existing).await?;

    let mut restored = Vec::with_capacity(files.len());
    let mut reentry_required: Vec<String> = Vec::new();
    for file in files {
        let mut file = file.clone();
        let name = file.get("name").and_then(Value::as_str).map(str::to_string);
        let content = file
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let (Some(name), Some(content)) = (name, content) {
            if content.contains("[REDACTED]") {
                let stored = material.file_content(&name).or_else(|| {
                    // Compose arrives as a config file entry; fall back to the
                    // compose body the material holds under its own key.
                    (name == "docker-compose.yml" || name == "docker-compose.yaml")
                        .then(|| material.compose.as_deref())
                        .flatten()
                });
                if let Some(stored) = stored {
                    let outcome = restore_env_values_in_text(stored, &content);
                    for key in &outcome.reentry_required {
                        reentry_required.push(format!("{name}:{key}"));
                    }
                    if let Some(object) = file.as_object_mut() {
                        object.insert("content".to_string(), Value::String(outcome.text));
                    }
                }
            }
        }
        restored.push(file);
    }

    // A `[REDACTED]` that cannot be restored safely (a URL whose scheme, user
    // or host changed) must not be persisted over the real value — the caller
    // gets 422 and enters the secret again.
    if !reentry_required.is_empty() {
        return Err(JsonResponse::<()>::build().unprocessable_entity(format!(
            "re-enter the password for: {}",
            reentry_required.join(", ")
        )));
    }
    Ok(Value::Array(restored))
}

/// The env-map twin of [`restore_masked_config_files`]: the GET reads mask
/// `environment` (whole values and secrets inside URL values), so the editor
/// round-trips markers on save. Stored values return behind the markers; a
/// partial restore that cannot be done safely (a URL whose host/user changed)
/// refuses with 422 instead of persisting a marker or splicing a password
/// into the wrong place. No marker in the payload means no fetch and no
/// change.
async fn restore_masked_environment(
    pool: &PgPool,
    project: &Project,
    code: &str,
    env: &Value,
) -> Result<Value, actix_web::Error> {
    let Some(incoming) = env.as_object() else {
        return Ok(env.clone());
    };
    let has_markers = incoming.values().any(|value| {
        value
            .as_str()
            .is_some_and(|text| text.contains("[REDACTED]"))
    });
    if !has_markers {
        return Ok(env.clone());
    }

    let Some(existing) = db::project_app::fetch_by_project_and_code(pool, project.id, code)
        .await
        .map_err(JsonResponse::internal_server_error)?
    else {
        return Ok(env.clone());
    };
    let Some(stored) = existing.environment.as_ref().and_then(Value::as_object) else {
        return Ok(env.clone());
    };

    let (restored, reentry_required) = restore_env_map_values(stored, incoming);
    if !reentry_required.is_empty() {
        return Err(JsonResponse::<()>::build().unprocessable_entity(format!(
            "re-enter the password for: {}",
            reentry_required.join(", ")
        )));
    }
    Ok(Value::Object(restored))
}

async fn ensure_no_service_secret_key_conflicts(
    pool: &PgPool,
    user_id: &str,
    project_id: i32,
    app_code: &str,
    candidate_keys: &[String],
) -> Result<()> {
    if candidate_keys.is_empty() {
        return Ok(());
    }

    let service_secrets =
        db::remote_secret::list_service_secrets(pool, user_id, project_id, app_code)
            .await
            .map_err(JsonResponse::internal_server_error)?;
    let secret_names: HashSet<String> = service_secrets
        .into_iter()
        .map(|secret| secret.name)
        .collect();

    if let Some(conflict) = candidate_keys
        .iter()
        .find(|key| secret_names.contains(key.as_str()))
    {
        return Err(JsonResponse::<String>::build().conflict(format!(
            "Environment variable '{}' is managed as a remote service secret. Use 'stacker secrets set {} --scope service --project {} --service {}' instead.",
            conflict, conflict, project_id, app_code
        )));
    }

    Ok(())
}

fn environment_keys(env: &Value) -> Vec<String> {
    match env {
        Value::Object(map) => map.keys().cloned().collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .and_then(|pair| pair.split_once('='))
                    .map(|(key, _)| key.to_string())
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Response for app configuration
#[derive(Debug, Serialize)]
pub struct AppConfigResponse {
    pub project_id: i32,
    pub app_code: String,
    pub environment: Value,
    pub runtime_env_contract: RuntimeEnvContractResponse,
    pub ports: Value,
    pub volumes: Value,
    pub domain: Option<String>,
    pub ssl_enabled: bool,
    pub resources: Value,
    pub restart_policy: String,
    /// Author-declared per-field policy (`config_contract`), `null` when
    /// none has been declared for this app.
    pub config_contract: Value,
}

/// Request to update environment variables
#[derive(Debug, Deserialize)]
pub struct UpdateEnvRequest {
    pub variables: Value, // JSON object of key-value pairs
}

/// Request to update a single environment variable
#[derive(Debug, Deserialize)]
pub struct SetEnvVarRequest {
    pub name: String,
    pub value: String,
}

/// Request to update port mappings
#[derive(Debug, Deserialize)]
pub struct UpdatePortsRequest {
    pub ports: Vec<PortMapping>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PortMapping {
    pub host: u16,
    pub container: u16,
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

fn default_protocol() -> String {
    "tcp".to_string()
}

/// Request to update domain settings
#[derive(Debug, Deserialize)]
pub struct UpdateDomainRequest {
    pub domain: Option<String>,
    #[serde(default)]
    pub ssl_enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct DeleteAppQuery {
    pub deployment_hash: Option<String>,
}

/// Request to create or update an app in a project
#[derive(Debug, Deserialize)]
pub struct CreateAppRequest {
    #[serde(alias = "app_code")]
    pub code: String,
    #[serde(default)]
    pub name: Option<String>,
    pub image: String,
    #[serde(default, alias = "environment")]
    pub env: Option<Value>,
    #[serde(default)]
    pub ports: Option<Value>,
    #[serde(default)]
    pub volumes: Option<Value>,
    #[serde(default)]
    pub config_files: Option<Value>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub ssl_enabled: Option<bool>,
    #[serde(default)]
    pub resources: Option<Value>,
    #[serde(default)]
    pub restart_policy: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub networks: Option<Value>,
    #[serde(default)]
    pub depends_on: Option<Value>,
    #[serde(default)]
    pub healthcheck: Option<Value>,
    #[serde(default)]
    pub labels: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub deploy_order: Option<i32>,
    #[serde(default)]
    pub deployment_hash: Option<String>,
    /// Author-declared per-field policy (`config_contract` from stacker.yml,
    /// as JSON) — which env vars are fixed/editable/generated. See
    /// `docs/MARKETPLACE_FIELD_POLICY.md`.
    #[serde(default)]
    pub config_contract: Option<Value>,
}

/// List all apps in a project
#[tracing::instrument(name = "List project apps", skip_all)]
#[get("/{project_id}/apps")]
pub async fn list_apps(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32,)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let project_id = path.0;

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::View,
        "Project not found",
    )
    .await?;

    // Fetch apps for project
    let apps = db::project_app::fetch_by_project(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?;

    // Hydrate additional config metadata via helper
    let hydrated = hydrate_apps_with_metadata(pg_pool.get_ref(), &project, apps).await?;

    Ok(JsonResponse::build().set_list(hydrated).ok("OK"))
}

/// Create or update an app in a project
#[tracing::instrument(name = "Create project app", skip_all)]
#[post("/{project_id}/apps")]
pub async fn create_app(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32,)>,
    payload: web::Json<CreateAppRequest>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let project_id = path.0;

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    let code = payload.code.trim();
    if code.is_empty() {
        return Err(JsonResponse::<()>::build().bad_request("app code is required"));
    }

    let image = payload.image.trim();
    if image.is_empty() {
        return Err(JsonResponse::<()>::build().bad_request("image is required"));
    }

    if let Some(env) = payload.env.as_ref() {
        let keys = environment_keys(env);
        ensure_no_service_secret_key_conflicts(
            pg_pool.get_ref(),
            &project.user_id,
            project_id,
            code,
            &keys,
        )
        .await?;
    }

    let mut app = models::ProjectApp::default();
    app.project_id = project_id;
    app.code = code.to_string();
    app.name = payload.name.clone().unwrap_or_else(|| code.to_string());
    app.image = image.to_string();
    // The GET .../apps reads mask `environment` (whole values and secrets
    // inside URL values), and the app editor round-trips it on save. Restore
    // the stored values behind the markers; an unsafe partial restore (a URL
    // whose host/user changed) refuses with 422 instead of persisting a
    // marker or splicing a password into the wrong place.
    app.environment = match payload.env.as_ref() {
        Some(env) => {
            Some(restore_masked_environment(pg_pool.get_ref(), &project, code, env).await?)
        }
        None => None,
    };
    app.ports = payload.ports.clone();
    app.volumes = payload.volumes.clone();
    app.domain = payload.domain.clone();
    app.ssl_enabled = payload.ssl_enabled;
    app.resources = payload.resources.clone();
    app.restart_policy = payload.restart_policy.clone();
    app.command = payload.command.clone();
    app.entrypoint = payload.entrypoint.clone();
    app.networks = payload.networks.clone();
    app.depends_on = payload.depends_on.clone();
    app.healthcheck = payload.healthcheck.clone();
    app.labels = payload.labels.clone();
    app.enabled = payload.enabled.or(Some(true));
    app.deploy_order = payload.deploy_order;

    // `GET .../apps` masks secret values in `config_files[].content`, and the
    // app editor round-trips that content on save. Put the stored values back
    // behind the markers so a save cannot overwrite real secrets with them.
    let config_files = match payload.config_files.as_ref() {
        Some(files) => {
            Some(restore_masked_config_files(pg_pool.get_ref(), &project, code, files).await?)
        }
        None => None,
    };
    app.config_files = config_files.clone();

    if let Some(config_files) = config_files.clone() {
        let mut labels = app.labels.clone().unwrap_or(json!({}));
        if let Some(obj) = labels.as_object_mut() {
            obj.insert("config_files".to_string(), config_files);
        }
        app.labels = Some(labels);
    }

    let app_service = if let Some(deployment_hash) = payload.deployment_hash.as_deref() {
        let service = ProjectAppService::new(Arc::new(pg_pool.get_ref().clone()))
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?;
        let created = service
            .upsert(&app, &project, deployment_hash)
            .await
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e.to_string()))?;
        if let Some(config_contract) = payload.config_contract.clone() {
            db::project_app::set_config_contract(
                pg_pool.get_ref(),
                project_id,
                code,
                config_contract,
            )
            .await
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?;
        }
        return Ok(JsonResponse::build().set_item(Some(created)).ok("OK"));
    } else {
        ProjectAppService::new_without_sync(Arc::new(pg_pool.get_ref().clone()))
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?
    };

    let created = app_service
        .upsert(&app, &project, "")
        .await
        .map_err(|e| JsonResponse::<()>::build().internal_server_error(e.to_string()))?;

    if let Some(config_contract) = payload.config_contract.clone() {
        db::project_app::set_config_contract(pg_pool.get_ref(), project_id, code, config_contract)
            .await
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?;
    }

    Ok(JsonResponse::build().set_item(Some(created)).ok("OK"))
}

/// Get a specific app by code
#[tracing::instrument(name = "Get project app", skip_all)]
#[get("/{project_id}/apps/{code}")]
pub async fn get_app(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::View,
        "Project not found",
    )
    .await?;

    // Fetch app
    let app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    let hydrated = hydrate_single_app(pg_pool.get_ref(), &project, app).await?;

    Ok(JsonResponse::build().set_item(Some(hydrated)).ok("OK"))
}

/// Delete a specific app by code
#[tracing::instrument(name = "Delete project app", skip_all)]
#[delete("/{project_id}/apps/{code}")]
pub async fn delete_app(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    query: web::Query<DeleteAppQuery>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    let app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    let app_service = if let Some(deployment_hash) = query.deployment_hash.as_deref() {
        let service = ProjectAppService::new(Arc::new(pg_pool.get_ref().clone()))
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?;
        (service, deployment_hash.to_string())
    } else {
        let service = ProjectAppService::new_without_sync(Arc::new(pg_pool.get_ref().clone()))
            .map_err(|e| JsonResponse::<()>::build().internal_server_error(e))?;
        (service, String::new())
    };

    let deleted = app_service
        .0
        .delete(app.id, &app_service.1)
        .await
        .map_err(|e| JsonResponse::<()>::build().internal_server_error(e.to_string()))?;

    tracing::info!(
        user_id = %user.id,
        project_id = project_id,
        app_code = %code,
        deleted = deleted,
        "Deleted project app"
    );

    Ok(JsonResponse::build()
        .set_item(Some(json!({
            "success": deleted,
            "message": if deleted { "App removed from project" } else { "App was not removed" }
        })))
        .ok("OK"))
}

/// Get app configuration (env vars, ports, domain, etc.)
#[tracing::instrument(name = "Get app config", skip_all)]
#[get("/{project_id}/apps/{code}/config")]
pub async fn get_app_config(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::View,
        "Project not found",
    )
    .await?;

    // Fetch app
    let app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Build response with redacted environment variables
    let env = redact_app_environment(
        pg_pool.get_ref(),
        &project.user_id,
        project_id,
        &code,
        app.environment.clone().unwrap_or(json!({})),
    )
    .await
    .map_err(JsonResponse::internal_server_error)?;

    let config_contract =
        db::project_app::get_config_contract(pg_pool.get_ref(), project_id, &code)
            .await
            .map_err(JsonResponse::internal_server_error)?;

    let config = AppConfigResponse {
        project_id,
        app_code: code,
        environment: env,
        runtime_env_contract: runtime_env_contract_response(),
        ports: app.ports.clone().unwrap_or(json!([])),
        volumes: app.volumes.clone().unwrap_or(json!([])),
        domain: app.domain.clone(),
        ssl_enabled: app.ssl_enabled.unwrap_or(false),
        resources: app.resources.clone().unwrap_or(json!({})),
        restart_policy: app
            .restart_policy
            .clone()
            .unwrap_or("unless-stopped".to_string()),
        config_contract,
    };

    Ok(JsonResponse::build().set_item(Some(config)).ok("OK"))
}

/// Get environment variables for an app
#[tracing::instrument(name = "Get app env vars", skip_all)]
#[get("/{project_id}/apps/{code}/env")]
pub async fn get_env_vars(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::View,
        "Project not found",
    )
    .await?;

    // Fetch app
    let app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Redact sensitive values
    let env = redact_app_environment(
        pg_pool.get_ref(),
        &project.user_id,
        project_id,
        &code,
        app.environment.clone().unwrap_or(json!({})),
    )
    .await
    .map_err(JsonResponse::internal_server_error)?;

    let response = json!({
        "project_id": project_id,
        "app_code": code,
        "variables": env,
        "runtime_env_contract": runtime_env_contract_response(),
        "count": env.as_object().map(|o| o.len()).unwrap_or(0),
        "note": "Sensitive values (passwords, tokens, keys) are redacted"
    });

    Ok(JsonResponse::build().set_item(Some(response)).ok("OK"))
}

/// Update environment variables for an app
#[tracing::instrument(name = "Update app env vars", skip_all)]
#[put("/{project_id}/apps/{code}/env")]
pub async fn update_env_vars(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    body: web::Json<UpdateEnvRequest>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    // Fetch and update app
    let mut app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Merge new variables with existing
    let keys = environment_keys(&body.variables);
    ensure_no_service_secret_key_conflicts(
        pg_pool.get_ref(),
        &project.user_id,
        project_id,
        &code,
        &keys,
    )
    .await?;

    let mut env = app.environment.clone().unwrap_or(json!({}));
    if let (Some(existing), Some(new)) = (env.as_object_mut(), body.variables.as_object()) {
        // Masked input (the editor round-trips the masked GET) gets its
        // stored values back; an unsafe partial restore refuses with 422
        // instead of merging a marker over a real value.
        let (restored, reentry_required) = restore_env_map_values(existing, new);
        if !reentry_required.is_empty() {
            return Err(JsonResponse::<()>::build().unprocessable_entity(format!(
                "re-enter the password for: {}",
                reentry_required.join(", ")
            )));
        }
        for (key, value) in restored {
            existing.insert(key, value);
        }
    }
    app.environment = Some(env);

    // Save
    let updated = db::project_app::update(pg_pool.get_ref(), &app)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?;

    tracing::info!(
        user_id = %user.id,
        project_id = project_id,
        app_code = %code,
        "Updated environment variables"
    );

    Ok(JsonResponse::build()
        .set_item(Some(json!({
            "success": true,
            "message": "Environment variables updated. Changes will take effect on next restart.",
            "updated_at": updated.updated_at
        })))
        .ok("OK"))
}

/// Delete a specific environment variable
#[tracing::instrument(name = "Delete app env var", skip_all)]
#[delete("/{project_id}/apps/{code}/env/{name}")]
pub async fn delete_env_var(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String, String)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code, var_name) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    // Fetch and update app
    let mut app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Remove the variable
    let mut env = app.environment.clone().unwrap_or(json!({}));
    let existed = if let Some(obj) = env.as_object_mut() {
        obj.remove(&var_name).is_some()
    } else {
        false
    };
    app.environment = Some(env);

    if !existed {
        return Err(JsonResponse::not_found("Environment variable not found"));
    }

    // Save
    db::project_app::update(pg_pool.get_ref(), &app)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?;

    tracing::info!(
        user_id = %user.id,
        project_id = project_id,
        app_code = %code,
        var_name = %var_name,
        "Deleted environment variable"
    );

    Ok(JsonResponse::build()
        .set_item(Some(json!({
            "success": true,
            "message": format!("Environment variable '{}' deleted", var_name)
        })))
        .ok("OK"))
}

/// Update port mappings for an app
#[tracing::instrument(name = "Update app ports", skip_all)]
#[put("/{project_id}/apps/{code}/ports")]
pub async fn update_ports(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    body: web::Json<UpdatePortsRequest>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    // Fetch and update app
    let mut app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Update ports
    app.ports = Some(serde_json::to_value(&body.ports).unwrap_or(json!([])));

    // Save
    let updated = db::project_app::update(pg_pool.get_ref(), &app)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?;

    tracing::info!(
        user_id = %user.id,
        project_id = project_id,
        app_code = %code,
        port_count = body.ports.len(),
        "Updated port mappings"
    );

    Ok(JsonResponse::build()
        .set_item(Some(json!({
            "success": true,
            "message": "Port mappings updated. Changes will take effect on next restart.",
            "ports": updated.ports,
            "updated_at": updated.updated_at
        })))
        .ok("OK"))
}

/// Update domain and SSL settings for an app
#[tracing::instrument(name = "Update app domain", skip_all)]
#[put("/{project_id}/apps/{code}/domain")]
pub async fn update_domain(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(i32, String)>,
    body: web::Json<UpdateDomainRequest>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let (project_id, code) = path.into_inner();

    // Verify project ownership
    let project = db::project::fetch(pg_pool.get_ref(), project_id)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("Project not found"))?;

    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    // Fetch and update app
    let mut app = db::project_app::fetch_by_project_and_code(pg_pool.get_ref(), project_id, &code)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?
        .ok_or_else(|| JsonResponse::not_found("App not found"))?;

    // Update domain settings
    app.domain = body.domain.clone();
    app.ssl_enabled = Some(body.ssl_enabled);

    // Save
    let updated = db::project_app::update(pg_pool.get_ref(), &app)
        .await
        .map_err(|e| JsonResponse::internal_server_error(e))?;

    tracing::info!(
        user_id = %user.id,
        project_id = project_id,
        app_code = %code,
        domain = ?body.domain,
        ssl_enabled = body.ssl_enabled,
        "Updated domain settings"
    );

    Ok(JsonResponse::build()
        .set_item(Some(json!({
            "success": true,
            "message": "Domain settings updated. Changes will take effect on next restart.",
            "domain": updated.domain,
            "ssl_enabled": updated.ssl_enabled,
            "updated_at": updated.updated_at
        })))
        .ok("OK"))
}
