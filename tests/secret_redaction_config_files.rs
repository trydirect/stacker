//! Leak-stop tests (D5) for the `GET .../apps` hydration and the write paths
//! that round-trip its masked content.
//!
//! `config_files[].content` and `compose` carry rendered `.env`/compose bodies
//! and must be masked by the same classification as `environment`; because the
//! app editor saves the content it read back, `POST .../apps` must restore the
//! stored values behind the `[REDACTED]` markers so a save cannot overwrite
//! real secrets with them. MCP `list_project_apps` masks `environment` like
//! `GET .../env`.

mod common;

use actix_web::web;
use serde_json::{json, Value};
use sqlx::Row;
use stacker::mcp::protocol::ToolContent;
use stacker::mcp::{ToolContext, ToolHandler};
use std::sync::Arc;
use tokio::sync::OnceCell;

// Value-class fixtures: shaped like a real connection string but obviously
// fake (`demo`). This repository is public.
const URL_WITH_PASSWORD: &str =
    "postgresql://demo_user:demo_pass_12345@db.internal.example:5432/demo"; // pragma: allowlist secret
const URL_WITH_PASSWORD_MASKED: &str =
    "postgresql://demo_user:[REDACTED]@db.internal.example:5432/demo"; // pragma: allowlist secret
const URL_PASSWORD_CLEARTEXT: &str = "demo_pass_12345"; // pragma: allowlist secret

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();
static VAULT_MOCK_READY: OnceCell<()> = OnceCell::const_new();

/// The Vault-backed hydration branch reads through `VaultService::from_env`,
/// so point it at the shared mock Vault for the whole process.
async fn app() -> common::TestAppWithVaultFresh {
    let shared = common::get_or_init_vault_app_fresh(&APP)
        .await
        .expect("Failed to start test app");
    VAULT_MOCK_READY
        .get_or_init(|| async {
            common::mount_vault_kv_mock(shared.vault_server).await;
            std::env::set_var("VAULT_ADDRESS", shared.vault_server.uri());
            std::env::set_var("VAULT_TOKEN", "test-vault-token"); // pragma: allowlist secret
            std::env::set_var("VAULT_CONFIG_PATH_PREFIX", "v1");
        })
        .await;
    shared
}

async fn create_app(
    app: &common::TestAppWithVaultFresh,
    project_id: i32,
    code: &str,
    env: Value,
    config_files: Value,
) -> Value {
    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/apps", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "code": code,
            "image": "nginx:stable",
            "env": env,
            "config_files": config_files,
        }))
        .send()
        .await
        .expect("Failed to create app");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "creating the app should succeed"
    );
    response
        .json()
        .await
        .expect("create response should be JSON")
}

async fn read_apps(app: &common::TestAppWithVaultFresh, project_id: i32) -> Value {
    let response = reqwest::Client::new()
        .get(format!("{}/project/{}/apps", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .send()
        .await
        .expect("Failed to list apps");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("list response should be JSON");
    body["list"].clone()
}

fn file_content<'a>(files: &'a Value, name: &str) -> &'a str {
    files
        .as_array()
        .and_then(|list| list.iter().find(|file| file["name"] == name))
        .and_then(|file| file["content"].as_str())
        .unwrap_or_else(|| panic!("config file {name} should be listed"))
}

#[tokio::test]
async fn apps_read_masks_secret_values_in_config_files() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let secret = format!("config-file-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    create_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "VISIBLE_SETTING": "visible-value", "DATABASE_URL": URL_WITH_PASSWORD }),
        json!([
            {
                "name": ".env",
                "content": format!(
                    "API_TOKEN={}\nDATABASE_URL={}\nVISIBLE_SETTING=visible-value",
                    secret, URL_WITH_PASSWORD
                )
            },
            {
                "name": "docker-compose.yml",
                "content": format!(
                    "services:\n  web:\n    environment:\n      API_TOKEN: {}\n      DATABASE_URL: {}\n      VISIBLE_SETTING: visible-value\n    image: nginx:stable\n",
                    secret, URL_WITH_PASSWORD
                )
            }
        ]),
    )
    .await;

    let apps = read_apps(&app, project_id).await;
    let body = apps.to_string();
    assert!(
        !body.contains(&secret),
        "the secret must not appear in the GET .../apps response: {body}"
    );
    assert!(
        !body.contains(URL_PASSWORD_CLEARTEXT),
        "value-level secrets must not appear in the GET .../apps response: {body}"
    );

    let hydrated = &apps[0];
    assert_eq!(hydrated["environment"]["API_TOKEN"], "[REDACTED]");
    assert_eq!(hydrated["environment"]["VISIBLE_SETTING"], "visible-value");
    assert_eq!(
        hydrated["environment"]["DATABASE_URL"], URL_WITH_PASSWORD_MASKED,
        "a URL password under an unrecognised key name must still be masked"
    );

    let env_content = file_content(&hydrated["config_files"], ".env");
    assert!(
        env_content.contains("API_TOKEN=[REDACTED]"),
        ".env values must be masked: {env_content}"
    );
    assert!(
        env_content.contains(URL_WITH_PASSWORD_MASKED),
        ".env URL passwords must be masked: {env_content}"
    );
    assert!(
        env_content.contains("VISIBLE_SETTING=visible-value"),
        "{env_content}"
    );

    let compose_content = file_content(&hydrated["config_files"], "docker-compose.yml");
    assert!(
        compose_content.contains("API_TOKEN: \"[REDACTED]\""),
        "compose values must be masked: {compose_content}"
    );
    assert!(
        compose_content.contains(&format!("DATABASE_URL: {}", URL_WITH_PASSWORD_MASKED)),
        "compose URL passwords must be masked: {compose_content}"
    );
    assert!(
        compose_content.contains("image: nginx:stable"),
        "non-secret compose content must survive: {compose_content}"
    );
}

