//! Stack Builder's "Dockerhub Image" fields feed the user-level registry
//! credential (R6 of `previews/docs/PLAN-registry-credentials.md`): one input
//! feeds both mechanisms — the Docker Hub image check and the multi-provider
//! user-level registry-auth (R2) — the password reaches Vault only, and the
//! stored project form keeps no plaintext.
//!
//! Route behavior of `PUT/GET /api/v1/registry-auth` itself is pinned by
//! `tests/user_registry_auth.rs` (metadata-only round trip, fallback order) and
//! `tests/registry_access_probe.rs` (probe accepts / rejects / unreachable).
//! `deploy_app` enrichment is pinned by
//! `tests/user_registry_auth.rs::test_deploy_app_picks_up_the_user_registry_auth`;
//! this file proves the builder-saved credential flows into that same store.

mod common;

use serde_json::{json, Value};
use stacker::configuration::{get_configuration, Settings};
use stacker::services::VaultService;
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USER_PASSWORD: &str = "builder-registry-marker";
const CREDENTIAL_KEEPER_PASSWORD: &str = "keeper-registry-marker";

#[allow(dead_code)]
static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();

async fn app() -> Option<common::TestAppWithVaultFresh> {
    let app = common::get_or_init_vault_app_fresh(&APP).await?;
    static WIRING: OnceCell<()> = OnceCell::const_new();
    WIRING
        .get_or_init(|| async {
            common::mount_vault_kv_mock(app.vault_server).await;
        })
        .await;
    Some(app)
}

fn settings() -> Settings {
    let mut configuration = get_configuration().expect("Failed to get configuration");
    let app = APP.get().expect("app not spawned");
    configuration.vault.address = app.vault_server.uri();
    configuration.vault.token = "test-vault-token".to_string();
    configuration.vault.api_prefix = "v1".to_string();
    configuration.vault.agent_path_prefix = "agent".to_string();
    configuration
}

fn vault() -> VaultService {
    VaultService::from_settings(&settings().vault).expect("vault service")
}

/// The user-level credential as it sits in Vault, if stored at all.
async fn stored_user_credential() -> Option<Value> {
    let vault = vault();
    let stored = vault
        .fetch_secret_value(&vault.user_registry_auth_path(common::USER_A_ID))
        .await
        .ok()?;
    Some(serde_json::from_str(&stored).expect("stored credential is json"))
}

/// The Vault KV mock is one stateful store for the whole test binary (under
/// `cargo test`); drop any credential left by a previous test so assertions
/// about absence mean what they say.
async fn clear_user_credential() {
    let vault = vault();
    let _ = vault
        .delete_secret_value(&vault.user_registry_auth_path(common::USER_A_ID))
        .await;
}

/// The standard Bearer challenge; `token_status` is what the token endpoint
/// answers to the credential (200 accepts, 401 rejects).
async fn mock_registry(token_status: u16) -> MockServer {
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/"))
        .respond_with(
            ResponseTemplate::new(401).insert_header(
                "WWW-Authenticate",
                format!(
                    "Bearer realm=\"{}/token\",service=\"test-registry\"",
                    registry.uri()
                )
                .as_str(),
            ),
        )
        .mount(&registry)
        .await;
    let token_response = if token_status == 200 {
        ResponseTemplate::new(200).set_body_json(json!({"token": "probe-token"}))
    } else {
        ResponseTemplate::new(token_status)
    };
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(token_response)
        .mount(&registry)
        .await;
    registry
}

/// A Stack Builder form whose single web app carries the dockerhub_* fields
/// and points at `registry_image`. `custom: true` skips the Docker Hub
/// connector's image check so these tests stay hermetic.
fn project_payload(stack_code: &str, registry_image: &str, user: &str, password: &str) -> Value {
    let mut web = json!({
        "_id": "web-1",
        "name": "Website",
        "code": "website",
        "type": "web",
        "custom": true,
        "dockerhub_image": registry_image,
        "domain": "example.com",
        "restart": "always",
        "network": ["default-network"],
        "environment": [],
        "shared_ports": [{"host_port": "80", "container_port": "8080"}],
        "volumes": []
    });
    if !user.is_empty() {
        web["dockerhub_user"] = json!(user);
    }
    if !password.is_empty() {
        web["dockerhub_password"] = json!(password);
    }
    json!({
        "custom": {
            "custom_stack_code": stack_code,
            "project_name": format!("Project {stack_code}"),
            "networks": [{"id": "default-network", "name": "default_network"}],
            "web": [web],
            "service": [],
            "feature": []
        }
    })
}

