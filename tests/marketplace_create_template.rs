#![allow(clippy::await_holding_lock)]

mod common;

use reqwest::{Client, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn create_template(
    client: &Client,
    address: &str,
    token: &str,
    name: &str,
    slug: &str,
) -> Response {
    create_template_with_body(
        client,
        address,
        token,
        json!({
            "name": name,
            "slug": slug,
        }),
    )
    .await
}

/// Poll for the submit webhook instead of sleeping a fixed 200 ms: the
/// handlers answer first and send the webhook from a detached `tokio::spawn`,
/// so a fixed sleep races CI load and fails the suite at random.
async fn wait_for_submit_webhook(mock_user_service: &MockServer) -> Option<wiremock::Request> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let requests = mock_user_service.received_requests().await?;
        if let Some(request) = requests
            .iter()
            .find(|request| request.url.path() == "/marketplace/sync")
            .cloned()
        {
            return Some(request);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn create_template_with_body(
    client: &Client,
    address: &str,
    token: &str,
    body: Value,
) -> Response {
    client
        .post(format!("{}/api/templates", address))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("Failed to send template create request")
}

async fn list_my_templates(client: &Client, address: &str, token: &str) -> Value {
    client
        .get(format!("{}/api/templates/mine", address))
        .bearer_auth(token)
        .send()
        .await
        .expect("Failed to fetch my templates")
        .json()
        .await
        .expect("Templates response should be valid JSON")
}

struct EnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous {
            std::env::set_var(self.key, previous);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn marketplace_storage_test_configuration() -> stacker::configuration::Settings {
    let mut configuration =
        stacker::configuration::get_configuration().expect("Failed to get configuration");
    configuration.marketplace_assets.enabled = true;
    configuration.marketplace_assets.current_env = "test".to_string();
    configuration.marketplace_assets.endpoint_url = "https://objects.trydirect.test".to_string();
    configuration.marketplace_assets.region = "eu-central".to_string();
    configuration.marketplace_assets.access_key_id = "marketplace-test-access".to_string();
    configuration.marketplace_assets.secret_access_key = "marketplace-test-secret".to_string();
    configuration.marketplace_assets.bucket_test = "marketplace-assets-test".to_string();
    configuration.marketplace_assets.server_side_encryption = Some("AES256".to_string());
    configuration
}

#[tokio::test]
async fn create_template_with_duplicate_slug_by_different_user_returns_409() {
    let app = match common::spawn_app_two_users().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let first = create_template(
        &client,
        &app.address,
        common::USER_A_TOKEN,
        "User A Template",
        "duplicate-marketplace-slug",
    )
    .await;
    assert_eq!(StatusCode::CREATED, first.status());

    let second = create_template(
        &client,
        &app.address,
        common::USER_B_TOKEN,
        "User B Template",
        "duplicate-marketplace-slug",
    )
    .await;
    assert_eq!(StatusCode::CONFLICT, second.status());

    let body: Value = second
        .json()
        .await
        .expect("Conflict response should be valid JSON");
    let message = body["message"]
        .as_str()
        .expect("Conflict response should include a message");
    assert!(
        message.contains("already in use"),
        "Conflict message should explain the slug collision: {message}"
    );
    assert!(
        message.contains("duplicate-marketplace-slug"),
        "Conflict message should include the conflicting slug: {message}"
    );
}

#[tokio::test]
async fn create_template_same_slug_same_user_updates_existing_template() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let first = create_template(
        &client,
        &app.address,
        "test-bearer-token",
        "Original Template",
        "same-user-upsert-slug",
    )
    .await;
    assert_eq!(StatusCode::CREATED, first.status());
    let first_body: Value = first
        .json()
        .await
        .expect("Create response should be valid JSON");
    let first_id = first_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id")
        .to_string();

    let second = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Renamed Template",
            "slug": "same-user-upsert-slug",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.28" }
                }
            },
            "changelog": "Updated stack definition"
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, second.status());
    let second_body: Value = second
        .json()
        .await
        .expect("Second create response should be valid JSON");
    let second_id = second_body["item"]["id"]
        .as_str()
        .expect("Updated template should include an id");
    assert_eq!(
        first_id, second_id,
        "Same-user duplicate slug should upsert"
    );
    assert_eq!(
        Some("Renamed Template"),
        second_body["item"]["name"].as_str(),
        "Second request should update template metadata"
    );
    let mine_response = client
        .get(format!("{}/api/templates/mine", app.address))
        .bearer_auth("test-bearer-token")
        .send()
        .await
        .expect("Failed to load templates after same-user upsert");
    assert_eq!(StatusCode::OK, mine_response.status());
    let mine_body: Value = mine_response
        .json()
        .await
        .expect("Mine response should be valid JSON");
    let updated_template = mine_body["list"]
        .as_array()
        .and_then(|templates| {
            templates
                .iter()
                .find(|template| template["slug"] == "same-user-upsert-slug")
        })
        .expect("Expected to find the upserted template");
    assert_eq!(Some("1.0.0"), updated_template["version"].as_str());
    assert_eq!(
        Some("Updated stack definition"),
        updated_template["changelog"].as_str()
    );
}

#[tokio::test]
async fn create_template_returns_infrastructure_requirements_when_provided() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Requirements Template",
            "slug": "requirements-template",
            "infrastructure_requirements": {
                "supported_clouds": ["hetzner", "aws"],
                "supported_os": ["ubuntu-22.04"],
                "min_ram_mb": 2048,
                "min_disk_gb": 20,
                "min_cpu_cores": 2
            }
        }),
    )
    .await;

    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response
        .json()
        .await
        .expect("Create response should be valid JSON");

    assert_eq!(
        json!({
            "supported_clouds": ["hetzner", "aws"],
            "supported_os": ["ubuntu-22.04"],
            "min_ram_mb": 2048,
            "min_disk_gb": 20,
            "min_cpu_cores": 2
        }),
        body["item"]["infrastructure_requirements"]
    );
}

