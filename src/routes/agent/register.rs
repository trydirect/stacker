use crate::helpers::AgentPgPool;
use actix_web::{post, web, HttpRequest, HttpResponse, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct RegisterAgentRequest {
    pub deployment_hash: String,
    #[allow(dead_code)]
    pub public_key: Option<String>,
    pub capabilities: Vec<String>,
    pub system_info: serde_json::Value,
    pub agent_version: String,
    /// The owner's user id (the same id `deployment.user_id` holds), sent by the
    /// registering service. Used only to record the owner of a deployment
    /// Stacker has no row for; see
    /// [`services::agent_registration::register_agent`].
    #[serde(default)]
    pub user_id: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct RegisterAgentResponse {
    pub agent_id: String,
    pub agent_token: String,
    pub dashboard_version: String,
    pub supported_api_versions: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RegisterAgentResponseWrapper {
    pub data: RegisterAgentResponseData,
}

#[derive(Debug, Serialize)]
pub struct RegisterAgentResponseData {
    pub item: RegisterAgentResponse,
}

/// Register (or re-register) an agent over HTTP.
///
/// Service-to-service only. A registering agent has no credential yet — that
/// is what it is here to obtain — so the endpoint is granted to
/// `group_anonymous` in Casbin and authorised by the shared key instead, the
/// same arrangement `agent_audit_ingest_handler` uses. Its caller is the
/// Ansible statuspanel role, which runs on the controller and holds the key.
///
/// `deployment_hash` alone is not sufficient authorisation: it is an
/// identifier, not a secret, and appears in the dashboard, in URLs and in
/// logs.
///
/// The registration itself lives in
/// [`services::agent_registration::register_agent`] and is shared with the
/// clone bootstrap, which registers an agent in-process (no HTTP, no internal
/// key). This handler adds only the key check and the HTTP shapes.
#[tracing::instrument(name = "Register agent", skip_all)]
#[post("/register")]
pub async fn register_handler(
    payload: web::Json<RegisterAgentRequest>,
    agent_pool: web::Data<AgentPgPool>,
    vault_client: web::Data<crate::helpers::VaultClient>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    crate::helpers::internal_key::require_internal_key(&req)?;

    let input = crate::services::agent_registration::RegistrationInput {
        deployment_hash: &payload.deployment_hash,
        capabilities: payload.capabilities.clone(),
        system_info: payload.system_info.clone(),
        agent_version: &payload.agent_version,
        user_id: payload.user_id.as_deref(),
    };

    let registered = crate::services::agent_registration::register_agent(
        agent_pool.as_ref(),
        vault_client.as_ref(),
        &input,
        req.peer_addr().map(|addr| addr.ip().to_string()),
    )
    .await
    .map_err(|err| {
        tracing::error!("Failed to register agent: {}", err);
        crate::helpers::JsonResponse::<RegisterAgentResponse>::build().internal_server_error(err)
    })?;

    let response = RegisterAgentResponseWrapper {
        data: RegisterAgentResponseData {
            item: RegisterAgentResponse {
                agent_id: registered.agent_id.to_string(),
                // A field move, not a literal: the value goes to the agent
                // that just registered and is never logged.
                agent_token: registered.agent_token, // pragma: allowlist secret
                dashboard_version: "2.0.0".to_string(),
                supported_api_versions: vec!["1.0".to_string()],
            },
        },
    };

    if registered.created {
        Ok(HttpResponse::Created().json(response))
    } else {
        Ok(HttpResponse::Ok().json(response))
    }
}
