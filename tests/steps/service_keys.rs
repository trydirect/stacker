//! Steps for the service-key guard scenarios (`service_keys.feature`):
//! seeding Vault app configs for a deployment, and asserting that an MCP
//! tool response never carries a service key's content.

use crate::steps::StepWorld;
use cucumber::{given, then};
use serde_json::json;
use stacker::services::{AppConfig, VaultService};

fn vault_settings() -> stacker::configuration::VaultSettings {
    stacker::configuration::VaultSettings {
        address: crate::steps::common::bdd_vault_address(),
        token: "bdd-vault-token".to_string(),
        agent_path_prefix: "agent".to_string(),
        api_prefix: "v1".to_string(),
        ssh_key_path_prefix: None,
        client_cert: None,
        client_key: None,
        ca_cert: None,
    }
}

async fn store_config(deployment_hash: &str, key: &str, content: &str) {
    let config = AppConfig {
        content: content.to_string(),
        content_type: "application/json".to_string(),
        destination_path: format!("/app/{key}"),
        file_mode: "0600".to_string(),
        owner: None,
        group: None,
    };
    VaultService::from_settings(&vault_settings())
        .expect("vault service")
        .store_app_config(deployment_hash, key, &config)
        .await
        .expect("store config in the vault mock");
}

#[given(
    regex = r#"^the deployment "([^"]+)" has a stored registry auth config with password "([^"]*)"$"#
)]
async fn seed_registry_auth(_world: &mut StepWorld, deployment_hash: String, password: String) {
    let content = json!({
        "registry": "docker.io",
        "username": "bdd-registry-user",
        "password": password,
    })
    .to_string();
    store_config(&deployment_hash, "_registry_auth", &content).await;
}

#[given(
    regex = r#"^the deployment "([^"]+)" has a stored "([^"]+)" config with content "([^"]*)"$"#
)]
async fn seed_named_config(
    _world: &mut StepWorld,
    deployment_hash: String,
    key: String,
    content: String,
) {
    store_config(&deployment_hash, &key, &content).await;
}

#[then(regex = r#"^the MCP tool text response should not contain "([^"]*)"$"#)]
fn assert_tool_text_not_contains(world: &mut StepWorld, needle: String) {
    let resp = world.mcp_response.as_ref().expect("No MCP response");
    // An error response carries its message on `error`, a result on
    // `result.content[0].text` - check whatever text the response holds.
    let text = resp
        .get("result")
        .and_then(|result| result.get("content"))
        .and_then(|content| content.as_array())
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .or_else(|| Some(resp.to_string()));

    let text = text.expect("No text in MCP response");
    assert!(
        !text.contains(&needle),
        "Expected MCP tool text to NOT contain '{}', got: {}",
        needle,
        text
    );
}