#[tokio::test]
async fn update_template_persists_infrastructure_requirements() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template(
        &client,
        &app.address,
        "test-bearer-token",
        "Updatable Template",
        "updatable-template",
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let update_response = client
        .put(format!("{}/api/templates/{}", app.address, template_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "infrastructure_requirements": {
                "supported_clouds": ["digitalocean"],
                "min_ram_mb": 1024
            }
        }))
        .send()
        .await
        .expect("Failed to update template");
    assert_eq!(StatusCode::OK, update_response.status());

    let mine = list_my_templates(&client, &app.address, "test-bearer-token").await;
    let templates = mine["list"]
        .as_array()
        .expect("Mine response should contain a list");
    let template = templates
        .iter()
        .find(|template| template["slug"] == "updatable-template")
        .expect("Updated template should be present in my templates");

    assert_eq!(
        json!({
            "supported_clouds": ["digitalocean"],
            "min_ram_mb": 1024
        }),
        template["infrastructure_requirements"]
    );
}

#[tokio::test]
async fn create_template_persists_assets_from_initial_version_payload() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Asset Payload Template",
            "slug": "asset-payload-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            },
            "assets": [
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/template-1/versions/1.0.0/assets/abc12345/bundle.tgz",
                    "filename": "bundle.tgz",
                    "sha256": "abc12345",
                    "size": 2048,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ]
        }),
    )
    .await;

    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let persisted_assets: Value = sqlx::query_scalar(
        r#"SELECT assets FROM stack_template_version WHERE template_id = $1::uuid AND is_latest = true"#,
    )
    .bind(Uuid::parse_str(template_id).expect("Template id should be a UUID"))
    .fetch_one(&app.db_pool)
    .await
    .expect("Expected latest version assets to persist");

    assert_eq!(
        json!([
            {
                "storage_provider": "hetzner-object-storage",
                "bucket": "marketplace-assets-test",
                "key": "templates/template-1/versions/1.0.0/assets/abc12345/bundle.tgz",
                "filename": "bundle.tgz",
                "sha256": "abc12345",
                "size": 2048,
                "content_type": "application/gzip",
                "decompress": true
            }
        ]),
        persisted_assets
    );
}

#[tokio::test]
async fn list_my_templates_includes_latest_version_contract_fields() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Versioned Template",
            "slug": "versioned-template",
            "version": "1.3.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            },
            "changelog": "Adds runtime contract fields",
            "config_files": [
                {"path": "/etc/app/config.yaml", "content": "runtimeBundle: enabled"}
            ],
            "assets": [
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/versioned-template/versions/1.3.0/assets/abc12345/bundle.tgz",
                    "filename": "bundle.tgz",
                    "sha256": "abc12345",
                    "size": 1024,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ],
            "seed_jobs": [
                {"name": "seed-db", "command": "bin/seed-db.sh"}
            ],
            "post_deploy_hooks": [
                {"name": "warm-cache", "command": "bin/warm-cache.sh"}
            ],
            "update_mode_capabilities": {
                "mode_self_managed": true,
                "mode_managed_status_panel": true
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, response.status());

    let mine = list_my_templates(&client, &app.address, "test-bearer-token").await;
    let template = mine["list"]
        .as_array()
        .and_then(|templates| {
            templates
                .iter()
                .find(|template| template["slug"] == "versioned-template")
        })
        .expect("Versioned template should be listed");

    assert_eq!(json!("1.3.0"), template["version"]);
    assert_eq!(json!("Adds runtime contract fields"), template["changelog"]);
    assert_eq!(
        json!([{ "path": "/etc/app/config.yaml", "content": "runtimeBundle: enabled" }]),
        template["config_files"]
    );
    assert_eq!(
        json!(1),
        template["assets"]
            .as_array()
            .map(|items| items.len())
            .unwrap_or(0)
    );
    assert_eq!(
        json!(1),
        template["seed_jobs"]
            .as_array()
            .map(|items| items.len())
            .unwrap_or(0)
    );
    assert_eq!(
        json!(1),
        template["post_deploy_hooks"]
            .as_array()
            .map(|items| items.len())
            .unwrap_or(0)
    );
    assert_eq!(
        json!({
            "mode_self_managed": true,
            "mode_managed_status_panel": true
        }),
        template["update_mode_capabilities"]
    );
}

