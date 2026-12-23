//! L2 part 1: `DELETE /api/v1/deploy/clone/{provider_server_id}` — the owner
//! deletes their clone VM for real: the Hetzner server, the firewall the clone
//! created, and the platform records, in one call. Every test drives the route
//! over HTTP with a fake Hetzner API (wiremock) — nothing ever touches the real
//! provider. The tests pin both what must happen and what must not: no record
//! change without a provider delete, no provider delete without the mapping,
//! no second delete while one is running.
//!
//! DB-backed tests fail with an explicit `SKIPPED:` message when postgres is
//! unavailable — they must never pass silently without a database.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use stacker::db::clone_server_map;
use stacker::db::managed_usage::{self, NewManagedUsage};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Env vars (`HETZNER_*`, `VAULT_*`) are process-global; tests that point them
/// at their own mock serialize on this lock (nextest isolates processes; the
/// lock covers plain `cargo test`, which threads one process).
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The app under test + the DB check that must never pass silently.
macro_rules! app_or_skip {
    () => {
        match common::spawn_app_two_users().await {
            Some(app) => app,
            None => panic!(
                "SKIPPED: postgres is unavailable — this test needs a DB \
                 (config/docs/TESTING-RULES.md)"
            ),
        }
    };
}

fn point_hetzner_env(mock: &MockServer) {
    std::env::set_var("HETZNER_API_BASE_URL", mock.uri());
    std::env::set_var("HETZNER_TOKEN", "test-hetzner-token");
    // The cleanup's Vault calls must fail fast on localhost, never reach a real
    // Vault from a test run (they are warn-only by contract).
    std::env::set_var("VAULT_ADDRESS", "http://127.0.0.1:1");
}

struct SeededVm {
    server_id: i32,
    deployment_hash: String,
}

/// Seed what a clone leaves behind: project, deployment, server row, the
/// provider-id mapping (with the deployment hash), and an active managed-usage
/// (billing) row.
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
    clone_server_map::insert(
        pool,
        provider_server_id,
        server_id,
        provider_firewall_id,
        &deployment_hash,
    )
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

/// The provider-side identity the clone set at clone time (F7).
async fn mount_labels_ok(hetzner: &MockServer, pid: i64, hash: &str, server_row_id: i32) {
    Mock::given(method("GET"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "server": {"id": pid, "labels": {
                "deployment_hash": hash,
                "stacker_server_id": server_row_id.to_string(),
            }}
        })))
        .mount(hetzner)
        .await;
}

fn delete_action_ok(id: i64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "action": { "id": id, "status": "success", "command": "delete_server", "resources": [] },
        "resources": [{ "id": id, "type": "server" }]
    }))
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

#[tokio::test]
async fn the_clone_vm_is_deleted_end_to_end() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4242_i64, 9001_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_action_ok(11))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(delete_action_ok(12))
        .expect(1)
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["hetzner_server_deleted"], true, "{body}");
    assert_eq!(body["hetzner_server_already_gone"], false, "{body}");
    assert_eq!(body["firewall_deleted"], true, "{body}");
    assert_eq!(body["firewall_delete_failed"], false, "{body}");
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
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4243_i64, 9002_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_action_ok(21))
        .mount(&hetzner)
        .await;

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
        body["would_delete"]["records"]["deployment_hash"], vm.deployment_hash,
        "the report is keyed by the clone's own deployment hash: {body}"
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
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pid = 4244_i64;
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9003)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_action_ok(31))
        .mount(&hetzner)
        .await;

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
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    Mock::given(method("DELETE"))
        .respond_with(delete_action_ok(41))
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

/// F2 + F5 acceptance: Hetzner says the server is already gone (a retried
/// delete) and the firewall delete answers 204 No Content — the records are
/// still cleaned and an empty delete answer is a done delete.
#[tokio::test]
async fn a_hetzner_404_and_a_204_firewall_still_clean_the_records() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4246_i64, 9004_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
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
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&hetzner)
        .await;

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

