// Role enforcement over the MCP tool surface (stacker#492, follow-up to the
// /mcp cross-site WebSocket hijacking finding).
//
// The finding captured `tools/list` answering a regular user with the full
// tool surface (admin tools included) and left tool-level role enforcement
// untested. These tests pin two invariants over the same Casbin rules the
// calls are enforced with (`/mcp/tools/<name>`, action CALL):
//
// - `tools/list` advertises exactly the tools the caller's role may call —
//   no more (surface disclosure) and no less (over-filtering);
// - a tool the role cannot call is refused before its handler runs,
//   whatever arguments are sent.

mod common;

use std::collections::BTreeSet;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use stacker::mcp::ToolRegistry;
use tokio_tungstenite::tungstenite;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Tools `role` may call, according to the Casbin rules in the database
/// (including roles it inherits through `g` rules). Same query as
/// tests/security_mcp_tools.rs.
async fn tools_granted_to(pool: &sqlx::PgPool, role: &str) -> BTreeSet<String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        r#"WITH RECURSIVE roles(name) AS (
               SELECT $1::text
               UNION
               SELECT g.v1 FROM casbin_rule g JOIN roles r ON g.ptype = 'g' AND g.v0 = r.name
           )
           SELECT DISTINCT substring(p.v1 from '^/mcp/tools/(.+)$')
           FROM casbin_rule p JOIN roles r ON p.ptype = 'p' AND p.v0 = r.name
           WHERE p.v1 LIKE '/mcp/tools/%' AND p.v2 = 'CALL'"#,
    )
    .bind(role)
    .fetch_all(pool)
    .await
    .expect("casbin_rule query failed");
    rows.into_iter().map(|r| r.0).collect()
}

async fn connect(base_url: &str) -> WsStream {
    let url = format!("{}/mcp", base_url.replace("http://", "ws://"));
    let request = tungstenite::http::Request::builder()
        .uri(&url)
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .header("Sec-WebSocket-Protocol", "mcp")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("Host", url.replace("ws://", ""))
        .body(())
        .unwrap();
    let (ws, _resp) = tokio_tungstenite::connect_async(request)
        .await
        .expect("MCP WebSocket connect failed");
    ws
}

async fn rpc(ws: &mut WsStream, id: u64, method: &str, params: Option<Value>) -> Value {
    let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if let Some(params) = params {
        msg["params"] = params;
    }
    ws.send(tungstenite::Message::Text(msg.to_string()))
        .await
        .expect("send failed");
    // The server heartbeats with pings every 5s and drops a silent client
    // after 10s (src/mcp/websocket.rs HEARTBEAT_INTERVAL/CLIENT_TIMEOUT), so
    // answer pings and keep waiting for the actual JSON-RPC reply.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Ok(Some(Ok(tungstenite::Message::Text(text)))) => {
                return serde_json::from_str(&text).expect("response is not JSON");
            }
            Ok(Some(Ok(tungstenite::Message::Ping(payload)))) => {
                ws.send(tungstenite::Message::Pong(payload)).await.ok();
            }
            Ok(Some(Ok(tungstenite::Message::Close(_)))) => {
                panic!("connection closed while waiting for {method}");
            }
            Ok(Some(Ok(_))) => continue,
            other => panic!("no JSON-RPC response for {method}: {other:?}"),
        }
    }
}

async fn initialize(ws: &mut WsStream) {
    let response = rpc(
        ws,
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "acl-test", "version": "1.0.0"}
        })),
    )
    .await;
    assert!(
        response.get("result").is_some(),
        "initialize failed: {response}"
    );
}

/// The tool names `tools/list` offers the connected caller.
async fn listed_tool_names(ws: &mut WsStream) -> BTreeSet<String> {
    initialize(ws).await;
    let response = rpc(ws, 2, "tools/list", None).await;
    response["result"]["tools"]
        .as_array()
        .expect("tools/list returned no tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn tools_list_only_offers_tools_the_role_can_call() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    let granted = tools_granted_to(&app.db_pool, "group_user").await;
    assert!(
        granted.len() > 20,
        "only {} MCP tools granted to group_user - did the casbin migrations run?",
        granted.len()
    );

    let mut ws = connect(&app.address).await;
    let listed = listed_tool_names(&mut ws).await;

    let disclosed: BTreeSet<&String> = listed.difference(&granted).collect();
    assert!(
        disclosed.is_empty(),
        "tools/list discloses {} tools the caller's role cannot call: {disclosed:?}",
        disclosed.len()
    );
}

#[tokio::test]
async fn tools_list_offers_every_tool_the_role_can_call() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    let granted = tools_granted_to(&app.db_pool, "group_user").await;

    let mut ws = connect(&app.address).await;
    let listed = listed_tool_names(&mut ws).await;

    let missing: BTreeSet<&String> = granted.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "tools/list hides {} callable tools - over-filtered: {missing:?}",
        missing.len()
    );
}

#[tokio::test]
async fn tools_the_role_cannot_call_are_refused() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    let granted = tools_granted_to(&app.db_pool, "group_user").await;
    let registry = ToolRegistry::new();

    let not_granted: Vec<String> = {
        let mut all: BTreeSet<String> = registry
            .list_tools()
            .iter()
            .map(|t| t.name.clone())
            .collect();
        all.retain(|name| !granted.contains(name));
        all.into_iter().collect()
    };
    assert!(
        !not_granted.is_empty(),
        "every tool in the registry is granted to group_user - did the admin rules regress?"
    );

    let mut ws = connect(&app.address).await;
    initialize(&mut ws).await;

    let mut id = 100;
    for name in &not_granted {
        id += 1;
        let response = rpc(
            &mut ws,
            id,
            "tools/call",
            Some(json!({"name": name, "arguments": {}})),
        )
        .await;
        assert_eq!(
            response["result"]["isError"],
            json!(true),
            "tool {name} is not granted to group_user but was not refused: {response}"
        );
    }
}
