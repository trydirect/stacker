//! `services::agent_registration::register` against the real database.
//!
//! The HTTP handler is a thin shell around this function (and the clone's
//! `agent_bootstrap` task calls it without HTTP), so the contract lives here:
//! a registration creates the agent and its token, a repeat re-registers
//! instead of duplicating, and an unknown deployment gets its owner recorded.
//!
//! The token goes to Vault through `services::agent_token::issue`, whose own
//! tests cover its order; what matters here is that `register` never returns
//! a credential unless that store succeeded - the Vault mock below answers.

mod common;

use tokio::sync::OnceCell;

use stacker::configuration::VaultSettings;
use stacker::helpers::vault::VaultClient;
use stacker::services::agent_registration::{self, Outcome, RegistrationInput};

static APP: OnceCell<common::TestAppWithVaultShared> = OnceCell::const_new();
static VAULT_MOCK_READY: OnceCell<()> = OnceCell::const_new();

#[allow(dead_code)]
async fn app() -> common::TestAppWithVaultFresh {
    let shared = common::get_or_init_vault_app_fresh(&APP)
        .await
        .expect("Failed to start test app");
    VAULT_MOCK_READY
        .get_or_init(|| async {
            common::mount_vault_kv_mock(shared.vault_server).await;
        })
        .await;
    shared
}

fn vault_client(address: &str) -> VaultClient {
    let settings: VaultSettings = serde_json::from_value(serde_json::json!({
        "address": address,
        "token": "test-vault-token",
        "agent_path_prefix": "secret/test/status_panel",
    }))
    .expect("VaultSettings must accept a minimal configuration");
    VaultClient::new(&settings)
}

/// Owns what [`RegistrationInput`] borrows, so tests build one value instead
/// of threading temporaries.
struct Fixture {
    deployment_hash: String,
    user_id: Option<String>,
    capabilities: Vec<String>,
    system_info: serde_json::Value,
}

impl Fixture {
    fn new(deployment_hash: impl Into<String>) -> Self {
        Self {
            deployment_hash: deployment_hash.into(),
            user_id: None,
            capabilities: vec!["docker".to_string()],
            system_info: serde_json::json!({ "source": "test" }),
        }
    }

    fn as_input(&self) -> RegistrationInput<'_> {
        RegistrationInput {
            deployment_hash: &self.deployment_hash,
            agent_version: "test",
            capabilities: &self.capabilities,
            system_info: &self.system_info,
            user_id: self.user_id.as_deref(),
            ip: None,
        }
    }
}

#[tokio::test]
async fn register_creates_the_agent_and_its_token() {
    let app = app().await;
    let vault = vault_client(&app.vault_server.uri());
    let fixture = Fixture::new(format!("deployment_test_create_{}", uuid::Uuid::new_v4()));

    let registration = agent_registration::register(&app.db_pool, &vault, &fixture.as_input())
        .await
        .expect("registration must succeed");

    assert_eq!(registration.outcome, Outcome::Created);
    assert!(!registration.agent_token.is_empty());
    let digest: String =
        sqlx::query_scalar("SELECT token_hash FROM agents WHERE deployment_hash = $1")
            .bind(&fixture.deployment_hash)
            .fetch_optional(&app.db_pool)
            .await
            .expect("db read must succeed")
            .flatten()
            .expect("the agent row must exist with a token digest");
    // The digest in the database must verify the token returned - that is the
    // pairing `agent_token::issue` exists for.
    assert!(stacker::helpers::agent_token::verify(
        &registration.agent_token,
        &digest
    ));
}

#[tokio::test]
async fn register_reregisters_instead_of_duplicating() {
    let app = app().await;
    let vault = vault_client(&app.vault_server.uri());
    let fixture = Fixture::new(format!("deployment_test_rereg_{}", uuid::Uuid::new_v4()));

    let first = agent_registration::register(&app.db_pool, &vault, &fixture.as_input())
        .await
        .expect("first registration must succeed");
    let second = agent_registration::register(&app.db_pool, &vault, &fixture.as_input())
        .await
        .expect("re-registration must succeed");

    assert_eq!(second.outcome, Outcome::ReRegistered);
    assert_eq!(
        first.agent_id, second.agent_id,
        "re-registration must not create a second agent"
    );
    assert_ne!(
        first.agent_token, second.agent_token,
        "re-registration re-issues the token"
    );
}

#[tokio::test]
async fn register_records_the_owner_of_an_unknown_deployment() {
    let app = app().await;
    let vault = vault_client(&app.vault_server.uri());
    let mut fixture = Fixture::new(format!("deployment_test_owner_{}", uuid::Uuid::new_v4()));
    fixture.user_id = Some("owner-test-user".to_string());

    agent_registration::register(&app.db_pool, &vault, &fixture.as_input())
        .await
        .expect("registration must succeed");

    let owner: Option<String> =
        sqlx::query_scalar("SELECT user_id FROM deployment WHERE deployment_hash = $1")
            .bind(&fixture.deployment_hash)
            .fetch_optional(&app.db_pool)
            .await
            .expect("db read must succeed")
            .flatten();
    assert_eq!(
        owner.as_deref(),
        Some("owner-test-user"),
        "an unknown deployment must be linked to the owner the caller named"
    );
}

#[tokio::test]
async fn a_vault_failure_returns_an_error_without_a_credential() {
    let app = app().await;
    // No mock on this address: the store inside `agent_token::issue` fails and
    // `register` must fail with it rather than return a credential nothing can
    // verify.
    let vault = vault_client("http://127.0.0.1:1");
    let fixture = Fixture::new(format!("deployment_test_vault_{}", uuid::Uuid::new_v4()));

    let err = agent_registration::register(&app.db_pool, &vault, &fixture.as_input())
        .await
        .expect_err("registration must fail when the token cannot be stored");
    // The error travels up to logs and HTTP error bodies: no credential may be
    // in it - neither the agent token (which `agent_token::issue` never formats
    // into its errors) nor the Vault token the client authenticates with.
    assert!(
        !err.contains("test-vault-token"),
        "the error must not carry a credential: {err}"
    );
}