/// F8: a provider error answers a generic "provider error" plus a correlation
/// id — no detail, no env variable name — and the records stay untouched.
#[tokio::test]
async fn a_hetzner_500_touches_no_records() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4247_i64, 9005_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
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
        .respond_with(delete_action_ok(62))
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"], "provider error", "{body}");
    assert!(
        body["correlation_id"].is_string() && !body["correlation_id"].as_str().unwrap().is_empty(),
        "the caller needs the correlation id to find the log line: {body}"
    );
    assert_eq!(
        body.as_object().unwrap().len(),
        2,
        "no detail, no env variable name in a provider error: {body}"
    );
    assert!(
        body.get("details").is_none(),
        "no detail, no env variable name in a provider error: {body}"
    );

    let requests = hetzner.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "labels + server delete only; the firewall must not be touched after a failed server delete: {requests:?}"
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

/// F1: once the server is gone (here: already gone), a firewall delete failure
/// is a reported leftover — billing and record cleanup still run to the end.
#[tokio::test]
async fn a_firewall_failure_is_a_leftover_not_a_stop() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4248_i64, 9006_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": { "code": "service_error", "message": "firewall boom" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["firewall_delete_failed"], true, "{body}");
    assert_eq!(
        body["hetzner_firewall_id"], fid,
        "the leftover is identified"
    );
    assert_eq!(body["billing"]["managed_usage_status"], "stopped", "{body}");
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_none(),
        "the cleanup must run to the end despite the leftover"
    );
}

/// F3: a billing step that fails keeps the mapping and the rows (the server row
/// is never deleted before billing is settled), and a retry finishes the job.
#[tokio::test]
async fn a_usage_stop_failure_keeps_the_mapping_and_a_retry_finishes() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4249_i64, 9007_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    // The first call verifies the identity; the retry finds the server gone
    // (GET /servers/{id} -> 404) and trusts that only because the token probe
    // (GET /servers?per_page=1) answers 200.
    Mock::given(method("GET"))
        .and(path(format!("/servers/{pid}")))
        .respond_with({
            let calls = Arc::new(AtomicUsize::new(0));
            let hash = vm.deployment_hash.clone();
            let row = vm.server_id;
            move |_req: &Request| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "server": {"id": pid, "labels": {
                            "deployment_hash": hash,
                            "stacker_server_id": row.to_string(),
                        }}
                    }))
                } else {
                    ResponseTemplate::new(404)
                }
            }
        })
        .mount(&hetzner)
        .await;
    Mock::given(method("GET"))
        .and(path("/servers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "servers": [] })))
        .expect(1)
        .mount(&hetzner)
        .await;

    // The provider answers, then billing fails: the first call deletes the
    // server at Hetzner and dies before touching a record; the retry finds the
    // server already gone and completes.
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with({
            let calls = Arc::new(AtomicUsize::new(0));
            move |_req: &Request| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    delete_action_ok(71)
                } else {
                    ResponseTemplate::new(404)
                }
            }
        })
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(ResponseTemplate::new(204))
        .mount(&hetzner)
        .await;

    // Inject a managed_usage failure for this test's row only.
    sqlx::query(&format!(
        "CREATE OR REPLACE FUNCTION clone_del_test_fail_usage() RETURNS trigger AS $$
         BEGIN
             IF NEW.deployment_hash = '{}' THEN
                 RAISE EXCEPTION 'injected managed_usage failure';
             END IF;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql",
        vm.deployment_hash
    ))
    .execute(&app.db_pool)
    .await
    .expect("create trigger function");
    sqlx::query(
        "CREATE TRIGGER clone_del_test_fail_usage_trg \
         BEFORE UPDATE ON managed_usage \
         FOR EACH ROW EXECUTE FUNCTION clone_del_test_fail_usage()",
    )
    .execute(&app.db_pool)
    .await
    .expect("create trigger");

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "cleanup failed", "{body}");

    // Mapping, server row and billing state all survive for the retry.
    let mapping = clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
        .await
        .unwrap()
        .expect("the mapping must stay for a retry");
    assert!(
        mapping.deleting_at.is_none(),
        "the claim must be released so the retry can run at once"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "the server row must not go before billing is settled"
    );
    let usage = managed_usage::fetch_by_hash(&app.db_pool, &vm.deployment_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.status, "active", "billing must be unchanged");

    // Remove the fault and retry: the call completes.
    sqlx::query("DROP TRIGGER clone_del_test_fail_usage_trg ON managed_usage")
        .execute(&app.db_pool)
        .await
        .expect("drop trigger");
    sqlx::query("DROP FUNCTION clone_del_test_fail_usage()")
        .execute(&app.db_pool)
        .await
        .expect("drop function");

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "the retry must finish the delete: {body}");
    assert_eq!(body["hetzner_server_already_gone"], true, "{body}");
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_none(),
        "the retry cleans the records"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
            .await
            .unwrap()
            .is_none(),
        "the mapping goes only with the finished delete"
    );
}

