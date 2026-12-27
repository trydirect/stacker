//! Internal production deploy endpoints, for a trusted service holding the
//! shared service key (`x-internal-key`):
//!
//! - `POST /api/internal/deploy-app`: queue a `deploy_app` on a user's
//!   production deployment with the image named by their registry
//!   credential and the release SHA (R4 of the registry credentials plan;
//!   the image-name contract is the client CI template);
//! - `GET /api/internal/deploy-app/{command_id}?user_id=`: its state, with
//!   the same rules as the build-release state
//!   (`internal_build_release::owned_command_state`).
//!
//! The credential and its metadata never leave the platform: the image
//! name is composed here from the stored credential, and `registry_auth`
//! rides the command the same way it does for any `deploy_app`, so the
//! agent logs in on the client's server before pulling.
//!
//! Rules:
//! - the service key is checked first, before anything else;
//! - the deployment must belong to `user_id`, and its agent must be online;
//! - the request is validated before anything is stored; nothing in an
//!   error or a response echoes the credential;
//! - the registry credential is the user's own (`PUT /api/v1/registry-auth`);
//! - the image must be in the registry: a tag the registry says this
//!   credential cannot pull is a `409 image not found` naming the image (an
//!   unreachable registry is not checked).

use actix_web::{get, post, web, HttpRequest, HttpResponse, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::configuration::Settings;
use crate::db;
use crate::forms::status_panel::RegistryAuthCommandRequest;
use crate::helpers::internal_key::require_internal_key;
use crate::helpers::AgentPgPool;
use crate::models::{Command, CommandPriority};
use crate::services::VaultService;

#[derive(Deserialize)]
pub struct DeployBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub deployment_hash: String,
    #[serde(default)]
    pub app_code: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub sha: String,
}

fn bad(message: &str) -> HttpResponse {
    HttpResponse::BadRequest().json(json!({ "error": message }))
}

/// Validate the request; `Err` is a message that never contains a credential.
pub fn validate(body: &DeployBody) -> std::result::Result<(), &'static str> {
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
    let repo_ok = !body.repo.is_empty()
        && body.repo.len() <= 100
        && !body.repo.starts_with('-')
        && !body.repo.starts_with('.')
        && body
            .repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if !repo_ok {
        return Err("repo must be a repository name (letters, digits, '-', '_', '.')");
    }
    let sha_ok = body.sha.len() == 40
        && body
            .sha
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if !sha_ok {
        return Err("sha must be a full 40-character lowercase SHA");
    }
    Ok(())
}

/// The image a client's CI pushes for `repo` at `sha`:
/// `{registry}/{username}/{repo}:{sha}` (previews
/// `docs/GITHUB-ACTION-IMAGE-PUSH.md`).
///
/// Docker repository path components must be lowercase (`docker pull
/// ghcr.io/Acme/shop` is "invalid reference format: repository name must be
/// lowercase"), while a GitHub repository or user name may carry capitals:
/// the namespace and the repository are lowercased. The registry host is
/// kept as it is (a host name is case-insensitive and Docker accepts it).
pub fn image_reference(registry: &str, username: &str, repo: &str, sha: &str) -> String {
    format!(
        "{}/{}/{}:{}",
        registry.trim_end_matches('/'),
        username.to_ascii_lowercase(),
        repo.to_ascii_lowercase(),
        sha
    )
}