async fn create_project(address: &str, payload: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{address}/project"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(payload)
        .send()
        .await
        .expect("create project request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn update_project(address: &str, id: i32, payload: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .put(format!("{address}/project/{id}"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(payload)
        .send()
        .await
        .expect("update project request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn get_project_json(address: &str, id: i32) -> Value {
    let response = reqwest::Client::new()
        .get(format!("{address}/project/{id}"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get project request");
    response.json().await.expect("project body is json")
}

/// `project.metadata` / `project.request_json` straight from the DB.
async fn stored_form(pool: &sqlx::PgPool, id: i32) -> (Value, Value) {
    sqlx::query_as::<_, (Value, Value)>("SELECT metadata, request_json FROM project WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("project row")
}

async fn put_user_registry_auth(
    address: &str,
    username: &str,
    password: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .put(format!("{address}/api/v1/registry-auth"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            // A closed loopback port: the access probe cannot reach it, so the
            // credential is stored with `access: "unreachable"` and the fixture
            // stays hermetic (no live registry).
            "registry": "http://127.0.0.1:9",
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .expect("put registry auth")
}

/// A project row seeded straight into the DB with a plaintext password in
/// both form blobs — bypassing every save path, so only the read API stands
/// between this row and the wire.
async fn insert_project_with_plaintext_password(pool: &sqlx::PgPool, password: &str) -> i32 {
    let metadata = json!({
        "custom": {
            "custom_stack_code": "r6-plaintext",
            "web": [{
                "_id": "web-1",
                "name": "Website",
                "code": "website",
                "type": "web",
                "custom": true,
                "dockerhub_image": "example/app:1.0",
                "dockerhub_user": "plain-user",
                "dockerhub_password": password
            }]
        }
    })
    .to_string();
    let request_json = json!({
        "custom": {
            "custom_stack_code": "r6-plaintext",
            "web": [{
                "_id": "web-1",
                "name": "Website",
                "code": "website",
                "type": "web",
                "custom": true,
                "dockerhub_image": "example/app:1.0",
                "dockerhub_user": "plain-user",
                "dockerhub_password": password
            }]
        }
    })
    .to_string();
    sqlx::query_scalar(
        r#"INSERT INTO project (stack_id, user_id, name, metadata, request_json, is_protected, created_at, updated_at)
        VALUES (gen_random_uuid(), $1, 'R6 Plaintext', $2::jsonb, $3::jsonb, false, NOW(), NOW())
        RETURNING id"#,
    )
    .bind(common::USER_A_ID)
    .bind(metadata)
    .bind(request_json)
    .fetch_one(pool)
    .await
    .expect("insert plaintext project")
}

#[tokio::test]
async fn test_saving_a_project_with_dockerhub_fields_stores_the_user_registry_credential() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let registry = mock_registry(200).await;
    let registry_image = format!("{}/team/app:1.0", registry.address());

    let (status, body) = create_project(
        &app.address,
        &project_payload(
            "r6-credential",
            &registry_image,
            "builder-user",
            USER_PASSWORD,
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let credential = stored_user_credential()
        .await
        .expect("the dockerhub fields must reach the user-level registry credential in Vault");
    assert_eq!(credential["username"], "builder-user", "{credential}");
    assert_eq!(credential["password"], USER_PASSWORD, "{credential}");
    assert_eq!(
        credential["registry"],
        format!("http://{}", registry.address()),
        "{credential}"
    );

    let project_id = body["item"]["id"].as_i64().expect("project id") as i32;
    let (metadata, request_json) = stored_form(&app.db_pool, project_id).await;
    let stored = format!("{metadata}{request_json}");
    assert!(
        !stored.contains(USER_PASSWORD),
        "the stored form must carry no plaintext password: {stored}"
    );
    assert!(
        stored.contains("[REDACTED]"),
        "the password slot must carry the restored-secret marker: {stored}"
    );
    // The rest of the form survives untouched.
    assert_eq!(
        metadata["custom"]["web"][0]["dockerhub_user"], "builder-user",
        "{metadata}"
    );
    assert_eq!(
        metadata["custom"]["web"][0]["dockerhub_image"], registry_image,
        "{metadata}"
    );
}

#[tokio::test]
async fn test_creating_a_project_with_a_rejected_registry_credential_refuses_the_save() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let registry = mock_registry(401).await;
    let registry_image = format!("{}/team/app:1.0", registry.address());

    let (status, body) = create_project(
        &app.address,
        &project_payload(
            "r6-reject-create",
            &registry_image,
            "builder-user",
            USER_PASSWORD,
        ),
    )
    .await;

    assert_eq!(
        status, 400,
        "a rejected credential must refuse the save: {body}"
    );
    assert!(
        !body.to_string().contains(USER_PASSWORD),
        "the refusal must not echo the password: {body}"
    );
    assert!(
        stored_user_credential().await.is_none(),
        "a refused credential must not be stored"
    );
    let project_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project WHERE name = $1")
        .bind("r6-reject-create")
        .fetch_one(&app.db_pool)
        .await
        .expect("project count");
    assert_eq!(
        project_count, 0,
        "the refused save must not create a project"
    );
}

#[tokio::test]
async fn test_updating_a_project_with_a_rejected_registry_credential_refuses_the_save() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let (status, body) = create_project(
        &app.address,
        &project_payload("r6-reject-update", "example/app:1.0", "", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let project_id = body["item"]["id"].as_i64().expect("project id") as i32;

    let registry = mock_registry(401).await;
    let registry_image = format!("{}/team/app:1.0", registry.address());
    let (status, body) = update_project(
        &app.address,
        project_id,
        &project_payload(
            "r6-reject-update",
            &registry_image,
            "builder-user",
            USER_PASSWORD,
        ),
    )
    .await;

    assert_eq!(
        status, 400,
        "a rejected credential must refuse the save: {body}"
    );
    assert!(
        !body.to_string().contains(USER_PASSWORD),
        "the refusal must not echo the password: {body}"
    );
    assert!(
        stored_user_credential().await.is_none(),
        "a refused credential must not be stored"
    );
    let (metadata, request_json) = stored_form(&app.db_pool, project_id).await;
    let stored = format!("{metadata}{request_json}");
    assert!(
        !stored.contains("builder-user") && !stored.contains(USER_PASSWORD),
        "the refused save must leave the stored form untouched: {stored}"
    );
}

#[tokio::test]
async fn test_saving_a_project_with_an_unreachable_registry_still_stores_the_credential() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;

    // Port 9 (discard) on loopback: connection refused, nothing listens —
    // R2 semantics keep an unreachable registry's credential (marked
    // `unreachable` on the registry-auth route's response).
    let (status, body) = create_project(
        &app.address,
        &project_payload(
            "r6-unreachable",
            "127.0.0.1:9/team/app:1.0",
            "builder-user",
            USER_PASSWORD,
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let credential = stored_user_credential()
        .await
        .expect("an unreachable registry must not lose the credential");
    assert_eq!(credential["registry"], "http://127.0.0.1:9", "{credential}");
    assert_eq!(credential["username"], "builder-user", "{credential}");
    assert_eq!(credential["password"], USER_PASSWORD, "{credential}");
}

#[tokio::test]
async fn test_saving_a_project_without_dockerhub_fields_leaves_the_user_credential_untouched() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let put = put_user_registry_auth(&app.address, "keeper-user", CREDENTIAL_KEEPER_PASSWORD).await;
    assert_eq!(put.status().as_u16(), 200);

    let (status, body) = create_project(
        &app.address,
        &project_payload("r6-no-credential", "example/app:1.0", "", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let credential = stored_user_credential()
        .await
        .expect("the existing credential must survive the save");
    assert_eq!(credential["username"], "keeper-user", "{credential}");
    assert_eq!(
        credential["password"], CREDENTIAL_KEEPER_PASSWORD,
        "a save without the fields must not clobber the credential: {credential}"
    );
}

#[tokio::test]
async fn test_resaving_a_project_with_the_redaction_marker_keeps_the_user_credential() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let put = put_user_registry_auth(&app.address, "keeper-user", CREDENTIAL_KEEPER_PASSWORD).await;
    assert_eq!(put.status().as_u16(), 200);

    let (status, body) = create_project(
        &app.address,
        &project_payload("r6-marker", "example/app:1.0", "", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let project_id = body["item"]["id"].as_i64().expect("project id") as i32;

    // A client that round-trips the masked form sends the marker back; it is
    // not a new credential and must never overwrite the stored one.
    let (status, body) = update_project(
        &app.address,
        project_id,
        &project_payload(
            "r6-marker",
            "127.0.0.1:9/team/app:1.0",
            "keeper-user",
            "[REDACTED]",
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let credential = stored_user_credential()
        .await
        .expect("the existing credential must survive the marker save");
    assert_eq!(
        credential["password"], CREDENTIAL_KEEPER_PASSWORD,
        "the marker must not clobber the credential: {credential}"
    );
    let (metadata, request_json) = stored_form(&app.db_pool, project_id).await;
    let stored = format!("{metadata}{request_json}");
    assert!(
        !stored.contains(CREDENTIAL_KEEPER_PASSWORD) && !stored.contains("plain"),
        "no plaintext may be persisted: {stored}"
    );
}

#[tokio::test]
async fn test_project_read_api_never_returns_the_dockerhub_password() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let password = "plain-db-marker";
    let project_id = insert_project_with_plaintext_password(&app.db_pool, password).await;

    let item = get_project_json(&app.address, project_id).await;
    let item = item.to_string();
    assert!(
        !item.contains(password),
        "GET /project/{{id}} must never return the password plaintext: {item}"
    );

    let response = reqwest::Client::new()
        .get(format!("{}/project", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("list projects request");
    let list = response
        .json::<Value>()
        .await
        .expect("list body")
        .to_string();
    assert!(
        !list.contains(password),
        "the project list must never return the password plaintext: {list}"
    );
}

#[tokio::test]
async fn test_updating_a_project_with_an_unreadable_docker_image_is_refused() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let (status, body) = create_project(
        &app.address,
        &project_payload("r6-image-check", "example/app:1.0", "", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let project_id = body["item"]["id"].as_i64().expect("project id") as i32;

    // A non-custom app runs the Docker Hub image check; this repository does
    // not exist, so the save must be refused exactly as before R6.
    let mut payload = project_payload("r6-image-check", "example/app:1.0", "", "");
    payload["custom"]["web"][0]["custom"] = json!(false);
    payload["custom"]["web"][0]["dockerhub_user"] = json!("r6-no-such-user");
    payload["custom"]["web"][0]["dockerhub_name"] =
        json!(format!("r6-no-such-repo-{}", uuid::Uuid::new_v4()));

    let (status, body) = update_project(&app.address, project_id, &payload).await;
    assert_eq!(
        status, 400,
        "the image check must still refuse unreadable images: {body}"
    );
    assert!(
        body.to_string().contains("Can not access docker image"),
        "{body}"
    );
}

#[tokio::test]
async fn test_dockerhub_fields_credential_reaches_a_deploy_app_command() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    clear_user_credential().await;
    let registry = mock_registry(200).await;
    let registry_image = format!("{}/team/app:1.0", registry.address());

    let (status, body) = create_project(
        &app.address,
        &project_payload("r6-enrich", &registry_image, "builder-user", USER_PASSWORD),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let project_id = body["item"]["id"].as_i64().expect("project id") as i32;
    common::create_test_deployment(&app.db_pool, common::USER_A_ID, project_id, "r6-enrich").await;

    let response = reqwest::Client::new()
        .post(format!("{}/api/v1/commands", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({
            "deployment_hash": "r6-enrich",
            "command_type": "deploy_app",
            "parameters": { "app_code": "web" },
        }))
        .send()
        .await
        .expect("create deploy_app command");
    assert_eq!(response.status().as_u16(), 201);

    let params: Value =
        sqlx::query_scalar("SELECT parameters FROM commands WHERE deployment_hash = $1")
            .bind("r6-enrich")
            .fetch_one(&app.db_pool)
            .await
            .expect("command row");
    assert_eq!(
        params["registry_auth"]["username"], "builder-user",
        "the builder credential must reach the deploy_app command, got: {params}"
    );
    assert_eq!(
        params["registry_auth"]["password"], USER_PASSWORD,
        "the builder credential must reach the deploy_app command, got: {params}"
    );
}
