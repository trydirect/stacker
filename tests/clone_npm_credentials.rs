mod common;

use serde_json::json;
use stacker::configuration::{get_configuration, Settings};
use stacker::db;
use stacker::models;
use stacker::routes::oneclick_deploy::clone::clone_npm_seed_features;
use stacker::routes::project::deploy::{
    ensure_default_status_panel_npm_credentials, should_seed_status_panel_npm_credentials,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// C4: a clone seeds the default status-panel npm credentials exactly like a
/// regular deploy (`routes/project/deploy.rs`). The write is the shared
/// `ensure_default_status_panel_npm_credentials`; the condition is the shared
/// `should_seed_status_panel_npm_credentials` over `clone_npm_seed_features`
/// (the clone's stored composition). With a managed NPM + a status panel the
/// record lands at `status_panel_npm_credentials_path(server.id)`; without
/// them nothing is written at all.
///
/// Run the clone's exact call chain so the test fails if the wiring drifts.
fn npm_credentials_path(server_id: i32) -> String {
    format!(
        "/v1/secret/debug/status_panel/hosts/{}/npm_credentials",
        server_id
    )
}

fn test_user() -> models::User {
    models::User {
        id: common::USER_A_ID.to_string(),
        first_name: "Test".to_string(),
        last_name: "User".to_string(),
        email: common::USER_A_EMAIL.to_string(),
        role: "group_user".to_string(),
        email_confirmed: true,
        mfa_verified: true,
        suspended: false,
        access_token: None,
    }
}

fn vault_configuration(vault_uri: &str) -> Settings {
    let mut configuration = get_configuration().expect("Failed to get configuration");
    configuration.vault.address = vault_uri.to_string();
    configuration.vault.token = "test-vault-token".to_string();
    configuration.vault.api_prefix = "v1".to_string();
    configuration.vault.agent_path_prefix = "secret/debug/status_panel".to_string();
    configuration.vault.ssh_key_path_prefix = Some("users".to_string());
    configuration.connectors.install_service =
        Some(stacker::connectors::InstallServiceConfig { enabled: false });
    configuration
}

/// The clone's call chain: composition -> condition -> seeded write.
async fn run_the_clone_chain(
    request_json: &serde_json::Value,
    pg_pool: &sqlx::PgPool,
    settings: &Settings,
    server: &models::Server,
    user: &models::User,
) -> bool {
    let (extended, connection_mode, integrated) = clone_npm_seed_features(request_json);
    ensure_default_status_panel_npm_credentials(
        user,
        should_seed_status_panel_npm_credentials(
            Some(&extended),
            connection_mode.as_deref(),
            Some(&integrated),
        ),
        pg_pool,
        settings,
        server,
    )
    .await
    .expect("seeding must not error")
}

#[tokio::test]
async fn a_clone_with_managed_npm_and_a_status_panel_seeds_the_default_npm_credentials() {
    let vault_server = MockServer::start().await;
    let configuration = vault_configuration(&vault_server.uri());
    let Some(app) = common::spawn_app_with_test_auth_configuration(configuration.clone()).await
    else {
        return;
    };

    let project_id = common::create_test_project(&app.db_pool, common::USER_A_ID).await;
    let server_id =
        common::create_test_server(&app.db_pool, common::USER_A_ID, project_id, "active", None)
            .await;
    let server = db::server::fetch(&app.db_pool, server_id)
        .await
        .expect("server fetch")
        .expect("the test server row");

    Mock::given(method("POST"))
        .and(path(npm_credentials_path(server_id)))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&vault_server)
        .await;

    // The clone's stored composition, the way the project payload carries the
    // deploy form's feature fields (flattened to the root).
    let request_json = json!({
        "extended_features": ["nginx_proxy_manager"],
        "integrated_features": ["statuspanel"],
    });

    let seeded = run_the_clone_chain(
        &request_json,
        &app.db_pool,
        &configuration,
        &server,
        &test_user(),
    )
    .await;
    assert!(
        seeded,
        "the clone must seed under managed NPM + a status panel"
    );

    let stored = db::remote_secret::fetch_server_secret(
        &app.db_pool,
        common::USER_A_ID,
        server_id,
        "npm_credentials",
    )
    .await
    .expect("server secret fetch");
    assert!(
        stored.is_some(),
        "the npm_credentials record must exist after the seed"
    );
}

#[tokio::test]
async fn a_clone_without_managed_npm_or_a_status_panel_seeds_nothing() {
    let vault_server = MockServer::start().await;
    let configuration = vault_configuration(&vault_server.uri());
    let Some(app) = common::spawn_app_with_test_auth_configuration(configuration.clone()).await
    else {
        return;
    };

    let project_id = common::create_test_project(&app.db_pool, common::USER_A_ID).await;
    let server_id =
        common::create_test_server(&app.db_pool, common::USER_A_ID, project_id, "active", None)
            .await;
    let server = db::server::fetch(&app.db_pool, server_id)
        .await
        .expect("server fetch")
        .expect("the test server row");

    Mock::given(method("POST"))
        .and(path(npm_credentials_path(server_id)))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&vault_server)
        .await;

    // A plain stack: no managed NPM, no status panel.
    let request_json = json!({
        "integrated_features": ["fail2ban"],
        "custom": {"web": [{"code": "wordpress"}]},
    });

    let seeded = run_the_clone_chain(
        &request_json,
        &app.db_pool,
        &configuration,
        &server,
        &test_user(),
    )
    .await;
    assert!(
        !seeded,
        "without NPM + a status panel there is nothing to seed"
    );

    let requests = vault_server.received_requests().await.unwrap();
    assert!(
        requests.is_empty(),
        "nothing may be written to Vault, got {} requests",
        requests.len()
    );

    let stored = db::remote_secret::fetch_server_secret(
        &app.db_pool,
        common::USER_A_ID,
        server_id,
        "npm_credentials",
    )
    .await
    .expect("server secret fetch");
    assert!(stored.is_none(), "no npm_credentials record may exist");
}

#[tokio::test]
async fn a_clone_declaring_npm_and_the_panel_as_apps_seeds_too() {
    let vault_server = MockServer::start().await;
    let configuration = vault_configuration(&vault_server.uri());
    let Some(app) = common::spawn_app_with_test_auth_configuration(configuration.clone()).await
    else {
        return;
    };

    let project_id = common::create_test_project(&app.db_pool, common::USER_A_ID).await;
    let server_id =
        common::create_test_server(&app.db_pool, common::USER_A_ID, project_id, "active", None)
            .await;
    let server = db::server::fetch(&app.db_pool, server_id)
        .await
        .expect("server fetch")
        .expect("the test server row");

    Mock::given(method("POST"))
        .and(path(npm_credentials_path(server_id)))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&vault_server)
        .await;

    // The composition declares the two as apps - the codes the install-side
    // mapper collects (tools `custom_stack_mapper`).
    let request_json = json!({
        "custom": {
            "feature": [{"code": "nginx_proxy_manager"}],
            "service": [{"code": "statuspanel"}],
        },
    });

    let seeded = run_the_clone_chain(
        &request_json,
        &app.db_pool,
        &configuration,
        &server,
        &test_user(),
    )
    .await;
    assert!(
        seeded,
        "app codes must carry the same condition as the root lists"
    );
}
