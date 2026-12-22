//! CORS policy for the API.
//!
//! By default every origin is accepted, as before. Setting `CORS_ALLOWED_ORIGINS`
//! (comma-separated, e.g. `https://example.com,https://app.example.com`) limits
//! the `Access-Control-Allow-Origin` echo to those origins; any other origin,
//! including `null`, gets no CORS headers. Requests are not refused by the
//! server either way (actix-cors `block_on_origin_mismatch` is off): browsers
//! enforce the policy, and same-origin or non-browser clients are unaffected.

use actix_cors::Cors;
use actix_web::http;

/// Environment variable holding the comma-separated origin allowlist.
pub const CORS_ALLOWED_ORIGINS_ENV: &str = "CORS_ALLOWED_ORIGINS";

/// Origins from `raw`: trimmed, empty entries dropped. Only `http(s)://host[:port]`
/// values are kept; anything else (a path, `*`, `null`) is logged and skipped,
/// because actix-cors refuses to start on an invalid origin.
pub fn parse_allowed_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .filter(|origin| {
            let valid = is_valid_origin(origin);
            if !valid {
                tracing::warn!(
                    "{}: ignoring invalid origin {:?} (expected scheme://host[:port])",
                    CORS_ALLOWED_ORIGINS_ENV,
                    origin
                );
            }
            valid
        })
        .map(str::to_string)
        .collect()
}

fn is_valid_origin(origin: &str) -> bool {
    let rest = match origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
    {
        Some(rest) => rest,
        None => return false,
    };
    !rest.is_empty()
        && !rest.contains(['/', '?', '#', '*', '@'])
        && origin.parse::<http::Uri>().is_ok()
}

/// The allowlist configured in the environment; empty means "any origin".
pub fn allowed_origins_from_env() -> Vec<String> {
    parse_allowed_origins(&std::env::var(CORS_ALLOWED_ORIGINS_ENV).unwrap_or_default())
}

/// The CORS middleware for `allowed_origins` (empty: any origin).
pub fn cors(allowed_origins: &[String]) -> Cors {
    let mut cors = Cors::default();
    if allowed_origins.is_empty() {
        cors = cors.allow_any_origin();
    } else {
        for origin in allowed_origins {
            cors = cors.allowed_origin(origin);
        }
    }
    cors.allow_any_method()
        .allowed_headers(vec![
            http::header::AUTHORIZATION,
            http::header::CONTENT_TYPE,
            http::header::ACCEPT,
            http::header::ORIGIN,
            http::header::HeaderName::from_static("x-requested-with"),
        ])
        .expose_any_header()
        .max_age(3600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as actix_test, web, App, HttpResponse};

    async fn allow_origin_header(allowed: &[String], origin: &str) -> (u16, Option<String>) {
        let app = actix_test::init_service(
            App::new()
                .wrap(cors(allowed))
                .route("/x", web::get().to(HttpResponse::Ok)),
        )
        .await;
        let req = actix_test::TestRequest::get()
            .uri("/x")
            .insert_header(("Origin", origin))
            .to_request();
        let res = actix_test::call_service(&app, req).await;
        let header = res
            .headers()
            .get(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        (res.status().as_u16(), header)
    }

    #[actix_web::test]
    async fn any_origin_when_no_allowlist() {
        let (status, header) = allow_origin_header(&[], "https://elsewhere.example").await;
        assert_eq!(200, status);
        assert_eq!(Some("https://elsewhere.example".to_string()), header);
    }

    #[actix_web::test]
    async fn allowlist_echoes_only_listed_origins() {
        let allowed = parse_allowed_origins("https://app.example, https://admin.example");

        let (status, header) = allow_origin_header(&allowed, "https://app.example").await;
        assert_eq!(200, status);
        assert_eq!(Some("https://app.example".to_string()), header);

        for origin in [
            "https://evil.example",
            "null",
            "https://app.example.evil.example",
        ] {
            let (status, header) = allow_origin_header(&allowed, origin).await;
            // Not blocked server-side; the browser refuses without the header.
            assert_eq!(200, status, "{origin}");
            assert_eq!(None, header, "{origin}");
        }
    }

    #[test]
    fn parse_keeps_only_valid_origins() {
        assert_eq!(
            vec!["https://a.example", "http://localhost:3333"],
            parse_allowed_origins(
                " https://a.example ,,http://localhost:3333,*,null,https://b.example/path,ftp://c.example"
            )
        );
        assert!(parse_allowed_origins("").is_empty());
    }
}