/// F5: the mapping claim serializes deletes — two concurrent calls mean one
/// Hetzner delete, and the loser gets 409.
#[tokio::test]
async fn two_parallel_deletes_call_hetzner_once() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4250_i64, 9008_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(delete_action_ok(81).set_delay(Duration::from_millis(800)))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&hetzner)
        .await;

    let first = delete_clone(&app.address, common::USER_A_TOKEN, pid, false);
    let second = delete_clone(&app.address, common::USER_A_TOKEN, pid, false);
    let (first, second) = tokio::join!(first, second);
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{:?} {:?}", first.1, second.1);
    let loser_body = if first.0 == 409 { &first.1 } else { &second.1 };
    assert_eq!(
        loser_body["error"], "A delete is already in progress for this server",
        "{loser_body}"
    );

    let deletes = hetzner.received_requests().await.unwrap();
    let server_deletes = deletes
        .iter()
        .filter(|r| r.method == wiremock::http::Method::Delete)
        .count();
    assert_eq!(
        server_deletes, 2,
        "server + firewall each once: {deletes:?}"
    );
    let firewall_deletes = deletes
        .iter()
        .filter(|r| r.url.path().starts_with("/firewalls/"))
        .count();
    assert_eq!(firewall_deletes, 1, "{deletes:?}");
}

/// F7: the provider-side labels must match the mapping — a mismatched (or
/// foreign) provider id is refused before anything is deleted.
#[tokio::test]
async fn a_provider_identity_mismatch_is_refused() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pid = 4251_i64;
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9009)).await;
    // The provider id is really somebody else's server: labels do not match.
    Mock::given(method("GET"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "server": {"id": pid, "labels": {
                "deployment_hash": "deployment_someone_else",
                "stacker_server_id": "1",
            }}
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(delete_action_ok(91))
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, json!({"error": "Not found"}), "no details, no oracle");
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "an identity mismatch must not delete anything"
    );
    let requests = hetzner.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.method != wiremock::http::Method::Delete),
        "the provider must not be asked to delete: {requests:?}"
    );
}

/// A service JWT (the admin-service signed token) carries no user token: 401,
/// exactly like the clone route turns away non-owners' service calls.
#[tokio::test]
async fn a_service_jwt_is_refused_with_401() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pid = 4252_i64;
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9010)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;

    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let header = URL_SAFE_NO_PAD.encode(json!({"alg": "HS256", "typ": "JWT"}).to_string());
    let payload = URL_SAFE_NO_PAD.encode(
        json!({
            "role": "group_admin",
            "email": "svc@test.com",
            "exp": (chrono::Utc::now() + chrono::Duration::minutes(30)).timestamp(),
        })
        .to_string(),
    );
    let signature = common::sign_test_jwt(&header, &payload);
    let jwt = format!("{header}.{payload}.{signature}");

    let resp = reqwest::Client::new()
        .delete(format!(
            "{}/api/v1/deploy/clone/{}?dry_run=false",
            app.address, pid
        ))
        .header("Authorization", format!("Bearer {jwt}"))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 401);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "Unauthorized", "{body}");
    assert!(
        hetzner.received_requests().await.unwrap().is_empty(),
        "a service JWT must not reach the provider"
    );
}

