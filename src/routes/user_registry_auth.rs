//! User-level registry credentials: `PUT/GET /api/v1/registry-auth`.
//!
//! One credential per user, stored in Vault (`user_registry_auth_path`);
//! values live only in Vault and are never returned - both endpoints answer
//! metadata only (`registry`, `username`). `deploy_app` commands that carry
//! no `registry_auth` of their own pick the credential up
//! (`routes/command/create.rs`), unless the deployment overrides it with a
//! stored `_registry_auth`.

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
