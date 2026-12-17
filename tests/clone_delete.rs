//! L2 part 1: `DELETE /api/v1/deploy/clone/{provider_server_id}` — the owner
//! deletes their clone VM for real: the Hetzner server, the firewall the clone
//! created, and the platform records, in one call. Every test drives the route
//! over HTTP with a fake Hetzner API (wiremock) — nothing ever touches the real
//! provider, and the tests assert both what must happen and what must not.

mod common;

use serde_json::{json, Value};
use stacker::db::clone_server_map;
use stacker::db::managed_usage::{self, NewManagedUsage};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Env vars (`HETZNER_*`, `VAULT_*`) are process-global; tests that point them
/// at their own mock serialize on this lock (nextest isolates processes; the
/// lock covers plain `cargo test`, which threads one process).
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn point_hetzner_env(mock: &MockServer) {
    std::env::set_var("HETZNER_API_BASE_URL", mock.uri());
    std::env::set_var("HETZNER_TOKEN", "test-hetzner-token");
}

/// The cleanup's Vault calls must fail fast on localhost, never reach the real
/// Vault from a test run.
fn vault_fail_fast_env() {
    std::env::set_var("VAULT_ADDRESS", "http://127.0.0.1:1");
}

struct SeededVm {
    server_id: i32,
    deployment_hash: String,
}

/// Seed what a clone leaves behind: project, deployment, server row, the
/// provider-id mapping, and an active managed-usage (billing) row.
async fn seed_clone_vm(
    app: &common::TwoUserTestApp,
    user_id: &str,
    provider_server_id: i64,
    provider_firewall_id: Option<i64>,
) -> SeededVm {
    let pool = &app.db_pool;
    let project_id = common::create_test_project(pool, user_id).await;
    let deployment_hash = format!("deployment_clone_del_{}", uuid::Uuid::new_v4());
    common::create_test_deployment(pool, user_id, project_id, &deployment_hash).await;
    let server_id = common::create_test_server(pool, user_id, project_id, "active", None).await;
    clone_server_map::insert(pool, provider_server_id, server_id, provider_firewall_id)
        .await
        .expect("map row");
    managed_usage::insert_pending(
        pool,
        &NewManagedUsage {
            deployment_hash: deployment_hash.clone(),
            user_id: user_id.to_string(),
            stack: "local-ai-packaged".to_string(),
            server_type: "cpx23".to_string(),
            daily_rate_minor: 86,
            monthly_cap_minor: 2600,
        },
    )
    .await
    .expect("usage row");
    managed_usage::start(pool, &deployment_hash)
        .await
        .expect("usage active");
    SeededVm {
        server_id,
        deployment_hash,
    }
}

async fn delete_clone(
    address: &str,
    token: &str,
    provider_server_id: i64,
    dry_run: bool,
) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .delete(format!(
            "{address}/api/v1/deploy/clone/{provider_server_id}?dry_run={dry_run}"
        ))
        .bearer_auth(token)
        .send()
        .await
        .expect("request");
    let status = resp.status().as_u16();
    let body = resp.json().await.unwrap_or(Value::Null);
    (status, body)
}

fn delete_ok(id: i64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "action": { "id": id, "status": "success", "command": "delete_server", "resources": [] },
        "resources": [{ "id": id, "type": "server" }]
    }))
}

#[tokio::test]
async fn the_clone_vm_is_deleted_end_to_end() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4242_i64, 9001_i64);
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_ok(11))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(delete_ok(12))
        .expect(1)
        .mount(&hetzner)
        .await;

    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["hetzner_server_deleted"], true, "{body}");
    assert_eq!(body["hetzner_server_already_gone"], false, "{body}");
    assert_eq!(body["firewall_deleted"], true, "{body}");
    assert_eq!(body["billing"]["managed_usage_status"], "stopped", "{body}");

    // Records: the server row and its mapping are gone (the mapping goes with
    // the row by FK cascade), and billing stopped.
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_none(),
        "the server row must be deleted"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
            .await
            .unwrap()
            .is_none(),
        "the mapping must be deleted with the server row"
    );
    let usage = managed_usage::fetch_by_hash(&app.db_pool, &vm.deployment_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.status, "stopped", "billing must stop with the VM");
}