/// Anonymous and client (HMAC) callers are Casbin outsiders for this route.
#[tokio::test]
async fn anonymous_and_client_callers_are_forbidden() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pid = 4253_i64;
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9011)).await;
    mount_labels_ok(&hetzner, pid, &vm.deployment_hash, vm.server_id).await;

    // Anonymous: no Authorization header at all.
    let resp = reqwest::Client::new()
        .delete(format!(
            "{}/api/v1/deploy/clone/{pid}?dry_run=false",
            app.address
        ))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 403, "anonymous must be refused");

    // A client (HMAC service identity) is subject "client" — also outside.
    let client_id = common::create_test_client(&app.db_pool, common::USER_A_ID).await;
    let body = "{}";
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let mut mac = Hmac::<Sha256>::new_from_slice(b"test-client-secret").unwrap();
    mac.update(body.as_bytes());
    let hash = format!("{:x}", mac.finalize().into_bytes());
    let resp = reqwest::Client::new()
        .delete(format!(
            "{}/api/v1/deploy/clone/{pid}?dry_run=false",
            app.address
        ))
        .header("stacker-id", client_id.to_string())
        .header("stacker-hash", hash)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 403, "a client must be refused");

    assert!(
        hetzner.received_requests().await.unwrap().is_empty(),
        "refused callers must not reach the provider"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "refused callers must not delete anything"
    );
}

/// F6: `DELETE /server/{id}` must not clear the records of a clone VM — that
/// would leave the provider VM running and billing. It points at the clone
/// delete route instead.
#[tokio::test]
async fn server_delete_refuses_a_clone_mapped_row() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let pid = 4254_i64;
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(9012)).await;

    let resp = reqwest::Client::new()
        .delete(format!("{}/server/{}", app.address, vm.server_id))
        .bearer_auth(common::USER_A_TOKEN)
        .send()
        .await
        .expect("request");
    assert_eq!(
        resp.status().as_u16(),
        409,
        "a mapped row is not deletable here"
    );
    let text = resp.text().await.unwrap();
    assert!(
        text.contains(&format!("/api/v1/deploy/clone/{pid}")),
        "the answer must point at the clone delete route: {text}"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "nothing may be deleted by the refused call"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
            .await
            .unwrap()
            .is_some(),
        "the mapping must stay"
    );
}

