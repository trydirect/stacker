#![allow(dead_code)]

pub mod agent;
pub mod agent_bootstrap;
pub mod agent_executor;
pub mod backup;
pub mod bake_sanitization;
pub mod cdc;
pub mod cloud_server;
pub mod common;
pub mod dag;
pub mod dag_execution;
pub mod deployment;
pub mod deployment_state;
pub mod github;
pub mod health;
pub mod marketplace;
pub mod mcp;
pub mod ml_field_match;
pub mod notification;
pub mod pipe;
pub mod project;
pub mod prometheus;
pub mod registry_auth;
pub mod resilience;
pub mod service_keys;
pub mod streaming;
pub mod supporting;
pub mod visual_editor;

use cucumber::World;
use sqlx::PgPool;
use std::collections::HashMap;

/// Shared BDD test world holding the running app and request/response state.
#[derive(Debug, World)]
#[world(init = Self::new)]
pub struct StepWorld {
    /// Base URL of the test server (e.g. "http://127.0.0.1:54321")
    pub base_url: String,
    /// Database connection pool for the test database
    pub db_pool: Option<PgPool>,
    /// HTTP client for making requests
    pub client: reqwest::Client,
    /// Last HTTP response status code
    pub status_code: Option<u16>,
    /// Last HTTP response body as string
    pub response_body: Option<String>,
    /// Auth token for the current user (default: User A)
    pub auth_token: String,
    /// Stored IDs from create operations (e.g. "project_id" -> "42")
    pub stored_ids: HashMap<String, String>,
    /// Last JSON response parsed
    pub response_json: Option<serde_json::Value>,
    /// Last HTTP response headers
    pub response_headers: Option<reqwest::header::HeaderMap>,
    /// MCP WebSocket response (last JSON-RPC response received)
    pub mcp_response: Option<serde_json::Value>,
    /// Whether the MCP WebSocket connection is open
    pub mcp_connected: bool,
    /// Active MCP WebSocket connection
    pub mcp_ws: McpWs,
    /// Circuit breaker for agent executor tests
    pub circuit_breaker: Option<stacker::services::resilience_engine::InMemoryCircuitBreaker>,
    /// CDC change event for CDC BDD tests
    pub cdc_event: Option<stacker::models::cdc::CdcChangeEvent>,
    /// CDC pipe payload for CDC BDD tests
    pub cdc_payload: Option<serde_json::Value>,
    /// CDC trigger config for CDC BDD tests
    pub cdc_trigger: Option<stacker::models::cdc::CdcTriggerConfig>,
    /// Scratch state for the bake-sanitization scenarios
    pub bake: bake_sanitization::BakeWorld,
    /// Scratch state for the agent-bootstrap scenarios
    pub agent_bootstrap: agent_bootstrap::BootstrapWorld,
}

/// Wrapper for WebSocket stream that implements Debug
pub struct McpWs(
    pub  Option<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
);

impl std::fmt::Debug for McpWs {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match &self.0 {
            Some(_) => f.write_str("McpWs(connected)"),
            None => f.write_str("McpWs(none)"),
        }
    }
}

/// Shared test app singleton — avoids spawning a new server per scenario.
static APP_INIT: std::sync::OnceLock<Option<(String, PgPool)>> = std::sync::OnceLock::new();
static APP_INIT_ASYNC: tokio::sync::OnceCell<Option<(String, PgPool)>> =
    tokio::sync::OnceCell::const_new();

async fn get_shared_app() -> &'static Option<(String, PgPool)> {
    APP_INIT_ASYNC
        .get_or_init(|| async {
            common::spawn_bdd_app()
                .await
                .map(|a| (a.address, a.db_pool))
        })
        .await
}

pub async fn ensure_shared_app_available() -> bool {
    get_shared_app().await.is_some()
}

impl StepWorld {
    async fn new() -> Self {
        let shared = get_shared_app().await;
        let (base_url, db_pool) = shared
            .as_ref()
            .expect("BDD: Failed to start test server (is PostgreSQL running?)");

        Self {
            base_url: base_url.clone(),
            db_pool: Some(db_pool.clone()),
            client: reqwest::Client::new(),
            status_code: None,
            response_body: None,
            auth_token: "user-a-token".to_string(),
            stored_ids: HashMap::new(),
            response_json: None,
            response_headers: None,
            mcp_response: None,
            mcp_connected: false,
            mcp_ws: McpWs(None),
            circuit_breaker: None,
            cdc_event: None,
            cdc_payload: None,
            cdc_trigger: None,
            bake: Default::default(),
            agent_bootstrap: Default::default(),
        }
    }

    /// Make a GET request to the app, returns (status, body)
    pub async fn get(&mut self, path: &str) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .send()
            .await
            .expect("GET request failed");

        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        self.response_headers = Some(headers);
        (status, body)
    }

    /// Make an unauthenticated GET request (no Authorization header)
    pub async fn get_unauthenticated(&mut self, path: &str) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .expect("GET (unauthenticated) request failed");

        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        self.response_headers = Some(headers);
        (status, body)
    }

    /// Make a POST request with JSON body
    pub async fn post_json(&mut self, path: &str, body: &serde_json::Value) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .json(body)
            .send()
            .await
            .expect("POST request failed");

        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        self.response_headers = Some(headers);
        (status, body)
    }

    /// Make a PUT request with JSON body
    pub async fn put_json(&mut self, path: &str, body: &serde_json::Value) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .put(&url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .json(body)
            .send()
            .await
            .expect("PUT request failed");

        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        (status, body)
    }

    /// Make a PATCH request with JSON body
    pub async fn patch(&mut self, path: &str, body: &serde_json::Value) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .patch(&url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .json(body)
            .send()
            .await
            .expect("PATCH request failed");

        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        (status, body)
    }

    /// Make a DELETE request
    pub async fn delete(&mut self, path: &str) -> (u16, String) {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .delete(&url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .send()
            .await
            .expect("DELETE request failed");

        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        self.status_code = Some(status);
        self.response_body = Some(body.clone());
        self.response_json = serde_json::from_str(&body).ok();
        (status, body)
    }

    /// Store an ID from the last response JSON
    pub fn store_id_from_response(&mut self, key: &str, json_path: &str) {
        if let Some(ref json) = self.response_json {
            if let Some(val) = json.pointer(json_path) {
                let id_str = match val {
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                self.stored_ids.insert(key.to_string(), id_str);
            }
        }
    }
}
