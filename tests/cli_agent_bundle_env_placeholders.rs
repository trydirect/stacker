//! Research G10 regression: a `${VAR}` that exists only on the server must
//! not fail a local `agent deploy-app/add/update` (or `secrets push`).
//!
//! `collect_local_config_files_for_agent_deploy` ships the compose and the
//! env file as written and the server resolves container values at deploy
//! time — so container-bound env maps (`app.environment`,
//! `services[].environment`, top-level `env:`) keep their `${VAR}` references
//! and travel to the server as references, never as local values.

use assert_cmd::Command;
use chrono::{Duration, Utc};
use mockito::{Matcher, Mock, Server};
use predicates::prelude::*;
use serde_json::json;
use stacker::cli::credentials::StoredCredentials;
use std::fs;
use tempfile::TempDir;

const HASH: &str = "deployment_g10";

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

/// A project whose `db` service declares a server-side secret reference and
/// whose project compose does NOT define `db` — so the CLI materializes the
/// service into the shipped compose (the path that used to need the value).
fn setup_project(dir: &TempDir) {
    fs::write(
        dir.path().join("stacker.yml"),
        "name: g10-demo\nproject:\n  identity: g10-demo\napp:\n  type: static\n  path: \".\"\n\
         services:\n  - name: db\n    image: postgres:16\n    environment:\n      \
         DB_PASSWORD: \"${G10TEST_DB_PASSWORD}\"\ndeploy:\n  target: server\n  environment: prod\n\
         environments:\n  prod:\n    compose_file: docker/prod/compose.yml\n    \
         env_file: docker/prod/.env\n",
    )
    .expect("write stacker.yml");
    fs::create_dir_all(dir.path().join("docker/prod")).expect("create docker/prod");
    fs::write(
        dir.path().join("docker/prod/compose.yml"),
        "services:\n  web:\n    image: nginx:alpine\n",
    )
    .expect("write compose");
    fs::write(dir.path().join("docker/prod/.env"), "FOO=bar\n").expect("write env file");
    fs::create_dir_all(dir.path().join(".stacker")).expect("create .stacker");
    fs::write(dir.path().join(".stacker/active-target"), "server").expect("write active-target");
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
                    "apps": [{ "code": "db", "image": "postgres:16" }],
                }
            })
            .to_string(),
        )
        .create()
}

fn mock_deploy_app_enqueue(server: &mut Server, hash: &str) -> Mock {
    server
        .mock("POST", "/api/v1/agent/commands/enqueue")
        .match_header("authorization", "Bearer tok")
        .match_body(Matcher::AllOf(vec![
            Matcher::PartialJson(json!({ "command_type": "deploy_app", "deployment_hash": hash })),
            // The service's secret reference travels as a reference.
            Matcher::Regex(r"\$\{G10TEST_DB_PASSWORD\}".to_string()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "command_id": "cmd_deploy",
                    "deployment_hash": hash,
                    "type": "deploy_app",
                    "status": "queued",
                }
            })
            .to_string(),
        )
        .create()
}

fn mock_command_status(server: &mut Server, hash: &str) -> Mock {
    server
        .mock(
            "GET",
            format!("/api/v1/commands/{hash}/cmd_deploy").as_str(),
        )
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "_status": "OK",
                "item": {
                    "command_id": "cmd_deploy",
                    "deployment_hash": hash,
                    "type": "deploy_app",
                    "status": "completed",
                    "result": null,
                    "error": null,
                }
            })
            .to_string(),
        )
        .create()
}

/// The G10 regression: before the scoped interpolation this exact project
/// failed with `Environment variable not found: $G10TEST_DB_PASSWORD` — the
/// value lives on the server, not on this machine.
#[test]
fn agent_deploy_ships_server_side_env_references_instead_of_failing_locally() {
    let mut server = Server::new();
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server.url());
    setup_project(&dir);

    let _snapshot = mock_agent_snapshot(&mut server, HASH);
    let enqueue = mock_deploy_app_enqueue(&mut server, HASH);
    let _status = mock_command_status(&mut server, HASH);

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove("G10TEST_DB_PASSWORD")
        .args(["agent", "deploy", "db", "--deployment", HASH])
        .assert()
        .success()
        .stderr(predicate::str::contains("Materialized service 'db'").and(
            predicate::str::contains(
                "ℹ ${G10TEST_DB_PASSWORD} (services[0].environment.DB_PASSWORD) will be resolved \
                 on the server — make sure it is set there (stacker secrets set \
                 G10TEST_DB_PASSWORD --scope service --service db)",
            ),
        ));
    enqueue.assert();
}

/// A field the CLI consumes locally is still resolved — or fails loudly with
/// the YAML path and the files it consulted (variant B). It is not silently
/// passed through like container values.
#[test]
fn a_missing_var_in_a_cli_consumed_field_still_fails_with_the_reference_path() {
    let config_home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    write_credentials(&config_home, &server_url_unused());
    fs::write(
        dir.path().join("stacker.yml"),
        "name: g10-demo\napp:\n  type: static\n  path: \".\"\nhooks:\n  pre_build: \
         ${G10TEST_HOOKS_DIR}/pre.sh\ndeploy:\n  target: server\n  environment: prod\n\
         environments:\n  prod:\n    compose_file: docker/prod/compose.yml\n",
    )
    .expect("write stacker.yml");
    fs::create_dir_all(dir.path().join("docker/prod")).expect("create docker/prod");
    fs::write(
        dir.path().join("docker/prod/compose.yml"),
        "services:\n  web:\n    image: nginx:alpine\n",
    )
    .expect("write compose");
    fs::create_dir_all(dir.path().join(".stacker")).expect("create .stacker");
    fs::write(dir.path().join(".stacker/active-target"), "server").expect("write active-target");

    stacker_cmd()
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove("G10TEST_HOOKS_DIR")
        .args(["agent", "deploy", "web", "--deployment", HASH])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("G10TEST_HOOKS_DIR")
                .and(predicate::str::contains("hooks.pre_build"))
                .and(predicate::str::contains("referenced at stacker.yml")),
        );
}

fn server_url_unused() -> String {
    "http://127.0.0.1:1".to_string()
}
