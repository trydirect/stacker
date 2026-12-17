//! `DELETE /api/v1/deploy/clone/{provider_server_id}` — delete a clone VM for
//! real (L2), in one call and only ever at its provider id.
//!
//! Undoes `POST /api/v1/deploy/clone` for the owner: the Hetzner server (the
//! `server_id` the clone response returned), the firewall the clone created
//! for it, and the platform records. Before records are touched, the provider
//! must confirm the VM is gone: Hetzner 404 counts as gone (a retried delete),
//! any other provider error stops the call with the records intact. Once the
//! provider side is clear — including a failed firewall delete, which is
//! reported as a leftover, not a stop — billing and record cleanup always run
//! to the end.
//!
//! Scope is narrow on purpose. The route addresses exactly one provider id,
//! and acts only when the clone route mapped that id to a `server` row of the
//! caller (`clone_server_map`): never by IP, never by name, never a server the
//! platform did not create. A VM created before the mapping existed stays
//! manual — it is deleted by an operator, not here. Foreign and unknown ids
//! both answer 404 with no details, so the route is not an oracle. The
//! provider-side labels set at clone time (`deployment_hash`,
//! `stacker_server_id`) must match the mapping before anything is deleted.
//!
//! The mapping row doubles as the concurrency guard: one delete at a time
//! (409 for the loser), a lease that expires so a crashed call cannot block a
//! VM, and the row itself is removed only when every step succeeded.
//!
//! Errors: provider failures answer a generic "provider error" plus a
//! correlation id — details are in the log, never in the response. The same
//! applies to cleanup failures ("cleanup failed"): a failed step keeps the
//! mapping and the records so the call can be retried to completion.
//!
//! `?dry_run=true` reports what would be removed and touches nothing — no
//! Hetzner call, no record change, no claim.

use std::sync::Arc;

use actix_web::web::Data;
use actix_web::{delete, web, HttpResponse, Responder};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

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

/// One audit line per call (who, provider id, dry_run, result, correlation id)
/// — no secrets, and one line regardless of which exit the call took.
fn audit(
    user_id: &str,
    provider_server_id: i64,
    dry_run: bool,
    result: &str,
    correlation_id: &str,
) {
    tracing::info!(
        user_id,
        provider_server_id,
        dry_run,
        result,
        correlation_id,
        "deploy clone delete"
    );
}

/// Provider failures: details to the log, a generic answer plus the
/// correlation id to the caller. Never name an env variable or an internal
/// host in a response.
fn provider_error(correlation_id: &str) -> HttpResponse {
    HttpResponse::BadGateway().json(json!({
        "error": "provider error",
        "correlation_id": correlation_id,
    }))
}

/// A cleanup step failed (billing, records): nothing is orphaned silently and
/// the mapping survives for a retry. Generic for the caller, detailed in the
/// log under the same correlation id.
fn cleanup_failed(correlation_id: &str) -> HttpResponse {
    HttpResponse::InternalServerError().json(json!({
        "error": "cleanup failed",
        "correlation_id": correlation_id,
    }))
}

/// Every "this API will not touch it" answer: unknown id, a pre-mapping VM, a
/// foreign server, an identity mismatch at the provider. One body with no
/// details for all of them.
fn not_found() -> HttpResponse {
    HttpResponse::NotFound().json(json!({ "error": "Not found" }))
}