#[tokio::test]
async fn update_template_persists_latest_version_contract_fields_for_drafts() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Draft Contract Update Template",
            "slug": "draft-contract-update-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());

    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let update_response = client
        .put(format!("{}/api/templates/{}", app.address, template_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "version": "1.2.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.28" }
                }
            },
            "category_code": "developer-tools",
            "definition_format": "json",
            "changelog": "Adds draft update persistence",
            "required_plan_name": "professional",
            "config_files": [
                {
                    "path": "/etc/app/config.yaml",
                    "content": "runtimeBundle: enabled"
                }
            ],
            "assets": [
                {
                    "storage_provider": "hetzner-object-storage",
                    "bucket": "marketplace-assets-test",
                    "key": "templates/template-1/versions/1.2.0/assets/def67890/bundle.tgz",
                    "filename": "bundle.tgz",
                    "sha256": "def67890",
                    "size": 4096,
                    "content_type": "application/gzip",
                    "decompress": true
                }
            ],
            "seed_jobs": [
                {
                    "name": "seed-db",
                    "command": "bin/seed-db.sh"
                }
            ],
            "post_deploy_hooks": [
                {
                    "name": "warm-cache",
                    "command": "bin/warm-cache.sh"
                }
            ],
            "update_mode_capabilities": {
                "mode_self_managed": true,
                "mode_managed_status_panel": true
            }
        }))
        .send()
        .await
        .expect("Failed to update template");
    assert_eq!(StatusCode::OK, update_response.status());

    let latest_version: Value = sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
                'version', version,
                'stack_definition', stack_definition,
                'definition_format', definition_format,
                'changelog', changelog,
                'config_files', config_files,
                'assets', assets,
                'seed_jobs', seed_jobs,
                'post_deploy_hooks', post_deploy_hooks,
                'update_mode_capabilities', update_mode_capabilities
            )
            FROM stack_template_version
            WHERE template_id = $1::uuid AND is_latest = true"#,
    )
    .bind(Uuid::parse_str(template_id).expect("Template id should be a UUID"))
    .fetch_one(&app.db_pool)
    .await
    .expect("Expected latest version contract to persist");

    assert_eq!(json!("1.2.0"), latest_version["version"]);
    assert_eq!(json!("json"), latest_version["definition_format"]);
    assert_eq!(
        json!("Adds draft update persistence"),
        latest_version["changelog"]
    );
    assert_eq!(
        json!([{ "path": "/etc/app/config.yaml", "content": "runtimeBundle: enabled" }]),
        latest_version["config_files"]
    );
    assert_eq!(
        json!([
            {
                "storage_provider": "hetzner-object-storage",
                "bucket": "marketplace-assets-test",
                "key": "templates/template-1/versions/1.2.0/assets/def67890/bundle.tgz",
                "filename": "bundle.tgz",
                "sha256": "def67890",
                "size": 4096,
                "content_type": "application/gzip",
                "decompress": true
            }
        ]),
        latest_version["assets"]
    );
    assert_eq!(
        json!([{ "name": "seed-db", "command": "bin/seed-db.sh" }]),
        latest_version["seed_jobs"]
    );
    assert_eq!(
        json!([{ "name": "warm-cache", "command": "bin/warm-cache.sh" }]),
        latest_version["post_deploy_hooks"]
    );
    assert_eq!(
        json!({
            "mode_self_managed": true,
            "mode_managed_status_panel": true
        }),
        latest_version["update_mode_capabilities"]
    );

    let template_fields: Value = sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
                'category_code', c.name,
                'required_plan_name', t.required_plan_name
            )
            FROM stack_template t
            LEFT JOIN stack_category c ON c.id = t.category_id
            WHERE t.id = $1::uuid"#,
    )
    .bind(Uuid::parse_str(template_id).expect("Template id should be a UUID"))
    .fetch_one(&app.db_pool)
    .await
    .expect("Expected template metadata to persist");

    assert_eq!(json!("developer-tools"), template_fields["category_code"]);
    // The author sent "professional"; the buyer's required plan is admin-only.
    assert_eq!(Value::Null, template_fields["required_plan_name"]);
}

#[tokio::test]
async fn create_template_ignores_author_required_plan_name() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Plan Escalation Template",
            "slug": "plan-escalation-template",
            "required_plan_name": "enterprise",
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response.json().await.expect("valid JSON");
    let template_id = body["item"]["id"].as_str().expect("template id");

    let stored: Option<String> =
        sqlx::query_scalar("SELECT required_plan_name FROM stack_template WHERE id = $1::uuid")
            .bind(Uuid::parse_str(template_id).expect("uuid"))
            .fetch_one(&app.db_pool)
            .await
            .expect("template row");
    assert_eq!(None, stored);
}

#[tokio::test]
async fn create_template_returns_public_ports_when_provided() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Ports Template",
            "slug": "ports-template",
            "public_ports": [
                {"name": "web", "port": 8080},
                {"name": "https", "port": 443}
            ]
        }),
    )
    .await;

    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response
        .json()
        .await
        .expect("Create response should be valid JSON");

    assert_eq!(
        json!([
            {"name": "web", "port": 8080},
            {"name": "https", "port": 443}
        ]),
        body["item"]["public_ports"]
    );
}

#[tokio::test]
async fn create_template_returns_vendor_url_when_provided() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Vendor Template",
            "slug": "vendor-template",
            "vendor_url": "https://example.com"
        }),
    )
    .await;

    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response
        .json()
        .await
        .expect("Create response should be valid JSON");

    assert_eq!(
        "https://example.com",
        body["item"]["vendor_url"]
            .as_str()
            .expect("vendor_url should be a string")
    );
}

#[tokio::test]
async fn update_template_persists_public_ports_and_vendor_url() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template(
        &client,
        &app.address,
        "test-bearer-token",
        "Updatable Template",
        "updatable-ports-template",
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());

    let template_id = create_response
        .json::<Value>()
        .await
        .expect("Create response should be valid JSON")["item"]["id"]
        .as_str()
        .expect("id should be a string")
        .to_string();

    let update_response = client
        .put(format!("{}/api/templates/{}", app.address, template_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "public_ports": [{"name": "app", "port": 3000}],
            "vendor_url": "https://app.example.com/docs"
        }))
        .send()
        .await
        .expect("Failed to send template update request");

    assert_eq!(StatusCode::OK, update_response.status());

    update_response
        .json::<Value>()
        .await
        .expect("Update response should be valid JSON");

    let response = list_my_templates(&client, &app.address, "test-bearer-token").await;
    let template = response
        .get("list")
        .and_then(|list| list.get(0))
        .expect("Should return updated template");

    assert_eq!(
        json!([{"name": "app", "port": 3000}]),
        template["public_ports"]
    );
    assert_eq!(
        "https://app.example.com/docs",
        template["vendor_url"]
            .as_str()
            .expect("vendor_url should be a string")
    );
}

