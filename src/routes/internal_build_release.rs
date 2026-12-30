//! Internal `build_release` endpoints, for a trusted service holding the
//! shared service key (`x-internal-key`):
//!
//! - `POST /api/internal/build-release`: queue a `build_release` agent
//!   command on a deployment of `user_id` - build one commit of a git
//!   repository with the supplied build files on that deployment's server;
//! - `GET /api/internal/build-release/{command_id}?user_id=`: its state.
//!
//! Users cannot queue `build_release` themselves (`forms::status_panel`):
//! the command carries a repository token and the deployment's secrets.
//!
//! Rules:
//! - the service key is checked first, before anything else;
//! - the deployment must belong to `user_id`, and its agent must be online;
//! - the request is validated before anything is stored; nothing in an
//!   error or a response echoes the token;
//! - runtime env is the project's service secrets, as for a full deploy;
//!   never from the caller;
//! - the token and the env are removed from the stored command once it
//!   reached a final state: the agent's report, a cancel, or the stale
//!   command sweep (`db::command::scrub_secret_parameters`).

use actix_web::{get, post, web, HttpRequest, HttpResponse, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::path::{Component, Path};

use crate::configuration::Settings;
use crate::db;
use crate::helpers::internal_key::require_internal_key;
use crate::helpers::AgentPgPool;
use crate::models::{Command, CommandPriority};
use crate::services;

#[derive(Deserialize)]
pub struct BuildFile {
    pub path: String,
    pub content: String,
}

#[derive(Deserialize)]
pub struct BuildReleaseBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub deployment_hash: String,
    #[serde(default)]
    pub app_code: String,
    #[serde(default)]
    pub repo_url: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub git_token: String,
    #[serde(default)]
    pub files: Vec<BuildFile>,
    #[serde(default)]
    pub compose_file: Option<String>,
    /// Refused when present: runtime env comes from the deployment's secrets.
    #[serde(default)]
    pub env_vars: Option<Value>,
}

fn bad(message: &str) -> HttpResponse {
    HttpResponse::BadRequest().json(json!({ "error": message }))
}

/// A plain `https://host/path` URL without credentials.
pub fn plain_https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    !authority.is_empty()
        && !authority.contains('@')
        && authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':')
        && !path.trim_matches('/').is_empty()
}

/// A relative path that stays inside a workspace: no absolute path, no
/// `..`, nothing under `.git`, not empty.
pub fn safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains('\0') {
        return false;
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    let mut normal = 0;
    for component in p.components() {
        match component {
            Component::Normal(part) if part == ".git" => return false,
            Component::Normal(_) => normal += 1,
            Component::CurDir => {}
            _ => return false,
        }
    }
    normal > 0
}

/// Validate the request; `Err` is a message that never contains the token.
pub fn validate(body: &BuildReleaseBody) -> std::result::Result<(), &'static str> {
    if body.user_id.trim().is_empty() {
        return Err("user_id is required");
    }
    if body.deployment_hash.trim().is_empty() {
        return Err("deployment_hash is required");
    }
    let app_ok = !body.app_code.is_empty()
        && body.app_code.len() <= 64
        && !body.app_code.starts_with('-')
        && body
            .app_code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !app_ok {
        return Err("app_code must be letters, digits, '-' or '_'");
    }
    let commit_ok = body.commit.len() == 40
        && body
            .commit
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if !commit_ok {
        return Err("commit must be a full 40-character lowercase SHA");
    }
    if !plain_https_url(&body.repo_url) {
        return Err("repo_url must be https://<host>/<path> without credentials");
    }
    if body.git_token.trim().is_empty() {
        return Err("git_token is required");
    }
    if body.env_vars.is_some() {
        return Err("env_vars are not accepted: runtime env comes from the deployment's secrets");
    }
    if let Some(compose) = &body.compose_file {
        if !safe_relative_path(compose) {
            return Err("compose_file must be a relative path inside the repository");
        }
    }
    if body.files.iter().any(|f| !safe_relative_path(&f.path)) {
        return Err("every file path must be relative and inside the repository");
    }
    Ok(())
}

