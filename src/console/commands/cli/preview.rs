//! `stacker preview check` — run the stack locally and probe the app the way
//! a hosted preview does, so a stacker.yml can be iterated on before pushing.
//!
//! The check mirrors the preview contract: it succeeds when the app answers
//! HTTP — **any** status code counts — and fails otherwise (nothing published,
//! or no HTTP response). The host port is discovered from Docker after
//! `up`, like the preview does: since the preview publishes only the container
//! port, the host port is Docker's to choose. On failure the last 30 log
//! lines of the `app` service are printed, because that is what the user
//! needs to iterate.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::cli::config_parser::{DeployTarget, StackerConfig};
use crate::cli::error::CliError;
use crate::cli::install_runner::{
    collect_compose_container_port_services, ensure_docker_daemon_running,
    local_compose_project_name, resolve_compose_cmd, CommandExecutor, HookPolicy, ShellExecutor,
};
use crate::cli::local_compose::generated_compose_path;
use crate::console::commands::cli::deploy::{
    run_deploy_for_environment_with_policy, RemoteDeployOverrides, StepSelection,
};
use crate::console::commands::CallableTrait;

const DEFAULT_CONFIG_FILE: &str = "stacker.yml";
/// The generated compose always calls the main app service `app`
/// (`src/cli/generator/compose.rs`); the check probes and logs that service.
const APP_SERVICE: &str = "app";
/// Total budget for the app to answer HTTP — the same wait the preview's
/// check uses. Covers slow starts (first database dump load, first render):
/// publishing the port, then answering `GET /`, both count against it.
const APP_WAIT: Duration = Duration::from_secs(90);
/// Log lines shown when the check fails.
const LOG_TAIL: &str = "30";

/// `stacker preview check [--keep]`
pub struct PreviewCheckCommand {
    keep: bool,
}

impl PreviewCheckCommand {
    pub fn new(keep: bool) -> Self {
        Self { keep }
    }
}

impl CallableTrait for PreviewCheckCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        let project_dir = std::env::current_dir().map_err(CliError::Io)?;
        let executor = ShellExecutor;

        // 1. Generate — the same code path as
        //    `stacker deploy --target local --dry-run --only generate`:
        //    config validation, Dockerfile, compose. `dry_run` also keeps the
        //    deployment lock's step-progress bookkeeping untouched.
        let steps =
            StepSelection::from_cli(Some("generate"), None).map_err(CliError::ConfigValidation)?;
        run_deploy_for_environment_with_policy(
            &project_dir,
            None,
            Some("local"),
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            HookPolicy::default(),
            steps,
        )?;

        // Resolve the compose file and project name exactly like the generate
        // step and `LocalDeploy` do: the configured `deploy.compose_file` when
        // present (a user-supplied compose is used as-is), else the generated
        // `.stacker/docker-compose.yml`.
        let config_path = project_dir.join(DEFAULT_CONFIG_FILE);
        let config = StackerConfig::from_file_for_target(&config_path, Some("local"))?;
        let project_name = local_compose_project_name(&config);
        let compose_path = match config.deploy.compose_file {
            Some(ref configured) => {
                let p = project_dir.join(configured);
                if p.exists() {
                    p
                } else {
                    generated_compose_path(&project_dir)
                }
            }
            None => generated_compose_path(&project_dir),
        };

        // 2. The container port the app publishes (from the compose that will
        //    run). The host port is NOT taken from the compose: the preview
        //    publishes only the container port and lets Docker choose the
        //    host port, so the real one is discovered after `up`.
        let container_port = app_container_port(&compose_path)?;

        // 3. Build, 4. up.
        ensure_docker_daemon_running(&executor)?;
        let (cmd, base_args) = resolve_compose_cmd(&executor);
        let base = compose_base_args(
            &base_args,
            &config,
            &project_dir,
            &project_name,
            &compose_path,
        );

        println!("Building the `{APP_SERVICE}` image...");
        let build_args = with_command(&base, "build");
        let output = executor.execute(cmd, &build_args_refs(&build_args))?;
        if !output.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason: format!("docker compose build failed:\n{}", output.stderr.trim()),
            }
            .into());
        }

        println!("Starting the stack...");
        let mut up_args = with_command(&base, "up");
        up_args.push("-d".to_string());
        let output = executor.execute(cmd, &build_args_refs(&up_args))?;
        if !output.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason: format!("docker compose up failed:\n{}", output.stderr.trim()),
            }
            .into());
        }

        // 5./6. Discover the published host port, then `GET /` — any HTTP
        // status is success. Both share the APP_WAIT budget.
        let deadline = Instant::now() + APP_WAIT;
        let probe = probe_app(&executor, cmd, &base, &container_port, deadline);

        // On failure: the last log lines of the app service (before teardown).
        if let Err(reason) = &probe {
            eprintln!("  ✗ {}", reason);
            eprintln!("── last {LOG_TAIL} log lines of service '{APP_SERVICE}' ──");
            let log_args = {
                let mut a = with_command(&base, "logs");
                a.push("--tail".to_string());
                a.push(LOG_TAIL.to_string());
                a.push(APP_SERVICE.to_string());
                a
            };
            match executor.execute(cmd, &build_args_refs(&log_args)) {
                Ok(out) => {
                    let text = if out.stdout.trim().is_empty() {
                        out.stderr.trim()
                    } else {
                        out.stdout.trim()
                    };
                    eprintln!("{}", text);
                }
                Err(err) => eprintln!("  (could not read logs: {err})"),
            }
        }

        // 7. Tear down unless --keep (volumes included, like a preview).
        if self.keep {
            println!(
                "  Stack kept running (--keep). Tear it down with: \
                 docker compose -p {project_name} down -v"
            );
        } else {
            let down_args = {
                let mut a = with_command(&base, "down");
                a.push("-v".to_string());
                a
            };
            let output = executor.execute(cmd, &build_args_refs(&down_args))?;
            if !output.success() {
                eprintln!(
                    "  ! docker compose down failed (stack may still be running): {}",
                    output.stderr.trim()
                );
            }
        }

        match probe {
            Ok((host_port, status)) => {
                println!("✓ app answered HTTP {status} on port {host_port}");
                Ok(())
            }
            Err(reason) => Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason,
            }
            .into()),
        }
    }
}