#[tokio::test]
async fn submit_template_sends_template_submitted_webhook() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();
    let mock_user_service = MockServer::start().await;
    let _url_server_user = EnvGuard::set("URL_SERVER_USER", &mock_user_service.uri());
    let _user_service_url = EnvGuard::set("USER_SERVICE_URL", &mock_user_service.uri());
    let _user_service_base_url = EnvGuard::set("USER_SERVICE_BASE_URL", &mock_user_service.uri());
    let _stacker_service_token = EnvGuard::set("STACKER_SERVICE_TOKEN", "stacker-test-token");

    Mock::given(method("POST"))
        .and(path("/marketplace/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "message": "ok",
            "product_id": null
        })))
        .mount(&mock_user_service)
        .await;

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Submit Notification Template",
            "slug": "submit-notification-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "stack_definition": { "services": {} }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&serde_json::json!({
            "confirm_no_secrets": true
        }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::OK, submit_response.status());

    // The submit webhook is dispatched from a detached `tokio::spawn`, so it
    // reaches the mock some time after the response — a fixed 200 ms sleep
    // raced a loaded CI runner and failed the suite at random (the same fix
    // already used in tests/marketplace_admin_review.rs).
    let webhook_request = wait_for_submit_webhook(&mock_user_service)
        .await
        .expect("Submit should send marketplace webhook");
    let payload: Value =
        serde_json::from_slice(&webhook_request.body).expect("Webhook body should be valid JSON");

    assert_eq!("template_submitted", payload["action"]);
    assert_eq!(template_id, payload["stack_template_id"]);
    assert_eq!("submit-notification-template", payload["code"]);
}

#[tokio::test]
async fn asset_presign_and_finalize_persist_marketplace_asset_metadata() {
    let app = match common::spawn_app_with_test_auth_configuration(
        marketplace_storage_test_configuration(),
    )
    .await
    {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Asset Template",
            "slug": "asset-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());

    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id")
        .to_string();

    let presign_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/presign",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "filename": "bundle.tgz",
            "sha256": "abc12345",
            "size": 2048,
            "content_type": "application/gzip",
            "fetch_target": "/bootstrap/bundle.tgz",
            "immutable": true
        }))
        .send()
        .await
        .expect("Failed to presign asset upload");
    assert_eq!(StatusCode::OK, presign_response.status());

    let presign_body: Value = presign_response
        .json()
        .await
        .expect("Presign response should be valid JSON");
    let asset = presign_body["item"]["asset"].clone();
    let asset_key = asset["key"]
        .as_str()
        .expect("Asset key should be returned")
        .to_string();

    assert_eq!("PUT", presign_body["item"]["method"]);
    assert_eq!(
        Some("AES256"),
        presign_body["item"]["headers"]["x-amz-server-side-encryption"].as_str()
    );
    assert!(presign_body["item"]["url"]
        .as_str()
        .expect("Presigned upload URL should be a string")
        .contains("X-Amz-Signature="));
    assert!(
        asset_key.contains("/versions/1.0.0/assets/abc12345/bundle.tgz"),
        "Asset key should use the immutable versioned layout"
    );

    let finalize_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/finalize",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "bucket": asset["bucket"],
            "key": asset["key"],
            "filename": asset["filename"],
            "sha256": asset["sha256"],
            "size": asset["size"],
            "content_type": asset["content_type"],
            "fetch_target": asset["fetch_target"],
            "immutable": true
        }))
        .send()
        .await
        .expect("Failed to finalize asset upload");
    assert_eq!(StatusCode::OK, finalize_response.status());

    let finalize_body: Value = finalize_response
        .json()
        .await
        .expect("Finalize response should be valid JSON");
    let persisted_assets = finalize_body["item"]
        .as_array()
        .expect("Finalize should return the latest version asset list");
    assert_eq!(1, persisted_assets.len());
    assert_eq!(asset_key, persisted_assets[0]["key"]);

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let detail_response = client
        .get(format!("{}/api/v1/templates/asset-template", app.address))
        .send()
        .await
        .expect("Failed to fetch template detail");
    assert_eq!(StatusCode::OK, detail_response.status());

    let detail_body: Value = detail_response
        .json()
        .await
        .expect("Detail response should be valid JSON");
    let detail_assets = detail_body["item"]["latest_version"]["assets"]
        .as_array()
        .expect("Approved template detail should expose latest version assets");
    assert_eq!(1, detail_assets.len());
    assert_eq!(asset_key, detail_assets[0]["key"]);

    let download_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/presign-download",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "key": asset_key }))
        .send()
        .await
        .expect("Failed to presign asset download");
    assert_eq!(StatusCode::OK, download_response.status());

    let download_body: Value = download_response
        .json()
        .await
        .expect("Download presign response should be valid JSON");
    assert_eq!("GET", download_body["item"]["method"]);
    assert!(download_body["item"]["url"]
        .as_str()
        .expect("Presigned download URL should be a string")
        .contains("X-Amz-Signature="));
}

