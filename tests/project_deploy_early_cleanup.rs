//! G12: a deploy that fails validation right after creating its server row
//! must remove the row again — and must never touch a pre-existing row.
//!
//! Rows orphaned by a failed deploy are how a project accumulates servers
//! whose recorded IPs belong to other machines.

mod common;

use serde_json::json;
use sqlx::Row;
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// One provider mock shared by the tests in this binary: process-wide env
/// must point at a single URL.
static PROVIDER: OnceCell<MockServer> = OnceCell::const_new();

async fn provider() -> &'static MockServer {
    PROVIDER
        .get_or_init(|| async {
            let mock = MockServer::start().await;
            // Server types without the one the deploy asks for.
            Mock::given(method("GET"))
                .and(path("/server_types"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "server_types": [
                        {
                            "id": 1,
                            "name": "cx22",
                            "description": "small",
                            "cores": 2,
                            "memory": 4.0,
                            "disk": 40,
                            "cpu_type": "shared",
                            "storage_type": "local",
                            "architecture": "x86",
                            "included_traffic": 20000000000u64,
                            "prices": [],
                            "deprecation": null
                        }
                    ]
                })))
                .mount(&mock)
                .await;
            // The provider has no server matching a reused one.
            Mock::given(method("GET"))
                .and(path("/servers"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "servers": []
                })))
                .mount(&mock)
                .await;
            mock
        })
        .await
}

async fn insert_project(pool: &sqlx::PgPool, user_id: &str) -> i32 {
    sqlx::query(
        r#"INSERT INTO project (
            stack_id,
            user_id,
            name,
            metadata,
            request_json,
            created_at,
            updated_at
        )
        VALUES (gen_random_uuid(), $1, 'Early Cleanup Test', '{}'::jsonb, '{}'::jsonb, NOW(), NOW())
        RETURNING id"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("failed to insert test project")
    .get::<i32, _>("id")
}

async fn count_server_rows(pool: &sqlx::PgPool, project_id: i32) -> i64 {
    sqlx::query("SELECT count(*) FROM server WHERE project_id = $1")
        .bind(project_id)
        .fetch_one(pool)
        .await
        .expect("failed to count server rows")
        .get::<i64, _>(0)
}

fn deploy_body() -> serde_json::Value {
    json!({
        "stack": {
            "vars": [],
            "integrated_features": [],
            "extended_features": [],
            "subscriptions": [],
            "form_app": []
        },
        "cloud": {
            "provider": "htz",
            "cloud_token": "test-cloud-token",
            "save_token": false
        },
        "server": {
            "region": "fsn1",
            "server": "cx99-inexistent",
            "os": "ubuntu-24.04",
            "disk_type": "local"
        }
    })
}

/// A deploy that fails the post-insert validation (unknown server type) must
/// not leave the row it created behind.
#[tokio::test]
async fn failed_validation_removes_the_server_row_it_just_created() {
    let Some(app) = common::spawn_app_with_vault().await else {
        return;
    };
    let mock = provider().await;
    std::env::set_var("STACKER_HETZNER_API_URL", mock.uri());

    let project_id = insert_project(&app.db_pool, common::USER_A_ID).await;

    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/deploy", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&deploy_body())
        .send()
        .await
        .expect("deploy request failed");

    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.expect("response body should be json");
    let message = body["message"]
        .as_str()
        .expect("error response should include message");
    assert!(
        message.contains("cx99-inexistent"),
        "the failure must be the post-insert server-type validation: {message}"
    );

    assert_eq!(
        count_server_rows(&app.db_pool, project_id).await,
        0,
        "the row created by the failed deploy must be removed"
    );
}

/// The same failure against a pre-existing row must NOT delete it: only rows
/// created by the failing deploy are cleaned up.
#[tokio::test]
async fn failed_validation_keeps_a_pre_existing_server_row() {
    let Some(app) = common::spawn_app_with_vault().await else {
        return;
    };
    let mock = provider().await;
    std::env::set_var("STACKER_HETZNER_API_URL", mock.uri());

    let project_id = insert_project(&app.db_pool, common::USER_A_ID).await;
    let server_id =
        common::create_test_server(&app.db_pool, common::USER_A_ID, project_id, "none", None).await;

    // Reuse the row by id and give it an IP: the reused-server validation
    // runs (the provider has no such machine) and fails after the update.
    let mut body = deploy_body();
    body["server"]["server_id"] = json!(server_id);
    body["server"]["srv_ip"] = json!("203.0.113.7");

    let response = reqwest::Client::new()
        .post(format!("{}/project/{}/deploy", app.address, project_id))
        .bearer_auth("test-bearer-token")
        .json(&body)
        .send()
        .await
        .expect("deploy request failed");

    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        count_server_rows(&app.db_pool, project_id).await,
        1,
        "a pre-existing row must survive a failed deploy"
    );
}
