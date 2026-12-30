mod common;

// Pentest 2026-12-28 #16: a suspended account (User Service role `suspended`,
// pending deletion) kept full write access: suspension was enforced only by
// the SPA redirect to /account/restore. A suspended account may read, but
// every request that changes data is refused with 403 before the handler.

use stacker::configuration::get_configuration;
use stacker::forms;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SUSPENDED_ID: &str = "suspended_user_id";
const SUSPENDED_TOKEN: &str = "suspended-user-token";
const ACTIVE_ID: &str = "active_user_id";
const ACTIVE_TOKEN: &str = "active-user-token";

fn me(id: &str, roles: &[&str]) -> serde_json::Value {
    let user = forms::user::User {
        id: id.to_string(),
        email: format!("{id}@example.com"),
        role: "group_user".to_string(),
        roles: roles.iter().map(|r| r.to_string()).collect(),
        email_confirmed: true,
        ..Default::default()
    };
    serde_json::to_value(forms::UserForm { user }).unwrap()
}

async fn spawn() -> Option<(common::TestApp, MockServer)> {
    let auth = MockServer::start().await;
    for (token, body) in [
        (
            SUSPENDED_TOKEN,
            me(SUSPENDED_ID, &["group_user", "suspended"]),
        ),
        (ACTIVE_TOKEN, me(ACTIVE_ID, &["group_user"])),
    ] {
        Mock::given(method("GET"))
            .and(path("/me"))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&auth)
            .await;
    }

    let mut configuration = get_configuration().expect("Failed to get configuration");
    if let Some(ref mut cfg) = configuration.connectors.dockerhub_service {
        cfg.enabled = false;
    }
    configuration.auth_url = format!("{}/me", auth.uri());
    let app = common::spawn_app_with_configuration(configuration).await?;
    Some((app, auth))
}

async fn insert_session(pool: &sqlx::PgPool, user_id: &str) -> uuid::Uuid {
    sqlx::query_scalar(
        "INSERT INTO chat_sessions (user_id, title, messages_encrypted) \
         VALUES ($1, 'kept', '') RETURNING id",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn sessions_of(pool: &sqlx::PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM chat_sessions WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn create_body() -> String {
    serde_json::json!({
        "title": "suspension check",
        "messages": [{"role": "user", "content": "hello"}]
    })
    .to_string()
}

#[tokio::test]
async fn suspended_account_cannot_change_data_but_can_read() {
    let Some((app, _auth)) = spawn().await else {
        return;
    };
    let client = reqwest::Client::new();
    let kept = insert_session(&app.db_pool, SUSPENDED_ID).await;

    let create = client
        .post(format!("{}/api/chat/sessions", app.address))
        .bearer_auth(SUSPENDED_TOKEN)
        .header("Content-Type", "application/json")
        .body(create_body())
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(
        create
            .text()
            .await
            .unwrap()
            .contains("Account is suspended"),
        "the 403 says why"
    );

    let delete = client
        .delete(format!("{}/api/chat/sessions/{}", app.address, kept))
        .bearer_auth(SUSPENDED_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        sessions_of(&app.db_pool, SUSPENDED_ID).await,
        1,
        "nothing was created or deleted"
    );

    let list = client
        .get(format!("{}/api/chat/sessions", app.address))
        .bearer_auth(SUSPENDED_TOKEN)
        .send()
        .await
        .unwrap();
    assert!(
        list.status().is_success(),
        "reads stay open: {}",
        list.status()
    );
    assert!(list.text().await.unwrap().contains(&kept.to_string()));
}

#[tokio::test]
async fn active_account_still_changes_data() {
    let Some((app, _auth)) = spawn().await else {
        return;
    };

    let create = reqwest::Client::new()
        .post(format!("{}/api/chat/sessions", app.address))
        .bearer_auth(ACTIVE_TOKEN)
        .header("Content-Type", "application/json")
        .body(create_body())
        .send()
        .await
        .unwrap();
    assert!(create.status().is_success(), "{}", create.status());
    assert_eq!(sessions_of(&app.db_pool, ACTIVE_ID).await, 1);
}
