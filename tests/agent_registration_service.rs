//! The registration core (`services::agent_registration`) against the real
//! test database (TESTING-RULES §3: `stacker-test-pg`, port 55432).
//!
//! The HTTP endpoint is a thin wrapper around this service (its own coverage
//! lives in `tests/agent_command_flow.rs`); what is proven here is the core
//! the clone bootstrap shares: the agent row, the token **digest** in
//! Postgres (never the value), the awaited Vault publish — a failed store
//! must fail the registration, the detached-spawn race is gone — and the
//! deployment bridge for a deployment Stacker has no row for.
//!
//! Tests create their own database (uuid) and never skip: a missing test
//! database fails the test loudly, per TESTING-RULES ("no silent skips").
mod common;

use stacker::helpers::vault::VaultClient;
use stacker::services::agent_registration::{register_agent, RegistrationInput};

async fn setup() -> (sqlx::PgPool, VaultClient) {
    let mock = wiremock::MockServer::start().await;
    common::mount_vault_kv_mock(&mock).await;

    let mut configuration = stacker::configuration::get_configuration()
        .expect("configuration.yaml must be present (TESTING-RULES §3)");
    configuration.database.database_name = uuid::Uuid::new_v4().to_string();
    let pool = common::configure_database(&configuration.database)
        .await
        .expect("test database on stacker-test-pg (TESTING-RULES §3)");

    let vault: VaultClient =
        serde_json::from_value::<stacker::configuration::VaultSettings>(serde_json::json!({
            "address": mock.uri(),
            "token": "test-vault-token",
            "agent_path_prefix": "secret/test/status_panel",
        }))
        .map(|settings| VaultClient::new(&settings))
        .expect("vault settings");

    (pool, vault)
}

#[tokio::test]
async fn registers_the_agent_and_bridges_an_unknown_deployment() {
    let (pool, vault) = setup().await;
    let hash = format!("deployment_{}", uuid::Uuid::new_v4());
    let owner = format!("user-{}", uuid::Uuid::new_v4());

    let registered = register_agent(
        &pool,
        &vault,
        &RegistrationInput {
            deployment_hash: &hash,
            capabilities: vec!["containers".to_string()],
            system_info: serde_json::json!({ "source": "test" }),
            agent_version: "0.0.0-test",
            user_id: Some(&owner),
        },
        None,
    )
    .await
    .expect("registration succeeds (the Vault store is awaited)");
    assert!(registered.created, "a new deployment registers a new agent");

    // The digest lands in Postgres; the token value itself never does.
    let agent = stacker::db::agent::fetch_by_deployment_hash(&pool, &hash)
        .await
        .expect("query")
        .expect("agent row");
    assert_eq!(agent.id, registered.agent_id);
    assert_eq!(
        agent.token_hash.as_deref(),
        Some(stacker::helpers::agent_token::hash(&registered.agent_token).as_str()),
        "the stored digest must be of the token that was handed out"
    );

    // The deployment Stacker had no row for is now owned by the caller.
    // (`db::deployment` is private to the crate; the table is what the test
    // cares about, so it reads it directly — like tests/agent_sweep.rs does.)
    let owner_row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT user_id FROM deployment WHERE deployment_hash = $1")
            .bind(&hash)
            .fetch_optional(&pool)
            .await
            .expect("query");
    let (stored_owner,) = owner_row.expect("deployment row (link_unknown_deployment)");
    assert_eq!(stored_owner.as_deref(), Some(owner.as_str()));
}

#[tokio::test]
async fn re_registration_reissues_a_token_for_the_same_agent() {
    let (pool, vault) = setup().await;
    let hash = format!("deployment_{}", uuid::Uuid::new_v4());

    let input = |capabilities: Vec<String>| RegistrationInput {
        deployment_hash: &hash,
        capabilities,
        system_info: serde_json::json!({ "source": "test" }),
        agent_version: "0.0.0-test",
        user_id: None,
    };

    let first = register_agent(&pool, &vault, &input(vec!["containers".to_string()]), None)
        .await
        .expect("first registration");
    let second = register_agent(&pool, &vault, &input(vec!["deploy".to_string()]), None)
        .await
        .expect("re-registration");

    assert!(!second.created, "the agent already existed");
    assert_eq!(first.agent_id, second.agent_id, "the agent is reused");
    assert_ne!(
        first.agent_token, second.agent_token,
        "re-registration re-issues a fresh token (the old one is not read back)"
    );

    // The new digest is the one now stored — verification would follow it.
    let agent = stacker::db::agent::fetch_by_deployment_hash(&pool, &hash)
        .await
        .expect("query")
        .expect("agent row");
    assert_eq!(
        agent.token_hash.as_deref(),
        Some(stacker::helpers::agent_token::hash(&second.agent_token).as_str())
    );
    // Metadata was refreshed on the way through.
    assert_eq!(
        agent.capabilities,
        Some(serde_json::json!(["deploy"])),
        "the re-registration refreshes capabilities"
    );
}

#[tokio::test]
async fn a_failed_vault_store_fails_the_registration() {
    // No Vault behind this address: `issue` awaits the store and retries, so
    // the caller gets an error instead of a credential nothing can verify.
    let mut configuration = stacker::configuration::get_configuration()
        .expect("configuration.yaml must be present (TESTING-RULES §3)");
    configuration.database.database_name = uuid::Uuid::new_v4().to_string();
    let pool = common::configure_database(&configuration.database)
        .await
        .expect("test database on stacker-test-pg (TESTING-RULES §3)");

    let dead = wiremock::MockServer::start().await; // nothing mounted: every Vault call 404s
    let vault: VaultClient =
        serde_json::from_value::<stacker::configuration::VaultSettings>(serde_json::json!({
            "address": dead.uri(),
            "token": "test-vault-token",
            "agent_path_prefix": "secret/test/status_panel",
        }))
        .map(|settings| VaultClient::new(&settings))
        .expect("vault settings");

    let hash = format!("deployment_{}", uuid::Uuid::new_v4());
    let result = register_agent(
        &pool,
        &vault,
        &RegistrationInput {
            deployment_hash: &hash,
            capabilities: vec![],
            system_info: serde_json::json!({}),
            agent_version: "0.0.0-test",
            user_id: None,
        },
        None,
    )
    .await;

    let Err(err) = result else {
        panic!("a Vault store that fails must fail the registration");
    };
    assert!(
        !err.contains("test-vault-token"),
        "the error text must not carry credentials: {err}"
    );
}