#[tokio::test]
async fn apps_read_masks_the_vault_rendered_compose() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let deployment_hash = format!("vault-{}", uuid::Uuid::new_v4());
    let secret = format!("vault-render-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    sqlx::query("UPDATE project SET request_json = $1 WHERE id = $2")
        .bind(json!({ "report": { "deployment_hash": deployment_hash } }))
        .bind(project_id)
        .execute(&app.db_pool)
        .await
        .expect("Failed to set deployment hash on project");

    let vault = stacker::services::VaultService::from_env()
        .expect("Vault env should parse")
        .expect("Vault env should be set");
    vault
        .store_app_config(
            &deployment_hash,
            &code,
            &stacker::services::AppConfig {
                content: format!(
                    "services:\n  web:\n    environment:\n      API_TOKEN: {}\n    image: nginx:stable\n",
                    secret
                ),
                content_type: "text/yaml".to_string(),
                destination_path: format!("/home/trydirect/{}/docker-compose.yml", code),
                file_mode: "0644".to_string(),
                owner: None,
                group: None,
            },
        )
        .await
        .expect("Failed to seed compose in Vault");
    vault
        .store_app_config(
            &deployment_hash,
            &format!("{}_env", code),
            &stacker::services::AppConfig {
                content: format!("API_TOKEN={}\nVISIBLE_SETTING=visible-value", secret),
                content_type: "text/plain".to_string(),
                destination_path: format!("/home/trydirect/{}/.env", code),
                file_mode: "0600".to_string(),
                owner: None,
                group: None,
            },
        )
        .await
        .expect("Failed to seed .env in Vault");

    create_app(&app, project_id, &code, json!({}), json!([])).await;

    let apps = read_apps(&app, project_id).await;
    let body = apps.to_string();
    assert!(
        !body.contains(&secret),
        "the secret must not appear in the GET .../apps response: {body}"
    );

    let hydrated = &apps[0];
    let compose = hydrated["compose"].as_str().expect("compose is a string");
    assert!(
        compose.contains("API_TOKEN: \"[REDACTED]\""),
        "the rendered compose must be masked: {compose}"
    );
    assert!(compose.contains("image: nginx:stable"), "{compose}");

    let env_content = file_content(&hydrated["config_files"], ".env");
    assert!(
        env_content.contains("API_TOKEN=[REDACTED]"),
        "{env_content}"
    );
    assert!(
        env_content.contains("VISIBLE_SETTING=visible-value"),
        "{env_content}"
    );
}