/// The clone route itself records the mapping — including the firewall id —
/// and the labels the delete route verifies (F4, F7).
#[tokio::test]
async fn the_clone_route_writes_the_mapping_including_the_firewall_id() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pool = &app.db_pool;

    // A baked snapshot, an approved (free) template and a priced server type:
    // the exact market the clone deploys into.
    let stack = format!("clone-map-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    stacker::db::baked_snapshot::record(
        pool, &stack, "1.0.0", "hetzner", 777, true, None, None, None, None,
    )
    .await
    .expect("snapshot");
    sqlx::query(
        "INSERT INTO stack_template (creator_user_id, name, slug, status, price, daily_rate, monthly_cap)
         VALUES ('test_user_id', 'Clone Map', $1, 'approved', 0, 0.05, 15.0)",
    )
    .bind(&stack)
    .execute(pool)
    .await
    .expect("template");
    sqlx::query(
        "INSERT INTO server_type_daily_rate (server_type, daily_rate, monthly_cap)
         VALUES ('cpx11', 0.048, 14.4)
         ON CONFLICT (server_type) DO NOTHING",
    )
    .execute(pool)
    .await
    .expect("server type rate");

    // What the clone asks of the provider.
    Mock::given(method("POST"))
        .and(path("/ssh_keys"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "ssh_key": { "id": 1, "name": "deploy" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    let create_body = Arc::new(std::sync::Mutex::new(Value::Null));
    let create_record = create_body.clone();
    Mock::given(method("POST"))
        .and(path("/servers"))
        .respond_with(move |req: &Request| {
            *create_record.lock().unwrap() =
                serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            ResponseTemplate::new(201).set_body_json(json!({
                "server": {
                    "id": 4255,
                    "name": "clone-map-1",
                    "public_net": { "ipv4": { "ip": "203.0.113.7" } }
                }
            }))
        })
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("POST"))
        .and(path("/firewalls"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "firewall": { "id": 9013, "name": "frw-clone-map" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    let label_body = Arc::new(std::sync::Mutex::new(Value::Null));
    let label_record = label_body.clone();
    Mock::given(method("POST"))
        .and(path("/servers/4255/actions/change_labels"))
        .respond_with(move |req: &Request| {
            *label_record.lock().unwrap() =
                serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            ResponseTemplate::new(201).set_body_json(json!({
                "action": { "id": 5, "status": "success", "command": "change_labels", "resources": [] }
            }))
        })
        .expect(1)
        .mount(&hetzner)
        .await;

    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/deploy/clone", app.address))
        .bearer_auth(common::USER_A_TOKEN)
        .json(&json!({
            "stack": stack,
            "domain": format!("{stack}.example.com"),
        }))
        .send()
        .await
        .expect("request");
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "{body}");

    // The mapping is exactly what the delete route will rely on.
    let mapping = clone_server_map::fetch_by_provider_server_id(pool, 4255)
        .await
        .unwrap()
        .expect("the clone must write the mapping");
    assert_eq!(
        mapping.server_id,
        body["stacker_server_id"].as_i64().unwrap() as i32,
        "{body}"
    );
    assert_eq!(mapping.provider_firewall_id, Some(9013), "{body}");
    assert_eq!(mapping.deployment_hash, body["deployment_hash"], "{body}");

    // And the provider carries the identity labels (F7): the create request
    // brought the deployment hash, the follow-up completed the set with the
    // server row id.
    let create = create_body.lock().unwrap().clone();
    assert_eq!(create["labels"]["deployment_hash"], body["deployment_hash"]);
    let labels = label_body.lock().unwrap().clone();
    assert_eq!(labels["labels"]["deployment_hash"], body["deployment_hash"]);
    let expected_row = body["stacker_server_id"].as_i64().unwrap().to_string();
    assert_eq!(
        labels["labels"]["stacker_server_id"].as_str(),
        Some(expected_row.as_str()),
    );
}

/// F7b, positive half: when the provider no longer knows the id, "already
/// gone" is trusted because the token check proves the 404 is real — and the
/// cleanup still finishes (this is the retry shape of the F3 flow).
#[tokio::test]
async fn an_already_gone_server_is_trusted_when_the_token_works() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4256_i64, 9014_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    Mock::given(method("GET"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("GET"))
        .and(path("/servers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "servers": [] })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/firewalls/{fid}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["hetzner_server_already_gone"], true, "{body}");
    assert_eq!(body["billing"]["managed_usage_status"], "stopped", "{body}");
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_none(),
        "the cleanup must finish for an already-gone server"
    );
}

/// F7b, negative half: a 404 is NOT "already gone" while the token itself is
/// rejected (a revoked or rotated token makes every id look gone). The call
/// answers a provider error and touches no record.
#[tokio::test]
async fn a_404_with_a_broken_token_touches_no_records() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let (pid, fid) = (4257_i64, 9015_i64);
    let vm = seed_clone_vm(&app, common::USER_A_ID, pid, Some(fid)).await;
    Mock::given(method("GET"))
        .and(path(format!("/servers/{pid}")))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&hetzner)
        .await;
    // The token is no longer valid: its project cannot be trusted to say
    // "gone" about anything.
    Mock::given(method("GET"))
        .and(path("/servers"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": { "code": "unauthorized" }
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(delete_action_ok(101))
        .mount(&hetzner)
        .await;

    let (status, body) = delete_clone(&app.address, common::USER_A_TOKEN, pid, false).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"], "provider error", "{body}");

    let requests = hetzner.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.method != wiremock::http::Method::Delete),
        "nothing may be deleted on an untrusted 404: {requests:?}"
    );
    assert!(
        stacker::db::server::fetch(&app.db_pool, vm.server_id)
            .await
            .unwrap()
            .is_some(),
        "the records must stay"
    );
    let mapping = clone_server_map::fetch_by_provider_server_id(&app.db_pool, pid)
        .await
        .unwrap()
        .expect("the mapping must stay for a retry");
    assert!(
        mapping.deleting_at.is_none(),
        "the claim must be released so a retry can run at once"
    );
}

/// A clone whose label completion failed still succeeds (the VM is up and
/// mapped), but the delete route then refuses it: without the matching labels
/// the provider-side identity cannot be proven, so the VM stays manual.
#[tokio::test]
async fn a_clone_whose_label_change_failed_stays_manual() {
    let _guard = ENV_LOCK.lock().await;
    let app = app_or_skip!();
    let hetzner = MockServer::start().await;
    point_hetzner_env(&hetzner);
    let pool = &app.db_pool;

    let stack = format!("clone-lbl-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    stacker::db::baked_snapshot::record(
        pool, &stack, "1.0.0", "hetzner", 778, true, None, None, None, None,
    )
    .await
    .expect("snapshot");
    sqlx::query(
        "INSERT INTO stack_template (creator_user_id, name, slug, status, price, daily_rate, monthly_cap)
         VALUES ('test_user_id', 'Clone Labels', $1, 'approved', 0, 0.05, 15.0)",
    )
    .bind(&stack)
    .execute(pool)
    .await
    .expect("template");
    sqlx::query(
        "INSERT INTO server_type_daily_rate (server_type, daily_rate, monthly_cap)
         VALUES ('cpx11', 0.048, 14.4)
         ON CONFLICT (server_type) DO NOTHING",
    )
    .execute(pool)
    .await
    .expect("server type rate");

    Mock::given(method("POST"))
        .and(path("/ssh_keys"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "ssh_key": { "id": 1, "name": "deploy" }
        })))
        .mount(&hetzner)
        .await;
    Mock::given(method("POST"))
        .and(path("/servers"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "server": {
                "id": 4258,
                "name": "clone-lbl-1",
                "public_net": { "ipv4": { "ip": "203.0.113.8" } }
            }
        })))
        .mount(&hetzner)
        .await;
    Mock::given(method("POST"))
        .and(path("/firewalls"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "firewall": { "id": 9016, "name": "frw-clone-lbl" }
        })))
        .mount(&hetzner)
        .await;
    // The label completion fails loudly — and the clone must still succeed.
    Mock::given(method("POST"))
        .and(path("/servers/4258/actions/change_labels"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&hetzner)
        .await;

    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/deploy/clone", app.address))
        .bearer_auth(common::USER_A_TOKEN)
        .json(&json!({
            "stack": stack,
            "domain": format!("{stack}.example.com"),
        }))
        .send()
        .await
        .expect("request");
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        status, 200,
        "a label failure must not fail the clone: {body}"
    );

    let mapping = clone_server_map::fetch_by_provider_server_id(pool, 4258)
        .await
        .unwrap()
        .expect("the mapping is still written");
    let server_row_id = mapping.server_id;

    // What the provider shows now: only the create-time hash label survived,
    // the stacker_server_id never arrived.
    Mock::given(method("GET"))
        .and(path("/servers/4258"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "server": {"id": 4258, "labels": {
                "deployment_hash": body["deployment_hash"],
            }}
        })))
        .expect(1)
        .mount(&hetzner)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(delete_action_ok(102))
        .mount(&hetzner)
        .await;

    let (status, delete_body) = delete_clone(&app.address, common::USER_A_TOKEN, 4258, false).await;
    assert_eq!(
        status, 404,
        "without the proven identity the delete must refuse: {delete_body}"
    );
    assert_eq!(delete_body, json!({"error": "Not found"}), "no details");
    let requests = hetzner.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.method != wiremock::http::Method::Delete),
        "nothing may be deleted without the proven identity: {requests:?}"
    );
    assert!(
        stacker::db::server::fetch(pool, server_row_id)
            .await
            .unwrap()
            .is_some(),
        "the server row must stay"
    );
    assert!(
        clone_server_map::fetch_by_provider_server_id(pool, 4258)
            .await
            .unwrap()
            .is_some(),
        "the mapping must stay — the VM is deleted by hand, not by this API"
    );
}
