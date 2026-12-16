//! Integration tests for `stacker preview check`.
//!
//! These need a real Docker daemon (they build and run a tiny app), so they
//! are marked ignored in the same style as `tests/dockerhub.rs`. Run with:
//!
//! ```text
//! cargo test --test cli_preview_check -- --include-ignored
//! ```
//!
//! Every fixture publishes on a free port chosen at test time — never a fixed
//! one, a shared stand may already hold it.

use assert_cmd::Command;
use std::fs;
use std::net::TcpListener;
use std::process::Command as SysCommand;
use tempfile::TempDir;

fn stacker_cmd() -> Command {
    Command::cargo_bin("stacker-cli").expect("stacker-cli binary not found")
}

/// A free localhost port.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A tiny static app on a free port. Returns the port.
fn write_static_fixture(dir: &TempDir, project: &str) -> u16 {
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

/// An app that prints a line and crashes, on a free port. Returns the port.
fn write_failing_fixture(dir: &TempDir, project: &str) -> u16 {
    let port = free_port();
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
             \x20   - \"{port}:1234\"\n"
        ),
    )
    .unwrap();
    port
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
fn preview_check_succeeds_on_static_app() {
    let dir = TempDir::new().unwrap();
    let port = write_static_fixture(&dir, "previewcheckok");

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
    // the check reports the HTTP status and the port it probed
    assert!(stdout.contains("HTTP 200"), "stdout: {stdout}");
    assert!(
        stdout.contains(&format!("port {port}")),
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
    let port = write_static_fixture(&dir, "previewcheckkeep");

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
    assert!(
        stdout.contains(&format!("port {port}")),
        "stdout: {stdout}"
    );
    // --keep: the stack stays up
    assert!(
        running_containers().contains("previewcheckkeep"),
        "--keep must leave the stack running"
    );
    force_down("previewcheckkeep");
}
