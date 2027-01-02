//! Backup-storage connector (WS-1 1.3): management operations against the
//! storage backend — device registration and file deletion (retention). The
//! heavy data path (upload/download) is the agent's job; this client handles
//! the control-plane calls Stacker makes.
//!
//! Auth is OAuth2 `client_credentials` (service account); the token is cached
//! and refreshed on 401. Transient failures (5xx / connect / timeout) are
//! retried with a short backoff.

use serde_json::Value;
use std::time::Duration;

/// Retry attempts for a transient request.
const RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub struct StorageClient {
    http: reqwest::Client,
    /// Storage base endpoint (upload/download/control plane).
    endpoint: String,
    /// OAuth2 token endpoint (not a secret).
    token_url: String,
    client_id: String,
    client_secret: String,
    /// OAuth2 scope the token is requested with (decides its audience).
    scope: Option<String>,
    /// Cached bearer token.
    token: Option<String>,
}

impl StorageClient {
    pub fn new(
        endpoint: impl Into<String>,
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scope: None,
            token: None,
        }
    }

    /// Request the token with this scope (the storage service checks the
    /// token's audience, which the scope selects).
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        self.scope = (!scope.trim().is_empty()).then_some(scope);
        self
    }

    fn token_form(&self) -> Vec<(&str, &str)> {
        let mut form = vec![
            ("grant_type", "client_credentials"),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ];
        if let Some(scope) = &self.scope {
            form.push(("scope", scope.as_str()));
        }
        form
    }

    /// A bearer token for this client's credentials and scope (B4: minted by
    /// Stacker and handed to the agent for one run).
    pub async fn access_token(&mut self) -> Result<String, String> {
        self.bearer().await
    }

    /// Obtain (and cache) a bearer token via OAuth2 `client_credentials`.
    async fn bearer(&mut self) -> Result<String, String> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let resp = self
            .http
            .post(&self.token_url)
            .form(&self.token_form())
            .send()
            .await
            .map_err(|e| format!("token request failed: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("token request rejected: {}", resp.status()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("token response invalid: {}", e))?;
        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or("token response missing access_token")?
            .to_string();
        self.token = Some(token.clone());
        Ok(token)
    }

    /// Send a request with bearer auth and retry. Retries on 5xx / connect /
    /// timeout; refreshes the token and retries once on 401.
    async fn send(
        &mut self,
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.bearer().await?;
            let mut req = self.http.request(method.clone(), url).bearer_auth(&token);
            if let Some(payload) = body {
                req = req.json(payload);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let text = resp.text().await.unwrap_or_default();
                        return Ok(serde_json::from_str(&text).unwrap_or(Value::Null));
                    }
                    // Expired/invalid token: drop the cache and retry.
                    if status.as_u16() == 401 {
                        self.token = None;
                        if attempt < RETRIES {
                            continue;
                        }
                    }
                    if status.is_server_error() && attempt < RETRIES {
                        tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
                        continue;
                    }
                    return Err(format!("storage request rejected: {}", status));
                }
                Err(error) => {
                    if attempt < RETRIES {
                        tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
                        continue;
                    }
                    return Err(format!("storage request failed: {}", error));
                }
            }
        }
    }

    /// Register a device (the agent's `device_id`) with the storage backend.
    pub async fn register_device(&mut self, device_id: &str) -> Result<Value, String> {
        let url = format!("{}/connect", self.endpoint);
        let body = serde_json::json!({ "device_id": device_id });
        self.send(reqwest::Method::POST, &url, Some(&body)).await
    }

    /// Delete a stored archive (retention cleanup for a pruned run).
    pub async fn delete_file(&mut self, remote_file_id: &str) -> Result<(), String> {
        let url = crate::services::backup::storage_file_url(&self.endpoint, remote_file_id);
        self.send(reqwest::Method::DELETE, &url, None)
            .await
            .map(|_| ())
    }

    /// Upload a small file (a manifest) as `multipart/form-data` with the
    /// agent's `device_id` field, like the agent uploads archives, plus the
    /// storage's metadata header. Returns the stored file id.
    pub async fn upload_file(
        &mut self,
        filename: &str,
        bytes: &[u8],
        device_id: &str,
        metadata: Option<&str>,
    ) -> Result<String, String> {
        let url = format!("{}/upload", self.endpoint);
        let boundary = format!("stacker-{}", uuid::Uuid::new_v4().simple());
        let body = multipart_body(&boundary, filename, bytes, device_id);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.bearer().await?;
            let mut req = self
                .http
                .post(&url)
                .bearer_auth(&token)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .body(body.clone());
            if let Some(value) = metadata {
                req = req.header(crate::services::backup::STORAGE_METADATA_HEADER, value);
            }
            let retry = match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let value: Value = resp.json().await.unwrap_or(Value::Null);
                    return value
                        .get("file_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .ok_or_else(|| "storage upload answered without a file_id".to_string());
                }
                Ok(resp) if resp.status().as_u16() == 401 => {
                    self.token = None;
                    format!("storage upload rejected: {}", resp.status())
                }
                Ok(resp) if resp.status().is_server_error() => {
                    format!("storage upload rejected: {}", resp.status())
                }
                Ok(resp) => return Err(format!("storage upload rejected: {}", resp.status())),
                Err(error) => format!("storage upload failed: {}", error),
            };
            if attempt >= RETRIES {
                return Err(retry);
            }
            tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
        }
    }

    /// List stored archives (restore discovery).
    pub async fn list_files(&mut self) -> Result<Value, String> {
        let url = format!("{}/upload/files", self.endpoint);
        self.send(reqwest::Method::GET, &url, None).await
    }
}