/// The app service's container port from the compose file — the port
/// `docker compose port <service> <port>` is queried with. Host bindings are
/// irrelevant here: the preview publishes only the container port and lets
/// Docker pick the host port.
fn app_container_port(compose_path: &Path) -> Result<String, CliError> {
    collect_compose_container_port_services(compose_path)
        .into_iter()
        .find(|(_, service)| service == APP_SERVICE)
        .map(|(port, _)| port)
        .ok_or_else(|| {
            CliError::ConfigValidation(format!(
                "the `{APP_SERVICE}` service in {} declares no ports — the check needs \
                 one to probe (e.g. app.ports: [\"8000\"]; the host port can be left \
                 to Docker)",
                compose_path.display()
            ))
        })
}

/// Discover the app's real host port, then `GET /` — all within `deadline`
/// (APP_WAIT, the preview's budget). Any HTTP response — any status code —
/// answers the question "does the app run"; only silence is a failure.
///
/// The host port comes from `docker compose port` because Docker chooses it:
/// the preview publishes only the container port. Connection errors on
/// `GET /` are retried within the budget — docker-proxy accepts TCP before
/// the app finishes starting and resets the first requests, and slow first
/// renders are exactly what the budget is for.
fn probe_app(
    executor: &dyn CommandExecutor,
    cmd: &str,
    base: &[String],
    container_port: &str,
    deadline: Instant,
) -> Result<(u16, String), String> {
    println!("Waiting for the published port (container port {container_port})...");
    let host_port = loop {
        if let Some(port) = published_host_port(executor, cmd, base, container_port) {
            break port;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the app service never published port {container_port} within {}s",
                APP_WAIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    println!("Waiting for port {host_port}...");

    let remaining = deadline
        .checked_duration_since(Instant::now())
        .unwrap_or(Duration::from_secs(1));
    let client = reqwest::blocking::Client::builder()
        .timeout(remaining)
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))?;
    let mut last_err = String::new();
    loop {
        match client.get(format!("http://127.0.0.1:{host_port}/")).send() {
            Ok(response) => {
                return Ok((host_port, response.status().as_u16().to_string()));
            }
            Err(err) => {
                last_err = err.to_string();
                if Instant::now() >= deadline {
                    return Err(format!(
                        "no HTTP response from port {host_port} within {}s: {last_err}",
                        APP_WAIT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

/// `docker compose port <service> <container-port>` → the host port Docker
/// published it on (`0.0.0.0:49153`, possibly plus an `[::]:49153` line).
/// `None` while the service has not published it yet (or the container is
/// already gone).
fn published_host_port(
    executor: &dyn CommandExecutor,
    cmd: &str,
    base: &[String],
    container_port: &str,
) -> Option<u16> {
    let mut args = base.to_vec();
    args.push("port".to_string());
    args.push(APP_SERVICE.to_string());
    args.push(container_port.to_string());
    let output = executor.execute(cmd, &build_args_refs(&args)).ok()?;
    if !output.success() {
        return None;
    }
    parse_published_port(&output.stdout)
}

/// First line's host port of `docker compose port` output.
fn parse_published_port(stdout: &str) -> Option<u16> {
    let line = stdout.lines().find(|l| !l.trim().is_empty())?;
    let (_, port) = line.trim().rsplit_once(':')?;
    port.trim().parse().ok()
}

/// `docker compose` argument prefix shared by build/up/logs/down — the same
/// `-p` / `--env-file` / `--file` shape `LocalDeploy` uses.
fn compose_base_args(
    base_args: &[&str],
    config: &StackerConfig,
    project_dir: &Path,
    project_name: &str,
    compose_path: &Path,
) -> Vec<String> {
    let mut args: Vec<String> = base_args.iter().map(|s| s.to_string()).collect();
    args.push("-p".to_string());
    args.push(project_name.to_string());
    if let Some(ref env_file) = config.env_file {
        let env_file_path = if env_file.is_absolute() {
            env_file.clone()
        } else {
            project_dir.join(env_file)
        };
        args.push("--env-file".to_string());
        args.push(env_file_path.to_string_lossy().to_string());
    }
    args.push("--file".to_string());
    args.push(compose_path.to_string_lossy().to_string());
    args
}

fn with_command(base: &[String], subcommand: &str) -> Vec<String> {
    let mut args = base.to_vec();
    args.push(subcommand.to_string());
    args
}

fn build_args_refs(args: &[String]) -> Vec<&str> {
    args.iter().map(|s| s.as_str()).collect()
}
