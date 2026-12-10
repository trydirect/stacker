//! Agent registration — the shared core behind the HTTP endpoint and the
//! clone bootstrap.
//!
//! `POST /api/v1/agent/register` is service-to-service (the Ansible statuspanel
//! role holds the internal key). The clone bootstrap (`deploy/clone`) registers
//! the agent of a freshly cloned VM itself — there is no HTTP hop and no
//! internal key involved — so the logic lives here and the endpoint is a thin
//! authorised wrapper around [`register_agent`].
//!
//! Everything that decides *what an agent is* — the idempotent re-register
//! path, the token issue (digest to Postgres, value to Vault), linking an
//! unknown deployment to its owner, the audit record — happens in this module,
//! so the two callers cannot drift apart.

use crate::helpers::vault::VaultClient;
use crate::{db, models};
use sqlx::PgPool;
use uuid::Uuid;

/// What the caller knows about the agent being registered.
pub struct RegistrationInput<'a> {
    pub deployment_hash: &'a str,
    pub capabilities: Vec<String>,
    pub system_info: serde_json::Value,
    pub agent_version: &'a str,
    /// The owner's user id, used only to record who owns a deployment Stacker
    /// has no row for (see [`link_unknown_deployment`]).
    pub user_id: Option<&'a str>,
}

/// What registration produced: the agent's identity and its freshly minted
/// bearer token.
///
/// The token is a secret. Callers may hand it to the agent being registered
/// (the HTTP response, the `.env` write on a clone) and must never log it or
/// put it in an error.
pub struct RegisteredAgent {
    pub agent_id: Uuid,
    pub agent_token: String,
    /// Whether this call created the agent (`201`) or re-registered an
    /// existing one (`200`) — the endpoint's status code depends on it.
    pub created: bool,
}

/// Register (or re-register) an agent for `deployment_hash`.
///
/// Idempotent: a deployment that already has an agent gets its metadata
/// refreshed and a **new** token — the old token is not read back, because
/// verification compares against the digest in Postgres and the previous
/// read-or-regenerate recovered nothing while rotating a healthy agent's
/// credential on any Vault error.
///
/// Errors are plain strings meant for logs and `500`s: they never carry the
/// token.
#[tracing::instrument(name = "Register agent (service)", skip_all, fields(deployment_hash = %input.deployment_hash))]
pub async fn register_agent(
    pool: &PgPool,
    vault: &VaultClient,
    input: &RegistrationInput<'_>,
    source_ip: Option<String>,
) -> Result<RegisteredAgent, String> {
    link_unknown_deployment(pool, input.deployment_hash, input.user_id).await;

    // 1. Already registered? Refresh metadata and re-issue the token.
    let existing_agent = db::agent::fetch_by_deployment_hash(pool, input.deployment_hash).await?;

    if let Some(mut existing) = existing_agent {
        tracing::info!(
            "Agent already registered for deployment {}, returning existing",
            input.deployment_hash
        );

        existing.capabilities = Some(serde_json::json!(input.capabilities));
        existing.version = Some(input.agent_version.to_string());
        existing.system_info = Some(input.system_info.clone());
        let existing = db::agent::update(pool, existing)
            .await
            .map_err(|err| format!("Failed to update agent metadata: {err}"))?;

        let agent_token =
            crate::services::agent_token::issue(pool, vault, existing.id, input.deployment_hash)
                .await
                .map_err(|err| format!("Failed to issue agent token on re-registration: {err}"))?;

        return Ok(RegisteredAgent {
            agent_id: existing.id,
            agent_token,
            created: false,
        });
    }

    // 2. First registration for this deployment.
    let mut agent = models::Agent::new(input.deployment_hash.to_string());
    agent.capabilities = Some(serde_json::json!(input.capabilities));
    agent.version = Some(input.agent_version.to_string());
    agent.system_info = Some(input.system_info.clone());

    // 3. Insert to DB first (source of truth), then issue the token: digest to
    //    Postgres, value to Vault, both awaited (see `services::agent_token`).
    let saved_agent = db::agent::insert(pool, agent)
        .await
        .map_err(|err| format!("Failed to save agent to DB: {err}"))?;

    let agent_token =
        crate::services::agent_token::issue(pool, vault, saved_agent.id, input.deployment_hash)
            .await
            .map_err(|err| format!("Failed to issue agent token on registration: {err}"))?;

    let audit_log = models::AuditLog::new(
        Some(saved_agent.id),
        Some(input.deployment_hash.to_string()),
        "agent.registered".to_string(),
        Some("success".to_string()),
    )
    .with_details(serde_json::json!({
        "version": input.agent_version,
        "capabilities": input.capabilities,
    }))
    .with_ip(source_ip.unwrap_or_default());

    if let Err(err) = db::agent::log_audit(pool, audit_log).await {
        tracing::warn!("Failed to log agent registration audit: {:?}", err);
    }

    tracing::info!(
        "Agent registered: {} for deployment: {}",
        saved_agent.id,
        input.deployment_hash
    );

    Ok(RegisteredAgent {
        agent_id: saved_agent.id,
        agent_token,
        created: true,
    })
}

/// Record who owns a deployment Stacker has no row for.
///
/// A deployment provisioned outside Stacker has no row here. Installing the
/// agent on it registered an agent for a hash with no `deployment` row, so
/// nothing in Stacker said whose it was, and every ownership check on the
/// agent routes answered 404 - the dashboard said "Deployment not registered
/// with the agent yet" while the agent was online. The caller is trusted (the
/// HTTP path holds the internal key; the clone path runs in-process), so the
/// owner it names is recorded here, the way `command/create.rs` records the
/// caller for `deploy_app`.
///
/// A known deployment is never touched, so its owner cannot be changed this
/// way. Failures are logged, not returned: the agent must still register.
async fn link_unknown_deployment(
    pool: &sqlx::PgPool,
    deployment_hash: &str,
    user_id: Option<&str>,
) {
    let Some(user_id) = user_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };

    match db::deployment::fetch_by_deployment_hash(pool, deployment_hash).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(err) => {
            tracing::error!(
                "Agent registration: could not look up deployment {}: {}",
                deployment_hash,
                err
            );
            return;
        }
    }

    let metadata = serde_json::json!({
        "auto_created": true,
        "source": "agent_register",
        "deployment_hash": deployment_hash,
    });
    let project = models::Project::new(
        user_id.to_string(),
        format!(
            "deployment-{}",
            deployment_hash.chars().take(8).collect::<String>()
        ),
        metadata.clone(),
        serde_json::json!({}),
    );
    let project = match db::project::insert(pool, project).await {
        Ok(project) => project,
        Err(err) => {
            tracing::error!(
                "Agent registration: could not create project for {}: {}",
                deployment_hash,
                err
            );
            return;
        }
    };

    let deployment = models::Deployment::new(
        project.id,
        Some(user_id.to_string()),
        deployment_hash.to_string(),
        "completed".to_string(),
        "runc".to_string(),
        metadata,
    );
    if let Err(err) = db::deployment::insert(pool, deployment).await {
        // Most likely a concurrent registration linked it first (the hash is
        // unique); drop the project this attempt created for nothing.
        tracing::warn!(
            "Agent registration: could not create deployment for {}: {}",
            deployment_hash,
            err
        );
        if let Err(err) = db::project::delete(pool, project.id, user_id).await {
            tracing::error!(
                "Agent registration: could not remove unused project {}: {}",
                project.id,
                err
            );
        }
    }
}