#[tokio::test]
async fn dry_run_changes_nothing_and_calls_no_hetzner_api() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4243_i64, 9002_i64);
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_ok(21))
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(delete_ok(22))
        .mount(&hetzner)
        .await;

    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["dry_run"], true, "{body}");
    assert_eq!(body["would_delete"]["hetzner_server_id"], pid, "{body}");
    assert_eq!(body["would_delete"]["hetzner_firewall_id"], fid, "{body}");
    assert_eq!(
        body["would_delete"]["records"]["server_id"], vm.server_id,
        "{body}"
    );
    assert_eq!(
        body["would_delete"]["billing"]["managed_usage_status"], "active",
        "the dry run reports the current state: {body}"
    );

    assert!(
        hetzner.received_requests().await.unwrap().is_empty(),
        "a dry run must not call the provider"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "a dry run must not delete the server row"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
            .await
            .unwrap()
            .is_some(),
        "a dry run must not delete the mapping"
    );
    let usage = managed_usage::fetch_by_hash(&app.db_pool, &vm.deployment_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.status, "active", "a dry run must not stop billing");
}

#[tokio::test]
async fn another_users_clone_vm_is_not_found() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pid = 4244_i64;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_ok(31))
        .mount(&hetzner)
        .await;

    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9003)).await;

    // User B owns nothing here: the same 404 as an unknown id, no details.
    let (status, body) = delete_clone(&app.address, common::USER_B_TOKEN, pid, false).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, json!({"error": "Not found"}), "no details, no oracle");

    assert!(
        hetzner.received_requests().await.unwrap().is_empty(),
        "a foreign server must not reach the provider"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "a refused call must not delete anything"
    );
}

#[tokio::test]
async fn a_server_the_clone_route_did_not_create_is_not_found() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    Mock::given(method("DELETE"))
        .respond_with(delete_ok(41))
        .mount(&hetzner)
        .await;

    // A VM from before the mapping existed: the usage record even knows its
    // Hetzner id, but there is no clone_server_map row — it stays manual.
    let pool = &app.db_pool;
    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    let hash = format!("deployment_clone_del_{}", uuid::Uuid::new_v4());
    common::create_test_deployment(pool, common::USER_A_ID, project_id, &hash).await;
    let server_id =
        common::create_test_server(pool, common::USER_A_ID, project_id, "active", None).await;
    managed_usage::insert_pending(
        pool,
        &NewManagedUsage {
            deployment_hash: hash.clone(),
            user_id: common::USER_A_ID.to_string(),
            stack: "local-ai-packaged".to_string(),
            server_type: "cpx23".to_string(),
            daily_rate_minor: 86,
            monthly_cap_minor: 2600,
        },
    )
    .await
    .expect("usage row");
    managed_usage::set_server_id(pool, &hash, 4245)
        .await
        .expect("usage server id");

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, 4245, false).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, json!({"error": "Not found"}), "no details, no oracle");
    assert!(
        hetzner.received_requests().await.unwrap().is_empty(),
        "a pre-mapping VM must not reach the provider"
    );
    assert!(
        stacker::db::server::fetch(pool, server_id)
            .await
            .unwrap()
            .is_some(),
        "a refused call must not delete anything"
    );
}

#[tokio::test]
async fn a_hetzner_404_still_cleans_the_records() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4246_i64, 9004_i64);
    // The VM is already gone (a retried delete): provider says 404.
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": { "code": "not_found" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(delete_ok(52))
        .expect(1)
        .mount(&hetzner)
        .await;

    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["hetzner_server_already_gone"], true, "{body}");
    assert_eq!(body["hetzner_server_deleted"], false, "{body}");
    assert_eq!(body["firewall_deleted"], true, "{body}");

    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_none(),
        "records must be cleaned even when the provider says already gone"
    );
    let usage = managed_usage::fetch_by_hash(&app.db_pool, &vm.deployment_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.status, "stopped");
}

#[tokio::test]
async fn a_hetzner_500_touches_no_records() {
    let _guard = ENV_LOCK.lock().await;
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    vault_fail_fast_env();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4247_i64, 9005_i64);
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": { "code": "service_error", "message": "boom" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(delete_ok(62))
        .mount(&hetzner)
        .await;

    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"], "Hetzner delete failed", "{body}");

    let requests = hetzner.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "the firewall must not be touched after a failed server delete: {requests:?}"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "records must stay while the provider error stands"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
            .await
            .unwrap()
            .is_some(),
        "the mapping must stay too"
    );
    let usage = managed_usage::fetch_by_hash(&app.db_pool, &vm.deployment_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        usage.status, "active",
        "billing must not stop on a failed delete"
    );
}
