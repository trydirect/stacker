//! `DELETE /api/v1/deploy/clone/{provider_server_id}` — delete a clone VM for
//! real (L2), in one call and only ever at its provider id.
//!
//! Undoes `POST /api/v1/deploy/clone` for the owner: the Hetzner server (the
//! `server_id` the clone response returned), the firewall the clone created
//! for it, and the platform records — the Vault SSH key, the billing hold and
//! the deployment's agent, via the shared `DELETE /server/{id}` cleanup
//! (`routes::server::delete::cleanup_related_records`). Before records are
//! touched, the provider must confirm the VM is gone: Hetzner 404 counts as
//! gone (a retried delete), any other provider error stops the call with the
//! records intact.
//!
//! Scope is narrow on purpose. The route addresses exactly one provider id,
//! and acts only when the clone route mapped that id to a `server` row of the
//! caller (`clone_server_map`): never by IP, never by name, never a server the
//! platform did not create. A VM created before the mapping existed stays
//! manual — it is deleted by an operator, not here. Foreign and unknown ids
//! both answer 404 with no details, so the route is not an oracle.
//!
//! `?dry_run=true` reports what would be removed and touches nothing — no
//! Hetzner call, no record change.

use std::sync::Arc;

use actix_web::web::Data;
use actix_web::{delete, web, HttpResponse, Responder};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;

use crate::connectors::config::HetznerConfig;
use crate::connectors::hetzner::{HetznerCloudClient, HetznerCloudConnector, HetznerDeleteOutcome};
use crate::connectors::user_service::UserServiceConnector;
use crate::helpers::VaultClient;
use crate::models::User;

/// `?dry_run=true` — report the removal plan without touching anything.
#[derive(Debug, Default, Deserialize)]
pub struct DeleteCloneQuery {
    #[serde(default)]
    pub dry_run: bool,
}

/// One audit line per call (who, provider id, dry_run, result) — no secrets,
/// and one line regardless of which exit the call took.
fn audit(user_id: &str, provider_server_id: i64, dry_run: bool, result: &str) {
    tracing::info!(
        user_id,
        provider_server_id,
        dry_run,
        result,
        "deploy clone delete"
    );
}

