//! User-level registry credentials: `PUT/GET /api/v1/registry-auth`.
//!
//! One credential per user, stored in Vault (`user_registry_auth_path`);
//! values live only in Vault and are never returned - both endpoints answer
//! metadata only (`registry`, `username`). `deploy_app` commands that carry
//! no `registry_auth` of their own pick the credential up
//! (`routes/command/create.rs`), unless the deployment overrides it with a
//! stored `_registry_auth`.
//!
//! `GET /api/v1/registry-auth/image?repository=&tag=` checks that the
//! user's CI pushed an image: the manifest of `<repository>:<tag>` in the
//! registry of the stored credential, authenticated with it. The registry
//! host is never taken from the request, so the credential only ever goes
//! to the registry it was saved for.

use actix_web::{get, put, web, Responder, Result};
use serde_json::json;
use std::sync::Arc;

use crate::configuration::Settings;
use crate::forms::status_panel::RegistryAuthCommandRequest;
use crate::helpers::JsonResponse;
use crate::models;
use crate::services::{registry_auth, VaultService};

/// The 500 bodies stay generic: Vault and serde error text can carry Vault
/// paths, addresses and upstream response bodies. The detail goes to the
/// server log only - never the credential or the request body.
const SAVE_FAILED: &str = "registry credentials could not be saved";
const READ_FAILED: &str = "registry credentials could not be read";

fn build_vault(
    settings: &Settings,
    public_message: &'static str,
) -> std::result::Result<VaultService, actix_web::Error> {
    VaultService::from_settings(&settings.vault).map_err(|error| {
        tracing::error!(error = %error, "registry-auth: vault init failed");
        JsonResponse::internal_server_error(public_message)
    })
}

/// Metadata only - the password stays in Vault.
fn metadata(auth: &RegistryAuthCommandRequest) -> serde_json::Value {
    json!({
        "registry": auth.registry,
        "username": auth.username,
    })
}

#[tracing::instrument(name = "Upsert user registry auth", skip_all)]
#[put("")]
pub async fn upsert(
    user: web::ReqData<Arc<models::User>>,
    body: web::Json<RegistryAuthCommandRequest>,
    settings: web::Data<Settings>,
) -> Result<impl Responder> {
    let username = body.username.trim().to_string();
    let password = body.password.trim().to_string();
    if username.is_empty() || password.is_empty() {
        return Err(JsonResponse::<()>::build().bad_request("username and password are required"));
    }
    let registry = body.registry.trim();

    let vault = build_vault(settings.get_ref(), SAVE_FAILED)?;

    // Probe + store share the path with the Stack Builder's dockerhub_*
    // fields (`services::registry_auth`): a rejected credential is refused,
    // an unreachable registry is kept and marked, values live only in Vault.
    let stored =
        registry_auth::store_user_credential(&vault, &user.id, registry, &username, &password)
            .await
            .map_err(|error| match error {
                registry_auth::StoreCredentialError::Vault(message) => {
                    tracing::error!(error = %message, "registry-auth: vault store failed");
                    JsonResponse::internal_server_error(SAVE_FAILED)
                }
                other => other.into(),
            })?;

    let mut response_item = metadata(&stored.auth);
    response_item["access"] = json!(stored.access.as_str());
    Ok(JsonResponse::build().set_item(response_item).ok("OK"))
}

#[tracing::instrument(name = "Get user registry auth", skip_all)]
#[get("")]
pub async fn item(
    user: web::ReqData<Arc<models::User>>,
    settings: web::Data<Settings>,
) -> Result<impl Responder> {
    let vault = build_vault(settings.get_ref(), READ_FAILED)?;
    match vault
        .fetch_secret_value(&vault.user_registry_auth_path(&user.id))
        .await
    {
        Ok(stored) => {
            let auth: RegistryAuthCommandRequest =
                serde_json::from_str(&stored).map_err(|error| {
                    // The message would quote the stored value - log only
                    // the kind and position of the failure.
                    tracing::error!(
                        category = ?error.classify(),
                        line = error.line(),
                        column = error.column(),
                        "registry-auth: stored credential unparsable"
                    );
                    JsonResponse::internal_server_error(READ_FAILED)
                })?;
            Ok(JsonResponse::build().set_item(metadata(&auth)).ok("OK"))
        }
        Err(crate::services::vault_service::VaultError::NotFound(_)) => {
            Err(JsonResponse::not_found("Registry credentials not found"))
        }
        Err(error) => {
            tracing::error!(error = %error, "registry-auth: vault fetch failed");
            Err(JsonResponse::internal_server_error(READ_FAILED))
        }
    }
}

