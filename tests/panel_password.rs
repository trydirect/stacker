//! `GET /api/v1/agent/panel-password/{deployment_hash}` (C5): the owner of a
//! deployment reads its status panel password back from Vault.
//!
//! What matters here is what the endpoint must NOT do: confirm another
//! tenant's deployment exists, cache the value, leave it in an error body or
//! in an audit row. The value only ever travels in the success response.
//!
//! Test credentials are generated per run (never literal): a password-like
//! literal in the tree is indistinguishable from a leaked one.

mod common;

use tokio::sync::OnceCell;

use stacker::configuration::get_configuration;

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

/// Any bearer works: the test auth server maps every token to
/// [`common::USER_A_ID`]. Ownership is decided by the deployment rows.
fn auth() -> String {
    format!("Bearer {}", common::USER_A_TOKEN)
}

/// A password-looking value that exists only in this run.
fn generated_password() -> String {
    format!("panel-{}", uuid::Uuid::new_v4())
}

/// Where the tfa post-clone step stores the password (KV path the
/// `VaultClient` reads back), seeded into the KV mock the way a writer
/// stores it.
async fn seed_panel_password(
    vault_server: &wiremock::MockServer,
    deployment_hash: &str,
    password: &str,
) {
    let settings = get_configuration().expect("configuration");
    let prefix = settings.vault.agent_path_prefix.trim_matches('/');
    let path = format!("/v1/{prefix}/{deployment_hash}/panel_password");
    let response = reqwest::Client::new()
        .post(format!("{}{}", vault_server.uri(), path))
        .json(&serde_json::json!({ "data": { "password": password } }))
        .send()
        .await
        .expect("seed request");
    assert!(response.status().is_success(), "seed failed: {response:?}");
}

async fn create_owned_deployment(pool: &sqlx::PgPool, user_id: &str, hash: &str) {
    let project_id = common::create_test_project(pool, user_id).await;
    common::create_test_deployment(pool, user_id, project_id, hash).await;
}

/// The audit rows this endpoint wrote for a hash (or, with `None`, the ones
/// that deliberately carry no deployment column).
async fn audit_rows(
    pool: &sqlx::PgPool,
    deployment_hash: Option<&str>,
) -> Vec<(String, Option<String>, serde_json::Value)> {
    match deployment_hash {
        Some(hash) => sqlx::query_as::<_, (String, Option<String>, serde_json::Value)>(
            "SELECT action, deployment_hash, details FROM audit_log \
             WHERE deployment_hash = $1 ORDER BY created_at",
        )
        .bind(hash)
        .fetch_all(pool)
        .await
        .expect("audit read"),
        None => sqlx::query_as::<_, (String, Option<String>, serde_json::Value)>(
            "SELECT action, deployment_hash, details FROM audit_log \
             WHERE deployment_hash IS NULL AND action LIKE 'panel_password%' \
             ORDER BY created_at",
        )
        .fetch_all(pool)
        .await
        .expect("audit read"),
    }
}

#[tokio::test]
async fn the_owner_reads_the_panel_password_and_the_response_is_never_cached() {
    let app = app().await;
    let hash = format!("deployment_pp_owner_{}", uuid::Uuid::new_v4());
    let password = generated_password();
    create_owned_deployment(&app.db_pool, common::USER_A_ID, &hash).await;
    seed_panel_password(app.vault_server, &hash, &password).await;

    let response = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/agent/panel-password/{hash}",
            app.address
        ))
        .header("Authorization", auth())
        .send()
        .await
        .expect("request");

    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "a credential must never be cached"
    );
    assert_eq!(
        response
            .headers()
            .get("pragma")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["password"], password.as_str());

    // The disclosure is audited - and the value is nowhere in the record.
    let rows = audit_rows(&app.db_pool, Some(&hash)).await;
    assert_eq!(rows.len(), 1, "exactly one audit row: {rows:?}");
    assert_eq!(rows[0].0, "panel_password_disclosed");
    let recorded = serde_json::to_string(&rows[0].2).unwrap();
    assert!(
        !recorded.contains(password.as_str()),
        "the audit row must carry the fact, not the value: {recorded}"
    );
}

#[tokio::test]
async fn a_foreign_deployment_is_a_404_and_a_denial_naming_the_attempt() {
    let app = app().await;
    let hash = format!("deployment_pp_foreign_{}", uuid::Uuid::new_v4());
    let password = generated_password();
    // Someone else's deployment.
    create_owned_deployment(&app.db_pool, "some-other-user", &hash).await;
    seed_panel_password(app.vault_server, &hash, &password).await;

    let response = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/agent/panel-password/{hash}",
            app.address
        ))
        .header("Authorization", auth())
        .send()
        .await
        .expect("request");

    // 404, like every deployment-scoped route: a distinguishable answer
    // would confirm that another tenant's deployment exists.
    assert_eq!(response.status(), 404);
    let body = response.text().await.unwrap();
    assert!(
        !body.contains(password.as_str()),
        "the value leaks in: {body}"
    );

    // The attempt is a security event: WHO tried, WHICH hash, from where.
    // The row's deployment_hash column stays empty (it must not link to
    // another tenant's record), so the hash travels in details.
    let rows = audit_rows(&app.db_pool, None).await;
    let denied: Vec<_> = rows
        .iter()
        .filter(|(action, _, _)| action == "panel_password_denied")
        .collect();
    assert!(
        !denied.is_empty(),
        "a refused attempt must be audited: {rows:?}"
    );
    for (_, hash_column, details) in &denied {
        assert!(
            hash_column.is_none(),
            "the denied row must not link to a deployment record"
        );
        let recorded = details.to_string();
        assert!(
            recorded.contains(&hash),
            "the requested hash belongs in the record: {recorded}"
        );
        assert!(
            !recorded.contains(password.as_str()),
            "the value must not be in the record: {recorded}"
        );
    }
}

#[tokio::test]
async fn no_stored_password_answers_404_and_is_audited() {
    let app = app().await;
    let hash = format!("deployment_pp_missing_{}", uuid::Uuid::new_v4());
    create_owned_deployment(&app.db_pool, common::USER_A_ID, &hash).await;

    let response = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/agent/panel-password/{hash}",
            app.address
        ))
        .header("Authorization", auth())
        .send()
        .await
        .expect("request");

    assert_eq!(response.status(), 404);
    let rows = audit_rows(&app.db_pool, Some(&hash)).await;
    assert_eq!(rows.len(), 1, "exactly one audit row: {rows:?}");
    assert_eq!(rows[0].0, "panel_password_unavailable");
    assert!(
        rows[0].2.to_string().contains("not_in_vault"),
        "the reason belongs in the record: {:?}",
        rows[0].2
    );
}
