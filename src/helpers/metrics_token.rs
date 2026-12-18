//! Optional bearer token for the metrics endpoints (`/metrics`,
//! `/health_check/metrics`).
//!
//! Casbin grants these paths to `group_anonymous` so a scraper without a user
//! account can reach them; this module is the actual gate. When `METRICS_TOKEN`
//! is unset or empty the endpoints stay open (backward compatible); when it is
//! set, the request must carry `Authorization: Bearer <METRICS_TOKEN>`.
//!
//! The scraper's token is not a user token, so the authentication middleware
//! must not try to resolve it as one: see [`is_metrics_path`].

use actix_web::HttpRequest;
use subtle::ConstantTimeEq;

/// Environment variable holding the expected scraper token.
pub const METRICS_TOKEN_ENV: &str = "METRICS_TOKEN";

/// Paths served by the metrics handlers. Exact match: these are the only
/// routes the handlers are mounted on.
pub fn is_metrics_path(path: &str) -> bool {
    path == "/metrics" || path == "/health_check/metrics"
}

/// True when the request may read metrics.
pub fn metrics_authorized(req: &HttpRequest) -> bool {
    let expected = std::env::var(METRICS_TOKEN_ENV).unwrap_or_default();
    if expected.is_empty() {
        return true;
    }

    let provided = req
        .headers()
        .get(actix_web::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();

    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// Test helper shared with the handler tests: sets `METRICS_TOKEN` for the
/// duration of `body`, serialised because the environment is process-wide.
#[cfg(test)]
pub(crate) mod test_support {
    use super::METRICS_TOKEN_ENV;

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub(crate) async fn with_token<F: std::future::Future>(
        value: Option<&str>,
        body: F,
    ) -> F::Output {
        let _guard = ENV_LOCK.lock().await;
        let previous = std::env::var(METRICS_TOKEN_ENV).ok();
        match value {
            Some(v) => std::env::set_var(METRICS_TOKEN_ENV, v),
            None => std::env::remove_var(METRICS_TOKEN_ENV),
        }
        let out = body.await;
        match previous {
            Some(v) => std::env::set_var(METRICS_TOKEN_ENV, v),
            None => std::env::remove_var(METRICS_TOKEN_ENV),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::with_token;
    use super::*;
    use actix_web::test::TestRequest;

    fn request(auth: Option<&str>) -> HttpRequest {
        let mut req = TestRequest::get().uri("/metrics");
        if let Some(auth) = auth {
            req = req.insert_header(("Authorization", auth));
        }
        req.to_http_request()
    }

    #[actix_web::test]
    async fn open_when_token_unset_or_empty() {
        with_token(None, async { assert!(metrics_authorized(&request(None))) }).await;
        with_token(Some(""), async {
            assert!(metrics_authorized(&request(None)))
        })
        .await;
    }

    #[actix_web::test]
    async fn requires_the_configured_token() {
        with_token(Some("scrape-me"), async {
            assert!(metrics_authorized(&request(Some("Bearer scrape-me"))));
            assert!(!metrics_authorized(&request(None)));
            assert!(!metrics_authorized(&request(Some("Bearer wrong"))));
            assert!(!metrics_authorized(&request(Some("Bearer scrape-me2"))));
            assert!(!metrics_authorized(&request(Some("Basic scrape-me"))));
            assert!(!metrics_authorized(&request(Some("scrape-me"))));
        })
        .await;
    }

    #[test]
    fn metrics_paths_are_exact() {
        assert!(is_metrics_path("/metrics"));
        assert!(is_metrics_path("/health_check/metrics"));
        assert!(!is_metrics_path("/metrics/x"));
        assert!(!is_metrics_path("/health_check"));
        assert!(!is_metrics_path("/api/metrics"));
    }
}
