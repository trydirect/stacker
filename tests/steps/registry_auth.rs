//! Steps for the user registry-credential scenarios
//! (`registry_auth.feature`): storing/reading the user-level credential and
//! asserting that a `deploy_app` command picks it up.

use crate::steps::StepWorld;
use cucumber::{given, then, when};
use serde_json::json;

async fn store_credentials(
    world: &mut StepWorld,
    registry: String,
    username: String,
    password: String,
) {
    let response = world
        .client
        .put(format!("{}/api/v1/registry-auth", world.base_url))
        .header("Authorization", format!("Bearer {}", world.auth_token))
        .json(&json!({
            "registry": registry,
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .expect("put registry auth");
    world.status_code = Some(response.status().as_u16());
    world.response_body = Some(response.text().await.expect("response body"));
}

#[when(
    regex = r#"^I store my registry credentials for "([^"]+)" with username "([^"]+)" and password "([^"]*)"$"#
)]
async fn when_store_credentials(
    world: &mut StepWorld,
    registry: String,
    username: String,
    password: String,
) {
    store_credentials(world, registry, username, password).await;
}

#[given(
    regex = r#"^I store my registry credentials for "([^"]+)" with username "([^"]+)" and password "([^"]*)"$"#
)]
async fn given_store_credentials(
    world: &mut StepWorld,
    registry: String,
    username: String,
    password: String,
) {
    store_credentials(world, registry, username, password).await;
}

#[when(regex = r#"^I read my registry credentials$"#)]
async fn read_credentials(world: &mut StepWorld) {
    let response = world
        .client
        .get(format!("{}/api/v1/registry-auth", world.base_url))
        .header("Authorization", format!("Bearer {}", world.auth_token))
        .send()
        .await
        .expect("get registry auth");
    world.status_code = Some(response.status().as_u16());
    world.response_body = Some(response.text().await.expect("response body"));
}

#[then(
    regex = r#"^the queued command for deployment "([^"]+)" carries registry auth username "([^"]+)"$"#
)]
async fn queued_command_carries_registry_auth(
    world: &mut StepWorld,
    deployment_hash: String,
    username: String,
) {
    let pool = world.db_pool.as_ref().expect("BDD: no database");
    let params: serde_json::Value =
        sqlx::query_scalar("SELECT parameters FROM commands WHERE deployment_hash = $1")
            .bind(&deployment_hash)
            .fetch_one(pool)
            .await
            .expect("command row");
    assert_eq!(
        params["registry_auth"]["username"], username,
        "the command must carry the user's registry auth, got: {params}"
    );
}