#[tracing::instrument(name = "Internal build_release enqueue", skip_all)]
#[post("")]
pub async fn enqueue(
    req: HttpRequest,
    body: web::Json<BuildReleaseBody>,
    pool: web::Data<PgPool>,
    agent_pool: web::Data<AgentPgPool>,
    settings: web::Data<Settings>,
) -> Result<HttpResponse> {
    // Authorisation first: nothing but the body extraction happens before it.
    require_internal_key(&req)?;
    if let Err(message) = validate(&body) {
        return Ok(bad(message));
    }

    let deployment =
        match db::deployment::fetch_by_deployment_hash(pool.get_ref(), &body.deployment_hash).await
        {
            Ok(Some(deployment))
                if deployment.user_id.as_deref() == Some(body.user_id.as_str()) =>
            {
                deployment
            }
            Ok(_) => {
                return Ok(HttpResponse::NotFound().json(json!({ "error": "deployment not found" })))
            }
            Err(err) => {
                tracing::error!(error = %err, "build_release: deployment lookup failed");
                return Ok(
                    HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
                );
            }
        };

    match db::agent::fetch_by_deployment_hash(agent_pool.as_ref(), &body.deployment_hash).await {
        Ok(Some(agent)) if agent.is_online() => {}
        Ok(_) => return Ok(HttpResponse::Conflict().json(json!({ "error": "agent_offline" }))),
        Err(err) => {
            tracing::error!(error = %err, "build_release: agent lookup failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    }

    // Runtime env: the project's service secrets, as for a full deploy.
    let project = match db::project::fetch(pool.get_ref(), deployment.project_id).await {
        Ok(Some(project)) => project,
        Ok(None) => {
            return Ok(HttpResponse::NotFound().json(json!({ "error": "deployment not found" })))
        }
        Err(err) => {
            tracing::error!(error = %err, "build_release: project lookup failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    };
    let renderer = match services::VaultService::from_settings(&settings.vault) {
        Ok(vault) => services::ConfigRenderer::with_vault(vault),
        Err(_) => services::ConfigRenderer::new(),
    };
    let env_vars = match renderer {
        // The same secrets a full deploy of this project gets
        // (`routes/project/deploy.rs`). A service secret can only be stored
        // for an existing project_app row, so the project's apps cover every
        // one. Server-scoped secrets are the server's own infrastructure
        // credentials and must never reach an app's env.
        Ok(renderer) => {
            renderer
                .resolve_project_service_secrets(pool.get_ref(), &project)
                .await
        }
        Err(err) => Err(err),
    };
    let env_vars = match env_vars {
        Ok(env) => env,
        Err(err) => {
            // The message names the app and the cause, never a secret value.
            tracing::error!(error = %err, app_code = %body.app_code, "build_release: secrets unavailable");
            return Ok(HttpResponse::InternalServerError()
                .json(json!({ "error": "the deployment's secrets could not be loaded" })));
        }
    };

    let mut parameters = json!({
        "deployment_hash": body.deployment_hash,
        "app_code": body.app_code,
        "repo_url": body.repo_url,
        "commit": body.commit,
        "git_token": body.git_token,
        "files": body.files.iter().map(|f| json!({"path": f.path, "content": f.content})).collect::<Vec<_>>(),
        "compose_file": body.compose_file.clone().unwrap_or_else(|| "docker-compose.yml".to_string()),
    });
    if !env_vars.is_empty() {
        parameters["env_vars"] = json!(env_vars);
    }

    let command_id = format!("cmd_{}", uuid::Uuid::new_v4());
    let priority = CommandPriority::Normal;
    let command = Command::new(
        command_id.clone(),
        body.deployment_hash.clone(),
        "build_release".to_string(),
        body.user_id.clone(),
    )
    .with_priority(priority.clone())
    .with_parameters(parameters);

    let saved = match db::command::insert(agent_pool.as_ref(), &command).await {
        Ok(saved) => saved,
        Err(err) => {
            tracing::error!(error = %err, "build_release: insert failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    };
    if let Err(err) = db::command::add_to_queue(
        agent_pool.as_ref(),
        &saved.command_id,
        &saved.deployment_hash,
        &priority,
    )
    .await
    {
        tracing::error!(error = %err, "build_release: queueing failed");
        return Ok(HttpResponse::InternalServerError().json(json!({ "error": "database error" })));
    }
    tracing::info!(command_id = %saved.command_id, deployment_hash = %saved.deployment_hash, "build_release queued");
    Ok(HttpResponse::Created().json(json!({ "command_id": saved.command_id })))
}

#[derive(Deserialize)]
pub struct StateQuery {
    #[serde(default)]
    pub user_id: String,
}

#[tracing::instrument(name = "Internal build_release state", skip_all)]
#[get("/{command_id}")]
pub async fn state(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<StateQuery>,
    agent_pool: web::Data<AgentPgPool>,
) -> Result<HttpResponse> {
    owned_command_state(&req, &path, &query.user_id, "build_release", &agent_pool).await
}

/// The state of an agent command queued through an internal route, for the
/// internal `GET .../{command_id}?user_id=` endpoints.
///
/// - the service key is checked first, before anything else;
/// - the command is found only when it is of type `kind` and `user_id`
///   created it; anything else (another user's command, another type, an
///   unknown id) is the same 404;
/// - `result` and `error` pass through `Command::redacted_for_view`, so no
///   secret-bearing key (`registry_auth`, `env_vars`, `content`, tokens,
///   passwords) and no credential-shaped value is echoed; `parameters` are
///   never returned.
pub(crate) async fn owned_command_state(
    req: &HttpRequest,
    command_id: &str,
    user_id: &str,
    kind: &str,
    agent_pool: &AgentPgPool,
) -> Result<HttpResponse> {
    require_internal_key(req)?;
    let not_found = || HttpResponse::NotFound().json(json!({ "error": "command not found" }));
    let command = match db::command::fetch_by_command_id(agent_pool.as_ref(), command_id).await {
        Ok(Some(command))
            if command.r#type == kind && !user_id.is_empty() && command.created_by == user_id =>
        {
            command.redacted_for_view()
        }
        Ok(_) => return Ok(not_found()),
        Err(err) => {
            tracing::error!(error = %err, kind, "internal command state lookup failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    };
    Ok(HttpResponse::Ok().json(json!({
        "command_id": command.command_id,
        "status": command.status,
        "result": command.result,
        "error": command.error,
        "updated_at": command.updated_at,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_path_rules() {
        assert!(plain_https_url("https://github.com/acme/shop"));
        for bad in [
            "http://github.com/a/b",
            "https://u:p@github.com/a/b", // pragma: allowlist secret (a refused example, not a credential)
            "https://github.com",
            "git@github.com:a/b",
            "https://github.com/a b",
        ] {
            assert!(!plain_https_url(bad), "{bad}");
        }
        assert!(safe_relative_path(".stacker/docker-compose.yml"));
        for bad in ["../x", "/etc/x", ".git/config", "a/../../x", "", "a\\..\\b"] {
            assert!(!safe_relative_path(bad), "{bad:?}");
        }
    }
}