#[tokio::test]
async fn approved_template_assets_are_read_only() {
    let app = match common::spawn_app_with_test_auth_configuration(
        marketplace_storage_test_configuration(),
    )
    .await
    {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Approved Asset Template",
            "slug": "approved-asset-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());

    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id")
        .to_string();

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let presign_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/presign",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "filename": "bundle.tgz",
            "sha256": "abc12345",
            "size": 2048
        }))
        .send()
        .await
        .expect("Failed to presign asset upload");
    assert_eq!(StatusCode::BAD_REQUEST, presign_response.status());
    let presign_body: Value = presign_response
        .json()
        .await
        .expect("Presign error should be valid JSON");
    assert!(presign_body["message"]
        .as_str()
        .expect("Error response should include a message")
        .contains("read-only"));

    let finalize_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/finalize",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "bucket": "marketplace-assets-test",
            "key": "templates/fake/versions/1.0.0/assets/abc12345/bundle.tgz",
            "filename": "bundle.tgz",
            "sha256": "abc12345",
            "size": 2048
        }))
        .send()
        .await
        .expect("Failed to finalize asset upload");
    assert_eq!(StatusCode::BAD_REQUEST, finalize_response.status());
    let finalize_body: Value = finalize_response
        .json()
        .await
        .expect("Finalize error should be valid JSON");
    assert!(finalize_body["message"]
        .as_str()
        .expect("Error response should include a message")
        .contains("read-only"));
}

#[tokio::test]
async fn finalize_asset_rejects_tampered_bucket_or_key() {
    let app = match common::spawn_app_with_test_auth_configuration(
        marketplace_storage_test_configuration(),
    )
    .await
    {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Tamper Guard Template",
            "slug": "tamper-guard-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:latest" }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());

    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id")
        .to_string();

    let presign_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/presign",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "filename": "bundle.tgz",
            "sha256": "abc12345",
            "size": 2048,
            "content_type": "application/gzip"
        }))
        .send()
        .await
        .expect("Failed to presign asset upload");
    assert_eq!(StatusCode::OK, presign_response.status());

    let presign_body: Value = presign_response
        .json()
        .await
        .expect("Presign response should be valid JSON");
    let asset = presign_body["item"]["asset"].clone();

    let finalize_response = client
        .post(format!(
            "{}/api/v1/templates/{}/assets/finalize",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "bucket": "marketplace-assets-prod",
            "key": "templates/other-template/versions/1.0.0/assets/abc12345/bundle.tgz",
            "filename": asset["filename"],
            "sha256": asset["sha256"],
            "size": asset["size"],
            "content_type": asset["content_type"]
        }))
        .send()
        .await
        .expect("Failed to finalize tampered asset upload");
    assert_eq!(StatusCode::BAD_REQUEST, finalize_response.status());
}

#[tokio::test]
async fn create_template_persists_extended_version_contract_in_public_detail() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Contract Mirror Template",
            "slug": "contract-mirror-template",
            "version": "1.0.0",
            "stack_definition": {
                "services": {
                    "web": { "image": "nginx:1.27" }
                }
            },
            "definition_format": "json",
            "changelog": "Initial marketplace release with config files and lifecycle hooks.",
            "config_files": [
                {
                    "path": "/etc/nginx/conf.d/default.conf",
                    "content": "server { listen 80; server_name _; }",
                    "encoding": "utf-8",
                    "mode": "0644",
                    "target_service": "nginx",
                    "description": "Base nginx vhost config"
                }
            ],
            "seed_jobs": [
                {
                    "name": "db-seed",
                    "image": "postgres:16",
                    "command": ["psql", "-f", "/bootstrap/init.sql"],
                    "execution_scope": "container",
                    "timeout_seconds": 900,
                    "retry_limit": 1,
                    "env": {
                        "PGDATABASE": "app"
                    },
                    "idempotency_key": "seed-db-v1"
                }
            ],
            "post_deploy_hooks": [
                {
                    "name": "warm-cache",
                    "command": "node scripts/warm-cache.js",
                    "execution_scope": "container",
                    "timeout_seconds": 300,
                    "retry_limit": 0,
                    "env": {
                        "NODE_ENV": "production"
                    },
                    "idempotency_key": "warm-cache-v1"
                }
            ],
            "update_mode_capabilities": {
                "mode_self_managed": true,
                "mode_managed_status_panel": true,
                "supports_rollback": true,
                "requires_backup": true,
                "backup_providers": ["managed", "snapshot"]
            }
        }),
    )
    .await;

    assert_eq!(StatusCode::CREATED, response.status());

    let body: Value = response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let detail_response = client
        .get(format!(
            "{}/api/v1/templates/contract-mirror-template",
            app.address
        ))
        .send()
        .await
        .expect("Failed to fetch template detail");
    assert_eq!(StatusCode::OK, detail_response.status());

    let detail_body: Value = detail_response
        .json()
        .await
        .expect("Detail response should be valid JSON");
    let latest_version = &detail_body["item"]["latest_version"];

    assert_eq!(
        "Initial marketplace release with config files and lifecycle hooks.",
        latest_version["changelog"]
    );
    assert_eq!(
        json!([
            {
                "path": "/etc/nginx/conf.d/default.conf",
                "content": "server { listen 80; server_name _; }",
                "encoding": "utf-8",
                "mode": "0644",
                "target_service": "nginx",
                "description": "Base nginx vhost config"
            }
        ]),
        latest_version["config_files"]
    );
    assert_eq!(
        json!([
            {
                "name": "db-seed",
                "image": "postgres:16",
                "command": ["psql", "-f", "/bootstrap/init.sql"],
                "execution_scope": "container",
                "timeout_seconds": 900,
                "retry_limit": 1,
                "env": {
                    "PGDATABASE": "app"
                },
                "idempotency_key": "seed-db-v1"
            }
        ]),
        latest_version["seed_jobs"]
    );
    assert_eq!(
        json!([
            {
                "name": "warm-cache",
                "command": "node scripts/warm-cache.js",
                "execution_scope": "container",
                "timeout_seconds": 300,
                "retry_limit": 0,
                "env": {
                    "NODE_ENV": "production"
                },
                "idempotency_key": "warm-cache-v1"
            }
        ]),
        latest_version["post_deploy_hooks"]
    );
    assert_eq!(
        json!({
            "mode_self_managed": true,
            "mode_managed_status_panel": true,
            "supports_rollback": true,
            "requires_backup": true,
            "backup_providers": ["managed", "snapshot"]
        }),
        latest_version["update_mode_capabilities"]
    );
}

