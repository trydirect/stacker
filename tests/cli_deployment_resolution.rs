//! Deployment resolution matrix (BUGS.md #70): lock files vs the pinned
//! `deploy.deployment_hash`.
//!
//! For `agent logs`, `agent restart`, `deployment state` and `status`:
//! (a) pin + stale lock → the pin wins, with a warning naming both;
//! (b) pin == lock → the pin wins, silent;
//! (c) no pin → the lock (for `deployment state --pinned`: the newest
//!     deployment from the API, with its own warning);
//! (d) pin + an env var the shell does not have → still the pin — the
//!     regression for the bug this file exists for (a missing `${VAR}` used
//!     to hide the pin and hand the command a stale lock);
//! (e) broken YAML → an error, never a silent fallthrough to the lock.

use assert_cmd::Command;
use chrono::{Duration, Utc};
use mockito::{Matcher, Mock, Server};
use predicates::prelude::*;
use serde_json::json;
use stacker::cli::credentials::StoredCredentials;
use std::fs;
use tempfile::TempDir;

const PIN: &str = "deployment_pinned";
const LOCK_HASH: &str = "deployment_locked";
const MISSING_VAR: &str = "MISSING_RESOLUTION_VAR";

fn stacker_cmd() -> Command {
    Command::cargo_bin("stacker-cli").expect("stacker-cli binary not found")
}

fn write_credentials(config_home: &TempDir, server_url: &str) {
    let creds = StoredCredentials {
        access_token: "tok".to_string(),
        refresh_token: Some("rtok".to_string()),
        token_type: "Bearer".to_string(),
        expires_at: Utc::now() + Duration::hours(1),
        email: Some("user@example.com".to_string()),
        server_url: Some(server_url.to_string()),
        org: None,
        domain: None,
    };

    let cred_dir = config_home.path().join("stacker");
    fs::create_dir_all(&cred_dir).expect("create credentials dir");
    fs::write(
        cred_dir.join("credentials.json"),
        serde_json::to_vec(&creds).expect("serialize credentials"),
    )
    .expect("write credentials");
}

/// `stacker.yml` with an optional pin and optional extra lines under `app:`.
fn project_yaml(pin: Option<&str>, app_extra: &str) -> String {
    format!(
        "name: resolution-demo\nproject:\n  identity: resolution-demo\napp:\n  type: static\n  \
         path: \".\"\n{app_extra}deploy:\n  target: server\n{pin_line}",
        pin_line = pin
            .map(|hash| format!("  deployment_hash: {hash}\n"))
            .unwrap_or_default(),
    )
}

fn write_project(dir: &TempDir, body: &str) {
    fs::write(dir.path().join("stacker.yml"), body).expect("write stacker.yml");
}

/// A server lock naming a deployment — with `.stacker/active-target` set to
/// `server`, so every command routes to the remote path.
fn write_server_lock(dir: &TempDir, deployment_hash: &str) {
    let stacker_dir = dir.path().join(".stacker");
    fs::create_dir_all(&stacker_dir).expect("create .stacker");
    fs::write(
        stacker_dir.join("deployment-server.lock"),
        format!(
            "target: server\nserver_ip: 203.0.113.10\nssh_user: root\nssh_port: 22\n\
             server_name: null\ndeployment_id: 1587\ndeployment_hash: {deployment_hash}\n\
             project_id: null\ncloud_id: null\nproject_name: resolution-demo\n\
             stacker_email: null\ndeployed_at: '2026-12-01T10:00:00Z'\n"
        ),
    )
    .expect("write deployment lock");
    fs::write(stacker_dir.join("active-target"), "server").expect("write active-target");
}

fn mock_agent_snapshot(server: &mut Server, hash: &str) -> Mock {
    server
        .mock("GET", format!("/api/v1/agent/deployments/{hash}").as_str())
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "project_id": 42,
                    "agent": {
                        "id": 7,
                        "version": "1.0.0",
                        "status": "online",
                        "capabilities": null,
                        "system_info": null,
                        "last_heartbeat": Utc::now().to_rfc3339(),
                        "deployment_hash": hash,
                    },
                    "commands": [],
                    "containers": [],
                    "apps": [],
                }
            })
            .to_string(),
        )
        .create()
}

fn mock_command_enqueue(
    server: &mut Server,
    hash: &str,
    command_type: &str,
    command_id: &str,
) -> Mock {
    server
        .mock("POST", "/api/v1/agent/commands/enqueue")
        .match_header("authorization", "Bearer tok")
        .match_body(Matcher::PartialJson(
            json!({ "command_type": command_type, "deployment_hash": hash }),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "command_id": command_id,
                    "deployment_hash": hash,
                    "type": command_type,
                    "status": "queued",
                }
            })
            .to_string(),
        )
        .create()
}

