//! A Stacker API that cannot be reached is reported as exactly that — not
//! as a failed deployment.
//!
//! Every transport error in `StackerClient` used to become
//! `CliError::DeployFailed`, rendered "Deployment to cloud failed: Stacker
//! server unreachable: ...", even for commands that deploy nothing, such as
//! `stacker agent status`. These tests run the real binary against a closed
//! local port (the discard port, 9) so the request fails at connect time.

use assert_cmd::Command;
use chrono::{Duration, Utc};
use predicates::prelude::*;
use stacker::cli::credentials::StoredCredentials;
use std::fs;
use tempfile::TempDir;

const CLOSED_PORT_URL: &str = "http://127.0.0.1:9";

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

#[test]
fn agent_status_against_unreachable_api_says_unreachable_not_deployment_failed() {
    let project = TempDir::new().unwrap();
    let config_home = TempDir::new().unwrap();
    write_credentials(&config_home, CLOSED_PORT_URL);

    stacker_cmd()
        .current_dir(project.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env("HOME", config_home.path())
        .env_remove("STACKER_TOKEN")
        .env_remove("STACKER_URL")
        .args(["agent", "status", "--deployment", "deployment_x"])
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .failure()
        .stderr(predicate::str::contains("Stacker server unreachable"))
        .stderr(predicate::str::contains(CLOSED_PORT_URL))
        .stderr(predicate::str::contains("Deployment to").not());
}
