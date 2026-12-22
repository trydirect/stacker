//! Plan numeric limits at deploy time (plan-numeric-limits contract,
//! tests/contracts/plan-numeric-limits.contract.json).
//!
//! The plan's deploy budget is checked against what the user already has
//! before a deploy mints rows: `deployments_left` (the User Service's ready
//! counter) must be positive, and Stacker's own count of the user's
//! `deployment` rows must be under `entitlements.deployment_limit` from the
//! `/plans/info` catalog.
//!
//! OUT OF SCOPE - no numeric source exists in the plan payload: "apps per
//! deployment" and "storage". TODO: enforce once the User Service reports
//! them numerically.

use crate::configuration::Settings;
use crate::connectors::user_service::UserServiceClient;
use crate::db;
use crate::helpers::JsonResponse;
use crate::models;

/// The counter the User Service computes for the plan.
const DEPLOYMENTS_LEFT: &str = "deployments_left";
/// The plan's deployment-record limit (the `/plans/info` entitlement).
const DEPLOYMENT_LIMIT: &str = "deployment_limit";

#[derive(Debug)]
pub enum PlanLimitError {
    /// The plan's deployment budget is used up; carries the exceeded limit
    /// codes (see the constants above).
    LimitExceeded { codes: Vec<&'static str> },
    /// The User Service could not be consulted. Refuse closed - an outage
    /// must not open minting to everyone (same as require_team_plan).
    PlanUnavailable(String),
    /// Stacker's own bookkeeping failed while counting consumption.
    Internal(String),
}

impl std::fmt::Display for PlanLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitExceeded { codes } => {
                write!(f, "limit_exceeded: {}", codes.join(", "))
            }
            Self::PlanUnavailable(reason) => {
                write!(f, "plan_check_unavailable: {}", reason)
            }
            Self::Internal(reason) => {
                write!(f, "plan check failed: {}", reason)
            }
        }
    }
}

impl std::error::Error for PlanLimitError {}

/// Map a gate refusal onto the HTTP error deploy routes return: 403 with the
/// exceeded limit codes, 503 when the plan could not be consulted (fail
/// closed), 500 for Stacker's own failures.
pub fn map_plan_limit_error(err: PlanLimitError) -> actix_web::Error {
    match err {
        PlanLimitError::LimitExceeded { codes } => {
            JsonResponse::<()>::build().forbidden(format!("limit_exceeded: {}", codes.join(", ")))
        }
        PlanLimitError::PlanUnavailable(reason) => {
            tracing::warn!("Plan check failed: {}", reason);
            actix_web::error::ErrorServiceUnavailable(
                JsonResponse::<()>::build()
                    .set_msg("plan_check_unavailable")
                    .to_string(),
            )
        }
        PlanLimitError::Internal(reason) => {
            tracing::error!("Plan limit check failed: {}", reason);
            JsonResponse::<()>::build().internal_server_error("Internal Server Error")
        }
    }
}

/// Refuse when the plan's deployment budget is used up: `deployments_left` is
/// 0 or less, or the user's live deployment rows have reached
/// `deployment_limit`. Call before creating deployment/server rows.
///
/// A caller without a user token (agent/JWT/internal paths) cannot be
/// checked; those skip with a warning.
pub async fn ensure_deployment_allowed(
    pg_pool: &sqlx::PgPool,
    settings: &Settings,
    user: &models::User,
) -> Result<(), PlanLimitError> {
    let Some(token) = user.access_token.as_deref() else {
        tracing::warn!(
            user_id = %user.id,
            "plan limits not checked: the caller carries no user token"
        );
        return Ok(());
    };

    let client = UserServiceClient::new_public(&settings.user_service_url);
    let me = client
        .get_me_plan_response(token)
        .await
        .map_err(|err| PlanLimitError::PlanUnavailable(err.to_string()))?;
    let deployments_left = me.user.numeric_deployments_left();
    let plan_code = me.user.plan.code.as_deref().unwrap_or_default();
    let deployment_limit = client
        .get_plan_deployment_limit(plan_code)
        .await
        .map_err(|err| PlanLimitError::PlanUnavailable(err.to_string()))?;

    let mut codes: Vec<&'static str> = Vec::new();
    if let Some(left) = deployments_left {
        if left <= 0 {
            codes.push(DEPLOYMENTS_LEFT);
        }
    }
    if let Some(max) = deployment_limit {
        let used = db::deployment::count_by_user(pg_pool, &user.id)
            .await
            .map_err(PlanLimitError::Internal)?;
        if used >= max {
            codes.push(DEPLOYMENT_LIMIT);
        }
    }

    if codes.is_empty() {
        Ok(())
    } else {
        Err(PlanLimitError::LimitExceeded { codes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_caller_without_a_user_token_is_not_refused() {
        let user = models::User {
            id: "agent-user".to_string(),
            first_name: String::new(),
            last_name: String::new(),
            email: "agent@example.com".to_string(),
            role: "group_agent".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            access_token: None,
        };
        // No pool and no reachable User Service: the check must skip before
        // touching either (agent/JWT/internal callers).
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/nowhere")
            .expect("lazy pool");
        assert!(
            ensure_deployment_allowed(&pool, &Settings::default(), &user)
                .await
                .is_ok()
        );
    }
}