fn mock_command_status(
    server: &mut Server,
    hash: &str,
    command_id: &str,
    status: &str,
    error: serde_json::Value,
) -> Mock {
    server
        .mock(
            "GET",
            format!("/api/v1/commands/{hash}/{command_id}").as_str(),
        )
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "command_id": command_id,
                    "deployment_hash": hash,
                    "type": "x",
                    "status": status,
                    "result": null,
                    "error": error,
                }
            })
            .to_string(),
        )
        .create()
}

/// The `check_connections` pre-flight of `agent restart` — mocked as refused
/// so the command proceeds with the non-fatal "Connection check skipped"
/// warning instead of a second poll round.
fn mock_connection_check(server: &mut Server, hash: &str) -> (Mock, Mock) {
    let enqueue = mock_command_enqueue(server, hash, "check_connections", "cmd_check");
    let status = mock_command_status(
        server,
        hash,
        "cmd_check",
        "failed",
        json!({ "message": "refused in test" }),
    );
    (enqueue, status)
}

fn state_body(hash: &str) -> String {
    json!({
        "_status": "OK",
        "msg": "Deployment state fetched",
        "item": {
            "schemaVersion": "v1alpha1",
            "project": {
                "id": 17,
                "identity": "resolution-demo",
                "name": "Resolution Demo"
            },
            "deployment": {
                "id": 31,
                "deploymentHash": hash,
                "status": "healthy",
                "runtime": "runc"
            },
            "agent": {
                "id": "agent-1",
                "status": "online",
                "version": "0.1.9",
                "lastHeartbeat": "2026-12-01T10:15:00Z",
                "capabilities": ["docker", "compose", "logs"],
                "features": {
                    "compose": true,
                    "kataRuntime": false,
                    "backup": false,
                    "pipes": false,
                    "proxyCredentialsVault": false
                }
            },
            "runtime": {
                "composePath": "/tmp/resolution-demo/docker-compose.yml",
                "envPath": "/tmp/resolution-demo/.env",
                "stackCode": "resolution-demo"
            },
            "apps": [],
            "drift": {
                "hasDrift": false,
                "summary": "no drift detected"
            }
        }
    })
    .to_string()
}

fn mock_deployment_state(server: &mut Server, hash: &str) -> Mock {
    server
        .mock("GET", format!("/api/v1/deployments/{hash}/state").as_str())
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(state_body(hash))
        .create()
}

fn mock_deployment_by_hash(server: &mut Server, hash: &str) -> Mock {
    server
        .mock("GET", format!("/api/v1/deployments/hash/{hash}").as_str())
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "msg": "Deployment fetched",
                "item": {
                    "id": 31,
                    "project_id": 42,
                    "deployment_hash": hash,
                    "status": "completed",
                    "status_message": null,
                    "created_at": "2026-12-01T10:05:00Z",
                    "updated_at": "2026-12-01T10:05:00Z"
                }
            })
            .to_string(),
        )
        .create()
}

fn pin_warning(pin: &str, lock_hash: &str) -> String {
    format!(
        "warning: stacker.yml pins {pin}, but .stacker/deployment-server.lock points to \
         {lock_hash} — using the pin"
    )
}

fn resolved(hash: &str, source: &str) -> String {
    format!("resolved deployment {hash} (from {source})")
}

// ── agent logs ──────────────────────────────────────────────────────

#[test]
fn agent_logs_prefers_the_pin_over_a_stale_lock_and_warns() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let enqueue = mock_command_enqueue(&mut server, PIN, "logs", "cmd_logs");
    let _status = mock_command_status(&mut server, PIN, "cmd_logs", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "logs", "demo-app"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains(pin_warning(PIN, LOCK_HASH))),
        );
    enqueue.assert();
}

#[test]
fn agent_logs_stays_silent_when_the_pin_matches_the_lock() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, PIN);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let enqueue = mock_command_enqueue(&mut server, PIN, "logs", "cmd_logs");
    let _status = mock_command_status(&mut server, PIN, "cmd_logs", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "logs", "demo-app"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains("warning: stacker.yml pins").not()),
        );
    enqueue.assert();
}

#[test]
fn agent_logs_resolves_the_lock_when_no_pin_is_set() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(None, ""));
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, LOCK_HASH);
    let enqueue = mock_command_enqueue(&mut server, LOCK_HASH, "logs", "cmd_logs");
    let _status = mock_command_status(&mut server, LOCK_HASH, "cmd_logs", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "logs", "demo-app"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            LOCK_HASH,
            ".stacker/deployment-server.lock, target: server",
        )));
    enqueue.assert();
}