#[tokio::test]
async fn submit_template_without_source_project_id_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "No Source Project Template",
            "slug": "no-source-project-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "stack_definition": { "services": {} }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::BAD_REQUEST, submit_response.status());
}

#[tokio::test]
async fn submit_template_with_source_project_but_no_successful_deployment_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Undeployed Source Project Template",
            "slug": "undeployed-source-project-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "stack_definition": { "services": {} }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::BAD_REQUEST, submit_response.status());
}

#[tokio::test]
async fn submit_template_with_successful_deployment_is_accepted() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Deployed Source Project Template",
            "slug": "deployed-source-project-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "stack_definition": { "services": {} }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::OK, submit_response.status());
}

#[tokio::test]
async fn submit_template_with_undeclared_secret_shaped_field_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Undeclared Secret Template",
            "slug": "undeclared-secret-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "stack_definition": {
                "services": {
                    "auth": { "environment": { "JWT_SECRET": "dev-only-value" } }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::BAD_REQUEST, submit_response.status());
    let body: Value = submit_response
        .json()
        .await
        .expect("Bad request response should be valid JSON");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("JWT_SECRET"),
        "Rejection message should name the undeclared field: {message}"
    );
}

#[tokio::test]
async fn submit_template_with_generated_policy_for_secret_field_is_accepted() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Declared Secret Template",
            "slug": "declared-secret-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "stack_definition": {
                "services": {
                    "auth": { "environment": { "JWT_SECRET": "dev-only-value" } }
                }
            },
            "config_contract": {
                "services": {
                    "auth": {
                        "fields": {
                            "JWT_SECRET": { "mutability": "generated", "type": "hex", "length": 32 }
                        }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    let submit_response = client
        .post(format!(
            "{}/api/templates/{}/submit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review");
    assert_eq!(StatusCode::OK, submit_response.status());
}

#[tokio::test]
async fn create_handler_updates_approved_template_metadata() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Approved Metadata Template",
            "slug": "approved-metadata-template",
            "version": "1.0.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.27" } } }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let template_id = create_response
        .json::<Value>()
        .await
        .expect("Create response should be valid JSON")["item"]["id"]
        .as_str()
        .expect("Template id should be a string")
        .to_string();

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let update_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Approved Metadata Template v2",
            "slug": "approved-metadata-template",
            "version": "1.0.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } }
        }),
    )
    .await;
    assert_eq!(
        StatusCode::CREATED,
        update_response.status(),
        "POST /api/templates should succeed for approved templates (uses update_metadata_for_resubmit)"
    );
    let body: Value = update_response
        .json()
        .await
        .expect("Update response should be valid JSON");
    assert_eq!(
        "Approved Metadata Template v2",
        body["item"]["name"]
            .as_str()
            .expect("name should be a string"),
        "Template name should be updated"
    );
}