#[derive(serde::Deserialize)]
pub struct ImageQuery {
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub tag: String,
}

/// A repository path a registry takes: lowercase components of letters,
/// digits and `.`, `_`, `-`, joined by `/`; no empty or dot-only component.
pub fn valid_repository(repository: &str) -> bool {
    !repository.is_empty()
        && repository.len() <= 255
        && repository.split('/').all(|part| {
            !part.is_empty()
                && part.chars().any(|c| c.is_ascii_alphanumeric())
                && part.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                })
        })
}

/// A tag as Docker takes it: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`.
pub fn valid_tag(tag: &str) -> bool {
    let mut chars = tag.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() || first == '_' => {}
        _ => return false,
    }
    tag.len() <= 128 && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

#[tracing::instrument(name = "Check a pushed image", skip_all)]
#[get("/image")]
pub async fn image(
    user: web::ReqData<Arc<models::User>>,
    query: web::Query<ImageQuery>,
    settings: web::Data<Settings>,
) -> Result<impl Responder> {
    let repository = query.repository.trim();
    let tag = query.tag.trim();
    if !valid_repository(repository) {
        return Err(JsonResponse::<()>::build()
            .bad_request("repository must be a lowercase registry path, e.g. acme/shop"));
    }
    if !valid_tag(tag) {
        return Err(JsonResponse::<()>::build().bad_request("tag is not a valid image tag"));
    }
    let vault = build_vault(settings.get_ref(), READ_FAILED)?;
    let auth = match vault
        .fetch_secret_value(&vault.user_registry_auth_path(&user.id))
        .await
    {
        Ok(stored) => {
            serde_json::from_str::<RegistryAuthCommandRequest>(&stored).map_err(|error| {
                tracing::error!(
                    category = ?error.classify(),
                    line = error.line(),
                    column = error.column(),
                    "registry-auth: stored credential unparsable"
                );
                JsonResponse::internal_server_error(READ_FAILED)
            })?
        }
        Err(crate::services::vault_service::VaultError::NotFound(_)) => {
            return Err(JsonResponse::not_found("Registry credentials not found"));
        }
        Err(error) => {
            tracing::error!(error = %error, "registry-auth: vault fetch failed");
            return Err(JsonResponse::internal_server_error(READ_FAILED));
        }
    };
    let found = crate::helpers::registry_access::check_image_tag(
        &auth.registry,
        &auth.username,
        &auth.password,
        repository,
        tag,
    )
    .await;
    Ok(JsonResponse::build()
        .set_item(json!({
            "image": format!("{}/{}:{}", auth.registry.trim_end_matches('/'), repository, tag),
            "tag": found.as_str(),
        }))
        .ok("OK"))
}

#[cfg(test)]
mod tests {
    use super::{valid_repository, valid_tag};

    #[test]
    fn only_a_lowercase_registry_path_is_a_repository() {
        for ok in [
            "acme/shop",
            "trydirect/demo-nodejs",
            "a/b.c_d-e",
            "library/node",
        ] {
            assert!(valid_repository(ok), "{ok}");
        }
        for bad in [
            "",
            "Acme/shop",
            "acme//shop",
            "../etc",
            "acme/..",
            "acme/shop:tag",
            "http://x/y",
            "acme/shop?x",
            "a b/c",
        ] {
            assert!(!valid_repository(bad), "{bad}");
        }
    }

    #[test]
    fn only_a_docker_tag_is_a_tag() {
        assert!(valid_tag("a7c15c565fc4314344bd7056550a5b50d08e2d34"));
        assert!(valid_tag("v1.2.3-rc_1"));
        for bad in ["", ".hidden", "-x", "a/b", "a:b", &"a".repeat(129)] {
            assert!(!valid_tag(bad), "{bad}");
        }
    }
}