#[test]
fn agent_logs_sees_the_pin_despite_a_missing_env_var() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(
        &dir,
        &project_yaml(
            Some(PIN),
            &format!("  environment:\n    TOKEN: ${{{MISSING_VAR}}}\n"),
        ),
    );
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let enqueue = mock_command_enqueue(&mut server, PIN, "logs", "cmd_logs");
    let _status = mock_command_status(&mut server, PIN, "cmd_logs", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove(MISSING_VAR)
        .args(["agent", "logs", "demo-app"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            PIN,
            "stacker.yml deploy.deployment_hash",
        )));
    enqueue.assert();
}

#[test]
fn agent_logs_fails_on_a_broken_stacker_yml_instead_of_using_the_lock() {
    let server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, "deploy:\n  target: [unclosed\n");
    write_server_lock(&dir, LOCK_HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "logs", "demo-app"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stacker.yml")
                .and(predicate::str::contains("could not be parsed"))
                .and(predicate::str::contains("resolved deployment").not()),
        );
}

// ── agent restart ───────────────────────────────────────────────────

#[test]
fn agent_restart_prefers_the_pin_over_a_stale_lock_and_warns() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let _check = mock_connection_check(&mut server, PIN);
    let restart = mock_command_enqueue(&mut server, PIN, "restart", "cmd_restart");
    let _restart_status =
        mock_command_status(&mut server, PIN, "cmd_restart", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "restart", "demo-app"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains(pin_warning(PIN, LOCK_HASH))),
        );
    restart.assert();
}

#[test]
fn agent_restart_stays_silent_when_the_pin_matches_the_lock() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, PIN);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let _check = mock_connection_check(&mut server, PIN);
    let restart = mock_command_enqueue(&mut server, PIN, "restart", "cmd_restart");
    let _restart_status =
        mock_command_status(&mut server, PIN, "cmd_restart", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "restart", "demo-app"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains("warning: stacker.yml pins").not()),
        );
    restart.assert();
}

#[test]
fn agent_restart_resolves_the_lock_when_no_pin_is_set() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(None, ""));
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, LOCK_HASH);
    let _check = mock_connection_check(&mut server, LOCK_HASH);
    let restart = mock_command_enqueue(&mut server, LOCK_HASH, "restart", "cmd_restart");
    let _restart_status = mock_command_status(
        &mut server,
        LOCK_HASH,
        "cmd_restart",
        "completed",
        json!(null),
    );

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "restart", "demo-app"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            LOCK_HASH,
            ".stacker/deployment-server.lock, target: server",
        )));
    restart.assert();
}

#[test]
fn agent_restart_sees_the_pin_despite_a_missing_env_var() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(
        &dir,
        &project_yaml(
            Some(PIN),
            &format!("  environment:\n    TOKEN: ${{{MISSING_VAR}}}\n"),
        ),
    );
    write_server_lock(&dir, LOCK_HASH);

    let _snapshot = mock_agent_snapshot(&mut server, PIN);
    let _check = mock_connection_check(&mut server, PIN);
    let restart = mock_command_enqueue(&mut server, PIN, "restart", "cmd_restart");
    let _restart_status =
        mock_command_status(&mut server, PIN, "cmd_restart", "completed", json!(null));

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove(MISSING_VAR)
        .args(["agent", "restart", "demo-app"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            PIN,
            "stacker.yml deploy.deployment_hash",
        )));
    restart.assert();
}

#[test]
fn agent_restart_fails_on_a_broken_stacker_yml_instead_of_using_the_lock() {
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let server = Server::new();
    write_credentials(&config_home, &server.url());
    write_project(&dir, "deploy:\n  target: [unclosed\n");
    write_server_lock(&dir, LOCK_HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["agent", "restart", "demo-app"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stacker.yml")
                .and(predicate::str::contains("could not be parsed"))
                .and(predicate::str::contains("resolved deployment").not()),
        );
    drop(server);
}

// ── deployment state (--pinned) ─────────────────────────────────────

#[test]
fn deployment_state_pinned_prefers_the_pin_over_a_stale_lock_and_warns() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, LOCK_HASH);

    let state = mock_deployment_state(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["deployment", "state", "--pinned"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains(pin_warning(PIN, LOCK_HASH))),
        );
    state.assert();
}

#[test]
fn deployment_state_pinned_stays_silent_when_the_pin_matches_the_lock() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, PIN);

    let state = mock_deployment_state(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["deployment", "state", "--pinned"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains("warning:").not()),
        );
    state.assert();
}