/// A template in the review queue is frozen until an admin decides on it.
/// `create_handler` used to route these statuses into
/// `update_metadata_for_resubmit`, which refuses them, and answered 500.
#[tokio::test]
async fn create_handler_refuses_to_update_template_under_review() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    for status in ["submitted", "under_review"] {
        let slug = format!("frozen-{}-template", status.replace('_', "-"));

        let create_response = create_template_with_body(
            &client,
            &app.address,
            "test-bearer-token",
            json!({
                "name": "Frozen Template",
                "slug": slug,
                "version": "1.0.0",
                "stack_definition": { "services": { "web": { "image": "nginx:1.27" } } }
            }),
        )
        .await;
        assert_eq!(StatusCode::CREATED, create_response.status());
        let template_id = Uuid::parse_str(
            create_response
                .json::<Value>()
                .await
                .expect("Create response should be valid JSON")["item"]["id"]
                .as_str()
                .expect("Template id should be a string"),
        )
        .expect("Template id should be a UUID");

        sqlx::query(r#"UPDATE stack_template SET status = $2 WHERE id = $1"#)
            .bind(template_id)
            .bind(status)
            .execute(&app.db_pool)
            .await
            .expect("Failed to set template status");

        let update_response = create_template_with_body(
            &client,
            &app.address,
            "test-bearer-token",
            json!({
                "name": "Frozen Template v2",
                "slug": slug,
                "version": "1.0.0",
                "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } }
            }),
        )
        .await;
        assert_eq!(
            StatusCode::CONFLICT,
            update_response.status(),
            "POST /api/templates must refuse a {} template with 409",
            status
        );

        let (name, persisted_status): (String, String) =
            sqlx::query_as(r#"SELECT name, status FROM stack_template WHERE id = $1"#)
                .bind(template_id)
                .fetch_one(&app.db_pool)
                .await
                .expect("Template should still exist");
        assert_eq!(
            "Frozen Template", name,
            "{} template name must not change",
            status
        );
        assert_eq!(status, persisted_status);

        let definition: Value = sqlx::query_scalar(
            r#"SELECT stack_definition FROM stack_template_version
               WHERE template_id = $1 AND is_latest = true"#,
        )
        .bind(template_id)
        .fetch_one(&app.db_pool)
        .await
        .expect("Latest version should still exist");
        assert_eq!(
            json!({ "services": { "web": { "image": "nginx:1.27" } } }),
            definition,
            "{} template stack definition must not change under the reviewer",
            status
        );
    }
}

#[tokio::test]
async fn resubmit_approved_template_with_new_version_preserves_source_project_id() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Resubmit Version Template",
            "slug": "resubmit-version-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_project_id": project_id,
            "version": "1.0.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.27" } } }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let template_id = create_response
        .json::<Value>()
        .await
        .expect("Create response should be valid JSON")["item"]["id"]
        .as_str()
        .expect("Template id should be a string")
        .to_string();

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let resubmit_response = client
        .post(format!(
            "{}/api/templates/{}/resubmit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "version": "1.1.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } },
            "confirm_no_secrets": true,
            "source_project_id": project_id
        }))
        .send()
        .await
        .expect("Failed to resubmit template");
    assert_eq!(
        StatusCode::OK,
        resubmit_response.status(),
        "Resubmit with new version should succeed even when source_project_id was on the old version"
    );

    let stored_source_id: Option<i32> = sqlx::query_scalar(
        r#"SELECT source_project_id FROM stack_template_version
           WHERE template_id = $1::uuid AND is_latest = true"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to query latest version source_project_id");
    assert_eq!(
        Some(project_id),
        stored_source_id,
        "source_project_id should be persisted on the new version after resubmit"
    );

    let template_status: String =
        sqlx::query_scalar(r#"SELECT status FROM stack_template WHERE id = $1::uuid"#)
            .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
            .fetch_one(&app.db_pool)
            .await
            .expect("Failed to query template status");
    assert_eq!(
        "submitted", template_status,
        "Template should be in submitted status after resubmit"
    );
}

/// Listing descriptions accepted by the marketplace review checklist
/// (`docs/MARKETPLACE_PUBLISH.md` "Required metadata"): short 20-200 chars,
/// long 100-5000 chars. The submit gate rejects anything outside those ranges.
const VALID_SHORT_DESCRIPTION: &str =
    "Self-hosted invoicing stack for small teams and freelancers.";
const VALID_LONG_DESCRIPTION: &str =
    "Deploy a complete self-hosted invoicing platform: invoicing, \
recurring billing, client portal and email notifications come pre-wired with a database and \
background workers, ready for production use on a fresh server.";

async fn create_listing_template(app: &common::TestApp, body: Value) -> String {
    let client = Client::new();
    let create_response =
        create_template_with_body(&client, &app.address, "test-bearer-token", body).await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    create_response
        .json::<Value>()
        .await
        .expect("Create response should be valid JSON")["item"]["id"]
        .as_str()
        .expect("Created template should include an id")
        .to_string()
}

async fn submit_template_for_review(
    client: &Client,
    address: &str,
    template_id: &str,
) -> reqwest::Response {
    client
        .post(format!("{}/api/templates/{}/submit", address, template_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "confirm_no_secrets": true }))
        .send()
        .await
        .expect("Failed to submit template for review")
}

#[tokio::test]
async fn submit_template_without_listing_descriptions_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let template_id = create_listing_template(
        &app,
        json!({
            "name": "No Listing Description Template",
            "slug": "no-listing-description-template",
            "source_project_id": project_id,
            "stack_definition": { "services": {} }
        }),
    )
    .await;

    let submit_response = submit_template_for_review(&client, &app.address, &template_id).await;
    assert_eq!(
        StatusCode::BAD_REQUEST,
        submit_response.status(),
        "Submitting without listing descriptions must be rejected before review"
    );
    let body: Value = submit_response
        .json()
        .await
        .expect("Bad request response should be valid JSON");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("description"),
        "Rejection message should name the missing description: {message}"
    );
}

#[tokio::test]
async fn submit_template_with_too_short_listing_descriptions_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let template_id = create_listing_template(
        &app,
        json!({
            "name": "Short Listing Description Template",
            "slug": "short-listing-description-template",
            "source_project_id": project_id,
            "short_description": "AI helpdesk",
            "long_description": "Missing long description",
            "stack_definition": { "services": {} }
        }),
    )
    .await;

    let submit_response = submit_template_for_review(&client, &app.address, &template_id).await;
    assert_eq!(
        StatusCode::BAD_REQUEST,
        submit_response.status(),
        "Submitting with too-short listing descriptions must be rejected before review"
    );
    let body: Value = submit_response
        .json()
        .await
        .expect("Bad request response should be valid JSON");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("too short"),
        "Rejection message should say the description is too short: {message}"
    );
}

#[tokio::test]
async fn resubmit_without_descriptions_keeps_stored_ones() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let template_id = create_listing_template(
        &app,
        json!({
            "name": "Resubmit Keeps Descriptions Template",
            "slug": "resubmit-keeps-descriptions-template",
            "source_project_id": project_id,
            "version": "1.0.0",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "stack_definition": { "services": { "web": { "image": "nginx:1.27" } } }
        }),
    )
    .await;

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let resubmit_response = client
        .post(format!(
            "{}/api/templates/{}/resubmit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "version": "1.1.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } },
            "confirm_no_secrets": true,
            "source_project_id": project_id
        }))
        .send()
        .await
        .expect("Failed to resubmit template");
    assert_eq!(
        StatusCode::OK,
        resubmit_response.status(),
        "Resubmit without description fields must fall back to the stored listing descriptions"
    );
}

