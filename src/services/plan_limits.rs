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
    /// The User Service could not be consulted while enforcement is on.
    PlanUnavailable(String),
    /// A customer deployment route did not receive a user token to check.
    MissingUserToken,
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
            Self::MissingUserToken => write!(f, "plan_check_unavailable: user token required"),
            Self::Internal(reason) => {
                write!(f, "plan check failed: {}", reason)
            }
        }
    }
}

impl std::error::Error for PlanLimitError {}

fn handle_plan_unavailable(
    settings: &Settings,
    user_id: &str,
    error: impl std::fmt::Display,
) -> Result<(), PlanLimitError> {
    if settings.plan_limits_enforce {
        Err(PlanLimitError::PlanUnavailable(error.to_string()))
    } else {
        tracing::warn!(user_id, error = %error, "plan limit check unavailable; deployment allowed in log-only mode");
        Ok(())
    }
}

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
        PlanLimitError::MissingUserToken => {
            JsonResponse::<()>::build().unauthorized("user token required for plan check")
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
/// Internal callers without a user token cannot be checked and skip with a
/// warning. Customer-facing routes must use `ensure_customer_deployment_allowed`.
async fn ensure_deployment_allowed(
    pg_pool: &sqlx::PgPool,
    settings: &Settings,
    user: &models::User,
) -> Result<(), PlanLimitError> {
    let Some(token) = user.access_token.as_deref() else {
        if settings.plan_limits_enforce {
            return Err(PlanLimitError::MissingUserToken);
        }
        tracing::warn!(
            user_id = %user.id,
            "plan limit check unavailable: trusted internal caller has no user token; deployment allowed in log-only mode"
        );
        return Ok(());
    };

    let client = UserServiceClient::new_public(&settings.user_service_url);
    let me = client
        .get_me_plan_response(token)
        .await
        .map_err(|err| PlanLimitError::PlanUnavailable(err.to_string()));
    let me = match me {
        Ok(me) => me,
        Err(err) => {
            handle_plan_unavailable(settings, &user.id, err)?;
            return Ok(());
        }
    };
    let deployments_left = me.user.numeric_deployments_left();
    let plan_code = me.user.plan.code.as_deref().unwrap_or_default();
    let deployment_limit = client.get_plan_deployment_limit(plan_code).await;
    let deployment_limit = match deployment_limit {
        Ok(limit) => limit,
        Err(err) => {
            handle_plan_unavailable(settings, &user.id, err)?;
            return Ok(());
        }
    };

    let mut codes: Vec<&'static str> = Vec::new();
    if let Some(left) = deployments_left {
        if left <= 0 {
            codes.push(DEPLOYMENTS_LEFT);
        }
    }
    let deployment_count = if deployment_limit.is_some() {
        Some(
            db::deployment::count_by_user(pg_pool, &user.id)
                .await
                .map_err(PlanLimitError::Internal)?,
        )
    } else {
        None
    };
    if let (Some(max), Some(used)) = (deployment_limit, deployment_count) {
        if used >= max {
            codes.push(DEPLOYMENT_LIMIT);
        }
    }

    if codes.is_empty() {
        Ok(())
    } else if !settings.plan_limits_enforce {
        tracing::warn!(
            user_id = %user.id,
            limits = ?codes,
            deployments_left = ?deployments_left,
            deployment_count = ?deployment_count,
            deployment_limit = ?deployment_limit,
            "plan limit would be exceeded; deployment allowed in log-only mode"
        );
        Ok(())
    } else {
        Err(PlanLimitError::LimitExceeded { codes })
    }
}

/// Customer-facing deployment routes must have a user token so the plan check
/// cannot silently be skipped when a service credential authenticates the
/// request. Internal agent registration uses its separate trusted path.
pub async fn ensure_customer_deployment_allowed(
    pg_pool: &sqlx::PgPool,
    settings: &Settings,
    user: &models::User,
) -> Result<(), PlanLimitError> {
    if user.access_token.is_none() {
        return Err(PlanLimitError::MissingUserToken);
    }
    ensure_deployment_allowed(pg_pool, settings, user).await
}

/// Trusted GitHub webhook redeploys have a verified service event and owner
/// ID, but no User Service session token. Allow them only in log-only mode;
/// enforcement mode fails closed because the owner's plan cannot be read.
pub async fn ensure_webhook_deployment_allowed(
    pg_pool: &sqlx::PgPool,
    settings: &Settings,
    user: &models::User,
) -> Result<(), PlanLimitError> {
    ensure_deployment_allowed(pg_pool, settings, user).await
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
            suspended: false,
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

    #[tokio::test]
    async fn customer_deployment_requires_a_user_token() {
        let user = models::User {
            id: "customer-user".to_string(),
            first_name: String::new(),
            last_name: String::new(),
            email: "customer@example.com".to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            suspended: false,
            access_token: None,
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/nowhere")
            .expect("lazy pool");
        let result = ensure_customer_deployment_allowed(&pool, &Settings::default(), &user).await;
        assert!(matches!(result, Err(PlanLimitError::MissingUserToken)));
    }

    #[tokio::test]
    async fn trusted_webhook_without_token_is_refused_when_enforcement_is_on() {
        let user = models::User {
            id: "webhook-owner".to_string(),
            first_name: String::new(),
            last_name: String::new(),
            email: String::new(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: false,
            suspended: false,
            access_token: None,
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/nowhere")
            .expect("lazy pool");
        let mut settings = Settings::default();
        settings.plan_limits_enforce = true;

        assert!(matches!(
            ensure_webhook_deployment_allowed(&pool, &settings, &user).await,
            Err(PlanLimitError::MissingUserToken)
        ));
    }

    #[test]
    fn user_service_outage_is_allowed_in_log_only_mode() {
        assert!(handle_plan_unavailable(&Settings::default(), "customer-user", "offline").is_ok());
    }

    #[test]
    fn user_service_outage_is_refused_when_enforcement_is_on() {
        let mut settings = Settings::default();
        settings.plan_limits_enforce = true;
        assert!(matches!(
            handle_plan_unavailable(&settings, "customer-user", "offline"),
            Err(PlanLimitError::PlanUnavailable(_))
        ));
    }
}