#[tokio::test]
async fn saving_round_tripped_config_files_keeps_the_stored_secrets() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let secret = format!("round-trip-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());
    let stored_env = format!(
        "API_TOKEN={}\nDATABASE_URL={}\nVISIBLE_SETTING=visible-value",
        secret, URL_WITH_PASSWORD
    );
    let stored_compose = format!(
        "services:\n  web:\n    environment:\n      API_TOKEN: {}\n      VISIBLE_SETTING: visible-value\n    image: nginx:stable\n",
        secret
    );

    create_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "VISIBLE_SETTING": "visible-value" }),
        json!([
            { "name": ".env", "content": stored_env },
            { "name": "docker-compose.yml", "content": stored_compose }
        ]),
    )
    .await;

    // What the editor round-trips: the masked read, plus one real user edit.
    create_app(
        &app,
        project_id,
        &code,
        json!({}),
        json!([
            {
                "name": ".env",
                "content": format!(
                    "API_TOKEN=[REDACTED]\nDATABASE_URL={}\nVISIBLE_SETTING=user-edited-value",
                    URL_WITH_PASSWORD_MASKED
                )  // pragma: allowlist secret
            },
            {
                "name": "docker-compose.yml",
                "content": "services:\n  web:\n    environment:\n      API_TOKEN: \"[REDACTED]\"\n      VISIBLE_SETTING: user-edited-value\n    image: nginx:stable\n"
            }
        ]),
    )
    .await;

    let row = sqlx::query(
        "SELECT config_files::text AS config_files, labels::text AS labels FROM project_app WHERE project_id = $1 AND code = $2",
    )
    .bind(project_id)
    .bind(&code)
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to read stored app");

    for column in ["config_files", "labels"] {
        let raw: String = row.get(column);
        let parsed: Value = serde_json::from_str(&raw).expect("column should be JSON");
        let files = if column == "labels" {
            &parsed["config_files"]
        } else {
            &parsed
        };
        let env_content = file_content(files, ".env");
        assert!(
            env_content.contains(&format!("API_TOKEN={}", secret)),
            "the save must restore the stored secret in {column}: {env_content}"
        );
        assert!(
            env_content.contains(&format!("DATABASE_URL={}", URL_WITH_PASSWORD)),
            "the save must restore the stored URL password in {column}: {env_content}"
        );
        assert!(
            env_content.contains("VISIBLE_SETTING=user-edited-value"),
            "a real user edit must survive: {env_content}"
        );
        assert!(
            !env_content.contains("[REDACTED]"),
            "no marker may be persisted in {column}: {env_content}"
        );

        let compose_content = file_content(files, "docker-compose.yml");
        assert!(
            compose_content.contains(&format!("API_TOKEN: {}", secret)),
            "the save must restore the stored compose secret in {column}: {compose_content}"
        );
        assert!(
            !compose_content.contains("[REDACTED]"),
            "no marker may be persisted in {column}: {compose_content}"
        );
    }
}

#[tokio::test]
async fn saving_an_edited_url_is_refused_with_422() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let code = format!("web-{}", uuid::Uuid::new_v4());
    let stored_env = format!(
        "DATABASE_URL={}\nVISIBLE_SETTING=visible-value",
        URL_WITH_PASSWORD
    );

    create_app(
        &app,
        project_id,
        &code,
        json!({ "DATABASE_URL": URL_WITH_PASSWORD }),
        json!([{ "name": ".env", "content": stored_env }]),
    )
    .await;

    // The editor round-trips the masked read, but the user repointed the URL
    // at another host while leaving the password as the marker: the stored
    // password must not be spliced into a different host.
    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/apps", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "code": code,
            "image": "nginx:stable",
            "config_files": [{
                "name": ".env",
                "content": "DATABASE_URL=postgresql://demo_user:[REDACTED]@other.example.com:5432/demo\nVISIBLE_SETTING=visible-value"  // pragma: allowlist secret
            }],
        }))
        .send()
        .await
        .expect("Failed to save app");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "an unsafe URL edit must be refused"
    );
    let body: Value = response.json().await.expect("error body should be JSON");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("re-enter the password"),
        "the refusal must say the password has to be entered again: {body}"
    );

    // Nothing was persisted over the stored value.
    let raw: String = sqlx::query_scalar(
        "SELECT config_files::text FROM project_app WHERE project_id = $1 AND code = $2",
    )
    .bind(project_id)
    .bind(&code)
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to read stored app");
    let parsed: Value = serde_json::from_str(&raw).expect("column should be JSON");
    let env_content = file_content(&parsed, ".env");
    assert!(
        env_content.contains(&format!("DATABASE_URL={}", URL_WITH_PASSWORD)),
        "the stored URL must survive the refused save: {env_content}"
    );
}

#[tokio::test]
async fn saving_a_round_tripped_environment_keeps_the_stored_values() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let secret = format!("env-round-trip-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    create_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "DATABASE_URL": URL_WITH_PASSWORD }),
        json!([]),
    )
    .await;

    // True round trip: save back exactly what the masked read returned.
    let apps = read_apps(&app, project_id).await;
    let masked_env = apps[0]["environment"].clone();
    assert!(
        !masked_env.to_string().contains(URL_PASSWORD_CLEARTEXT),
        "the read must be masked: {masked_env}"
    );
    create_app(&app, project_id, &code, masked_env, json!([])).await;

    let raw: String = sqlx::query_scalar(
        "SELECT environment::text FROM project_app WHERE project_id = $1 AND code = $2",
    )
    .bind(project_id)
    .bind(&code)
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to read stored app");
    let environment: Value = serde_json::from_str(&raw).expect("column should be JSON");
    assert_eq!(environment["API_TOKEN"], secret.as_str());
    assert_eq!(environment["DATABASE_URL"], URL_WITH_PASSWORD);
}

