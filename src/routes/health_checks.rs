use crate::health::{HealthCheckResponse, HealthChecker, HealthMetrics};
use crate::helpers::metrics_token::metrics_authorized;
use actix_web::{get, web, HttpRequest, HttpResponse};
use std::sync::Arc;

/// `/health_check` is unauthenticated: expose the overall status and nothing else.
/// Component details and messages carry internal hosts, URLs and credentials.
fn public_body(health: &HealthCheckResponse) -> serde_json::Value {
    serde_json::json!({ "status": health.status })
}

#[get("")]
pub async fn health_check(checker: web::Data<Arc<HealthChecker>>) -> HttpResponse {
    let health_response = checker.check_all().await;

    for (name, component) in &health_response.components {
        if let Some(message) = &component.message {
            tracing::warn!(component = %name, status = ?component.status, "Health check: {}", message);
        }
    }

    let body = public_body(&health_response);
    if health_response.is_operational() {
        HttpResponse::Ok().json(body)
    } else {
        HttpResponse::ServiceUnavailable().json(body)
    }
}

#[get("/metrics")]
pub async fn health_metrics(
    req: HttpRequest,
    metrics: web::Data<Arc<HealthMetrics>>,
) -> HttpResponse {
    if !metrics_authorized(&req) {
        return HttpResponse::Unauthorized().finish();
    }
    let stats = metrics.get_all_stats().await;
    HttpResponse::Ok().json(stats)
}

#[get("")]
pub async fn prometheus_metrics(req: HttpRequest) -> HttpResponse {
    if !metrics_authorized(&req) {
        return HttpResponse::Unauthorized().finish();
    }
    use prometheus::Encoder;
    let encoder = prometheus::TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buffer = Vec::new();
    if let Err(err) = encoder.encode(&metric_families, &mut buffer) {
        tracing::error!("Failed to encode Prometheus metrics: {}", err);
        return HttpResponse::InternalServerError().finish();
    }

    HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4; charset=utf-8")
        .body(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::ComponentHealth;
    use crate::helpers::metrics_token::test_support::with_token;
    use actix_web::{http::StatusCode, test as actix_test, App};
    use std::collections::HashMap;

    async fn metrics_status(path: &str, auth: Option<&str>) -> StatusCode {
        let app = actix_test::init_service(
            App::new()
                .app_data(web::Data::new(Arc::new(HealthMetrics::new(10))))
                .service(web::scope("/health_check").service(health_metrics))
                .service(web::scope("/metrics").service(prometheus_metrics)),
        )
        .await;
        let mut req = actix_test::TestRequest::get().uri(path);
        if let Some(auth) = auth {
            req = req.insert_header(("Authorization", auth));
        }
        actix_test::call_service(&app, req.to_request())
            .await
            .status()
    }

    #[actix_web::test]
    async fn metrics_endpoints_require_the_token_when_configured() {
        with_token(Some("scrape-me"), async {
            for path in ["/metrics", "/health_check/metrics"] {
                assert_eq!(metrics_status(path, None).await, StatusCode::UNAUTHORIZED);
                assert_eq!(
                    metrics_status(path, Some("Bearer wrong")).await,
                    StatusCode::UNAUTHORIZED
                );
                assert_eq!(
                    metrics_status(path, Some("Bearer scrape-me")).await,
                    StatusCode::OK
                );
            }
        })
        .await;
    }

    #[actix_web::test]
    async fn metrics_endpoints_stay_open_without_a_token() {
        with_token(None, async {
            for path in ["/metrics", "/health_check/metrics"] {
                assert_eq!(metrics_status(path, None).await, StatusCode::OK);
            }
        })
        .await;
    }

    #[test]
    fn public_body_is_only_the_status() {
        let mut health = HealthCheckResponse::new("1.0.0".to_string(), 1);
        health.add_component(
            "redis".to_string(),
            ComponentHealth::degraded("http://internal-host".to_string(), None).with_details(
                HashMap::from([(
                    "url".to_string(),
                    serde_json::json!("redis://:s3cret@internal-host/"),
                )]),
            ),
        );

        assert_eq!(
            public_body(&health),
            serde_json::json!({ "status": "degraded" })
        );
    }
}