#[tracing::instrument(name = "Internal deploy-app enqueue", skip_all)]
#[post("")]
pub async fn enqueue(
    req: HttpRequest,
    body: web::Json<DeployBody>,
    pool: web::Data<PgPool>,
    agent_pool: web::Data<AgentPgPool>,
    settings: web::Data<Settings>,
) -> Result<HttpResponse> {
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
                tracing::error!(error = %err, "deploy-app: deployment lookup failed");
                return Ok(
                    HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
                );
            }
        };
    let _ = deployment; // ownership checked above

    match db::agent::fetch_by_deployment_hash(agent_pool.as_ref(), &body.deployment_hash).await {
        Ok(Some(agent)) if agent.is_online() => {}
        Ok(_) => {
            return Ok(HttpResponse::Conflict().json(json!({ "error": "agent_offline" })));
        }
        Err(err) => {
            tracing::error!(error = %err, "deploy-app: agent lookup failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    };

    // The user's registry credential: the image name comes from its
    // metadata, the value rides the command for the agent's docker login.
    let vault = match VaultService::from_settings(&settings.vault) {
        Ok(vault) => vault,
        Err(err) => {
            tracing::error!(error = %err, "deploy-app: vault init failed");
            return Ok(
                HttpResponse::InternalServerError().json(json!({ "error": "database error" }))
            );
        }
    };
    let auth = match vault
        .fetch_secret_value(&vault.user_registry_auth_path(&body.user_id))
        .await
    {
        Ok(stored) => match serde_json::from_str::<RegistryAuthCommandRequest>(&stored) {
            Ok(auth) => auth,
            Err(err) => {
                // The serde message would quote the stored credential: log
                // only the kind and position of the failure.
                tracing::error!(
                    category = ?err.classify(),
                    line = err.line(),
                    column = err.column(),
                    "deploy-app: registry credential unparsable"
                );
                return Ok(HttpResponse::InternalServerError()
                    .json(json!({ "error": "the registry credential could not be read" })));
            }
        },
        Err(crate::services::vault_service::VaultError::NotFound(_)) => {
            return Ok(
                HttpResponse::Conflict().json(json!({ "error": "registry credential missing" }))
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "deploy-app: registry credential fetch failed");
            return Ok(HttpResponse::InternalServerError()
                .json(json!({ "error": "the registry credential could not be read" })));
        }
    };

    let image = image_reference(&auth.registry, &auth.username, &body.repo, &body.sha);
    // The client's CI may not have pushed this SHA yet (or ever): refuse
    // here, with the image named, instead of a failed pull on the server.
    // A registry the platform cannot see never blocks the deploy.
    let repository = format!(
        "{}/{}",
        auth.username.to_ascii_lowercase(),
        body.repo.to_ascii_lowercase()
    );
    let found = crate::helpers::registry_access::check_image_tag(
        &auth.registry,
        &auth.username,
        &auth.password,
        &repository,
        &body.sha,
    )
    .await;
    if found == crate::helpers::registry_access::ImageTag::Missing {
        tracing::info!(image = %image, "deploy-app: the image is not in the registry");
        return Ok(HttpResponse::Conflict().json(json!({
            "error": "image not found",
            "image": image,
        })));
    }
    let requested = Some(json!({
        "app_code": body.app_code,
        "image": image,
        "pull": true,
        "force_recreate": true,
    }));
    let mut parameters =
        match crate::forms::status_panel::validate_command_parameters("deploy_app", &requested)
            .map_err(|error| {
                tracing::error!(error = %error, "deploy-app: parameters rejected");
                actix_web::error::ErrorBadRequest("deploy_app parameters are invalid")
            })? {
            Some(parameters) => parameters,
            None => json!({}),
        };
    if let Some(object) = parameters.as_object_mut() {
        object.insert("registry_auth".to_string(), json!(auth));
    }

    let command_id = format!("cmd_{}", uuid::Uuid::new_v4());
    let priority = CommandPriority::Normal;
    let command = Command::new(
        command_id.clone(),
        body.deployment_hash.clone(),
        "deploy_app".to_string(),
        body.user_id.clone(),
    )
    .with_priority(priority.clone())
    .with_parameters(parameters);

    let saved = match db::command::insert(agent_pool.as_ref(), &command).await {
        Ok(saved) => saved,
        Err(err) => {
            tracing::error!(error = %err, "deploy-app: insert failed");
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
        tracing::error!(error = %err, "deploy-app: queueing failed");
        return Ok(HttpResponse::InternalServerError().json(json!({ "error": "database error" })));
    }
    tracing::info!(
        command_id = %saved.command_id,
        deployment_hash = %saved.deployment_hash,
        image = %image,
        "deploy-app queued"
    );
    Ok(HttpResponse::Created().json(json!({ "command_id": saved.command_id })))
}

#[tracing::instrument(name = "Internal deploy-app state", skip_all)]
#[get("/{command_id}")]
pub async fn state(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<crate::routes::internal_build_release::StateQuery>,
    agent_pool: web::Data<AgentPgPool>,
) -> Result<HttpResponse> {
    crate::routes::internal_build_release::owned_command_state(
        &req,
        &path,
        &query.user_id,
        "deploy_app",
        &agent_pool,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_namespace_and_repository_are_lowercase() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            image_reference("ghcr.io", "builder-user", "MyShop", sha),
            format!("ghcr.io/builder-user/myshop:{sha}")
        );
        assert_eq!(
            image_reference("ghcr.io/", "Acme-Org", "Shop.Web_API", sha),
            format!("ghcr.io/acme-org/shop.web_api:{sha}")
        );
        // the registry host is kept as it is
        assert_eq!(
            image_reference("Registry.Example.com:5000", "u", "r", sha),
            format!("Registry.Example.com:5000/u/r:{sha}")
        );
    }

    #[test]
    fn validation_names_the_offending_field_without_values() {
        assert!(validate(&DeployBody {
            user_id: "u".into(),
            deployment_hash: "d".into(),
            app_code: "web".into(),
            repo: "payments".into(),
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
        })
        .is_ok());
        for (field, value) in [
            ("sha", "main"),
            ("sha", "0123456789ABCDEF0123456789ABCDEF01234567"),
            ("repo", "../etc"),
            ("repo", ".hidden"),
            ("app_code", "../x"),
            ("user_id", ""),
        ] {
            let mut body = DeployBody {
                user_id: "u".into(),
                deployment_hash: "d".into(),
                app_code: "web".into(),
                repo: "payments".into(),
                sha: "0123456789abcdef0123456789abcdef01234567".into(),
            };
            match field {
                "sha" => body.sha = value.into(),
                "repo" => body.repo = value.into(),
                "app_code" => body.app_code = value.into(),
                _ => body.user_id = value.into(),
            }
            assert!(validate(&body).is_err(), "{field}={value}");
        }
    }
}