#[tokio::test]
async fn saving_an_edited_environment_url_is_refused_with_422() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let code = format!("web-{}", uuid::Uuid::new_v4());

    create_app(
        &app,
        project_id,
        &code,
        json!({ "DATABASE_URL": URL_WITH_PASSWORD }),
        json!([]),
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/apps", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "code": code,
            "image": "nginx:stable",
            "env": {
                "DATABASE_URL": "postgresql://demo_user:[REDACTED]@other.example.com:5432/demo" // pragma: allowlist secret
            },
        }))
        .send()
        .await
        .expect("Failed to save app");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "an unsafe URL edit must be refused"
    );
    let body: Value = response.json().await.expect("error body should be JSON");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("re-enter the password"),
        "the refusal must say the password has to be entered again: {body}"
    );

    let raw: String = sqlx::query_scalar(
        "SELECT environment::text FROM project_app WHERE project_id = $1 AND code = $2",
    )
    .bind(project_id)
    .bind(&code)
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to read stored app");
    let environment: Value = serde_json::from_str(&raw).expect("column should be JSON");
    assert_eq!(environment["DATABASE_URL"], URL_WITH_PASSWORD);
}

#[tokio::test]
async fn put_env_restores_markers_and_refuses_changed_urls() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let code = format!("web-{}", uuid::Uuid::new_v4());

    create_app(
        &app,
        project_id,
        &code,
        json!({ "DATABASE_URL": URL_WITH_PASSWORD }),
        json!([]),
    )
    .await;

    // A path edit keeps working: the stored password is spliced into the URL.
    let response = reqwest::Client::new()
        .put(format!(
            "{}/project/{}/apps/{}/env",
            app.address, project_id, code
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "variables": {
                "DATABASE_URL": "postgresql://demo_user:[REDACTED]@db.internal.example:5432/other" // pragma: allowlist secret
            }
        }))
        .send()
        .await
        .expect("Failed to update env");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let raw: String = sqlx::query_scalar(
        "SELECT environment::text FROM project_app WHERE project_id = $1 AND code = $2",
    )
    .bind(project_id)
    .bind(&code)
    .fetch_one(&app.db_pool)
    .await
    .expect("Failed to read stored app");
    let environment: Value = serde_json::from_str(&raw).expect("column should be JSON");
    assert_eq!(
        environment["DATABASE_URL"],
        "postgresql://demo_user:demo_pass_12345@db.internal.example:5432/other" // pragma: allowlist secret
    );

    // A host change is refused.
    let response = reqwest::Client::new()
        .put(format!(
            "{}/project/{}/apps/{}/env",
            app.address, project_id, code
        ))
        .bearer_auth("test-bearer-token")
        .json(&json!({
            "variables": {
                "DATABASE_URL": "postgresql://demo_user:[REDACTED]@other.example.com:5432/demo" // pragma: allowlist secret
            }
        }))
        .send()
        .await
        .expect("Failed to update env");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "an unsafe URL edit must be refused"
    );
}

#[tokio::test]
async fn mcp_list_project_apps_masks_environment() {
    let app = app().await;
    let project_id = common::create_test_project(&app.db_pool, "test_user_id").await;
    let secret = format!("mcp-list-secret-{}", uuid::Uuid::new_v4());
    let code = format!("web-{}", uuid::Uuid::new_v4());

    create_app(
        &app,
        project_id,
        &code,
        json!({ "API_TOKEN": secret, "VISIBLE_SETTING": "visible-value" }),
        json!([]),
    )
    .await;

    let settings =
        stacker::configuration::get_configuration().expect("Failed to load configuration");

    let context = ToolContext {
        user: Arc::new(stacker::models::User {
            id: "test_user_id".to_string(),
            first_name: "Test".to_string(),
            last_name: "User".to_string(),
            email: "test@example.com".to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            suspended: false,
            access_token: None,
        }),
        pg_pool: app.db_pool.clone(),
        settings: web::Data::new(settings),
    };

    let tool = stacker::mcp::tools::project::ListProjectAppsTool;
    let result = tool
        .execute(json!({ "project_id": project_id }), &context)
        .await
        .expect("list_project_apps should succeed");
    let ToolContent::Text { text } = result else {
        panic!("list_project_apps should answer with text");
    };

    assert!(
        !text.contains(&secret),
        "the MCP result must not carry secret values: {text}"
    );
    let parsed: Value = serde_json::from_str(&text).expect("tool result should be JSON");
    assert_eq!(parsed["apps"][0]["environment"]["API_TOKEN"], "[REDACTED]");
    assert_eq!(
        parsed["apps"][0]["environment"]["VISIBLE_SETTING"],
        "visible-value"
    );
}
