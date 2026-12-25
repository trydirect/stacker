// Cross-site WebSocket hijacking on /mcp (CWE-1385, WSTG-CLNT-09).
//
// The MCP WebSocket handshake authenticated the caller but never looked at the
// Origin header, so any web origin able to make the victim's browser send its
// access_token cookie (a compromised *.try.direct subdomain, XSS, a page on
// another site) opened a fully authenticated MCP session with the victim's
// privileges. These tests pin the handshake policy:
//
// - a present Origin must belong to the request host or the env allowlist,
//   otherwise the handshake is refused before the upgrade;
// - `Origin: null` (sandboxed iframe, data: URL) is refused;
// - an `http` origin only matches an `http` endpoint, so a cleartext page on
//   the same host (MITM on port 80) cannot ride the cookie into a TLS
//   endpoint;
// - no Origin at all stays accepted: non-browser MCP clients (CLI, MCP SDKs)
//   do not send one and browsers always do, so a browser-based attack can
//   never arrive without an Origin.

mod common;

use tokio_tungstenite::tungstenite;

/// Cookie-authenticated MCP handshake with an explicit Host and optional
/// Origin, mirroring what a browser sends (it sets both from the page and the
/// WebSocket URL and cannot override either). `forwarded_proto` stands in for
/// the `X-Forwarded-Proto` a TLS-terminating proxy sets.
// `tungstenite::Error` is large; boxing it would ripple through every caller
// of these assertions for no benefit (same as tests/steps/mcp.rs).
#[allow(clippy::result_large_err)]
async fn mcp_handshake(
    address: &str,
    host: &str,
    origin: Option<&str>,
    forwarded_proto: Option<&str>,
) -> Result<(), tungstenite::Error> {
    let url = format!("{}/mcp", address.replace("http://", "ws://"));
    let mut request = tungstenite::http::Request::builder()
        .uri(&url)
        .header("Cookie", format!("access_token={}", common::USER_A_TOKEN))
        .header("Sec-WebSocket-Protocol", "mcp")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("Host", host);
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    if let Some(proto) = forwarded_proto {
        request = request.header("X-Forwarded-Proto", proto);
    }
    let request = request.body(()).unwrap();
    tokio_tungstenite::connect_async(request).await.map(|_| ())
}

/// The offending handshakes must be refused with 403 before the upgrade.
fn assert_forbidden(result: Result<(), tungstenite::Error>) {
    match result {
        Err(tungstenite::Error::Http(response)) => assert_eq!(
            tungstenite::http::StatusCode::FORBIDDEN,
            response.status(),
            "expected the handshake to be refused with 403"
        ),
        Err(other) => panic!("expected an HTTP 403 handshake refusal, got {other:?}"),
        Ok(()) => panic!("expected the handshake to be refused, but it was accepted"),
    }
}

#[tokio::test]
async fn handshake_with_foreign_origin_is_rejected() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // The reported attack: a page on an unrelated origin rides the victim's
    // access_token cookie into an authenticated MCP session.
    let result = mcp_handshake(
        &app.address,
        "try.direct",
        Some("https://evil.example"),
        None,
    )
    .await;
    assert_forbidden(result);
}

#[tokio::test]
async fn handshake_with_same_site_subdomain_origin_is_rejected() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // Same-site sibling (https://evil.try.direct against try.direct): cookies
    // flow same-site, but the Origin still is not the one serving /mcp.
    let result = mcp_handshake(
        &app.address,
        "try.direct",
        Some("https://evil.try.direct"),
        None,
    )
    .await;
    assert_forbidden(result);
}

#[tokio::test]
async fn handshake_with_null_origin_is_rejected() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // Sandboxed iframes and data: URLs report `Origin: null`.
    let result = mcp_handshake(&app.address, "try.direct", Some("null"), None).await;
    assert_forbidden(result);
}

#[tokio::test]
async fn handshake_with_http_origin_is_rejected_for_tls_endpoint() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // Same host, but a cleartext page (MITM on port 80) must not ride the
    // cookie into the encrypted endpoint.
    let result = mcp_handshake(
        &app.address,
        "try.direct",
        Some("http://try.direct"),
        Some("https"),
    )
    .await;
    assert_forbidden(result);
}

#[tokio::test]
async fn handshake_with_matching_host_origin_is_accepted() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // The served UI opens /mcp on its own host
    // (blog/src/settings/global.js keeps the browser host for the MCP URL).
    let result = mcp_handshake(&app.address, "try.direct", Some("https://try.direct"), None).await;
    assert!(
        result.is_ok(),
        "same-host origin must be accepted: {result:?}"
    );
}

#[tokio::test]
async fn handshake_with_http_origin_still_matches_http_endpoint() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // Plain-http deployments (dev) keep working.
    let result = mcp_handshake(&app.address, "try.direct", Some("http://try.direct"), None).await;
    assert!(
        result.is_ok(),
        "http origin on an http endpoint must be accepted: {result:?}"
    );
}

#[tokio::test]
async fn handshake_without_origin_is_accepted() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    // Non-browser MCP clients (CLI, MCP SDKs, test_mcp.js) send no Origin and
    // browsers always do, so this cannot be reached from a browser attack.
    let result = mcp_handshake(&app.address, "try.direct", None, None).await;
    assert!(
        result.is_ok(),
        "origin-less handshake must be accepted: {result:?}"
    );
}