/// A `multipart/form-data` body with one file part and the `device_id`
/// field. The filename is Stacker's own (`[a-z0-9._-]`), never user input.
fn multipart_body(boundary: &str, filename: &str, bytes: &[u8], device_id: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 512);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/json\r\n\r\n");
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"device_id\"\r\n\r\n");
    body.extend_from_slice(device_id.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn token_mock(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "access_token": "tok-123", "token_type": "Bearer" }),
            ))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn test_delete_file_authenticates_and_calls_delete() {
        let server = MockServer::start().await;
        token_mock(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/upload/files/f-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        assert!(client.delete_file("f-1").await.is_ok());
    }

    #[tokio::test]
    async fn test_register_device_posts_connect() {
        let server = MockServer::start().await;
        token_mock(&server).await;
        Mock::given(method("POST"))
            .and(path("/connect"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "device_id": "agent-1", "account_id": 2 })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        let result = client.register_device("agent-1").await.unwrap();
        assert_eq!(result["account_id"], 2);
    }

    #[tokio::test]
    async fn test_transient_5xx_is_retried_then_succeeds() {
        let server = MockServer::start().await;
        token_mock(&server).await;
        // First attempt 503, second 204: the client retries and succeeds.
        Mock::given(method("DELETE"))
            .and(path("/upload/files/f-2"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload/files/f-2"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        assert!(client.delete_file("f-2").await.is_ok());
    }

    #[tokio::test]
    async fn test_bad_token_endpoint_fails() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        assert!(client.delete_file("f-3").await.is_err());
    }

    #[tokio::test]
    async fn test_access_token_returns_the_minted_token() {
        let server = MockServer::start().await;
        token_mock(&server).await;
        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        assert_eq!(client.access_token().await.unwrap(), "tok-123");
    }

    #[tokio::test]
    async fn test_delete_file_sends_the_full_file_id_as_one_encoded_segment() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "access_token": "tok-123", "token_type": "Bearer" }),
            ))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload/files/2%2Fagent-1%2Farchives%2Fx.bin"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        );
        assert!(client.delete_file("2/agent-1/archives/x.bin").await.is_ok());
    }

    #[tokio::test]
    async fn test_token_request_carries_the_configured_scope() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(wiremock::matchers::body_string_contains(
                "scope=openid+urn%3Azitadel%3Aiam%3Aorg%3Aproject%3Aid%3A42%3Aaud",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "access_token": "tok-123", "token_type": "Bearer" }),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload/files/f-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "cid",
            "csecret",
        )
        .with_scope("openid urn:zitadel:iam:org:project:id:42:aud");
        assert!(client.delete_file("f-1").await.is_ok());
    }

    #[tokio::test]
    async fn test_upload_file_sends_multipart_with_device_id_and_metadata() {
        use wiremock::matchers::{body_string_contains, header};
        let server = MockServer::start().await;
        token_mock(&server).await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .and(header("X-Syncopia-Metadata", "bWV0YQ=="))
            .and(body_string_contains("name=\"device_id\"\r\n\r\nagent-1"))
            .and(body_string_contains("filename=\"manifest-7.json\""))
            .and(body_string_contains("{\"format\":1}"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "file_id": "m-7" })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "id",
            "secret",
        );
        let file_id = client
            .upload_file(
                "manifest-7.json",
                b"{\"format\":1}",
                "agent-1",
                Some("bWV0YQ=="),
            )
            .await
            .expect("upload");
        assert_eq!(file_id, "m-7");
    }

    #[tokio::test]
    async fn test_upload_file_without_a_file_id_is_an_error() {
        let server = MockServer::start().await;
        token_mock(&server).await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let mut client = StorageClient::new(
            server.uri(),
            format!("{}/oauth/token", server.uri()),
            "id",
            "secret",
        );
        assert!(client
            .upload_file("manifest-7.json", b"{}", "agent-1", None)
            .await
            .is_err());
    }
}