/// Scenario (c) for `deployment state`: `--pinned` without a pin does NOT
/// fall to the lock — it warns and uses the newest deployment of the project
/// (the documented `--pinned` fallback; locks join this chain in a later PR).
#[test]
fn deployment_state_pinned_without_a_pin_warns_and_uses_the_newest_deployment() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(None, ""));
    write_server_lock(&dir, LOCK_HASH);

    let _projects = server
        .mock("GET", "/api/v1/project")
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "list": [{
                    "id": 42,
                    "name": "resolution-demo",
                    "user_id": "user-1",
                    "metadata": {},
                    "created_at": "2026-12-01T09:00:00Z",
                    "updated_at": "2026-12-01T09:00:00Z"
                }]
            })
            .to_string(),
        )
        .create();
    let _latest = server
        .mock("GET", "/api/v1/deployments/project/42")
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "id": 31,
                    "project_id": 42,
                    "deployment_hash": "deployment_api_newest",
                    "status": "completed",
                    "status_message": null,
                    "created_at": "2026-12-01T10:05:00Z",
                    "updated_at": "2026-12-01T10:05:00Z"
                }
            })
            .to_string(),
        )
        .create();
    let state = mock_deployment_state(&mut server, "deployment_api_newest");

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["deployment", "state", "--pinned"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(
                "warning: --pinned given but stacker.yml has no deploy.deployment_hash — using \
                 the newest deployment of the project",
            )
            .and(predicate::str::contains(resolved(
                "deployment_api_newest",
                "API: newest deployment of project",
            ))),
        );
    state.assert();
}

#[test]
fn deployment_state_pinned_sees_the_pin_despite_a_missing_env_var() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(
        &dir,
        &project_yaml(
            Some(PIN),
            &format!("  environment:\n    TOKEN: ${{{MISSING_VAR}}}\n"),
        ),
    );
    write_server_lock(&dir, LOCK_HASH);

    let state = mock_deployment_state(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove(MISSING_VAR)
        .args(["deployment", "state", "--pinned"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            PIN,
            "stacker.yml deploy.deployment_hash",
        )));
    state.assert();
}

#[test]
fn deployment_state_pinned_fails_on_a_broken_stacker_yml_instead_of_using_the_lock() {
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let server = Server::new();
    write_credentials(&config_home, &server.url());
    write_project(&dir, "deploy:\n  target: [unclosed\n");
    write_server_lock(&dir, LOCK_HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["deployment", "state", "--pinned"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stacker.yml")
                .and(predicate::str::contains("could not be parsed"))
                .and(predicate::str::contains("resolved deployment").not()),
        );
    drop(server);
}

// ── status ──────────────────────────────────────────────────────────

#[test]
fn status_prefers_the_pin_over_a_stale_lock_and_warns() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, LOCK_HASH);

    let status = mock_deployment_by_hash(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["status"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains(pin_warning(PIN, LOCK_HASH))),
        );
    status.assert();
}

#[test]
fn status_stays_silent_when_the_pin_matches_the_lock() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(Some(PIN), ""));
    write_server_lock(&dir, PIN);

    let status = mock_deployment_by_hash(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["status"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains(resolved(PIN, "stacker.yml deploy.deployment_hash"))
                .and(predicate::str::contains("warning: stacker.yml pins").not()),
        );
    status.assert();
}

#[test]
fn status_resolves_the_lock_when_no_pin_is_set() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(&dir, &project_yaml(None, ""));
    write_server_lock(&dir, LOCK_HASH);

    let status = mock_deployment_by_hash(&mut server, LOCK_HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["status"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            LOCK_HASH,
            ".stacker/deployment-server.lock, target: server",
        )));
    status.assert();
}

#[test]
fn status_sees_the_pin_despite_a_missing_env_var() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    write_project(
        &dir,
        &project_yaml(
            Some(PIN),
            &format!("  environment:\n    TOKEN: ${{{MISSING_VAR}}}\n"),
        ),
    );
    write_server_lock(&dir, LOCK_HASH);

    let status = mock_deployment_by_hash(&mut server, PIN);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove(MISSING_VAR)
        .args(["status"])
        .assert()
        .success()
        .stderr(predicate::str::contains(resolved(
            PIN,
            "stacker.yml deploy.deployment_hash",
        )));
    status.assert();
}

#[test]
fn status_fails_on_a_broken_stacker_yml_instead_of_using_the_lock() {
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let server = Server::new();
    write_credentials(&config_home, &server.url());
    write_project(&dir, "deploy:\n  target: [unclosed\n");
    write_server_lock(&dir, LOCK_HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .args(["status"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stacker.yml")
                .and(predicate::str::contains("could not be parsed"))
                .and(predicate::str::contains("resolved deployment").not()),
        );
    drop(server);
}
