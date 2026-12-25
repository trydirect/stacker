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

/// Environment variable holding extra web origins allowed to open WebSocket
/// handshakes, on top of [`CORS_ALLOWED_ORIGINS_ENV`].
pub const MCP_ALLOWED_ORIGINS_ENV: &str = "MCP_ALLOWED_ORIGINS";

/// Origins from `raw`: trimmed, empty entries dropped. Only `http(s)://host[:port]`
/// values are kept; anything else (a path, `*`, `null`) is logged and skipped,
/// because actix-cors refuses to start on an invalid origin.
pub fn parse_allowed_origins(raw: &str) -> Vec<String> {
    parse_allowed_origins_for(CORS_ALLOWED_ORIGINS_ENV, raw)
}

fn parse_allowed_origins_for(env_name: &str, raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .filter(|origin| {
            let valid = is_valid_origin(origin);
            if !valid {
                tracing::warn!(
                    "{}: ignoring invalid origin {:?} (expected scheme://host[:port])",
                    env_name,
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

/// Origins allowed to open a WebSocket handshake: the CORS allowlist plus
/// `MCP_ALLOWED_ORIGINS` (same comma-separated format). Same-host handshakes
/// are always allowed regardless, see [`ws_origin_allowed`].
pub fn ws_allowed_origins_from_env() -> Vec<String> {
    let mut allowed = allowed_origins_from_env();
    for origin in parse_allowed_origins_for(
        MCP_ALLOWED_ORIGINS_ENV,
        &std::env::var(MCP_ALLOWED_ORIGINS_ENV).unwrap_or_default(),
    ) {
        if !allowed.contains(&origin) {
            allowed.push(origin);
        }
    }
    allowed
}

/// Whether a WebSocket handshake carrying `origin` may be upgraded.
///
/// A browser sets `Origin` from the page and `Host` from the WebSocket URL,
/// and a page can override neither, so a web origin riding the caller's
/// ambient credentials into a WebSocket session (cross-site WebSocket
/// hijacking, CWE-1385) always presents an `Origin` that is not ours. Policy:
///
/// - no `Origin` at all: allowed. Non-browser MCP clients (CLI, MCP SDKs) do
///   not send one and browsers always do, so a browser-based attack cannot
///   arrive without it.
/// - `Origin` naming the request `Host` (the served UI opens /mcp on its own
///   host): allowed, but an `http` origin only matches an `http` endpoint —
///   a cleartext page on the same host (MITM on port 80) must not ride the
///   cookie into an encrypted endpoint.
/// - `Origin` listed in `allowed` (`CORS_ALLOWED_ORIGINS` /
///   `MCP_ALLOWED_ORIGINS`): allowed, for UIs served from another host.
/// - anything else — including `null`, an empty or malformed value, and
///   same-site siblings such as `https://evil.try.direct` against
///   `try.direct`: rejected.
pub fn ws_origin_allowed(
    origin: Option<&str>,
    host: Option<&str>,
    request_scheme: &str,
    allowed: &[String],
) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let origin = origin.trim();
    if origin.is_empty() {
        return false;
    }
    if origin_matches_host(origin, host, request_scheme) {
        return true;
    }
    allowed.iter().any(|a| a.eq_ignore_ascii_case(origin))
}

/// Whether `origin` (`scheme://host[:port]`) names the same host as the `Host`
/// header value (`host[:port]`). The origin scheme must be `https`, or `http`
/// for an `http` endpoint (`request_scheme`, which honours
/// `X-Forwarded-Proto`); default ports are insignificant on their own scheme's
/// origin and on either side of the `Host` header. Anything else must match
/// exactly.
fn origin_matches_host(origin: &str, host: Option<&str>, request_scheme: &str) -> bool {
    let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let Ok(uri) = origin.parse::<http::Uri>() else {
        return false;
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return false;
    };
    match scheme {
        "https" => {}
        "http" if request_scheme.eq_ignore_ascii_case("http") => {}
        _ => return false,
    };
    normalize_origin_netloc(authority.as_str(), scheme) == normalize_netloc(host)
}

/// The origin side knows its scheme: `:443` is only the default port of
/// `https`, `:80` only of `http`.
fn normalize_origin_netloc(netloc: &str, scheme: &str) -> String {
    let netloc = netloc.trim().to_ascii_lowercase();
    let default_port = match scheme {
        "https" | "wss" => ":443",
        _ => ":80",
    };
    netloc
        .strip_suffix(default_port)
        .unwrap_or(&netloc)
        .to_string()
}

/// The `Host` header carries no scheme; an explicit `:80`/`:443` is that
/// scheme's default port.
fn normalize_netloc(netloc: &str) -> String {
    let netloc = netloc.trim().to_ascii_lowercase();
    for suffix in [":443", ":80"] {
        if let Some(stripped) = netloc.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    netloc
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

    #[test]
    fn ws_origin_policy() {
        let allowed = parse_allowed_origins("https://app.example");
        let https = "https";
        let http = "http";

        // Absent Origin: non-browser MCP client. Browsers always send one.
        assert!(ws_origin_allowed(None, Some("try.direct"), https, &allowed));

        // Present but empty (or malformed, which callers fold to ""): fail
        // closed.
        assert!(!ws_origin_allowed(
            Some(""),
            Some("try.direct"),
            https,
            &allowed
        ));

        // The served UI opens /mcp on its own host; default ports and host
        // case are insignificant.
        assert!(ws_origin_allowed(
            Some("https://try.direct"),
            Some("try.direct"),
            https,
            &allowed
        ));
        assert!(ws_origin_allowed(
            Some("https://TRY.Direct"),
            Some("try.direct:443"),
            https,
            &allowed
        ));
        assert!(ws_origin_allowed(
            Some("http://127.0.0.1:8000"),
            Some("127.0.0.1:8000"),
            http,
            &allowed
        ));

        // An http origin only matches an http endpoint: a cleartext page on
        // the same host (MITM on port 80) must not ride the cookie into an
        // encrypted endpoint.
        assert!(ws_origin_allowed(
            Some("http://try.direct"),
            Some("try.direct"),
            http,
            &allowed
        ));
        assert!(!ws_origin_allowed(
            Some("http://try.direct"),
            Some("try.direct"),
            https,
            &allowed
        ));

        // Default ports are scheme-relative: :80 is not the default of https.
        assert!(!ws_origin_allowed(
            Some("https://try.direct:80"),
            Some("try.direct"),
            https,
            &allowed
        ));

        // Explicitly allowlisted UI origin (hosted elsewhere).
        assert!(ws_origin_allowed(
            Some("https://app.example"),
            Some("try.direct"),
            https,
            &allowed
        ));

        // Foreign origins, `null`, same-site siblings and other ports are out.
        for origin in [
            "https://evil.example",
            "null",
            "https://evil.try.direct",
            "https://try.direct.evil.example",
            "https://try.direct:8443",
        ] {
            assert!(
                !ws_origin_allowed(Some(origin), Some("try.direct"), https, &allowed),
                "{origin}"
            );
        }

        // A present Origin with no Host to compare against: fail closed.
        assert!(!ws_origin_allowed(
            Some("https://try.direct"),
            None,
            https,
            &allowed
        ));
    }
}