#[tokio::test]
async fn resubmit_with_too_short_long_description_is_rejected() {
    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    common::create_test_deployment(
        &app.db_pool,
        "test_user_id",
        project_id,
        &format!("dpl-{}", Uuid::new_v4()),
    )
    .await;

    let template_id = create_listing_template(
        &app,
        json!({
            "name": "Resubmit Short Long Description Template",
            "slug": "resubmit-short-long-description-template",
            "source_project_id": project_id,
            "version": "1.0.0",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "stack_definition": { "services": { "web": { "image": "nginx:1.27" } } }
        }),
    )
    .await;

    sqlx::query(
        r#"UPDATE stack_template SET status = 'approved', approved_at = NOW() WHERE id = $1"#,
    )
    .bind(Uuid::parse_str(&template_id).expect("Template id should be a UUID"))
    .execute(&app.db_pool)
    .await
    .expect("Failed to mark template approved");

    let resubmit_response = client
        .post(format!(
            "{}/api/templates/{}/resubmit",
            app.address, template_id
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "version": "1.1.0",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": "Missing long description",
            "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } },
            "confirm_no_secrets": true,
            "source_project_id": project_id
        }))
        .send()
        .await
        .expect("Failed to resubmit template");
    assert_eq!(
        StatusCode::BAD_REQUEST,
        resubmit_response.status(),
        "Resubmit must not shrink the long description below the review minimum"
    );
    let body: Value = resubmit_response
        .json()
        .await
        .expect("Bad request response should be valid JSON");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("too short"),
        "Rejection message should say the description is too short: {message}"
    );
}

// BUGS.md #30: a catalogue copy that lags its source repository must be
// visible, not inferred — the version carries the git commit it was published
// from, and the public detail response surfaces it.
#[tokio::test]
async fn template_detail_surfaces_the_source_commit() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use chrono::{Duration, Utc};

    let _env_lock = env_lock().lock().expect("env lock should be available");
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    // The approval publishes the template through the User Service webhook.
    let mock_user_service = MockServer::start().await;
    let _url_server_user = EnvGuard::set("URL_SERVER_USER", &mock_user_service.uri());
    let _user_service_url = EnvGuard::set("USER_SERVICE_URL", &mock_user_service.uri());
    let _user_service_base_url = EnvGuard::set("USER_SERVICE_BASE_URL", &mock_user_service.uri());
    Mock::given(method("POST"))
        .and(path("/marketplace/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "message": "ok",
            "product_id": null
        })))
        .mount(&mock_user_service)
        .await;

    let create_response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Provenance Template",
            "slug": "provenance-template",
            "short_description": VALID_SHORT_DESCRIPTION,
            "long_description": VALID_LONG_DESCRIPTION,
            "source_commit": "9e107d9d372bb6826bd81d3542a419d6",
            "stack_definition": { "services": {} }
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, create_response.status());
    let create_body: Value = create_response
        .json()
        .await
        .expect("Create response should be valid JSON");
    let template_id = create_body["item"]["id"]
        .as_str()
        .expect("Created template should include an id");

    // Admin JWT (same shape as tests/marketplace_admin_review.rs).
    let header = json!({"alg": "HS256", "typ": "JWT"});
    let payload = json!({
        "role": "admin_service",
        "email": "ops@test.com",
        "exp": (Utc::now() + Duration::minutes(30)).timestamp(),
    });
    let header_b64 = URL_SAFE_NO_PAD.encode(header.to_string());
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload.to_string());
    let admin_jwt = format!(
        "{}.{}.{}",
        header_b64,
        payload_b64,
        common::sign_test_jwt(&header_b64, &payload_b64)
    );

    let approve_response = client
        .post(format!(
            "{}/api/admin/templates/{}/approve",
            app.address, template_id
        ))
        .header("Authorization", format!("Bearer {}", admin_jwt))
        .json(&json!({
            "decision": "approved",
            "reason": "Looks good."
        }))
        .send()
        .await
        .expect("Failed to send admin approval request");
    assert_eq!(StatusCode::OK, approve_response.status());

    let detail: Value = client
        .get(format!("{}/api/templates/provenance-template", app.address))
        .send()
        .await
        .expect("Failed to fetch template detail")
        .json()
        .await
        .expect("Detail response should be valid JSON");

    assert_eq!(
        "9e107d9d372bb6826bd81d3542a419d6",
        detail["item"]["latest_version"]["source_commit"]
            .as_str()
            .expect("source_commit must be surfaced in the API response"),
    );
}

#[tokio::test]
async fn create_template_rejects_markup_in_short_description() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    let client = Client::new();

    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Markup Template",
            "slug": "markup-short-description-template",
            "short_description": "Great app <img src=x onerror=alert(1)>",
        }),
    )
    .await;
    assert_eq!(StatusCode::BAD_REQUEST, response.status());

    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stack_template WHERE slug = $1")
        .bind("markup-short-description-template")
        .fetch_one(&app.db_pool)
        .await
        .expect("count");
    assert_eq!(0, stored);

    // Plain text with a literal '<' is still accepted.
    let response = create_template_with_body(
        &client,
        &app.address,
        "test-bearer-token",
        json!({
            "name": "Plain Template",
            "slug": "plain-short-description-template",
            "short_description": "Deploys in < 5 minutes",
        }),
    )
    .await;
    assert_eq!(StatusCode::CREATED, response.status());
}