#[delete("/clone/{provider_server_id}")]
pub async fn delete_clone_server(
    user: web::ReqData<Arc<User>>,
    path: web::Path<(i64,)>,
    query: web::Query<DeleteCloneQuery>,
    pg_pool: Data<PgPool>,
    vault_client: Data<VaultClient>,
    user_service: Data<Arc<dyn UserServiceConnector>>,
) -> impl Responder {
    let (provider_server_id,) = path.into_inner();
    let dry_run = query.dry_run;

    // The same credential rule as the clone itself: the middleware resolves
    // users from methods that carry no user-service token, and this route is
    // only ever for a signed-in owner.
    if user
        .access_token
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        audit(&user.id, provider_server_id, dry_run, "unauthorized");
        return HttpResponse::Unauthorized().json(json!({
            "error": "Unauthorized",
            "details": "User access token is missing",
        }));
    }

    // ── scope: a clone-created server of the caller, by provider id only ──
    let mapping = match crate::db::clone_server_map::fetch_by_provider_server_id(
        &pg_pool,
        provider_server_id,
    )
    .await
    {
        Ok(mapping) => mapping,
        Err(err) => {
            audit(&user.id, provider_server_id, dry_run, "error");
            return HttpResponse::InternalServerError()
                .json(json!({ "error": "Mapping lookup failed", "details": err }));
        }
    };
    let Some(mapping) = mapping else {
        audit(&user.id, provider_server_id, dry_run, "not_found");
        return not_found();
    };
    let server = match crate::db::server::fetch(&pg_pool, mapping.server_id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            audit(&user.id, provider_server_id, dry_run, "not_found");
            return not_found();
        }
        Err(err) => {
            audit(&user.id, provider_server_id, dry_run, "error");
            return HttpResponse::InternalServerError()
                .json(json!({ "error": "Server lookup failed", "details": err }));
        }
    };
    // Ownership is the same rule as `DELETE /server/{id}`, and a foreign
    // server answers the same 404 as an unknown id — no oracle either way.
    if server.user_id != user.id {
        audit(&user.id, provider_server_id, dry_run, "forbidden");
        return not_found();
    }

    // ── what this call removes (the dry_run report, and the real run's map) ──
    let deployment = crate::db::deployment::fetch_by_project_id(&pg_pool, server.project_id)
        .await
        .ok()
        .flatten();
    let deployment_hash = deployment.as_ref().map(|d| d.deployment_hash.clone());
    let (managed, market, agent) = match &deployment_hash {
        Some(hash) => (
            crate::db::managed_usage::fetch_by_hash(&pg_pool, hash)
                .await
                .ok()
                .flatten(),
            crate::db::marketplace_billing::find_by_deployment_hash(&pg_pool, hash)
                .await
                .ok()
                .flatten(),
            crate::db::agent::fetch_by_deployment_hash(&pg_pool, hash)
                .await
                .ok()
                .flatten(),
        ),
        None => (None, None, None),
    };

    let records_json = json!({
        "server_id": server.id,
        "project_id": server.project_id,
        "deployment_id": deployment.as_ref().map(|d| d.id),
        "deployment_hash": deployment_hash,
        "agent_id": agent.as_ref().map(|a| a.id),
    });
    let billing_json = json!({
        "managed_usage_status": managed.as_ref().map(|m| m.status.clone()),
        "managed_usage_server_id": managed.as_ref().and_then(|m| m.server_id),
        "marketplace_authorization_id": market.as_ref().map(|a| a.authorization_id.clone()),
        "marketplace_server_deleted_at": market.as_ref().map(|a| a.server_deleted_at),
    });

    if dry_run {
        audit(&user.id, provider_server_id, true, "dry_run");
        return HttpResponse::Ok().json(json!({
            "dry_run": true,
            "provider_server_id": provider_server_id,
            "would_delete": {
                "hetzner_server_id": provider_server_id,
                "hetzner_firewall_id": mapping.provider_firewall_id,
                "records": records_json,
                "billing": billing_json,
            },
        }));
    }

    // ── the real run, provider first: records may only go once the VM is gone ──
    let htz = HetznerConfig::from_env();
    let Some(token) = htz.token.as_deref().filter(|t| !t.trim().is_empty()) else {
        audit(
            &user.id,
            provider_server_id,
            false,
            "hetzner_not_configured",
        );
        return HttpResponse::InternalServerError().json(json!({
            "error": "Hetzner not configured",
            "details": "HETZNER_TOKEN is not set on the TryDirect stacker backend",
        }));
    };
    let client = match HetznerCloudClient::new(htz.base_url.clone()) {
        Ok(client) => client,
        Err(err) => {
            audit(
                &user.id,
                provider_server_id,
                false,
                "hetzner_not_configured",
            );
            return HttpResponse::InternalServerError().json(json!({
                "error": "Hetzner client init failed",
                "details": err.to_string(),
            }));
        }
    };

    let (server_deleted, server_already_gone) =
        match client.delete_server(token, provider_server_id).await {
            Ok(HetznerDeleteOutcome::Deleted) => (true, false),
            Ok(HetznerDeleteOutcome::AlreadyGone) => (false, true),
            Err(err) => {
                // Stop before touching any record: the VM may still exist, and
                // records deleted now would point at a live billing server.
                audit(&user.id, provider_server_id, false, "hetzner_error");
                return HttpResponse::BadGateway().json(json!({
                    "error": "Hetzner delete failed",
                    "details": err.to_string(),
                }));
            }
        };

    let mut firewall_deleted = false;
    let mut firewall_already_gone = false;
    if let Some(firewall_id) = mapping.provider_firewall_id {
        match client.delete_firewall(token, firewall_id).await {
            Ok(HetznerDeleteOutcome::Deleted) => firewall_deleted = true,
            Ok(HetznerDeleteOutcome::AlreadyGone) => firewall_already_gone = true,
            Err(err) => {
                // Same policy as the server: records stay until the provider
                // side is clear (the server is gone; the firewall is not).
                audit(&user.id, provider_server_id, false, "hetzner_error");
                return HttpResponse::BadGateway().json(json!({
                    "error": "Hetzner firewall delete failed",
                    "details": err.to_string(),
                    "hetzner_server_deleted": server_deleted,
                    "hetzner_server_already_gone": server_already_gone,
                }));
            }
        }
    }

    // ── platform records: billing stops first, then the shared cleanup ──
    if let (Some(hash), Some(_)) = (deployment_hash.as_deref(), managed.as_ref()) {
        // `stop` = active/suspended -> stopped ("the server was deleted");
        // `close` covers a delete that lands mid-deploy (pending -> closed).
        if let Err(err) = crate::db::managed_usage::stop(&pg_pool, hash).await {
            tracing::warn!(deployment_hash = hash, "managed_usage stop failed: {err}");
        }
        if let Err(err) = crate::db::managed_usage::close(&pg_pool, hash, "server_deleted").await {
            tracing::warn!(deployment_hash = hash, "managed_usage close failed: {err}");
        }
    }

    crate::routes::server::delete::cleanup_related_records(
        pg_pool.get_ref(),
        vault_client.get_ref(),
        user_service.get_ref(),
        &user.id,
        &server,
    )
    .await;

    match crate::db::server::delete(&pg_pool, server.id, &user.id).await {
        Ok(true) => {}
        Ok(false) => {
            audit(&user.id, provider_server_id, false, "records_failed");
            return HttpResponse::InternalServerError().json(json!({
                "error": "Could not delete the server record",
                "details": "the row disappeared during the delete; retry the call",
            }));
        }
        Err(err) => {
            audit(&user.id, provider_server_id, false, "records_failed");
            return HttpResponse::InternalServerError()
                .json(json!({ "error": "Could not delete the server record", "details": err }));
        }
    }

    // The mapping row goes with the server row (FK ON DELETE CASCADE).
    let billing_final = {
        let managed = match &deployment_hash {
            Some(hash) => crate::db::managed_usage::fetch_by_hash(&pg_pool, hash)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let market = match &deployment_hash {
            Some(hash) => crate::db::marketplace_billing::find_by_deployment_hash(&pg_pool, hash)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        json!({
            "managed_usage_status": managed.as_ref().map(|m| m.status.clone()),
            "managed_usage_server_id": managed.as_ref().and_then(|m| m.server_id),
            "marketplace_authorization_id": market.as_ref().map(|a| a.authorization_id.clone()),
            "marketplace_server_deleted_at": market.as_ref().map(|a| a.server_deleted_at),
        })
    };

    audit(
        &user.id,
        provider_server_id,
        false,
        if server_already_gone || firewall_already_gone {
            "deleted_already_gone"
        } else {
            "deleted"
        },
    );

    HttpResponse::Ok().json(json!({
        "dry_run": false,
        "provider_server_id": provider_server_id,
        "hetzner_server_deleted": server_deleted,
        "hetzner_server_already_gone": server_already_gone,
        "hetzner_firewall_id": mapping.provider_firewall_id,
        "firewall_deleted": firewall_deleted,
        "firewall_already_gone": firewall_already_gone,
        "records": records_json,
        "billing": billing_final,
    }))
}

/// Every "this API will not touch it" answer: unknown id, a pre-mapping VM, a
/// foreign server. One body with no details for all of them.
fn not_found() -> HttpResponse {
    HttpResponse::NotFound().json(json!({ "error": "Not found" }))
}
