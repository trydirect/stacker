//! Integration tests for `stacker preview check`.
//!
//! These need a real Docker daemon (they build and run a tiny app), so they
//! are marked ignored in the same style as `tests/dockerhub.rs`. Run with:
//!
//! ```text
//! cargo test --test cli_preview_check -- --include-ignored
//! ```
//!
//! The container-only fixtures publish just the container port ("80") and
//! let Docker pick the host port — the preview works that way (since
//! trydirect/stacker#126), so the check must discover the real port from
//! Docker rather than require a fixed host port.

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::net::TcpListener;
use std::process::Command as SysCommand;
use tempfile::TempDir;

fn stacker_cmd() -> Command {
    Command::cargo_bin("stacker-cli").expect("stacker-cli binary not found")
}

/// A free localhost port (for the pinned-host-port fixture only).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A tiny static app publishing only its container port — the host port is
/// Docker's to choose, like in the preview. (The static template serves on
/// container port 80.)
fn write_static_fixture(dir: &TempDir, project: &str) {
    fs::write(dir.path().join("index.html"), "<h1>preview check</h1>").unwrap();
    fs::write(
        dir.path().join("stacker.yml"),
        format!(
            "name: {project}\n\
             app:\n\
             \x20 type: static\n\
             \x20 ports:\n\
             \x20   - \"80\"\n"
        ),
    )
    .unwrap();
}

/// The same app with a pinned host port on a free port. Returns the port.
fn write_pinned_fixture(dir: &TempDir, project: &str) -> u16 {
    let port = free_port();
    fs::write(dir.path().join("index.html"), "<h1>preview check</h1>").unwrap();
    fs::write(
        dir.path().join("stacker.yml"),
        format!(
            "name: {project}\n\
             app:\n\
             \x20 type: static\n\
             \x20 ports:\n\
             \x20   - \"{port}:80\"\n"
        ),
    )
    .unwrap();
    port
}

/// An app that prints a line and crashes. Publishes only its container port.
fn write_failing_fixture(dir: &TempDir, project: &str) {
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM alpine:3.20\nCMD [\"sh\", \"-c\", \"echo boom-from-app; exit 1\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("stacker.yml"),
        format!(
            "name: {project}\n\
             app:\n\
             \x20 type: custom\n\
             \x20 dockerfile: Dockerfile\n\
             \x20 ports:\n\
             \x20   - \"1234\"\n"
        ),
    )
    .unwrap();
}

/// Best-effort teardown (a `--keep` test must not leak a stack).
fn force_down(project: &str) {
    let _ = SysCommand::new("docker")
        .args(["compose", "-p", project, "down", "-v"])
        .output();
}

fn running_containers() -> String {
    let out = SysCommand::new("docker")
        .args(["ps", "-a", "--format", "{{.Names}}"])
        .output()
        .expect("docker ps failed");
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
#[ignore = "requires a running Docker daemon; run manually with --include-ignored"]
fn preview_check_succeeds_with_container_only_port() {
    let dir = TempDir::new().unwrap();
    write_static_fixture(&dir, "previewcheckok");

    let out = stacker_cmd()
        .current_dir(dir.path())
        .args(["preview", "check"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected success\nstdout: {stdout}\nstderr: {stderr}"
    );
    // the check discovers the Docker-chosen host port and reports it
    assert!(
        predicates::str::is_match(r"HTTP 200 on port [0-9]+")
            .unwrap()
            .eval(stdout.as_ref()),
        "stdout: {stdout}"
    );
    // and tears the stack down afterwards
    assert!(
        !running_containers().contains("previewcheckok"),
        "stack was not torn down"
    );
}

#[test]
#[ignore = "requires a running Docker daemon; run manually with --include-ignored"]
fn preview_check_succeeds_on_pinned_host_port() {
    let dir = TempDir::new().unwrap();
    let port = write_pinned_fixture(&dir, "previewcheckpinned");

    let out = stacker_cmd()
        .current_dir(dir.path())
        .args(["preview", "check"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected success\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("HTTP 200"), "stdout: {stdout}");
    // a pinned host port is reported as-is
    assert!(stdout.contains(&format!("port {port}")), "stdout: {stdout}");
    assert!(
        !running_containers().contains("previewcheckpinned"),
        "stack was not torn down"
    );
}

#[test]
#[ignore = "requires a running Docker daemon; run manually with --include-ignored"]
fn preview_check_fails_and_prints_app_logs() {
    let dir = TempDir::new().unwrap();
    write_failing_fixture(&dir, "previewcheckfail");

    let out = stacker_cmd()
        .current_dir(dir.path())
        .args(["preview", "check"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a crashing app must fail the check\nstdout: {stdout}\nstderr: {stderr}"
    );
    // the failure explains itself and carries the app's log output
    assert!(
        stderr.contains("last 30 log lines of service 'app'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("boom-from-app"),
        "app log line missing\nstdout: {stdout}\nstderr: {stderr}"
    );
    // the crashed stack is still torn down
    assert!(
        !running_containers().contains("previewcheckfail"),
        "stack was not torn down"
    );
}

#[test]
#[ignore = "requires a running Docker daemon; run manually with --include-ignored"]
fn preview_check_keep_leaves_the_stack_running() {
    let dir = TempDir::new().unwrap();
    write_static_fixture(&dir, "previewcheckkeep");

    let out = stacker_cmd()
        .current_dir(dir.path())
        .args(["preview", "check", "--keep"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected success\nstdout: {stdout}\nstderr: {stderr}"
    );
    // --keep: the stack stays up
    assert!(
        running_containers().contains("previewcheckkeep"),
        "--keep must leave the stack running"
    );
    force_down("previewcheckkeep");
}
