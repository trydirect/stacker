//! Disclosing a deployment's status panel password to its owner (C5).
//!
//! After tfa#179 a marketplace clone's panel password exists only in the
//! clone's `.env` and in Vault (`…/{deployment_hash}/panel_password`), and
//! the user has nowhere to read it — while logging into the panel needs it.
//! This is the disclosure: the OWNER of a deployment reads it back, on
//! demand.
//!
//! Rules this endpoint holds to:
//! - **owner only** — `authorize_deployment_access` with no agent branch, and
//!   a foreign hash answers 404 so the response cannot confirm that another
//!   tenant's deployment exists;
//! - **no cache** — a fresh Vault read per request, `Cache-Control: no-store`
//!   and `Pragma: no-cache` on the response;
//! - **the value goes nowhere else** — not into logs (`skip_all` on every
//!   function that touches it), not into error bodies, not into the audit
//!   rows; the audit records the FACT of a disclosure or a refused attempt.
//!
//! Not for the agent-bootstrap clones (stacker#441): those are preview VMs
//! whose deployments belong to the previews account and mint the password on
//! the box. This serves marketplace clones, whose password Vault holds.

use crate::db;
use crate::helpers::{AgentPgPool, VaultClient};
use crate::models;
use actix_web::{get, http::header, web, HttpRequest, HttpResponse, Responder, Result};
use serde::Serialize;
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Debug, Serialize)]
pub struct PanelPasswordResponse {
    pub password: String,
}

/// `GET /api/v1/agent/panel-password/{deployment_hash}`
///
/// The owner reads the panel password of their deployment. Every outcome is
/// audited (see [`audit_outcome`]); the value itself never leaves the
/// response body.
#[tracing::instrument(name = "Show panel password", skip_all)]
#[get("/panel-password/{deployment_hash}")]
pub async fn panel_password_handler(
    path: web::Path<String>,
    pg_pool: web::Data<PgPool>,
    agent_pool: web::Data<AgentPgPool>,
    vault_client: web::Data<VaultClient>,
    settings: web::Data<crate::configuration::Settings>,
    caller_user: Option<web::ReqData<Arc<models::User>>>,
    req: HttpRequest,
) -> Result<impl Responder> {
    let deployment_hash = path.into_inner();
    // The real client, not the socket: behind nginx/Cloudflare the peer is
    // the proxy. realip_remote_addr() reads Forwarded / X-Forwarded-For /
    // X-Real-IP, falling back to the peer for a direct connection.
    let ip = {
        let connection = req.connection_info();
        connection
            .realip_remote_addr()
            .map(str::to_string)
            .or_else(|| connection.peer_addr().map(|addr| addr.to_string()))
            .unwrap_or_default()
    };
    let user_id = caller_user.as_deref().map(|user| user.id.clone());

    // Owner only: `None` for the agent branch (an agent must not read its
    // panel's password through the API), and a foreign hash is a 404 like
    // every other deployment-scoped route - a distinguishable answer would
    // confirm that some other tenant's deployment exists.
    if let Err(error) = crate::routes::agent::guard::authorize_deployment_access(
        pg_pool.get_ref(),
        settings.get_ref(),
        &deployment_hash,
        None,
        caller_user.as_deref(),
    )
    .await
    {
        // A refused attempt is a security event: WHO tried, WHICH hash, from
        // where («кто, какой хэш, IP»). The row's deployment_hash column
        // stays empty - it must not link to another tenant's deployment
        // record - so the requested hash travels in details instead.
        audit_outcome(
            agent_pool.get_ref(),
            None,
            "panel_password_denied",
            "failure",
            serde_json::json!({
                "user_id": user_id,
                "deployment_hash": deployment_hash,
                "reason": "not_owner_or_missing_deployment",
            }),
            ip,
        )
        .await;
        return Err(error);
    }

    match vault_client.fetch_panel_password(&deployment_hash).await {
        Ok(Some(password)) => {
            audit_outcome(
                agent_pool.get_ref(),
                Some(&deployment_hash),
                "panel_password_disclosed",
                "success",
                serde_json::json!({ "user_id": user_id }),
                ip,
            )
            .await;
            Ok(HttpResponse::Ok()
                .insert_header((header::CACHE_CONTROL, "no-store"))
                .insert_header((header::PRAGMA, "no-cache"))
                .json(PanelPasswordResponse { password }))
        }
        Ok(None) => {
            audit_outcome(
                agent_pool.get_ref(),
                Some(&deployment_hash),
                "panel_password_unavailable",
                "failure",
                serde_json::json!({ "user_id": user_id, "reason": "not_in_vault" }),
                ip,
            )
            .await;
            Err(crate::helpers::JsonResponse::<String>::not_found(
                "No panel password is stored for this deployment",
            ))
        }
        Err(_err) => {
            // The error is deliberately not forwarded: it is a server-side
            // condition, and the owner gains nothing from its detail.
            audit_outcome(
                agent_pool.get_ref(),
                Some(&deployment_hash),
                "panel_password_unavailable",
                "failure",
                serde_json::json!({ "user_id": user_id, "reason": "vault_error" }),
                ip,
            )
            .await;
            Err(
                crate::helpers::JsonResponse::<String>::internal_server_error(
                    "The panel password could not be read",
                ),
            )
        }
    }
}

/// Record the fact of a disclosure or a refused attempt. Best effort — a
/// failed audit must not fail the request — and never carries the value.
async fn audit_outcome(
    agent_pool: &AgentPgPool,
    deployment_hash: Option<&str>,
    action: &str,
    status: &str,
    details: serde_json::Value,
    ip: String,
) {
    let audit_log = models::AuditLog::new(
        None,
        deployment_hash.map(str::to_string),
        action.to_string(),
        Some(status.to_string()),
    )
    .with_details(details)
    .with_ip(ip);
    if let Err(err) = db::agent::log_audit(agent_pool.as_ref(), audit_log).await {
        tracing::warn!("Failed to log the panel password audit event: {}", err);
    }
}