/// Release a delete claim after a failed attempt (best-effort: a crash before
/// this is covered by the lease expiry).
async fn release_claim(pg_pool: &PgPool, provider_server_id: i64) {
    if let Err(err) = crate::db::clone_server_map::release_claim(pg_pool, provider_server_id).await
    {
        tracing::warn!(%err, provider_server_id, "failed to release the delete claim");
    }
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
    let correlation_id = Uuid::new_v4().to_string();

    // The same credential rule as the clone itself: the middleware resolves
    // users from methods that carry no user-service token (a service JWT, for
    // example), and this route is only ever for a signed-in owner.
    if user
        .access_token
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        audit(
            &user.id,
            provider_server_id,
            dry_run,
            "unauthorized",
            &correlation_id,
        );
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
            tracing::error!(%err, correlation_id, "mapping lookup failed");
            audit(
                &user.id,
                provider_server_id,
                dry_run,
                "error",
                &correlation_id,
            );
            return cleanup_failed(&correlation_id);
        }
    };
    let Some(mapping) = mapping else {
        audit(
            &user.id,
            provider_server_id,
            dry_run,
            "not_found",
            &correlation_id,
        );
        return not_found();
    };
    let server = match crate::db::server::fetch(&pg_pool, mapping.server_id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            audit(
                &user.id,
                provider_server_id,
                dry_run,
                "not_found",
                &correlation_id,
            );
            return not_found();
        }
        Err(err) => {
            tracing::error!(%err, correlation_id, "server lookup failed");
            audit(
                &user.id,
                provider_server_id,
                dry_run,
                "error",
                &correlation_id,
            );
            return cleanup_failed(&correlation_id);
        }
    };
    // Ownership is the same rule as `DELETE /server/{id}`, and a foreign
    // server answers the same 404 as an unknown id — no oracle either way.
    if server.user_id != user.id {
        audit(
            &user.id,
            provider_server_id,
            dry_run,
            "forbidden",
            &correlation_id,
        );
        return not_found();
    }

    // ── what this call removes (the dry_run report, and the real run's map) ──
    // Keyed by the deployment hash the clone recorded — never by "whatever
    // deployment the project has now".
    let deployment_hash = mapping.deployment_hash.clone();
    let (managed, market, agent) = (
        crate::db::managed_usage::fetch_by_hash(&pg_pool, &deployment_hash)
            .await
            .ok()
            .flatten(),
        crate::db::marketplace_billing::find_by_deployment_hash(&pg_pool, &deployment_hash)
            .await
            .ok()
            .flatten(),
        crate::db::agent::fetch_by_deployment_hash(&pg_pool, &deployment_hash)
            .await
            .ok()
            .flatten(),
    );

    let records_json = || {
        json!({
            "server_id": server.id,
            "project_id": server.project_id,
            "deployment_hash": deployment_hash,
            "agent_id": agent.as_ref().map(|a| a.id),
        })
    };
    let billing_json =
        |managed: Option<&crate::db::managed_usage::ManagedUsage>,
         market: Option<&crate::db::marketplace_billing::AuthorizationRow>| {
            json!({
                "managed_usage_status": managed.map(|m| m.status.clone()),
                "managed_usage_server_id": managed.and_then(|m| m.server_id),
                "marketplace_authorization_id": market.map(|a| a.authorization_id.clone()),
                "marketplace_server_deleted_at": market.map(|a| a.server_deleted_at),
            })
        };

    if dry_run {
        audit(
            &user.id,
            provider_server_id,
            true,
            "dry_run",
            &correlation_id,
        );
        return HttpResponse::Ok().json(json!({
            "dry_run": true,
            "provider_server_id": provider_server_id,
            "correlation_id": correlation_id,
            "would_delete": {
                "hetzner_server_id": provider_server_id,
                "hetzner_firewall_id": mapping.provider_firewall_id,
                "records": records_json(),
                "billing": billing_json(managed.as_ref(), market.as_ref()),
            },
        }));
    }

    // ── claim the mapping: one delete at a time ──
    let claimed =
        match crate::db::clone_server_map::claim_for_delete(&pg_pool, provider_server_id).await {
            Ok(claimed) => claimed,
            Err(err) => {
                tracing::error!(%err, correlation_id, "claim failed");
                audit(
                    &user.id,
                    provider_server_id,
                    false,
                    "error",
                    &correlation_id,
                );
                return cleanup_failed(&correlation_id);
            }
        };
    if claimed.is_none() {
        // The claim is held: a concurrent delete is running (or crashed less
        // than a lease ago). The mapping still existing is what makes this a
        // 409 rather than the 404 of an already-finished delete.
        audit(
            &user.id,
            provider_server_id,
            false,
            "in_progress",
            &correlation_id,
        );
        return HttpResponse::Conflict().json(json!({
            "error": "A delete is already in progress for this server",
            "correlation_id": correlation_id,
        }));
    }

    // ── provider first: records may only go once the VM is gone ──
    let htz = HetznerConfig::from_env();
    let Some(token) = htz.token.as_deref().filter(|t| !t.trim().is_empty()) else {
        tracing::error!(
            correlation_id,
            "provider is not configured (no token in env)"
        );
        release_claim(&pg_pool, provider_server_id).await;
        audit(
            &user.id,
            provider_server_id,
            false,
            "provider_error",
            &correlation_id,
        );
        return provider_error(&correlation_id);
    };
    let client = match HetznerCloudClient::new(htz.base_url.clone()) {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(%err, correlation_id, "provider client init failed");
            release_claim(&pg_pool, provider_server_id).await;
            audit(
                &user.id,
                provider_server_id,
                false,
                "provider_error",
                &correlation_id,
            );
            return provider_error(&correlation_id);
        }
    };

    // ── F7: the provider-side identity must match the mapping ──
    // The labels the clone set at clone time pin the VM to this mapping, so a
    // wrong or reused provider id can never delete somebody else's server.
    let mut server_already_gone = false;
    match client.fetch_server_labels(token, provider_server_id).await {
        Ok(None) => {
            // F7b: a 404 means "already gone" only when the token actually
            // works — a revoked or rotated token answers 404 for every id and
            // would make a live VM look deletable. Prove access first; if the
            // token is broken, stop with the records untouched.
            if let Err(err) = client.verify_access(token).await {
                tracing::error!(
                    %err,
                    correlation_id,
                    provider_server_id,
                    "provider answered 404 for the server but the token check failed — \
                     refusing to treat the VM as gone"
                );
                release_claim(&pg_pool, provider_server_id).await;
                audit(
                    &user.id,
                    provider_server_id,
                    false,
                    "provider_error",
                    &correlation_id,
                );
                return provider_error(&correlation_id);
            }
            server_already_gone = true;
        }
        Ok(Some(labels)) => {
            let hash_matches =
                labels.get("deployment_hash").map(String::as_str) == Some(deployment_hash.as_str());
            let row_matches = labels.get("stacker_server_id").map(String::as_str)
                == Some(mapping.server_id.to_string().as_str());
            if !(hash_matches && row_matches) {
                tracing::error!(
                    correlation_id,
                    provider_server_id,
                    ?labels,
                    "provider identity does not match the mapping — refusing to delete"
                );
                release_claim(&pg_pool, provider_server_id).await;
                audit(
                    &user.id,
                    provider_server_id,
                    false,
                    "identity_mismatch",
                    &correlation_id,
                );
                return not_found();
            }
        }
        Err(err) => {
            tracing::error!(%err, correlation_id, "provider identity lookup failed");
            release_claim(&pg_pool, provider_server_id).await;
            audit(
                &user.id,
                provider_server_id,
                false,
                "provider_error",
                &correlation_id,
            );
            return provider_error(&correlation_id);
        }
    }

    let mut server_deleted = false;
    if !server_already_gone {
        match client.delete_server(token, provider_server_id).await {
            Ok(HetznerDeleteOutcome::Deleted) => server_deleted = true,
            Ok(HetznerDeleteOutcome::AlreadyGone) => server_already_gone = true,
            Err(err) => {
                // Stop before touching any record: the VM may still exist, and
                // records deleted now would point at a live billing server.
                tracing::error!(%err, correlation_id, provider_server_id, "provider delete failed");
                release_claim(&pg_pool, provider_server_id).await;
                audit(
                    &user.id,
                    provider_server_id,
                    false,
                    "provider_error",
                    &correlation_id,
                );
                return provider_error(&correlation_id);
            }
        }
    }

    // The firewall is a leftover, not a stop: the server is gone (or was
    // already gone), so billing and record cleanup must run to the end either
    // way. The leftover is reported in the response and in the log.
    let mut firewall_deleted = false;
    let mut firewall_already_gone = false;
    let mut firewall_delete_failed = false;
    if let Some(firewall_id) = mapping.provider_firewall_id {
        match client.delete_firewall(token, firewall_id).await {
            Ok(HetznerDeleteOutcome::Deleted) => firewall_deleted = true,
            Ok(HetznerDeleteOutcome::AlreadyGone) => firewall_already_gone = true,
            Err(err) => {
                firewall_delete_failed = true;
                tracing::error!(
                    %err,
                    correlation_id,
                    provider_server_id,
                    firewall_id,
                    "firewall delete failed — leftover reported, continuing with the cleanup"
                );
            }
        }
    }

    // ── billing and records: hard steps first, then the unbilled cleanup ──
    // Every step that could orphan a billed resource must succeed before the
    // server row goes; on failure the mapping and the rows stay for a retry.
    if let Err(err) = crate::db::managed_usage::stop(&pg_pool, &deployment_hash).await {
        tracing::error!(%err, correlation_id, deployment_hash, "managed_usage stop failed");
        release_claim(&pg_pool, provider_server_id).await;
        audit(
            &user.id,
            provider_server_id,
            false,
            "cleanup_failed",
            &correlation_id,
        );
        return cleanup_failed(&correlation_id);
    }
    if let Err(err) =
        crate::db::managed_usage::close(&pg_pool, &deployment_hash, "server_deleted").await
    {
        tracing::error!(%err, correlation_id, deployment_hash, "managed_usage close failed");
        release_claim(&pg_pool, provider_server_id).await;
        audit(
            &user.id,
            provider_server_id,
            false,
            "cleanup_failed",
            &correlation_id,
        );
        return cleanup_failed(&correlation_id);
    }
    if let Err(err) = crate::routes::server::delete::stop_marketplace_billing(
        pg_pool.get_ref(),
        user_service.get_ref(),
        &deployment_hash,
    )
    .await
    {
        tracing::error!(%err, correlation_id, deployment_hash, "marketplace billing cleanup failed");
        release_claim(&pg_pool, provider_server_id).await;
        audit(
            &user.id,
            provider_server_id,
            false,
            "cleanup_failed",
            &correlation_id,
        );
        return cleanup_failed(&correlation_id);
    }

    crate::routes::server::delete::cleanup_unbilled_records(
        pg_pool.get_ref(),
        vault_client.get_ref(),
        &user.id,
        &server,
        Some(&deployment_hash),
    )
    .await;

    match crate::db::server::delete(&pg_pool, server.id, &user.id).await {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            // The mapping row goes (FK cascade) only with the server row —
            // both stay, so the retry can finish.
            release_claim(&pg_pool, provider_server_id).await;
            audit(
                &user.id,
                provider_server_id,
                false,
                "cleanup_failed",
                &correlation_id,
            );
            return cleanup_failed(&correlation_id);
        }
    }

    let (managed, market) = (
        crate::db::managed_usage::fetch_by_hash(&pg_pool, &deployment_hash)
            .await
            .ok()
            .flatten(),
        crate::db::marketplace_billing::find_by_deployment_hash(&pg_pool, &deployment_hash)
            .await
            .ok()
            .flatten(),
    );
    audit(
        &user.id,
        provider_server_id,
        false,
        if server_already_gone || firewall_already_gone {
            "deleted_already_gone"
        } else {
            "deleted"
        },
        &correlation_id,
    );

    HttpResponse::Ok().json(json!({
        "dry_run": false,
        "provider_server_id": provider_server_id,
        "correlation_id": correlation_id,
        "hetzner_server_deleted": server_deleted,
        "hetzner_server_already_gone": server_already_gone,
        "hetzner_firewall_id": mapping.provider_firewall_id,
        "firewall_deleted": firewall_deleted,
        "firewall_already_gone": firewall_already_gone,
        "firewall_delete_failed": firewall_delete_failed,
        "records": records_json(),
        "billing": billing_json(managed.as_ref(), market.as_ref()),
    }))
}
