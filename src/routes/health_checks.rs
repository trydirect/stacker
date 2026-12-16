use crate::health::{HealthCheckResponse, HealthChecker, HealthMetrics};
use actix_web::{get, web, HttpResponse};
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
pub async fn health_metrics(metrics: web::Data<Arc<HealthMetrics>>) -> HttpResponse {
    let stats = metrics.get_all_stats().await;
    HttpResponse::Ok().json(stats)
}

#[get("")]
pub async fn prometheus_metrics() -> HttpResponse {
    use prometheus::Encoder;
    let encoder = prometheus::TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buffer = Vec::new();
    encoder.encode(&metric_families, &mut buffer).unwrap();
    let body = String::from_utf8(buffer).unwrap();

    HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4; charset=utf-8")
        .body(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::ComponentHealth;
    use std::collections::HashMap;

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
