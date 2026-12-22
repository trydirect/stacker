//! Agent registration as a service function.
//!
//! The core of `POST /api/v1/agent/register` ([`crate::routes::agent::register`]),
//! usable without HTTP. Two callers: the HTTP handler (thin shell around this),
//! and the clone's `agent_bootstrap` background task, which registers the
//! freshly cloned box straight from the control plane — no request, no internal
//! key round-trip.
//!
//! The behaviour is the handler's, unchanged: a deployment hash is an
//! identifier, not a secret, so authorisation belongs to the caller (the
//! handler checks the internal key, the clone path is the control plane
//! itself). A repeated registration is idempotent and re-issues the token
//! through [`super::agent_token::issue`] like the handler did.

use crate::helpers::vault::VaultClient;
use crate::{db, models};
use sqlx::PgPool;
use uuid::Uuid;

/// What the caller knows about the agent being registered.
pub struct RegistrationInput<'a> {
    pub deployment_hash: &'a str,
    pub agent_version: &'a str,
    pub capabilities: &'a [String],
    pub system_info: &'a serde_json::Value,
    /// The owner's user id (the same id `deployment.user_id` holds). Used only
    /// to record the owner of a deployment Stacker has no row for; see
    /// [`link_unknown_deployment`].
    pub user_id: Option<&'a str>,
    /// Caller IP for the audit entry, when the registration came over HTTP.
    pub ip: Option<String>,
}

/// Whether this call created the agent or refreshed an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Created,
    ReRegistered,
}

/// The credentials the caller must hand to the agent.
///
/// The token is the only secret here; the caller must never log it (the
/// response to the agent carries it, logs and errors must not).
#[derive(Debug)]
pub struct Registration {
    pub agent_id: Uuid,
    pub agent_token: String,
    pub outcome: Outcome,
}

/// Register (or re-register) an agent for a deployment hash.
///
/// Idempotent: an agent that already exists for the hash keeps its row, gets
/// its metadata refreshed, and gets a fresh token. Order of the underlying
/// writes is [`super::agent_token::issue`]'s: database first, then Vault.
#[tracing::instrument(name = "Register agent (service)", skip_all, fields(deployment_hash = %input.deployment_hash))]
pub async fn register(
    pool: &PgPool,
    vault: &VaultClient,
    input: &RegistrationInput<'_>,
) -> Result<Registration, String> {
    link_unknown_deployment(pool, input.deployment_hash, input.user_id).await;

    if let Some(mut existing) = db::agent::fetch_by_deployment_hash(pool, input.deployment_hash)
        .await
        .map_err(|err| format!("failed to look up agent: {err}"))?
    {
        tracing::info!(
            "Agent already registered for deployment {}, re-registering",
            input.deployment_hash
        );

        // Refresh agent metadata for existing registrations.
        existing.capabilities = Some(serde_json::json!(input.capabilities));
        existing.version = Some(input.agent_version.to_string());
        existing.system_info = Some(input.system_info.clone());
        let existing = db::agent::update(pool, existing)
            .await
            .map_err(|err| format!("failed to update agent metadata: {err}"))?;

        let agent_token =
            super::agent_token::issue(pool, vault, existing.id, input.deployment_hash)
                .await
                .map_err(|err| format!("failed to issue agent token on re-registration: {err}"))?;

        return Ok(Registration {
            agent_id: existing.id,
            agent_token,
            outcome: Outcome::ReRegistered,
        });
    }

    let mut agent = models::Agent::new(input.deployment_hash.to_string());
    agent.capabilities = Some(serde_json::json!(input.capabilities));
    agent.version = Some(input.agent_version.to_string());
    agent.system_info = Some(input.system_info.clone());

    let saved_agent = db::agent::insert(pool, agent)
        .await
        .map_err(|err| format!("failed to save agent to DB: {err}"))?;

    let agent_token = super::agent_token::issue(pool, vault, saved_agent.id, input.deployment_hash)
        .await
        .map_err(|err| format!("failed to issue agent token on registration: {err}"))?;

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
    .with_ip(input.ip.clone().unwrap_or_default());

    if let Err(err) = db::agent::log_audit(pool, audit_log).await {
        tracing::warn!("Failed to log agent registration audit: {:?}", err);
    }

    tracing::info!(
        "Agent registered: {} for deployment: {}",
        saved_agent.id,
        input.deployment_hash
    );

    Ok(Registration {
        agent_id: saved_agent.id,
        agent_token,
        outcome: Outcome::Created,
    })
}

/// Record who owns a deployment Stacker has no row for.
///
/// A deployment provisioned outside Stacker has no row here. Installing the
/// agent on it registered an agent for a hash with no `deployment` row, so
/// nothing in Stacker said whose it was, and every ownership check on the agent
/// routes answered 404 - the dashboard said "Deployment not registered with the
/// agent yet" while the agent was online. The caller is trusted (internal key
/// or the control plane itself), so the owner it names is recorded here, the
/// way `command/create.rs` records the caller for `deploy_app`.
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

    // Plan numeric limits (plan-numeric-limits contract): this mint has no
    // user token - the caller is trusted (internal key or the control plane)
    // and RegistrationInput carries only a user id - so the plan cannot be
    // consulted and the check is skipped with a warning, the same rule as for
    // other token-less agent/JWT callers (src/services/plan_limits.rs).
    // TODO: enforce here once an internal caller can present plan limits.
    tracing::warn!(
        user_id = %user_id,
        deployment_hash = %deployment_hash,
        "plan limits not checked for agent-linked deployment: no user token"
    );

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
