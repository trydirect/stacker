use crate::{helpers, services};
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
    /// [`services::agent_registration::register`].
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

/// Generate a secure random agent token (86 characters)

#[tracing::instrument(name = "Register agent", skip_all)]
#[post("/register")]
pub async fn register_handler(
    payload: web::Json<RegisterAgentRequest>,
    agent_pool: web::Data<helpers::AgentPgPool>,
    vault_client: web::Data<helpers::VaultClient>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    // Service-to-service only. A registering agent has no credential yet — that
    // is what it is here to obtain — so the endpoint is granted to
    // `group_anonymous` in Casbin and authorised by the shared key instead, the
    // same arrangement `agent_audit_ingest_handler` uses. Its caller is the
    // Ansible statuspanel role, which runs on the controller and holds the key.
    //
    // `deployment_hash` alone is not sufficient authorisation: it is an
    // identifier, not a secret, and appears in the dashboard, in URLs and in
    // logs.
    crate::helpers::internal_key::require_internal_key(&req)?;

    // The registration itself is a service function: the clone's
    // `agent_bootstrap` background task calls it directly (no HTTP), this
    // handler is the HTTP shell around it.
    let input = services::agent_registration::RegistrationInput {
        deployment_hash: &payload.deployment_hash,
        agent_version: &payload.agent_version,
        capabilities: &payload.capabilities,
        system_info: &payload.system_info,
        user_id: payload.user_id.as_deref(),
        ip: req.peer_addr().map(|addr| addr.ip().to_string()),
    };

    let registration =
        services::agent_registration::register(agent_pool.as_ref(), vault_client.as_ref(), &input)
            .await
            .map_err(|err| {
                tracing::error!("Agent registration failed: {}", err);
                helpers::JsonResponse::<RegisterAgentResponse>::build().internal_server_error(err)
            })?;

    // Destructured for the struct shorthand below: writing `agent_token: ...`
    // reads to secret scanners as an assignment of a literal.
    let services::agent_registration::Registration {
        agent_id,
        agent_token,
        outcome,
    } = registration;

    let response = RegisterAgentResponseWrapper {
        data: RegisterAgentResponseData {
            item: RegisterAgentResponse {
                agent_id: agent_id.to_string(),
                agent_token,
                dashboard_version: "2.0.0".to_string(),
                supported_api_versions: vec!["1.0".to_string()],
            },
        },
    };

    Ok(match outcome {
        services::agent_registration::Outcome::Created => HttpResponse::Created().json(response),
        services::agent_registration::Outcome::ReRegistered => HttpResponse::Ok().json(response),
    })
}
