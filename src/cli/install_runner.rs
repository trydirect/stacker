use std::path::{Path, PathBuf};

use crate::cli::cloud_env;
use crate::cli::compose_targets;
use crate::cli::config_parser::{CloudOrchestrator, DeployTarget, StackerConfig};
use crate::cli::credentials::{CredentialsManager, StoredCredentials};
use crate::cli::error::CliError;
use crate::cli::stacker_client::{self, StackerClient};

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Constants
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Default Docker image for the install container (Terraform + Ansible).
pub const DEFAULT_INSTALL_IMAGE: &str = "trydirect/install-service:latest";

/// Mount point for stacker.yml inside the install container.
pub const CONTAINER_CONFIG_PATH: &str = "/app/stacker.yml";

/// Mount point for the compose file inside the install container.
pub const CONTAINER_COMPOSE_PATH: &str = "/app/docker-compose.yml";

/// Mount point for SSH keys inside the install container.
pub const CONTAINER_SSH_KEY_PATH: &str = "/root/.ssh/id_rsa";

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// HookPolicy — user-controlled hook execution guard rails
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Runtime policy for shell hook execution during deploy.
///
/// Separates two concerns:
///   * `no_hooks` — skip all hooks unconditionally (CI-safe deploys).
///   * `allow_untrusted` — permit hooks even when `StackerConfig::origin`
///     is `MarketplaceGenerated`. Default is to refuse so a hostile
///     marketplace template can't drive local execution just because the
///     user typed `stacker deploy` after `stacker install`.
///
/// Both flags default to `false`. `run_hook` reads this policy together with
/// the config's origin and either runs, skips, or errors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookPolicy {
    pub no_hooks: bool,
    pub allow_untrusted: bool,
}

impl HookPolicy {
    pub fn trusted() -> Self {
        Self::default()
    }

    pub fn allow_untrusted() -> Self {
        Self {
            no_hooks: false,
            allow_untrusted: true,
        }
    }

    pub fn no_hooks() -> Self {
        Self {
            no_hooks: true,
            allow_untrusted: false,
        }
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// CommandExecutor — abstraction for running shell commands (DIP)
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Byte cap enforced at the OS pipe level by `ShellExecutor::execute_with_timeout`.
///
/// This is the OOM-defence layer: even if a hostile hook emits gigabytes on
/// stdout / stderr, at most this many bytes are ever held in the CLI's
/// memory. Anything beyond the cap is drained straight to a sink so the
/// child does not block on a full pipe.
///
/// Slightly larger than `HOOK_OUTPUT_MAX_BYTES` in `deploy.rs` (which caps
/// the *displayed* output at 1 MiB) so callers can distinguish "output
/// hit the pipe cap" from "output hit the display cap". Both layers are
/// necessary — pipe-level guards memory, display-level guards the terminal.
pub const HOOK_PIPE_OUTPUT_MAX_BYTES: usize = 1_048_576 + 1024;

/// Result of executing a command.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Abstraction over shell command execution.
///
/// Production: `ShellExecutor` runs commands via `std::process::Command`.
/// Tests: `MockExecutor` records commands for assertion without side effects.
pub trait CommandExecutor: Send + Sync {
    fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError>;

    /// Execute with a hard timeout.  The default implementation (used by
    /// `MockExecutor`) delegates to [`execute`](CommandExecutor::execute)
    /// and ignores the timeout + current_dir — mocks never block.
    ///
    /// `ShellExecutor` overrides this with a real timeout that uses
    /// [`Command::spawn`] + [`try_wait`] + [`kill`], clears the environment,
    /// and sets the working directory to `current_dir` when provided.
    fn execute_with_timeout(
        &self,
        program: &str,
        args: &[&str],
        _timeout: std::time::Duration,
        _current_dir: Option<&Path>,
    ) -> Result<CommandOutput, CliError> {
        self.execute(program, args)
    }
}

/// Production executor — actually runs docker commands.
pub struct ShellExecutor;

impl CommandExecutor for ShellExecutor {
    fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|e| CliError::CommandFailed {
                command: format!("{} {} — {}", program, args.join(" "), e),
                exit_code: -1,
            })?;

        Ok(CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    }

    fn execute_with_timeout(
        &self,
        program: &str,
        args: &[&str],
        timeout: std::time::Duration,
        current_dir: Option<&Path>,
    ) -> Result<CommandOutput, CliError> {
        let program_owned = program.to_string();
        let args_owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();

        let mut cmd = std::process::Command::new(&program_owned);
        cmd.args(&args_owned);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        // Security: clear environment to prevent secret leakage (H2)
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin:/usr/local/bin");
        if let Some(home) = std::env::var_os("HOME") {
            cmd.env("HOME", home);
        }
        if let Some(dir) = current_dir {
            cmd.current_dir(dir);
        }

        let mut child = cmd.spawn().map_err(|e| CliError::CommandFailed {
            command: format!("{} {} — {}", program, args.join(" "), e),
            exit_code: -1,
        })?;

        // Phase 8b OOM defence: drain each pipe in its own thread with a
        // hard byte cap. Anything past the cap is discarded — but the
        // drain CONTINUES so the child never blocks on a full pipe.
        //
        // Both threads must be spawned before `try_wait` sees `Some`,
        // otherwise the child can fill its pipe buffer and block on
        // write while we sit polling.
        let stdout_pipe = child.stdout.take().ok_or_else(|| CliError::CommandFailed {
            command: format!("{} {}", program, args.join(" ")),
            exit_code: -1,
        })?;
        let stderr_pipe = child.stderr.take().ok_or_else(|| CliError::CommandFailed {
            command: format!("{} {}", program, args.join(" ")),
            exit_code: -1,
        })?;

        let stdout_handle =
            std::thread::spawn(move || drain_capped(stdout_pipe, HOOK_PIPE_OUTPUT_MAX_BYTES));
        let stderr_handle =
            std::thread::spawn(move || drain_capped(stderr_pipe, HOOK_PIPE_OUTPUT_MAX_BYTES));

        let deadline = std::time::Instant::now() + timeout;
        let poll_interval = std::time::Duration::from_millis(100);

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // Reap the drainer threads — they exit on EOF once
                    // the child closes its pipes at exit.
                    let stdout_bytes = stdout_handle.join().unwrap_or_default();
                    let stderr_bytes = stderr_handle.join().unwrap_or_default();
                    return Ok(CommandOutput {
                        exit_code: status.code().unwrap_or(-1),
                        stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
                        stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
                    });
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        // Drainers will now see EOF and finish; joining
                        // them here is bounded by the OS pipe buffer size.
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(CliError::DeployFailed {
                            target: crate::cli::config_parser::DeployTarget::Local,
                            reason: format!(
                                "Command '{} {}' timed out after {}s",
                                program,
                                args.join(" "),
                                timeout.as_secs()
                            ),
                        });
                    }
                    std::thread::sleep(poll_interval);
                }
                Err(_e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(CliError::CommandFailed {
                        command: format!("{} {}", program, args.join(" ")),
                        exit_code: -1,
                    });
                }
            }
        }
    }
}

/// Read from `reader` and return up to `max_bytes` in a `Vec<u8>`. Anything
/// past the cap is discarded to a sink so the writer never blocks on a
/// full pipe. Returns on EOF or on the first read error.
fn drain_capped<R: std::io::Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut kept = Vec::with_capacity(4096.min(max_bytes));
    let mut chunk = [0u8; 8192];
    let mut sink_only = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return kept,
            Ok(n) => {
                if sink_only {
                    continue;
                }
                let remaining = max_bytes.saturating_sub(kept.len());
                let take = n.min(remaining);
                if take > 0 {
                    kept.extend_from_slice(&chunk[..take]);
                }
                if kept.len() >= max_bytes {
                    sink_only = true;
                }
            }
            Err(_) => return kept,
        }
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// DeployContext — everything needed for a deployment
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Aggregated deployment context passed to strategies.
#[derive(Debug, Clone)]
pub struct DeployContext {
    /// Path to the stacker.yml config file.
    pub config_path: PathBuf,

    /// Path to the generated docker-compose.yml.
    pub compose_path: PathBuf,

    /// Working directory of the project.
    pub project_dir: PathBuf,

    /// Whether this is a dry-run (plan) or real deployment (apply).
    pub dry_run: bool,

    /// Install container image override.
    pub image: Option<String>,

    /// Remote deploy overrides from CLI flags.
    pub project_name_override: Option<String>,
    pub key_name_override: Option<String>,
    pub key_id_override: Option<i32>,
    pub server_name_override: Option<String>,

    /// Container runtime preference ("runc" or "kata").
    pub runtime: String,

    /// Environment-specific config files collected from compose env_file and bind mounts.
    pub config_bundle: Option<crate::cli::config_bundle::ConfigBundleArtifacts>,

    /// Whether the Stacker-managed proxy role should be requested from Install Service.
    pub managed_proxy_feature_enabled: bool,

    /// Whether the user explicitly requested a fresh cloud server (`stacker deploy --force-new`).
    pub force_new: bool,
}

impl DeployContext {
    pub fn install_image(&self) -> &str {
        self.image.as_deref().unwrap_or(DEFAULT_INSTALL_IMAGE)
    }
}

fn should_run_managed_proxy_preflight(context: &DeployContext, target: DeployTarget) -> bool {
    context.managed_proxy_feature_enabled && !(target == DeployTarget::Cloud && context.force_new)
}

/// Outcome of a successful deployment.
#[derive(Debug, Clone)]
pub struct DeployResult {
    pub target: DeployTarget,
    pub message: String,
    pub server_ip: Option<String>,
    /// Cloud deployment ID (set for remote orchestrator deploys).
    pub deployment_id: Option<i64>,
    /// Stacker server project ID (set for remote orchestrator deploys).
    pub project_id: Option<i64>,
    /// Server name used/generated for this deploy (for lockfile persistence).
    pub server_name: Option<String>,
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// DeployStrategy — strategy pattern for deployment targets (OCP + DIP)
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Each deployment target implements this trait.
/// New targets can be added without modifying existing code (OCP).
pub trait DeployStrategy {
    fn validate(&self, config: &StackerConfig) -> Result<(), CliError>;
    fn deploy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<DeployResult, CliError>;
    fn destroy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<(), CliError>;
}

/// Factory: map `DeployTarget` to its strategy implementation.
pub fn strategy_for(target: &DeployTarget) -> Box<dyn DeployStrategy> {
    match target {
        DeployTarget::Local => Box::new(LocalDeploy),
        DeployTarget::Cloud => Box::new(CloudDeploy),
        DeployTarget::Server => Box::new(ServerDeploy),
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// LocalDeploy — docker compose up/down
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Parse the host-port side of a single compose port entry.
///
/// Handles both string form (`"127.0.0.1:3000:3000"`, `"3000:3000"`) and
/// mapping form (`{ published: 3000, target: 3000 }`).
/// Load the `.env` file sitting next to the compose file — the same file
/// `docker compose` reads when it expands `${VAR}` references for that
/// project. Missing file → empty map (preflight is best-effort by design).
fn load_compose_dotenv(compose_path: &Path) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Some(dir) = compose_path.parent() else {
        return map;
    };
    let Ok(content) = std::fs::read_to_string(dir.join(".env")) else {
        return map;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_start_matches("export ").trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let unquoted = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        map.insert(key.to_string(), unquoted.to_string());
    }
    map
}

/// Expand one `${name}{rest}` variable reference. `Err(())` means "cannot
/// resolve" — the caller must skip the whole port spec rather than probe it.
fn expand_port_var(
    name: &str,
    rest: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String, ()> {
    let value = lookup(name);
    if rest.is_empty() {
        // ${VAR} / $VAR — required, no default.
        return value.ok_or(());
    }
    if let Some(default) = rest.strip_prefix(":-") {
        // ${VAR:-default} — default when unset OR empty.
        let v = value.unwrap_or_default();
        return Ok(if v.is_empty() { default.to_string() } else { v });
    }
    if let Some(default) = rest.strip_prefix('-') {
        // ${VAR-default} — default only when unset.
        return Ok(value.unwrap_or_else(|| default.to_string()));
    }
    if rest.starts_with(":?") {
        // ${VAR:?err} — compose aborts on unset/empty; treat as unresolved so
        // preflight skips the port and compose itself surfaces the real error.
        return match value {
            Some(v) if !v.is_empty() => Ok(v),
            _ => Err(()),
        };
    }
    if let Some(alt) = rest.strip_prefix(":+") {
        // ${VAR:+alt} — alt when set and non-empty.
        return match value {
            Some(v) if !v.is_empty() => Ok(alt.to_string()),
            _ => Ok(String::new()),
        };
    }
    // Anything else (${VAR:offset} etc.) is not understood — skip, don't guess.
    Err(())
}

/// Resolve compose-style variable references in a port spec (`$VAR`,
/// `${VAR}`, `${VAR:-default}`, `${VAR-default}`, `${VAR:?err}`,
/// `${VAR:+alt}`). Values come from the process environment first, then the
/// compose file's `.env` — the precedence docker compose applies.
///
/// Returns `None` when a referenced variable cannot be resolved. Callers must
/// then skip the port entirely: probing the raw string is what produced the
/// false "port `-7130}` is already allocated" conflicts (the `${...}` braces
/// contain their own `:`, so splitting before resolution mangles the spec).
fn resolve_port_spec_vars(
    spec: &str,
    dotenv: &std::collections::HashMap<String, String>,
) -> Option<String> {
    use std::sync::LazyLock;
    static PORT_VAR_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\$\{([^}]+)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());

    if !spec.contains('$') {
        return Some(spec.to_string());
    }
    let lookup = |name: &str| -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| dotenv.get(name).cloned())
    };

    let mut unresolved = false;
    let out = PORT_VAR_RE.replace_all(spec, |caps: &regex::Captures| {
        let expansion = match (caps.get(1), caps.get(2)) {
            (Some(content), _) => {
                let content = content.as_str();
                let name_len = content
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .count();
                let (name, rest) = content.split_at(name_len);
                if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
                    Err(())
                } else {
                    expand_port_var(name, rest, &lookup)
                }
            }
            (_, Some(name)) => expand_port_var(name.as_str(), "", &lookup),
            _ => Err(()),
        };
        match expansion {
            Ok(v) => v,
            Err(()) => {
                unresolved = true;
                String::new()
            }
        }
    });
    if unresolved {
        None
    } else {
        Some(out.into_owned())
    }
}

/// Parse one compose `ports:` entry into its host-side port spec.
///
/// `${VAR}` forms are resolved BEFORE splitting on `:` — the braces carry
/// their own `:` (`${APP_PORT:-7130}`), and splitting first yields a mangled
/// fake port (`-7130}`) that then "fails" to bind and reads as occupied.
/// Returns `None` for container-only ports and for specs whose variables
/// cannot be resolved (skip, never probe).
fn parse_compose_host_port(
    entry: &serde_yaml::Value,
    dotenv: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let raw = match entry {
        serde_yaml::Value::String(spec) => {
            let resolved = resolve_port_spec_vars(spec.trim(), dotenv)?;
            let trimmed = resolved.trim();
            if trimmed.is_empty() {
                return None;
            }
            // Short syntax `[ip:]host:container[/proto]` — the host part is
            // the second-to-last ':' segment. Splitting happens only AFTER
            // variable resolution, so `${APP_PORT:-7130}` stays intact.
            let without_proto = trimmed.split('/').next().unwrap_or(trimmed);
            let parts: Vec<&str> = without_proto.split(':').collect();
            if parts.len() < 2 {
                return None; // container-only port, no host binding
            }
            let port = parts[parts.len() - 2].trim();
            if port.is_empty() {
                None
            } else {
                Some(port.to_string())
            }
        }
        serde_yaml::Value::Mapping(m) => {
            // Long syntax: `published` IS the host port — no split needed.
            let key = serde_yaml::Value::String("published".to_string());
            let published = match m.get(&key) {
                Some(serde_yaml::Value::String(s)) => s.clone(),
                Some(serde_yaml::Value::Number(n)) => n.to_string(),
                _ => return None,
            };
            let resolved = resolve_port_spec_vars(published.trim(), dotenv)?;
            let trimmed = resolved.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    };
    raw
}

/// Parse the container-side port of a compose port entry — the port `docker
/// compose port <service> <port>` is later queried with.
///
/// Short syntax `[ip:][host:]container[/proto]` — the container port is the
/// last `:` segment (`"8000"` → `8000`, `"3000:8000"` → `8000`). Long syntax
/// uses `target`. Like the host-side parser, `${VAR}` specs resolve against
/// the compose file's `.env` and unparseable entries are dropped.
fn parse_compose_container_port(
    entry: &serde_yaml::Value,
    dotenv: &std::collections::HashMap<String, String>,
) -> Option<String> {
    match entry {
        serde_yaml::Value::String(spec) => {
            let resolved = resolve_port_spec_vars(spec.trim(), dotenv)?;
            let trimmed = resolved.trim();
            if trimmed.is_empty() {
                return None;
            }
            let without_proto = trimmed.split('/').next().unwrap_or(trimmed);
            let parts: Vec<&str> = without_proto.split(':').collect();
            let port = parts[parts.len() - 1].trim();
            if port.is_empty() {
                None
            } else {
                Some(port.to_string())
            }
        }
        serde_yaml::Value::Mapping(m) => {
            let key = serde_yaml::Value::String("target".to_string());
            match m.get(&key) {
                Some(serde_yaml::Value::String(s)) => Some(s.clone()),
                Some(serde_yaml::Value::Number(n)) => Some(n.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Expand a host-side port string into the concrete ports it binds:
/// `"3000"` → `[3000]`, `"8100-8105"` → six ports.
///
/// Anything unparseable returns `[]` — an unparseable spec must never reach a
/// `bind()` probe, because `bind("0.0.0.0:8100-8105")` fails with an invalid
/// address that is indistinguishable from "port occupied". That conflation
/// was the entire range-mapping false-positive bug.
fn expand_host_ports(host_port: &str) -> Vec<u16> {
    let hp = host_port.trim();
    if let Ok(port) = hp.parse::<u16>() {
        return vec![port];
    }
    if let Some((start, end)) = hp.split_once('-') {
        if let (Ok(start), Ok(end)) = (start.trim().parse::<u16>(), end.trim().parse::<u16>()) {
            // Cap the expansion: a pathological range (1-65535) must not turn
            // the preflight into 65k probes. Real templates use a handful of
            // ports; beyond the cap we skip the spec (Docker's own bind error
            // still surfaces at up-time).
            if start <= end && end - start < 1024 {
                return (start..=end).collect();
            }
        }
    }
    vec![]
}

/// Return all `(host_port, service_name)` pairs declared in a compose file.
///
/// Range mappings expand to one entry per concrete port, and `${VAR}` specs
/// resolve against the compose file's `.env`; specs that cannot be resolved
/// are dropped (best-effort preflight — never a false conflict).
fn collect_compose_host_port_services(compose_path: &Path) -> Vec<(String, String)> {
    let raw = match std::fs::read_to_string(compose_path) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let doc: serde_yaml::Value = match serde_yaml::from_str(&raw) {
        Ok(d) => d,
        Err(_) => return vec![],
    };
    let services = match doc
        .as_mapping()
        .and_then(|m| m.get(serde_yaml::Value::String("services".to_string())))
        .and_then(|v| v.as_mapping())
    {
        Some(s) => s,
        None => return vec![],
    };

    let dotenv = load_compose_dotenv(compose_path);
    let mut result = Vec::new();
    for (svc_key, svc_val) in services {
        let svc_name = svc_key.as_str().unwrap_or("<unknown>").to_string();
        let svc_map = match svc_val.as_mapping() {
            Some(m) => m,
            None => continue,
        };
        let ports_key = serde_yaml::Value::String("ports".to_string());
        let ports = match svc_map.get(&ports_key).and_then(|v| v.as_sequence()) {
            Some(p) => p,
            None => continue,
        };
        for port in ports {
            if let Some(host_port) = parse_compose_host_port(port, &dotenv) {
                for concrete in expand_host_ports(&host_port) {
                    result.push((concrete.to_string(), svc_name.clone()));
                }
            }
        }
    }
    result
}

/// Return all `(container_port, service_name)` pairs declared in a compose
/// file — the ports `docker compose port <service> <port>` is queried with.
/// Unlike the host-side variant, entries without a host binding ("8000") are
/// the interesting case: the preview publishes only the container port and
/// lets Docker pick the host port.
pub(crate) fn collect_compose_container_port_services(
    compose_path: &Path,
) -> Vec<(String, String)> {
    let raw = match std::fs::read_to_string(compose_path) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let doc: serde_yaml::Value = match serde_yaml::from_str(&raw) {
        Ok(d) => d,
        Err(_) => return vec![],
    };
    let services = match doc
        .as_mapping()
        .and_then(|m| m.get(serde_yaml::Value::String("services".to_string())))
        .and_then(|v| v.as_mapping())
    {
        Some(s) => s,
        None => return vec![],
    };

    let dotenv = load_compose_dotenv(compose_path);
    let mut result = Vec::new();
    for (svc_key, svc_val) in services {
        let svc_name = svc_key.as_str().unwrap_or("<unknown>").to_string();
        let svc_map = match svc_val.as_mapping() {
            Some(m) => m,
            None => continue,
        };
        let ports_key = serde_yaml::Value::String("ports".to_string());
        let ports = match svc_map.get(&ports_key).and_then(|v| v.as_sequence()) {
            Some(p) => p,
            None => continue,
        };
        for port in ports {
            if let Some(container_port) = parse_compose_container_port(port, &dotenv) {
                result.push((container_port, svc_name.clone()));
            }
        }
    }
    result
}

/// Parse `0.0.0.0:3000->3000/tcp` → `"3000"` from `docker ps` port strings.
fn extract_port_from_docker_ps_entry(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    // e.g. "0.0.0.0:3000->3000/tcp" or ":::3000->3000/tcp" or "3000/tcp"
    let host_part = {
        let arrow = spec.find("->")?;
        &spec[..arrow]
    };
    // host_part is e.g. "0.0.0.0:3000" or ":::3000"
    host_part
        .rsplit(':')
        .next()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

/// Split the two-section remote pre-check output into (listeners, containers).
///
/// `__LISTENERS__` lines are `proc<TAB>address:port` (ss/netstat);
/// `__CONTAINERS__` lines are `label<TAB>name<TAB>ports` (docker ps).
fn split_remote_conflict_sections(output: &str) -> (&str, &str) {
    let listeners = output
        .split_once("__CONTAINERS__")
        .map(|(before, _)| before)
        .unwrap_or(output);
    let listeners = listeners
        .split_once("__LISTENERS__")
        .map(|(_, rest)| rest)
        .unwrap_or(listeners);
    let containers = output
        .split_once("__CONTAINERS__")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    (listeners, containers)
}

/// Classify remote port conflicts from the two-section pre-check output.
///
/// A `docker-proxy` listener is left to the container section — that is where
/// its owner is visible — and every other listener counts as a host process.
fn classify_remote_conflicts(
    port_services: &[(String, String)],
    output: &str,
    user_at_host: &str,
) -> Vec<String> {
    let (listeners, containers) = split_remote_conflict_sections(output);

    let mut occupied: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in listeners.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (proc, addr) = match line.split_once('\t') {
            Some((proc, addr)) => (proc.trim(), addr.trim()),
            None => ("-", line),
        };
        if proc.contains("docker-proxy") {
            continue;
        }
        if let Some(port) = addr.rsplit(':').next() {
            if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
                occupied.insert(port.to_string());
            }
        }
    }
    let own_services: std::collections::HashSet<&str> =
        port_services.iter().map(|(_, svc)| svc.as_str()).collect();
    for line in containers.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // BUGS.md #20: a container labelled with one of this compose file's
        // own service names belongs to the stack being deployed — `docker
        // compose up` replaces it, so its ports are not a conflict. Same
        // identification the tfa pre-check uses live (PR #150): the shipped
        // compose marks every container with `my.stacker.service=<service>`.
        let label = line.split('\t').next().unwrap_or("");
        if own_services.contains(label.trim()) {
            continue;
        }
        let ports = line.rsplit('\t').next().unwrap_or("");
        for segment in ports.split(',') {
            if let Some(port) = extract_port_from_docker_ps_entry(segment.trim()) {
                occupied.insert(port);
            }
        }
    }

    let mut conflicts = Vec::new();
    for (port, svc) in port_services {
        if occupied.contains(port) {
            conflicts.push(format!(
                "port {} (service '{}') is already occupied on remote {} — \
                 find the owning process with: ssh -t {} 'ss -tlnp sport = :{} || netstat -tlnp | grep :{}'",
                port, svc, user_at_host, user_at_host, port, port
            ));
        }
    }
    conflicts
}

/// Ask Docker for the host ports currently bound by THIS compose project's containers.
///
/// Uses `docker compose -p <project_name> -f <path> ps --format "{{.Ports}}"`.
/// Returns an empty set if Docker is unavailable or the project has no running containers.
fn get_own_compose_running_ports(
    compose_path: &Path,
    project_name: &str,
    executor: &dyn CommandExecutor,
) -> std::collections::HashSet<String> {
    let compose_str = compose_path.to_string_lossy();
    let out = match executor.execute(
        "docker",
        &[
            "compose",
            "-p",
            project_name,
            "-f",
            &compose_str,
            "ps",
            "--format",
            "{{.Ports}}",
        ],
    ) {
        Ok(o) if o.success() => o,
        _ => return Default::default(),
    };
    let mut ports = std::collections::HashSet::new();
    for line in out.stdout.lines() {
        for segment in line.split(',') {
            if let Some(p) = extract_port_from_docker_ps_entry(segment.trim()) {
                ports.insert(p);
            }
        }
    }
    ports
}

/// Check the remote server for port conflicts before `docker compose up`.
///
/// SSHs to the server and collects occupied ports from both system listeners
/// (`ss` or `netstat` fallback) and Docker containers (`docker ps`). Returns
/// a list of port conflicts that would prevent `docker compose up` from
/// succeeding.
///
/// Returns an empty vec if SSH fails (network issue, no key, etc.) so the
/// deployment can still proceed — the pre-check is best-effort.
fn check_remote_host_port_conflicts(
    compose_path: &Path,
    user_at_host: &str,
    ssh_args: &[&str],
) -> Vec<String> {
    let port_services = collect_compose_host_port_services(compose_path);
    if port_services.is_empty() {
        return vec![];
    }

    // Two sections: host listeners with their process, and containers with
    // their `my.stacker.service` label — so the classifier can tell the stack
    // being deployed apart from a real conflict (BUGS.md #20).
    let check_cmd = r#"echo '__LISTENERS__'; ( ss -tlnp 2>/dev/null || netstat -tlnp 2>/dev/null ) | awk '/LISTEN/{print $NF"\t"$4}'; echo '__CONTAINERS__'; docker ps --format '{{.Label "my.stacker.service"}}\t{{.Names}}\t{{.Ports}}' 2>/dev/null"#;

    let output = match std::process::Command::new("ssh")
        .args(ssh_args)
        .arg(user_at_host)
        .arg(check_cmd)
        .output()
    {
        Ok(o) => o,
        Err(_) => return vec![],
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    classify_remote_conflicts(&port_services, &stdout, user_at_host)
}

/// Detect port-conflict error patterns in install-container output and return
/// human-readable hints to help the user diagnose and fix them.
///
/// `pub(crate)` so the deploy watch can reuse it as a text fallback when the
/// status API predates `available_options.error_kind`.
pub(crate) fn detect_port_conflicts_in_output(stderr: &str, stdout: &str) -> Vec<String> {
    use std::sync::LazyLock;

    static BIND_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"Bind for [\d.]+:(\d+) failed").unwrap());
    static ALLOCATED_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"port (\d+) is already allocated").unwrap());
    static PRECHECK_PORTS_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)ingress ports ([\d,\s]+or\s+\d+|\d+)").unwrap());

    let combined = format!("{}\n{}", stderr, stdout);
    let lower = combined.to_lowercase();

    if !lower.contains("is already allocated")
        && !lower.contains("bind for 0.0.0.0")
        && !lower.contains("failed programming external connectivity")
        && !lower.contains("precheck_port_conflict")
        && !lower.contains("already occupied")
    {
        return vec![];
    }

    let mut hints = vec![
        "Port conflict detected on the deployment target.".to_string(),
        "A process or container on the remote server is already using a port that this deploy requires.".to_string(),
    ];

    if let Some(caps) = PRECHECK_PORTS_RE.captures(&combined) {
        if let Some(ports) = caps.get(1) {
            hints.push(format!(
                "Required ingress ports {} are already occupied — free them or move the conflicting container (e.g. another reverse proxy).",
                ports.as_str()
            ));
        }
    }

    let port: Option<String> = {
        let full = format!("{} {}", stderr, stdout);
        let mut found = None;
        for line in full.lines() {
            if let Some(caps) = BIND_RE.captures(line) {
                if let Some(port_match) = caps.get(1) {
                    found = Some(port_match.as_str().to_string());
                    break;
                }
            }
        }
        if found.is_none() {
            for line in full.lines() {
                if let Some(caps) = ALLOCATED_RE.captures(line) {
                    if let Some(port_match) = caps.get(1) {
                        found = Some(port_match.as_str().to_string());
                        break;
                    }
                }
            }
        }
        found
    };

    if let Some(ref port) = port {
        hints.push(format!(
            "Conflicting port: {} — use `ssh <host> 'ss -tlnp sport = :{} || netstat -tlnp | grep :{}'` to identify the owner.",
            port, port, port
        ));
    }

    hints.push(
        "Check for leftover containers from previous deploys below and clean them up:".to_string(),
    );
    hints.push("  ssh <host> 'docker ps --format \"table {{.Names}}\\t{{.Ports}}\"'".to_string());
    hints.push("  ssh <host> 'docker rm -f <container>'".to_string());
    hints.push(
        "Alternatively, change the conflicting port in stacker.yml and redeploy.".to_string(),
    );

    hints
}

/// Return a human-readable message listing port conflicts found before deploy.
fn format_preflight_port_conflicts(target: &str, conflicts: &[String]) -> String {
    format!(
        "Host port conflict detected before deploy to {}:\n  • {}\n\
         Stop the conflicting process or change the port in stacker.yml, then retry.",
        target,
        conflicts.join("\n  • ")
    )
}

/// Pre-flight check: detect host ports that are already occupied by something
/// OTHER than the current compose project's own running containers.
///
/// Returns a list of human-readable conflict descriptions (empty = no conflicts).
/// Silently skips any port it cannot inspect so that environments without full
/// Docker access still work.
/// Whether a failed port probe means "already occupied".
///
/// Only `AddrInUse` counts. Probing a privileged port as a non-root user
/// fails with EACCES on kernels with `ip_unprivileged_port_start=1024` even
/// when nothing listens on it — and the Docker daemon binds container ports
/// as root regardless. Misreading EACCES as occupancy refused every non-root
/// deploy of an app with a port below 1024 (static apps default to 80).
fn bind_failure_means_occupied(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AddrInUse
}

fn check_local_host_port_conflicts(
    compose_path: &Path,
    project_name: &str,
    executor: &dyn CommandExecutor,
) -> Vec<String> {
    use std::net::TcpListener;

    let port_services = collect_compose_host_port_services(compose_path);
    if port_services.is_empty() {
        return vec![];
    }

    // Find which ports are already bound on the local machine.
    // `collect_compose_host_port_services` only yields concrete numeric ports
    // (ranges expanded, unresolvable `${VAR}` dropped); the `parse` guard is
    // defense in depth — an unparseable spec reaching `bind()` fails with an
    // invalid address and would be misread as "occupied".
    let occupied: Vec<(String, String)> = port_services
        .into_iter()
        .filter(|(port, _)| port.parse::<u16>().is_ok())
        .filter(|(port, _)| {
            let addr = format!("0.0.0.0:{}", port);
            match TcpListener::bind(&addr) {
                Ok(_free) => false,
                Err(error) => bind_failure_means_occupied(&error),
            }
        })
        .collect();

    if occupied.is_empty() {
        return vec![];
    }

    // Exclude ports that belong to OUR own currently-running project containers —
    // docker compose up will stop-and-restart them without a conflict.
    let own_ports = get_own_compose_running_ports(compose_path, project_name, executor);

    occupied
        .into_iter()
        .filter(|(port, _)| !own_ports.contains(port))
        .map(|(port, svc)| {
            format!(
                "port {} (service '{}') is already allocated on this host — \
                 find the owner with: lsof -nP -iTCP:{} -sTCP:LISTEN",
                port, svc, port
            )
        })
        .collect()
}

/// Detect which compose invocation is available on this host.
///
/// Returns `("docker", vec!["compose"])` when the Docker Compose plugin is
/// installed (`docker compose version` exits 0), or `("docker-compose", vec![])`
/// when only the standalone tool is available.
pub(crate) fn resolve_compose_cmd(
    executor: &dyn CommandExecutor,
) -> (&'static str, Vec<&'static str>) {
    if let Ok(out) = executor.execute("docker", &["compose", "version"]) {
        if out.success() {
            return ("docker", vec!["compose"]);
        }
    }
    ("docker-compose", vec![])
}

/// Pre-flight: verify the Docker daemon is actually reachable before running
/// `docker compose`. When the daemon is down, compose emits cryptic errors such
/// as `unexpected end of JSON input` or `Cannot connect to the Docker daemon`,
/// which look like a project/config bug rather than "start Docker". `docker
/// compose version` (see `resolve_compose_cmd`) only checks the client, so it
/// succeeds even with the daemon stopped — `docker info` is the daemon probe.
/// See GH issue #212.
pub(crate) fn ensure_docker_daemon_running(executor: &dyn CommandExecutor) -> Result<(), CliError> {
    match executor.execute("docker", &["info", "--format", "{{.ServerVersion}}"]) {
        // `docker info` exits 0 only when the daemon is reachable; it exits
        // non-zero when the daemon is stopped/unreachable.
        Ok(out) if out.success() => Ok(()),
        // Non-zero exit (daemon down) or spawn error (`docker` not installed) —
        // both mean there is no usable container runtime.
        _ => Err(CliError::ContainerRuntimeUnavailable),
    }
}

/// Heuristic: does this `docker compose` stderr indicate the daemon is down
/// rather than a genuine build/config failure? Used as a fallback so a daemon
/// that dies mid-deploy (after the pre-flight passed) still maps to the clear
/// `ContainerRuntimeUnavailable` message. See GH issue #212.
fn stderr_indicates_daemon_down(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("cannot connect to the docker daemon")
        || s.contains("is the docker daemon running")
        || s.contains("unexpected end of json input")
        || s.contains("error during connect")
        || s.contains("the docker daemon is not running")
}

/// Compose project name for local deploys, derived from the project's own
/// identity rather than left to Compose's default (the containing
/// directory's basename). Every project's generated compose file lives
/// under `.stacker/`, so without an explicit name every project defaulted
/// to the same Compose project ("stacker") — deploying one project locally
/// would recreate/destroy another project's containers, and `down` would
/// report unrelated projects' containers as orphans of the "stacker"
/// project. See GH issue #235.
pub fn local_compose_project_name(config: &StackerConfig) -> String {
    let identity = config
        .project
        .identity
        .clone()
        .unwrap_or_else(|| config.name.clone());
    sanitize_stack_code(&identity)
}

pub struct LocalDeploy;

impl DeployStrategy for LocalDeploy {
    fn validate(&self, _config: &StackerConfig) -> Result<(), CliError> {
        // Local deploy only requires Docker to be available;
        // that check happens at command level before calling deploy().
        Ok(())
    }

    fn deploy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<DeployResult, CliError> {
        // In dry-run mode, artifacts have already been generated.
        // Skip calling docker compose — it may not be available in all environments,
        // and "dry run" means "preview, don't execute".
        if context.dry_run {
            return Ok(DeployResult {
                target: DeployTarget::Local,
                message: "Local deployment previewed successfully (dry-run)".to_string(),
                server_ip: None,
                deployment_id: None,
                project_id: None,
                server_name: None,
            });
        }

        // Pre-flight: the Docker daemon must be reachable. Without this, a
        // stopped daemon surfaces as a cryptic `docker compose` error
        // (`unexpected end of JSON input`) that looks like a project bug.
        // See GH issue #212.
        ensure_docker_daemon_running(executor)?;

        let compose_path = context.compose_path.to_string_lossy().to_string();
        let project_name = local_compose_project_name(config);

        // Pre-flight: catch host port conflicts before docker compose up so the
        // error is actionable rather than buried in Docker daemon output.
        let port_conflicts =
            check_local_host_port_conflicts(&context.compose_path, &project_name, executor);
        if !port_conflicts.is_empty() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason: format!(
                    "Host port conflict detected before deploy:\n  • {}\nStop the conflicting process or change the port in stacker.yml, then retry.",
                    port_conflicts.join("\n  • ")
                ),
            });
        }

        let (cmd, base_args) = resolve_compose_cmd(executor);
        let mut args: Vec<String> = base_args.iter().map(|s| s.to_string()).collect();

        args.push("-p".into());
        args.push(project_name);

        if let Some(ref env_file) = config.env_file {
            let env_file_path = if env_file.is_absolute() {
                env_file.clone()
            } else {
                context.project_dir.join(env_file)
            };
            args.push("--env-file".into());
            args.push(env_file_path.to_string_lossy().to_string());
        }
        args.push("--file".into());
        args.push(compose_path.clone());
        args.push("up".into());
        args.push("-d".into());
        args.push("--build".into());

        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let output = executor.execute(cmd, &args_refs)?;

        if !output.stdout.trim().is_empty() {
            println!("{}", output.stdout);
        }
        if !output.stderr.trim().is_empty() {
            eprintln!("{}", output.stderr);
        }

        if !output.success() {
            // A daemon that died after the pre-flight passed still yields a
            // cryptic compose error — map it to the clear runtime message.
            if stderr_indicates_daemon_down(&output.stderr) {
                return Err(CliError::ContainerRuntimeUnavailable);
            }
            return Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason: format!("docker compose failed: {}", output.stderr.trim()),
            });
        }

        Ok(DeployResult {
            target: DeployTarget::Local,
            message: "Local deployment started successfully".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        })
    }

    fn destroy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<(), CliError> {
        let compose_path = context.compose_path.to_string_lossy().to_string();

        let (cmd, base_args) = resolve_compose_cmd(executor);
        let mut args: Vec<String> = base_args.iter().map(|s| s.to_string()).collect();

        args.push("-p".into());
        args.push(local_compose_project_name(config));

        if let Some(ref env_file) = config.env_file {
            let env_file_path = if env_file.is_absolute() {
                env_file.clone()
            } else {
                context.project_dir.join(env_file)
            };
            args.push("--env-file".into());
            args.push(env_file_path.to_string_lossy().to_string());
        }
        args.push("--file".into());
        args.push(compose_path);
        args.push("down".into());
        args.push("--volumes".into());
        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let output = executor.execute(cmd, &args_refs)?;

        if !output.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Local,
                reason: format!("docker compose down failed: {}", output.stderr.trim()),
            });
        }

        Ok(())
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// InstallContainerCommand — builds `docker run` for the install container
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Builder for `docker run` commands that launch the install container
/// with Terraform + Ansible for cloud/server deployments.
///
/// Modeled after the existing install service docker-compose mounts
/// and the `ConfigureProxyCommandRequest` pattern in `forms/status_panel.rs`.
#[derive(Debug, Clone)]
pub struct InstallContainerCommand {
    image: String,
    volume_mounts: Vec<(String, String)>,
    env_vars: Vec<(String, String)>,
    action: InstallAction,
    remove_after: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallAction {
    Plan,
    Apply,
    Destroy,
}

impl InstallAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Apply => "apply",
            Self::Destroy => "destroy",
        }
    }
}

impl InstallContainerCommand {
    /// Create a new builder with the given image (or default).
    pub fn new(image: Option<&str>) -> Self {
        Self {
            image: image.unwrap_or(DEFAULT_INSTALL_IMAGE).to_string(),
            volume_mounts: Vec::new(),
            env_vars: Vec::new(),
            action: InstallAction::Apply,
            remove_after: true,
        }
    }

    /// Mount a host path into the container.
    pub fn mount(mut self, host_path: impl AsRef<Path>, container_path: &str) -> Self {
        self.volume_mounts.push((
            host_path.as_ref().to_string_lossy().to_string(),
            container_path.to_string(),
        ));
        self
    }

    /// Add an environment variable.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env_vars.push((key.to_string(), value.to_string()));
        self
    }

    /// Set the action to perform (plan, apply, destroy).
    pub fn action(mut self, action: InstallAction) -> Self {
        self.action = action;
        self
    }

    /// Whether to remove the container after exit (--rm). Default: true.
    pub fn remove_after(mut self, remove: bool) -> Self {
        self.remove_after = remove;
        self
    }

    /// Build the argument list for `docker run`.
    pub fn build_args(&self) -> Vec<String> {
        let mut args = vec!["run".to_string()];

        if self.remove_after {
            args.push("--rm".to_string());
        }

        for (host, container) in &self.volume_mounts {
            args.push("-v".to_string());
            args.push(format!("{}:{}", host, container));
        }

        for (key, value) in &self.env_vars {
            args.push("-e".to_string());
            args.push(format!("{}={}", key, value));
        }

        args.push(self.image.clone());
        args.push(self.action.as_str().to_string());

        args
    }

    /// Build from a `StackerConfig` and `DeployContext`, setting up
    /// standard mounts and environment variables.
    pub fn from_config(
        config: &StackerConfig,
        context: &DeployContext,
        action: InstallAction,
    ) -> Self {
        let mut cmd = Self::new(Some(context.install_image())).action(action);

        // Mount stacker.yml
        cmd = cmd.mount(&context.config_path, CONTAINER_CONFIG_PATH);

        // Mount compose file
        cmd = cmd.mount(&context.compose_path, CONTAINER_COMPOSE_PATH);

        // Set project name
        cmd = cmd.env("PROJECT_NAME", &config.name);

        // Cloud-specific configuration
        if let Some(ref cloud) = config.deploy.cloud {
            cmd = cmd.env("CLOUD_PROVIDER", &cloud.provider.to_string());

            if let Some(ref region) = cloud.region {
                cmd = cmd.env("CLOUD_REGION", region);
            }

            if let Some(ref size) = cloud.size {
                cmd = cmd.env("CLOUD_SIZE", size);
            }

            // Mount SSH key if specified
            if let Some(ref ssh_key) = cloud.ssh_key {
                let resolved_ssh_key = resolve_ssh_key_path(ssh_key);
                cmd = cmd.mount(&resolved_ssh_key, CONTAINER_SSH_KEY_PATH);
            }
        }

        // Server-specific configuration
        if let Some(ref server) = config.deploy.server {
            cmd = cmd.env("SERVER_HOST", &server.host);
            cmd = cmd.env("SERVER_USER", &server.user);
            cmd = cmd.env("SERVER_PORT", &server.port.to_string());

            if let Some(ref ssh_key) = server.ssh_key {
                let resolved_ssh_key = resolve_ssh_key_path(ssh_key);
                cmd = cmd.mount(&resolved_ssh_key, CONTAINER_SSH_KEY_PATH);
            }
        }

        cmd
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// CloudDeploy — install container with Terraform/Ansible
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

pub struct CloudDeploy;

impl DeployStrategy for CloudDeploy {
    fn validate(&self, config: &StackerConfig) -> Result<(), CliError> {
        if config.deploy.cloud.is_none() {
            return Err(CliError::CloudProviderMissing);
        }

        // BUGS.md #48: `--dry-run` must run every check the deploy runs. This
        // used to fire only in the real run, so the preview certified a
        // build-only app that could never deploy to a remote target.
        stacker_client::require_app_image_for_remote_deploy(config)?;

        Ok(())
    }

    fn deploy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<DeployResult, CliError> {
        if let Some(cloud_cfg) = &config.deploy.cloud {
            if cloud_cfg.orchestrator == CloudOrchestrator::Remote {
                let cred_manager = CredentialsManager::with_default_store();
                let creds =
                    cred_manager.require_valid_token("remote cloud orchestrator deployment")?;

                if context.dry_run {
                    return Ok(DeployResult {
                        target: DeployTarget::Cloud,
                        message: "Remote cloud deploy dry-run validated payload and credentials"
                            .to_string(),
                        server_ip: None,
                        deployment_id: None,
                        project_id: None,
                        server_name: None,
                    });
                }

                // Resolve project name: CLI flag > config project.identity > config name
                let project_name = context
                    .project_name_override
                    .clone()
                    .or_else(|| config.project.identity.clone())
                    .unwrap_or_else(|| config.name.clone());

                // Resolve cloud key name: CLI flag > config deploy.cloud.key
                let key_name = context
                    .key_name_override
                    .clone()
                    .or_else(|| cloud_cfg.key.clone());

                // Resolve server name: CLI flag > config deploy.cloud.server
                let server_name = context
                    .server_name_override
                    .clone()
                    .or_else(|| cloud_cfg.server.clone());

                let base_url = resolve_saved_stacker_base_url(&creds);

                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| CliError::DeployFailed {
                        target: DeployTarget::Cloud,
                        reason: format!("Failed to initialize async runtime: {}", e),
                    })?;

                let (response, effective_server_name) = rt.block_on(async {
                    let client = StackerClient::new_for_target(
                        &base_url,
                        &creds.access_token,
                        DeployTarget::Server,
                    );

                    // Step 1: Resolve or auto-create project
                    eprintln!("  Resolving project '{}'...", project_name);
                    let project_config =
                        compose_targets::config_with_compose_secret_target_services(
                            config,
                            &context.compose_path,
                        )?;
                    stacker_client::require_app_image_for_remote_deploy(&project_config)?;
                    let mut project_body = stacker_client::build_project_body(&project_config);
                    if let Some(bundle) = &context.config_bundle {
                        stacker_client::attach_config_bundle_to_project_body(
                            &mut project_body,
                            bundle,
                        );
                    }
                    let project = match client.find_project_by_name(&project_name).await? {
                        Some(p) => {
                            eprintln!("  Found project '{}' (id={}), syncing metadata...", p.name, p.id);
                            let updated = client
                                .update_project(p.id, project_body)
                                .await?;
                            eprintln!("  Updated project '{}' (id={})", updated.name, updated.id);
                            updated
                        }
                        None => {
                            eprintln!("  Project '{}' not found, creating...", project_name);
                            let p = client
                                .create_project(&project_name, project_body)
                                .await?;
                            eprintln!("  Created project '{}' (id={})", p.name, p.id);
                            p
                        }
                    };

                    if should_run_managed_proxy_preflight(context, DeployTarget::Cloud) {
                        cleanup_stale_managed_proxy_container(
                            &client,
                            project.id,
                            DeployTarget::Cloud,
                        )
                        .await?;
                    }

                    // Step 2: Resolve cloud credentials
                    let provider_str = cloud_cfg.provider.to_string();
                    let provider_code = provider_code_for_remote(&provider_str);
                    let env_creds = resolve_remote_cloud_credentials(provider_code);

                    let cloud_id = if let Some(cid) = context.key_id_override {
                        // --key-id flag: look up by ID (server checks ownership)
                        eprintln!("  Looking up cloud credentials by id={}...", cid);
                        match client.get_cloud(cid).await? {
                            Some(c) => {
                                eprintln!(
                                    "  Found cloud credentials (id={}, name='{}', provider={})",
                                    c.id, c.name, c.provider
                                );
                                Some(c.id)
                            }
                            None => {
                                return Err(CliError::DeployFailed {
                                    target: DeployTarget::Cloud,
                                    reason: format!(
                                        "Cloud credential id={} not found (or not owned by you). Use `stacker list clouds` to see available credentials.",
                                        cid
                                    ),
                                });
                            }
                        }
                    } else if let Some(key_ref) = &key_name {
                        // --key flag: look up by name first, fall back to provider match
                        eprintln!("  Looking up saved cloud key '{}'...", key_ref);
                        match client.find_cloud_by_name(key_ref).await? {
                            Some(c) => {
                                eprintln!(
                                    "  Found cloud credentials (id={}, name='{}', provider={})",
                                    c.id, c.name, c.provider
                                );
                                Some(c.id)
                            }
                            None => match client.find_cloud_by_provider(key_ref).await? {
                                Some(c) => {
                                    eprintln!(
                                        "  Found cloud credentials by provider (id={}, name='{}', provider={})",
                                        c.id, c.name, c.provider
                                    );
                                    Some(c.id)
                                }
                                None => {
                                    // Try saving current env-var creds under this provider
                                    let cloud_token = env_creds
                                        .get("cloud_token")
                                        .and_then(|v| v.as_str());
                                    let cloud_key = env_creds
                                        .get("cloud_key")
                                        .and_then(|v| v.as_str());
                                    let cloud_secret = env_creds
                                        .get("cloud_secret")
                                        .and_then(|v| v.as_str());

                                    if cloud_token.is_some()
                                        || cloud_key.is_some()
                                        || cloud_secret.is_some()
                                    {
                                        eprintln!(
                                            "  No saved cloud '{}', saving from env vars...",
                                            key_ref
                                        );
                                        let saved = client
                                            .save_cloud(
                                                provider_code,
                                                cloud_token,
                                                cloud_key,
                                                cloud_secret,
                                            )
                                            .await?;
                                        eprintln!(
                                            "  Saved/updated cloud credentials (id={})",
                                            saved.id
                                        );
                                        Some(saved.id)
                                    } else {
                                        return Err(CliError::DeployFailed {
                                            target: DeployTarget::Cloud,
                                            reason: format!(
                                                "Cloud key '{}' not found on server and no cloud credentials were found in env vars ({}).",
                                                key_ref,
                                                cloud_env::provider_env_summary(provider_code)
                                            ),
                                        });
                                    }
                                }
                            }
                        }
                    } else {
                        // No key specified: try to find existing cloud creds for this provider,
                        // or pass creds directly in deploy form from env vars
                        match client.find_cloud_by_provider(provider_code).await? {
                            Some(c) => {
                                eprintln!(
                                    "  Using saved cloud credentials (id={}, provider={})",
                                    c.id, c.provider
                                );
                                Some(c.id)
                            }
                            None => None,
                        }
                    };

                    ensure_remote_cloud_credentials_available(
                        cloud_id,
                        provider_code,
                        &env_creds,
                    )?;

                    // Step 3: Resolve server by name
                    let server_id = if let Some(srv_name) = &server_name {
                        eprintln!("  Looking up server '{}'...", srv_name);
                        match client.find_server_by_name(srv_name).await? {
                            Some(s) => {
                                eprintln!(
                                    "  Found server '{}' (id={})",
                                    s.name.as_deref().unwrap_or("unnamed"),
                                    s.id
                                );
                                Some(s.id)
                            }
                            None => {
                                return Err(CliError::DeployFailed {
                                    target: DeployTarget::Cloud,
                                    reason: format!(
                                        "Server '{}' not found. Create it on the Stacker server first or remove --server flag.",
                                        srv_name
                                    ),
                                });
                            }
                        }
                    } else {
                        None
                    };

                    // Step 4: Build deploy form
                    let mut deploy_form = stacker_client::build_deploy_form_with_options(
                        config,
                        stacker_client::DeployFormOptions {
                            include_managed_proxy: context.managed_proxy_feature_enabled,
                        },
                    );
                    if let Some(bundle) = &context.config_bundle {
                        stacker_client::attach_config_bundle_to_deploy_form(
                            &mut deploy_form,
                            bundle,
                        );
                    }

                    // Capture the server name from the form (auto-generated or overridden)
                    // so we can persist it in the deployment lock even if the API fetch
                    // after deploy doesn't return server details yet.
                    let effective_server_name = server_name.clone().or_else(|| {
                        deploy_form
                            .get("server")
                            .and_then(|s| s.get("name"))
                            .and_then(|n| n.as_str())
                            .map(|s| s.to_string())
                    });
                    if let Some(sid) = server_id {
                        if let Some(server_obj) = deploy_form.get_mut("server") {
                            if let Some(obj) = server_obj.as_object_mut() {
                                obj.insert(
                                    "server_id".to_string(),
                                    serde_json::Value::Number(sid.into()),
                                );
                                // When reusing an existing server, preserve
                                // the user-chosen / looked-up name rather
                                // than the auto-generated one.
                                if let Some(srv_name) = &server_name {
                                    obj.insert(
                                        "name".to_string(),
                                        serde_json::Value::String(srv_name.clone()),
                                    );
                                }
                            }
                        }
                    }

                    // Include env-var cloud creds in form if no saved cloud
                    if cloud_id.is_none() {
                        if let Some(cloud_obj) = deploy_form.get_mut("cloud") {
                            if let Some(obj) = cloud_obj.as_object_mut() {
                                for (k, v) in &env_creds {
                                    obj.insert(k.clone(), v.clone());
                                }
                                obj.insert(
                                    "save_token".to_string(),
                                    serde_json::Value::Bool(true),
                                );
                            }
                        }
                    }

                    // Inject container runtime preference
                    if let Some(form_obj) = deploy_form.as_object_mut() {
                        form_obj.insert(
                            "runtime".to_string(),
                            serde_json::json!(context.runtime),
                        );
                    }

                    // Step 5: Deploy
                    eprintln!("  Deploying project '{}' (id={})...", project_name, project.id);
                    let resp = client.deploy(project.id, cloud_id, deploy_form).await?;

                    Ok((resp, effective_server_name))
                }).map_err(|e: CliError| e)?;

                let deploy_id = response
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("deployment_id"))
                    .and_then(|v| v.as_i64());

                let project_id = response.id;

                let mut message = format!(
                    "Cloud deployment requested via Stacker server (project='{}'",
                    project_name
                );

                if let Some(pid) = project_id {
                    message.push_str(&format!(", project_id={}", pid));
                }
                if let Some(did) = deploy_id {
                    message.push_str(&format!(", deployment_id={}", did));
                }
                message.push(')');

                if let Some(srv) = &server_name {
                    message.push_str(&format!("; server='{}'", srv));
                }
                if let Some(key) = &key_name {
                    message.push_str(&format!("; cloud_key='{}'", key));
                }

                return Ok(DeployResult {
                    target: DeployTarget::Cloud,
                    message,
                    server_ip: None,
                    deployment_id: deploy_id,
                    project_id: project_id.map(|id| id as i64),
                    server_name: effective_server_name,
                });
            }
        }

        // Pre-flight: reject a server type Hetzner can't create in the chosen
        // region BEFORE the Terraform container runs, so we fail fast with a
        // clear message instead of a swallowed "unsupported location" Terraform
        // error that surfaces only as a paused deploy. Mirrors the server-side
        // guard in the deploy route — both call the shared connector.
        if let Some(cloud_cfg) = &config.deploy.cloud {
            if matches!(
                cloud_cfg.provider,
                crate::cli::config_parser::CloudProvider::Hetzner
            ) {
                if let Some(server_type) =
                    cloud_cfg.size.as_deref().filter(|s| !s.trim().is_empty())
                {
                    if let Some(token) = first_non_empty_env(cloud_env::token_env_vars("htz")) {
                        let base_url = crate::connectors::hetzner::api_base_url();
                        let region = cloud_cfg.region.clone();
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|e| CliError::DeployFailed {
                                target: DeployTarget::Cloud,
                                reason: format!("Failed to initialize async runtime: {}", e),
                            })?;
                        rt.block_on(
                            crate::connectors::hetzner::validate_server_type_availability(
                                &base_url,
                                &token,
                                server_type,
                                region.as_deref(),
                            ),
                        )
                        .map_err(|reason| CliError::DeployFailed {
                            target: DeployTarget::Cloud,
                            reason,
                        })?;
                    }
                }
            }
        }

        let action = if context.dry_run {
            InstallAction::Plan
        } else {
            InstallAction::Apply
        };

        let cmd = InstallContainerCommand::from_config(config, context, action);
        let args = cmd.build_args();
        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        let output = executor.execute("docker", &args_refs)?;

        if !output.success() {
            let mut reason = format!("Install container failed: {}", output.stderr.trim());
            let port_hints = detect_port_conflicts_in_output(&output.stderr, &output.stdout);
            if !port_hints.is_empty() {
                reason.push_str("\n\nPort conflict details:\n  • ");
                reason.push_str(&port_hints.join("\n  • "));
            }
            return Err(CliError::DeployFailed {
                target: DeployTarget::Cloud,
                reason,
            });
        }

        let action_str = if context.dry_run {
            "plan completed"
        } else {
            "deployed"
        };
        Ok(DeployResult {
            target: DeployTarget::Cloud,
            message: format!("Cloud deployment {}", action_str),
            server_ip: extract_server_ip(&output.stdout),
            deployment_id: None,
            project_id: None,
            server_name: None,
        })
    }

    fn destroy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<(), CliError> {
        if let Some(cloud_cfg) = &config.deploy.cloud {
            if cloud_cfg.orchestrator == CloudOrchestrator::Remote {
                return Err(CliError::DeployFailed {
                    target: DeployTarget::Cloud,
                    reason: "Remote cloud orchestrator destroy is not implemented yet. Use platform API/UI or switch deploy.cloud.orchestrator=local.".to_string(),
                });
            }
        }

        let cmd = InstallContainerCommand::from_config(config, context, InstallAction::Destroy);
        let args = cmd.build_args();
        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        let output = executor.execute("docker", &args_refs)?;

        if !output.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Cloud,
                reason: format!("Cloud destroy failed: {}", output.stderr.trim()),
            });
        }

        Ok(())
    }
}

pub fn provider_code_for_remote(config_provider: &str) -> &str {
    match config_provider {
        "hetzner" => "htz",
        "digitalocean" => "do",
        "aws" => "aws",
        "linode" => "lo",
        "vultr" => "vu",
        "contabo" => "cnt",
        _ => config_provider,
    }
}

#[allow(dead_code)]
fn normalize_user_service_base_url(raw: &str) -> String {
    let mut url = raw.trim_end_matches('/').to_string();
    if url.ends_with("/server/user/auth/login") {
        let len = url.len() - "/auth/login".len();
        return url[..len].to_string();
    }

    for suffix in ["/oauth_server/token", "/auth/login", "/login"] {
        if url.ends_with(suffix) {
            let len = url.len() - suffix.len();
            url = url[..len].to_string();
            break;
        }
    }
    url
}

/// Normalize the Stacker server URL from stored credentials.
/// Strips trailing slashes and known auth path suffixes to get the base API URL.
pub fn normalize_stacker_server_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return stacker_client::DEFAULT_STACKER_URL.to_string();
    }

    if let Ok(mut url) = reqwest::Url::parse(trimmed) {
        let path = url.path().trim_end_matches('/').to_string();
        for suffix in [
            "/api/v1",
            "/oauth_server/token",
            "/auth/login",
            "/login",
            "/api",
        ] {
            if path.ends_with(suffix) {
                let normalized = path.trim_end_matches(suffix);
                url.set_path(if normalized.is_empty() {
                    "/"
                } else {
                    normalized
                });
                url.set_query(None);
                url.set_fragment(None);
                break;
            }
        }

        return url.to_string().trim_end_matches('/').to_string();
    }

    trimmed.to_string()
}

fn resolve_saved_stacker_base_url(creds: &StoredCredentials) -> String {
    normalize_stacker_server_url(
        creds
            .server_url
            .as_deref()
            .unwrap_or(stacker_client::DEFAULT_STACKER_URL),
    )
}

#[allow(dead_code)]
fn sanitize_stack_code(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "app-stack".to_string()
    } else {
        out
    }
}

#[allow(dead_code)]
fn default_common_domain(project_name: &str) -> String {
    format!("{}.example.com", sanitize_stack_code(project_name))
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn resolve_remote_cloud_credentials(provider: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut creds = serde_json::Map::new();

    match provider {
        "htz" => {
            if let Some(token) = first_non_empty_env(cloud_env::token_env_vars("htz")) {
                creds.insert("cloud_token".to_string(), serde_json::Value::String(token));
            }
        }
        "do" => {
            if let Some(token) = first_non_empty_env(cloud_env::token_env_vars("do")) {
                creds.insert("cloud_token".to_string(), serde_json::Value::String(token));
            }
        }
        "lo" => {
            if let Some(token) = first_non_empty_env(cloud_env::token_env_vars("lo")) {
                creds.insert("cloud_token".to_string(), serde_json::Value::String(token));
            }
        }
        "vu" => {
            if let Some(token) = first_non_empty_env(cloud_env::token_env_vars("vu")) {
                creds.insert("cloud_token".to_string(), serde_json::Value::String(token));
            }
        }
        "aws" => {
            if let Some(key) = first_non_empty_env(cloud_env::key_env_vars("aws")) {
                creds.insert("cloud_key".to_string(), serde_json::Value::String(key));
            }
            if let Some(secret) = first_non_empty_env(cloud_env::secret_env_vars("aws")) {
                creds.insert(
                    "cloud_secret".to_string(),
                    serde_json::Value::String(secret),
                );
            }
        }
        "cnt" => {
            // Contabo uses four credentials: OAuth2 client_id/secret + API user/password.
            if let Some(v) = first_non_empty_env(cloud_env::CONTABO_CLIENT_ID_ENV_VARS) {
                creds.insert("cloud_key".to_string(), serde_json::Value::String(v));
            }
            if let Some(v) = first_non_empty_env(cloud_env::CONTABO_CLIENT_SECRET_ENV_VARS) {
                creds.insert("cloud_token".to_string(), serde_json::Value::String(v));
            }
            if let Some(v) = first_non_empty_env(cloud_env::CONTABO_API_USER_ENV_VARS) {
                creds.insert("cloud_user".to_string(), serde_json::Value::String(v));
            }
            if let Some(v) = first_non_empty_env(cloud_env::CONTABO_API_PASSWORD_ENV_VARS) {
                creds.insert("cloud_password".to_string(), serde_json::Value::String(v));
            }
        }
        _ => {}
    }

    creds
}

fn ensure_remote_cloud_credentials_available(
    cloud_id: Option<i32>,
    provider: &str,
    env_creds: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), CliError> {
    if cloud_id.is_some() || !env_creds.is_empty() {
        return Ok(());
    }

    let hint = cloud_env::provider_missing_credentials_hint(provider);

    Err(CliError::DeployFailed {
        target: DeployTarget::Cloud,
        reason: format!(
            "No saved cloud credentials were found for provider '{}', and no provider credentials were found in the environment. {}",
            provider, hint
        ),
    })
}

fn stale_managed_proxy_container_names(
    containers: &[serde_json::Value],
    app_code: &str,
) -> Vec<String> {
    let normalized_code = crate::project_app::normalize_app_code(app_code);
    containers
        .iter()
        .filter_map(|container| {
            let name = container.get("name").and_then(|value| value.as_str())?;
            let normalized_name = crate::project_app::normalize_app_code(name);
            let image = container
                .get("image")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_lowercase();

            let is_project_scoped = normalized_name.starts_with("project_")
                && normalized_name.contains(&normalized_code);
            let is_duplicate_npm_image =
                image.contains("nginx-proxy-manager") && normalized_name != normalized_code;

            if is_project_scoped || is_duplicate_npm_image {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

fn stale_managed_proxy_app_codes(
    project_apps: &[stacker_client::ProjectAppInfo],
    app_code: &str,
) -> Vec<String> {
    let normalized_code = crate::project_app::normalize_app_code(app_code);
    project_apps
        .iter()
        .filter(|app| {
            crate::project_app::normalize_app_code(&app.code) == normalized_code
                || crate::project_app::normalize_app_code(&app.name) == normalized_code
        })
        .map(|app| app.code.clone())
        .collect()
}

async fn wait_for_agent_command_completion(
    client: &StackerClient,
    deployment_hash: &str,
    command_id: &str,
    timeout_secs: u64,
    target: DeployTarget,
) -> Result<stacker_client::AgentCommandInfo, CliError> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let interval = std::time::Duration::from_secs(2);
    let mut last_status = "pending".to_string();

    loop {
        tokio::time::sleep(interval).await;

        if tokio::time::Instant::now() >= deadline {
            return Err(CliError::DeployFailed {
                target,
                reason: format!(
                    "Timed out waiting for cleanup command '{}' on deployment '{}' (last status: {})",
                    command_id, deployment_hash, last_status
                ),
            });
        }

        let status = client
            .agent_command_status(deployment_hash, command_id)
            .await?;
        last_status = status.status.clone();

        match status.status.as_str() {
            "completed" | "failed" => return Ok(status),
            _ => continue,
        }
    }
}

async fn fetch_live_containers(
    client: &StackerClient,
    deployment_hash: &str,
    target: DeployTarget,
) -> Result<Vec<serde_json::Value>, CliError> {
    let params = crate::forms::status_panel::ListContainersCommandRequest {
        include_health: true,
        include_logs: false,
        log_lines: 10,
    };
    let request = stacker_client::AgentEnqueueRequest::new(deployment_hash, "list_containers")
        .with_parameters(&params)
        .map_err(|error| {
            CliError::ConfigValidation(format!("Invalid list_containers parameters: {}", error))
        })?;

    let completed = client
        .agent_poll_result(&request, 120, 2)
        .await
        .map_err(|err| match err {
            CliError::AgentCommandTimeout {
                ref last_status,
                ref deployment_hash,
                ..
            } if last_status == "queued" => CliError::AgentNotFound {
                deployment_hash: deployment_hash.clone(),
            },
            other => other,
        })?;
    if completed.status != "completed" {
        let detail = completed
            .error
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        return Err(CliError::DeployFailed {
            target,
            reason: format!("Failed to fetch live containers before deploy: {}", detail),
        });
    }

    Ok(completed
        .result
        .and_then(|result| {
            result
                .get("containers")
                .and_then(|value| value.as_array())
                .cloned()
        })
        .unwrap_or_default())
}

async fn cleanup_stale_managed_proxy_container(
    client: &StackerClient,
    project_id: i32,
    target: DeployTarget,
) -> Result<bool, CliError> {
    let project_apps = client.list_project_apps(project_id).await?;
    let stale_project_app_codes =
        stale_managed_proxy_app_codes(&project_apps, "nginx_proxy_manager");
    let deployment = client.get_deployment_status_by_project(project_id).await?;
    let stale_container_names = if let Some(deployment) = deployment.as_ref() {
        match fetch_live_containers(client, &deployment.deployment_hash, target).await {
            Ok(containers) => {
                stale_managed_proxy_container_names(&containers, "nginx_proxy_manager")
            }
            Err(CliError::AgentNotFound { .. }) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        Vec::new()
    };

    if stale_project_app_codes.is_empty() && stale_container_names.is_empty() {
        return Ok(false);
    }

    if !stale_project_app_codes.is_empty() {
        eprintln!(
            "  Found stale managed proxy app registrations ({}); deleting them before deploy...",
            stale_project_app_codes.join(", ")
        );
        for app_code in &stale_project_app_codes {
            client
                .delete_project_app(
                    project_id,
                    app_code,
                    deployment
                        .as_ref()
                        .map(|value| value.deployment_hash.as_str()),
                )
                .await?;
        }
    }

    if stale_container_names.is_empty() {
        eprintln!("  Removed stale managed nginx_proxy_manager project state");
        return Ok(true);
    }

    let Some(deployment) = deployment else {
        eprintln!("  Removed stale managed nginx_proxy_manager project state");
        return Ok(true);
    };

    eprintln!(
        "  Found stale managed proxy containers on deployment '{}': {}; removing them before managed proxy restart...",
        deployment.deployment_hash,
        stale_container_names.join(", ")
    );

    for container_name in &stale_container_names {
        let params = crate::forms::status_panel::RemoveAppCommandRequest {
            app_code: container_name.clone(),
            delete_config: false,
            remove_volumes: false,
            remove_image: false,
        };
        let request =
            stacker_client::AgentEnqueueRequest::new(&deployment.deployment_hash, "remove_app")
                .with_parameters(&params)
                .map_err(|error| {
                    CliError::ConfigValidation(format!("Invalid cleanup parameters: {}", error))
                })?;

        let enqueued = client.agent_enqueue(&request).await?;
        let completed = wait_for_agent_command_completion(
            client,
            &deployment.deployment_hash,
            &enqueued.command_id,
            120,
            target,
        )
        .await?;

        if completed.status != "completed" {
            let detail = completed
                .error
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown error".to_string());
            return Err(CliError::DeployFailed {
                target,
                reason: format!(
                    "Failed to remove stale managed proxy container '{}' before deploy: {}",
                    container_name, detail
                ),
            });
        }
    }

    if !stale_project_app_codes.is_empty() {
        eprintln!("  Removed stale managed nginx_proxy_manager project state and containers");
    } else {
        eprintln!("  Removed stale managed nginx_proxy_manager containers");
    }
    Ok(true)
}

/// Resolve Docker registry credentials from the stacker.yml `deploy.registry` section
/// and/or environment variables. Env vars override config values (same pattern as cloud_token).
///
/// Returns a map with optional keys: `docker_username`, `docker_password`, `docker_registry`.
pub(crate) fn resolve_docker_registry_credentials(
    config: &super::config_parser::StackerConfig,
) -> serde_json::Map<String, serde_json::Value> {
    let mut creds = serde_json::Map::new();
    let registry = config.deploy.registry.as_ref();

    // Username: env var > config
    let username = first_non_empty_env(&["STACKER_DOCKER_USERNAME", "DOCKER_USERNAME"])
        .or_else(|| registry.and_then(|r| r.username.clone()));

    // Password: env var > config
    let password = first_non_empty_env(&["STACKER_DOCKER_PASSWORD", "DOCKER_PASSWORD"])
        .or_else(|| registry.and_then(|r| r.password.clone()));

    // Registry server: env var > config > default "docker.io"
    let server = first_non_empty_env(&["STACKER_DOCKER_REGISTRY", "DOCKER_REGISTRY"])
        .or_else(|| registry.and_then(|r| r.server.clone()))
        .or_else(|| {
            if username.is_some() || password.is_some() {
                Some("docker.io".to_string())
            } else {
                None
            }
        })
        .map(canonicalize_registry_server);

    if let Some(u) = username {
        creds.insert("docker_username".to_string(), serde_json::Value::String(u));
    }
    if let Some(p) = password {
        creds.insert("docker_password".to_string(), serde_json::Value::String(p));
    }
    if let Some(s) = server {
        creds.insert("docker_registry".to_string(), serde_json::Value::String(s));
    } else {
        // Always send docker_registry so the install service overrides any
        // regional Vault defaults (e.g. Aliyun) with Docker Hub (empty string).
        creds.insert(
            "docker_registry".to_string(),
            serde_json::Value::String(String::new()),
        );
    }

    creds
}

fn canonicalize_registry_server(server: String) -> String {
    let trimmed = server.trim().trim_end_matches('/').to_string();
    let lower = trimmed.to_ascii_lowercase();

    if lower == "docker.io"
        || lower == "hub.docker.com"
        || lower == "index.docker.io"
        || lower == "registry-1.docker.io"
        || lower == "https://docker.io"
        || lower == "https://hub.docker.com"
        || lower == "https://index.docker.io"
        || lower == "https://index.docker.io/v1"
        || lower == "https://index.docker.io/v1/"
        || lower == "https://registry-1.docker.io"
    {
        "docker.io".to_string()
    } else {
        trimmed
    }
}

#[allow(dead_code)]
fn build_remote_deploy_payload(config: &StackerConfig) -> serde_json::Value {
    let cloud = config.deploy.cloud.as_ref();
    let provider = cloud
        .map(|c| provider_code_for_remote(&c.provider.to_string()).to_string())
        .unwrap_or_else(|| "htz".to_string());
    let region = cloud
        .and_then(|c| c.region.clone())
        .unwrap_or_else(|| "nbg1".to_string());
    let server = cloud
        .and_then(|c| c.size.clone())
        .unwrap_or_else(|| "cx23".to_string());
    let stack_code = config
        .project
        .identity
        .clone()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "custom-stack".to_string());
    let os = match provider.as_str() {
        "do" => "docker-20-04", // DigitalOcean marketplace image with Docker pre-installed
        "htz" => "docker-ce",   // Hetzner snapshot with Docker CE pre-installed (Ubuntu 24.04)
        "cnt" => "ubuntu-22.04", // Contabo: standard Ubuntu image
        _ => "ubuntu-22.04",
    };

    let mut payload = serde_json::json!({
        "provider": provider,
        "region": region,
        "server": server,
        "os": os,
        "ssl": "letsencrypt",
        "commonDomain": default_common_domain(&config.name),
        "domainList": {},
        "stack_code": stack_code,
        "project_name": config.name,
        "selected_plan": "free",
        "payment_type": "subscription",
        "subscriptions": [],
        "vars": [],
        "integrated_features": [],
        "extended_features": [],
        "save_token": true,
        "custom": {
            "project_name": config.name,
            "custom_stack_code": sanitize_stack_code(&config.name),
            "project_overview": format!("Generated by stacker-cli for {}", config.name)
        }
    });

    if let Some(obj) = payload.as_object_mut() {
        for (key, value) in resolve_remote_cloud_credentials(&provider) {
            obj.insert(key, value);
        }
    }

    payload
}

#[allow(dead_code)]
fn validate_remote_deploy_payload(payload: &serde_json::Value) -> Result<(), CliError> {
    let required = [
        "provider",
        "region",
        "server",
        "os",
        "commonDomain",
        "stack_code",
        "selected_plan",
        "payment_type",
        "subscriptions",
    ];

    let mut missing = Vec::new();

    for key in required {
        match payload.get(key) {
            Some(v) if !v.is_null() => {
                if key == "subscriptions" && !v.is_array() {
                    missing.push("subscriptions(array)");
                }
                if key == "stack_code" && v.as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                    missing.push("stack_code(non-empty)");
                }
            }
            _ => missing.push(key),
        }
    }

    if !missing.is_empty() {
        let identity_hint = if missing.iter().any(|item| item.contains("stack_code")) {
            " stack_code defaults to 'custom-stack'. Optionally set project.identity in stacker.yml to a registered catalog stack code."
        } else {
            ""
        };
        Err(CliError::DeployFailed {
            target: DeployTarget::Cloud,
            reason: format!(
                "Remote deploy payload is missing required fields: {}. Preferred flow: remove `deploy.cloud.remote_payload_file` and run `stacker deploy --target cloud` so payload is generated automatically. For advanced/debug use `stacker-cli config setup remote-payload`.{}",
                missing.join(", "),
                identity_hint
            ),
        })
    } else {
        let mut invalid = Vec::new();

        if let Some(domain) = payload.get("commonDomain").and_then(|v| v.as_str()) {
            let normalized = domain.trim().to_ascii_lowercase();
            if normalized == "localhost" || !normalized.contains('.') {
                invalid.push("commonDomain(valid domain required)");
            }
        }

        let provider = payload
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        match provider {
            "htz" | "lo" | "vu" => {
                let has_token = payload
                    .get("cloud_token")
                    .and_then(|v| v.as_str())
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);
                if !has_token {
                    invalid.push("cloud_token");
                }
            }
            "aws" => {
                let has_key = payload
                    .get("cloud_key")
                    .and_then(|v| v.as_str())
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);
                let has_secret = payload
                    .get("cloud_secret")
                    .and_then(|v| v.as_str())
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);

                if !has_key {
                    invalid.push("cloud_key");
                }
                if !has_secret {
                    invalid.push("cloud_secret");
                }
            }
            _ => {}
        }

        if invalid.is_empty() {
            Ok(())
        } else {
            Err(CliError::DeployFailed {
                target: DeployTarget::Cloud,
                reason: format!(
                    "Remote deploy payload has invalid/missing provider credentials: {}. Set env vars before deploy (e.g. STACKER_CLOUD_TOKEN or provider-specific token vars; for AWS use AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY).",
                    invalid.join(", ")
                ),
            })
        }
    }
}

#[allow(dead_code)]
fn persist_remote_payload_snapshot(
    project_dir: &Path,
    payload: &serde_json::Value,
) -> Option<PathBuf> {
    let stacker_dir = project_dir.join(".stacker");
    let snapshot_path = stacker_dir.join("remote-payload.last.json");

    if let Err(err) = std::fs::create_dir_all(&stacker_dir) {
        eprintln!(
            "Warning: failed to create payload snapshot directory {}: {}",
            stacker_dir.display(),
            err
        );
        return None;
    }

    let payload_str = match serde_json::to_string_pretty(payload) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "Warning: failed to serialize remote payload snapshot: {}",
                err
            );
            return None;
        }
    };

    if let Err(err) = std::fs::write(&snapshot_path, payload_str) {
        eprintln!(
            "Warning: failed to write payload snapshot {}: {}",
            snapshot_path.display(),
            err
        );
        return None;
    }

    Some(snapshot_path)
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// ServerDeploy — SSH + install container
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

pub struct ServerDeploy;

/// Deploy to an intranet server directly from the CLI using the system `ssh`/`rsync`.
///
/// The Stacker cloud install service cannot reach private-IP servers, so this
/// path bypasses it entirely:
///   1. `rsync` the project directory to `~/stacker/<project>/` on the remote
///   2. `docker compose up -d --build` on the remote
///
/// The home-directory path avoids any permission issues — the SSH user can always
/// write there without sudo.  Falls back to `tar+ssh` if `rsync` is not found.
fn deploy_to_intranet_server(
    config: &StackerConfig,
    context: &DeployContext,
    server_cfg: &crate::cli::config_parser::ServerConfig,
) -> Result<DeployResult, CliError> {
    let project_name = context
        .project_name_override
        .clone()
        .or_else(|| config.project.identity.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| config.name.clone());

    let ssh_key_path = server_cfg
        .ssh_key
        .as_ref()
        .map(|p| {
            let s = p.to_string_lossy();
            if s.starts_with("~/") {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                std::path::PathBuf::from(home).join(&s[2..])
            } else {
                p.clone()
            }
        })
        .ok_or_else(|| {
            CliError::ConfigValidation(
                "deploy.server.ssh_key is required for intranet server deploy.\n\
                 Set it in stacker.yml: deploy.server.ssh_key: ~/.ssh/id_ed25519"
                    .to_string(),
            )
        })?;

    if !ssh_key_path.exists() {
        return Err(CliError::ConfigValidation(format!(
            "SSH key not found: {}",
            ssh_key_path.display()
        )));
    }

    // Use ~/stacker/<project> so the SSH user can write without sudo.
    // The shell expands ~ on the remote, so no hardcoded home path needed.
    let remote_dir = format!("$HOME/stacker/{}", project_name);
    let user_at_host = format!("{}@{}", server_cfg.user, server_cfg.host);
    let ssh_args = [
        "-i",
        ssh_key_path.to_str().unwrap_or(""),
        "-p",
        &server_cfg.port.to_string(),
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "BatchMode=yes",
    ];

    // 1. Resolve the remote home directory so rsync gets an absolute path.
    let remote_home = {
        let out = std::process::Command::new("ssh")
            .args(ssh_args)
            .arg(&user_at_host)
            .arg("echo $HOME")
            .output()
            .map_err(|e| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("Failed to run ssh: {}", e),
            })?;
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let remote_dir_abs = if remote_home.is_empty() {
        // Fallback: keep the $HOME token; mkdir/compose will still expand it
        remote_dir.clone()
    } else {
        format!("{}/stacker/{}", remote_home, project_name)
    };

    eprintln!("  Creating remote directory {}...", remote_dir_abs);
    let mkdir_status = std::process::Command::new("ssh")
        .args(ssh_args)
        .arg(&user_at_host)
        .arg(format!("mkdir -p {}", remote_dir_abs))
        .status()
        .map_err(|e| CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!("Failed to run ssh: {}", e),
        })?;

    if !mkdir_status.success() {
        return Err(CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!(
                "Could not create remote directory {}.\n\
                 Check that the SSH user '{}' has write access to their home directory.",
                remote_dir_abs, server_cfg.user
            ),
        });
    }

    // 1b. Pre-flight: verify Docker is installed on the remote server.
    // Fail fast with an actionable message instead of letting docker compose
    // fail later with a cryptic error.
    {
        let docker_check = std::process::Command::new("ssh")
            .args(ssh_args)
            .arg(&user_at_host)
            .arg("docker --version 2>/dev/null && docker compose version 2>/dev/null")
            .output()
            .map_err(|e| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("Failed to run ssh: {}", e),
            })?;

        let docker_ok = docker_check.status.success()
            && !String::from_utf8_lossy(&docker_check.stdout)
                .trim()
                .is_empty();

        if !docker_ok {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!(
                    "Docker is not installed on {}.\n\
                     \n\
                     Install Docker and Docker Compose on the server, then retry:\n\
                     \n\
                       ssh -i {} -p {} {} 'curl -fsSL https://get.docker.com | sh && sudo usermod -aG docker {}'\n\
                     \n\
                     After installing, log out and back in (or run `newgrp docker`), then retry the deploy.",
                    server_cfg.host,
                    ssh_key_path.display(),
                    server_cfg.port,
                    user_at_host,
                    server_cfg.user,
                ),
            });
        }
    }

    // 2. Sync project files to remote (rsync preferred, tar+ssh fallback)
    let project_src = format!("{}/", context.project_dir.display());
    let remote_dest = format!("{}:{}/", user_at_host, remote_dir_abs);
    let rsync_ssh_opt = format!(
        "ssh -i {} -p {} -o StrictHostKeyChecking=no -o BatchMode=yes",
        ssh_key_path.display(),
        server_cfg.port
    );
    let rsync_excludes = &[
        "--exclude=.git",
        "--exclude=target",
        "--exclude=node_modules",
    ];

    eprintln!("  Syncing project files to {}...", user_at_host);
    let rsync_available = std::process::Command::new("rsync")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if rsync_available {
        let mut rsync = std::process::Command::new("rsync");
        rsync
            .arg("-az")
            .arg("--progress")
            .args(rsync_excludes)
            .arg("-e")
            .arg(&rsync_ssh_opt)
            .arg(&project_src)
            .arg(&remote_dest);

        let status = rsync.status().map_err(|e| CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!("rsync failed: {}", e),
        })?;
        if !status.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: "rsync exited with error — check SSH key and server connectivity"
                    .to_string(),
            });
        }
    } else {
        // Fallback: tar over SSH (pipe tar → ssh, no shell -c to avoid injection)
        eprintln!("  (rsync not found, using tar+ssh fallback)");
        let mut tar_child = std::process::Command::new("tar")
            .arg("czf")
            .arg("-")
            .arg("--exclude=.git")
            .arg("--exclude=target")
            .arg("--exclude=node_modules")
            .arg("-C")
            .arg(context.project_dir.as_os_str())
            .arg(".")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("tar failed: {}", e),
            })?;

        let tar_stdout = tar_child
            .stdout
            .take()
            .ok_or_else(|| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: "Could not capture tar stdout".to_string(),
            })?;

        let ssh_status = std::process::Command::new("ssh")
            .args(ssh_args)
            .arg(&user_at_host)
            .arg(format!("tar xzf - -C {}", remote_dir_abs))
            .stdin(tar_stdout)
            .status()
            .map_err(|e| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("ssh (tar extract) failed: {}", e),
            })?;

        // Reap the tar child
        let tar_status = tar_child.wait().map_err(|e| CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!("tar wait failed: {}", e),
        })?;

        if !ssh_status.success() || !tar_status.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: "tar+ssh transfer failed — check SSH key and server connectivity"
                    .to_string(),
            });
        }
    }

    // 3. Pre-flight: check remote port availability before docker compose up.
    //    This catches "port is already allocated" errors before they become
    //    opaque Docker daemon failures on the remote server.
    let remote_ssh_args = [
        "-i",
        ssh_key_path.to_str().unwrap_or(""),
        "-p",
        &server_cfg.port.to_string(),
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "BatchMode=yes",
    ];
    let port_conflicts =
        check_remote_host_port_conflicts(&context.compose_path, &user_at_host, &remote_ssh_args);
    if !port_conflicts.is_empty() {
        return Err(CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format_preflight_port_conflicts(
                &format!("remote server {}", server_cfg.host),
                &port_conflicts,
            ),
        });
    }

    let compose_file = context
        .compose_path
        .strip_prefix(&context.project_dir)
        .unwrap_or(&context.compose_path)
        .display()
        .to_string();

    let compose_cmd = format!(
        "cd {} && docker compose -f {} up -d --build 2>&1",
        remote_dir_abs, compose_file
    );

    eprintln!("  Running docker compose on {}...", server_cfg.host);
    let output = std::process::Command::new("ssh")
        .args(ssh_args)
        .arg(&user_at_host)
        .arg(&compose_cmd)
        .output()
        .map_err(|e| CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!("SSH docker compose failed: {}", e),
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for line in stdout.lines().chain(stderr.lines()) {
        eprintln!("  │ {}", line);
    }

    if !output.status.success() {
        return Err(CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!(
                "docker compose failed on remote (exit {}). See output above.",
                output.status.code().unwrap_or(-1)
            ),
        });
    }

    eprintln!(
        "  ✓ Deployed '{}' to {} ({})",
        project_name, server_cfg.host, remote_dir_abs
    );

    Ok(DeployResult {
        target: DeployTarget::Server,
        message: format!(
            "Deployed '{}' to {} via local SSH (rsync + docker compose, remote: {})",
            project_name, server_cfg.host, remote_dir_abs
        ),
        server_ip: Some(server_cfg.host.clone()),
        deployment_id: None,
        project_id: None,
        server_name: None,
    })
}

impl DeployStrategy for ServerDeploy {
    fn validate(&self, config: &StackerConfig) -> Result<(), CliError> {
        if config.deploy.server.is_none() {
            return Err(CliError::ServerHostMissing);
        }

        // BUGS.md #48: `--dry-run` must run every check the deploy runs. This
        // used to fire only in the real run, so the preview certified a
        // build-only app that could never deploy to a remote target.
        stacker_client::require_app_image_for_remote_deploy(config)?;

        Ok(())
    }

    fn deploy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        _executor: &dyn CommandExecutor,
    ) -> Result<DeployResult, CliError> {
        // Dry-run must not have side effects: the real (non-dry-run) path
        // below never touches Docker at all — it deploys either via a direct
        // SSH/rsync flow (`deploy_to_intranet_server`) or via HTTP calls to
        // the Stacker API (`StackerClient`). Previously this branch ran a
        // real `docker` invocation of the `trydirect/install-service`
        // container in "Plan" mode, which is a genuinely different (and
        // unavailable — the image doesn't resolve on Docker Hub) code path
        // from what actually deploys. See GH issue #238.
        if context.dry_run {
            let server_host = config.deploy.server.as_ref().map(|s| s.host.clone());

            return Ok(DeployResult {
                target: DeployTarget::Server,
                message: "Server deployment previewed successfully (dry-run)".to_string(),
                server_ip: server_host,
                deployment_id: None,
                project_id: None,
                server_name: None,
            });
        }

        // For private/intranet hosts, the Stacker cloud install service cannot
        // reach the server via SSH. Deploy directly from the CLI using rsync +
        // docker compose over the local SSH key.
        let server_cfg = config
            .deploy
            .server
            .as_ref()
            .ok_or(CliError::ServerHostMissing)?;

        if crate::helpers::ip::is_private_host(&server_cfg.host) {
            eprintln!(
                "  Server {} is on a private network — deploying via local SSH.",
                server_cfg.host
            );
            return deploy_to_intranet_server(config, context, server_cfg);
        }

        let creds =
            CredentialsManager::with_default_store().require_valid_token("server deploy")?;
        let base_url = normalize_stacker_server_url(
            creds
                .server_url
                .as_deref()
                .unwrap_or(stacker_client::DEFAULT_STACKER_URL),
        );
        let project_name = resolve_remote_project_name(config, context);
        let project_config = compose_targets::config_with_compose_secret_target_services(
            config,
            &context.compose_path,
        )?;
        stacker_client::require_app_image_for_remote_deploy(&project_config)?;
        let mut project_body = stacker_client::build_project_body(&project_config);
        if let Some(bundle) = &context.config_bundle {
            stacker_client::attach_config_bundle_to_project_body(&mut project_body, bundle);
        }
        let bootstrap_status_panel = true;

        let (response, effective_server_name) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("Failed to initialize async runtime: {}", e),
            })?
            .block_on(async {
                let client = StackerClient::new_for_target(
                    &base_url,
                    &creds.access_token,
                    DeployTarget::Server,
                );

                let project = match client.find_project_by_name(&project_name).await? {
                    Some(existing) => {
                        let _ = client
                            .update_project(existing.id, project_body.clone())
                            .await;
                        existing
                    }
                    None => {
                        let created = client
                            .create_project(&project_name, project_body.clone())
                            .await?;
                        eprintln!("  Created project '{}' (id={})", created.name, created.id);
                        created
                    }
                };

                if should_run_managed_proxy_preflight(context, DeployTarget::Server) {
                    cleanup_stale_managed_proxy_container(
                        &client,
                        project.id,
                        DeployTarget::Server,
                    )
                    .await?;
                }

                let existing_server = client.list_servers().await?.into_iter().find(|server| {
                    server.project_id == project.id
                        && (server.srv_ip.as_deref() == Some(server_cfg.host.as_str())
                            || context
                                .server_name_override
                                .as_deref()
                                .is_some_and(|name| server.name.as_deref() == Some(name)))
                });

                let effective_server_name = context
                    .server_name_override
                    .clone()
                    .or_else(|| {
                        existing_server
                            .as_ref()
                            .and_then(|server| server.name.clone())
                    })
                    .unwrap_or_else(|| {
                        format!(
                            "{}-server",
                            sanitize_stack_code(
                                &config
                                    .project
                                    .identity
                                    .clone()
                                    .unwrap_or_else(|| config.name.clone())
                            )
                        )
                    });

                let mut deploy_form = stacker_client::build_server_deploy_form_with_options(
                    config,
                    server_cfg,
                    &effective_server_name,
                    bootstrap_status_panel,
                    stacker_client::DeployFormOptions {
                        include_managed_proxy: context.managed_proxy_feature_enabled,
                    },
                );
                if let Some(bundle) = &context.config_bundle {
                    stacker_client::attach_config_bundle_to_deploy_form(&mut deploy_form, bundle);
                }

                if let Some(server_obj) = deploy_form
                    .get_mut("server")
                    .and_then(|v| v.as_object_mut())
                {
                    if let Some(existing) = existing_server.as_ref() {
                        server_obj.insert("server_id".to_string(), serde_json::json!(existing.id));
                    }

                    if let Some((private_key, public_key)) =
                        load_existing_server_ssh_key(server_cfg)?
                    {
                        server_obj.insert(
                            "ssh_private_key".to_string(),
                            serde_json::Value::String(private_key),
                        );
                        if let Some(public_key) = public_key {
                            server_obj.insert(
                                "public_key".to_string(),
                                serde_json::Value::String(public_key),
                            );
                        }
                    }
                }

                if let Some(form_obj) = deploy_form.as_object_mut() {
                    form_obj.insert("runtime".to_string(), serde_json::json!(context.runtime));
                }

                eprintln!(
                    "  Deploying project '{}' to {} via Stacker server...",
                    project_name, server_cfg.host
                );
                let response = client.deploy(project.id, None, deploy_form).await?;
                Ok::<_, CliError>((response, effective_server_name))
            })?;

        let deploy_id = response
            .meta
            .as_ref()
            .and_then(|m| m.get("deployment_id"))
            .and_then(|v| v.as_i64());
        let project_id = response.id;

        let mut message = format!(
            "Server deployment requested via Stacker server (project='{}'",
            project_name
        );
        if let Some(pid) = project_id {
            message.push_str(&format!(", project_id={}", pid));
        }
        if let Some(did) = deploy_id {
            message.push_str(&format!(", deployment_id={}", did));
        }
        message.push(')');
        message.push_str(&format!("; server='{}'", effective_server_name));

        Ok(DeployResult {
            target: DeployTarget::Server,
            message,
            server_ip: Some(server_cfg.host.clone()),
            deployment_id: deploy_id,
            project_id: project_id.map(|id| id as i64),
            server_name: Some(effective_server_name),
        })
    }

    fn destroy(
        &self,
        config: &StackerConfig,
        context: &DeployContext,
        executor: &dyn CommandExecutor,
    ) -> Result<(), CliError> {
        let action = if context.dry_run {
            InstallAction::Plan
        } else {
            InstallAction::Destroy
        };
        let cmd = InstallContainerCommand::from_config(config, context, action);
        let args = cmd.build_args();
        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        let output = executor.execute("docker", &args_refs)?;

        if !output.success() {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!("Server destroy failed: {}", output.stderr.trim()),
            });
        }

        Ok(())
    }
}

fn resolve_remote_project_name(config: &StackerConfig, context: &DeployContext) -> String {
    context.project_name_override.clone().unwrap_or_else(|| {
        config
            .project
            .identity
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| config.name.clone())
    })
}

pub(crate) fn load_existing_server_ssh_key(
    server_cfg: &crate::cli::config_parser::ServerConfig,
) -> Result<Option<(String, Option<String>)>, CliError> {
    let Some(path) = server_cfg.ssh_key.as_ref() else {
        return Ok(None);
    };

    let resolved_path = resolve_ssh_key_path(path);

    let private_key =
        std::fs::read_to_string(&resolved_path).map_err(|e| CliError::DeployFailed {
            target: DeployTarget::Server,
            reason: format!(
                "Failed to read SSH private key {}: {}",
                resolved_path.display(),
                e
            ),
        })?;

    let public_key_path = PathBuf::from(format!("{}.pub", resolved_path.display()));
    let public_key = match std::fs::read_to_string(&public_key_path) {
        Ok(key) => Some(key),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(CliError::DeployFailed {
                target: DeployTarget::Server,
                reason: format!(
                    "Failed to read SSH public key {}: {}",
                    public_key_path.display(),
                    e
                ),
            });
        }
    };

    Ok(Some((private_key, public_key)))
}

fn resolve_ssh_key_path_with_home(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let path_str = path.to_string_lossy();
    if let Some(relative_path) = path_str.strip_prefix("~/") {
        if let Some(home_dir) = home_dir {
            return home_dir.join(relative_path);
        }
    }

    path.to_path_buf()
}

pub(crate) fn resolve_ssh_key_path(path: &Path) -> PathBuf {
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    resolve_ssh_key_path_with_home(path, home_dir.as_deref())
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Helpers
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Try to extract a server IP from install container stdout.
/// Looks for lines like `server_ip = 1.2.3.4` (Terraform output format).
fn extract_server_ip(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("server_ip") || trimmed.starts_with("public_ip") {
            if let Some(value) = trimmed.split('=').nth(1) {
                let ip = value.trim().trim_matches('"');
                if !ip.is_empty() {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Tests
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::config_parser::{
        CloudConfig, CloudOrchestrator, CloudProvider, ConfigBuilder, RegistryConfig, ServerConfig,
    };
    use std::sync::Mutex;

    // ── Host port conflict pre-check ────────────────

    #[test]
    fn test_privileged_port_probe_denied_is_not_a_host_port_conflict() {
        // Regression: probing a privileged port as a non-root user fails with
        // EACCES (ip_unprivileged_port_start=1024 kernels) even when the port
        // is free. Treating any bind failure as occupancy refused every
        // non-root deploy of an app with a port < 1024 (static apps default
        // to 80) with a false "Host port conflict detected".
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!bind_failure_means_occupied(&denied));
        let in_use = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        assert!(bind_failure_means_occupied(&in_use));
    }

    #[test]
    fn test_really_occupied_port_is_still_a_host_port_conflict() {
        use std::net::TcpListener;

        // Hold the port on the same wildcard address the probe uses — a
        // 127.0.0.1 listener would not block a 0.0.0.0 rebind on macOS
        // (SO_REUSEADDR), but does on Linux.
        let listener = TcpListener::bind("0.0.0.0:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();

        let dir = tempfile::tempdir().expect("tempdir");
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            format!(
                "services:\n  app:\n    image: nginx:latest\n    ports:\n      - \"{}:80\"\n",
                port
            ),
        )
        .expect("write compose");

        let executor = MockExecutor::success();
        let conflicts = check_local_host_port_conflicts(&compose_path, "test-project", &executor);
        assert!(
            conflicts
                .iter()
                .any(|line| line.contains(&port.to_string())),
            "an actually-occupied port must be reported: {conflicts:?}"
        );
    }

    // ── Mock executor ───────────────────────────────

    struct MockExecutor {
        recorded_calls: Mutex<Vec<(String, Vec<String>)>>,
        exit_code: i32,
        stdout: String,
        stderr: String,
        /// Overrides the exit code for `docker info ...` specifically, so a test
        /// can model "daemon is up but compose fails" independently of the
        /// global `exit_code`. `None` ⇒ use `exit_code`.
        info_exit_code: Option<i32>,
    }

    impl MockExecutor {
        fn success() -> Self {
            Self {
                recorded_calls: Mutex::new(Vec::new()),
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                info_exit_code: None,
            }
        }

        #[allow(dead_code)]
        fn success_with_stdout(stdout: &str) -> Self {
            Self {
                recorded_calls: Mutex::new(Vec::new()),
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
                info_exit_code: None,
            }
        }

        fn failure(stderr: &str) -> Self {
            Self {
                recorded_calls: Mutex::new(Vec::new()),
                exit_code: 1,
                stdout: String::new(),
                stderr: stderr.to_string(),
                info_exit_code: None,
            }
        }

        /// Force the `docker info` daemon probe to succeed regardless of the
        /// global exit code — models a running daemon whose later compose
        /// command still fails.
        fn with_docker_info_ok(mut self) -> Self {
            self.info_exit_code = Some(0);
            self
        }

        fn last_call(&self) -> (String, Vec<String>) {
            self.recorded_calls.lock().unwrap().last().cloned().unwrap()
        }

        fn last_args(&self) -> Vec<String> {
            self.last_call().1
        }
    }

    impl CommandExecutor for MockExecutor {
        fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
            self.recorded_calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));

            // Let the daemon probe (`docker info ...`) be controlled separately.
            let is_docker_info = program == "docker" && args.first() == Some(&"info");
            let exit_code = match (is_docker_info, self.info_exit_code) {
                (true, Some(code)) => code,
                _ => self.exit_code,
            };

            Ok(CommandOutput {
                exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }
    }

    // Helper to join args as a single string for easier assertion.
    fn args_as_string(args: &[String]) -> String {
        args.join(" ")
    }

    fn sample_cloud_config() -> StackerConfig {
        ConfigBuilder::new()
            .name("test-cloud-app")
            .deploy_target(DeployTarget::Cloud)
            .cloud(CloudConfig {
                provider: CloudProvider::Hetzner,
                orchestrator: CloudOrchestrator::Local,
                region: Some("fsn1".to_string()),
                size: Some("cpx21".to_string()),
                install_image: None,
                remote_payload_file: None,
                ssh_key: Some(PathBuf::from("/home/user/.ssh/id_ed25519")),
                key: None,
                server: None,
                public_ports: Vec::new(),
            })
            .build()
            .unwrap()
    }

    #[test]
    fn test_stale_managed_proxy_container_names_detect_project_scoped_nginx_proxy_manager() {
        let containers = vec![
            serde_json::json!({
                "name": "nginx-proxy-manager",
                "state": "running",
                "image": "jc21/nginx-proxy-manager:latest"
            }),
            serde_json::json!({
                "name": "project-nginx_proxy_manager-1",
                "state": "exited",
                "image": "jc21/nginx-proxy-manager:latest"
            }),
        ];

        assert_eq!(
            stale_managed_proxy_container_names(&containers, "nginx_proxy_manager"),
            vec!["project-nginx_proxy_manager-1".to_string()]
        );
    }

    #[test]
    fn test_stale_managed_proxy_container_names_ignore_managed_container_only() {
        let containers = vec![serde_json::json!({
            "name": "nginx-proxy-manager",
            "state": "running",
            "image": "jc21/nginx-proxy-manager:latest"
        })];

        assert!(stale_managed_proxy_container_names(&containers, "nginx_proxy_manager").is_empty());
    }

    #[test]
    fn test_stale_managed_proxy_container_names_detect_duplicate_npm_container_alias() {
        let containers = vec![
            serde_json::json!({
                "name": "nginx-proxy-manager",
                "state": "running",
                "image": "jc21/nginx-proxy-manager:latest"
            }),
            serde_json::json!({
                "name": "nginx-proxy-manager-app-1",
                "state": "running",
                "image": "jc21/nginx-proxy-manager:latest"
            }),
        ];

        assert_eq!(
            stale_managed_proxy_container_names(&containers, "nginx_proxy_manager"),
            vec!["nginx-proxy-manager-app-1".to_string()]
        );
    }

    #[test]
    fn test_stale_managed_proxy_app_codes_detect_nginx_proxy_manager_registration() {
        let apps = vec![
            stacker_client::ProjectAppInfo {
                id: 1,
                project_id: 1,
                code: "nginx_proxy_manager".to_string(),
                name: "Nginx Proxy Manager".to_string(),
                image: "jc21/nginx-proxy-manager".to_string(),
                enabled: true,
                deploy_order: None,
                parent_app_code: None,
            },
            stacker_client::ProjectAppInfo {
                id: 2,
                project_id: 1,
                code: "status-panel-web".to_string(),
                name: "Status Panel".to_string(),
                image: "trydirect/status".to_string(),
                enabled: true,
                deploy_order: None,
                parent_app_code: None,
            },
        ];

        assert_eq!(
            stale_managed_proxy_app_codes(&apps, "nginx_proxy_manager"),
            vec!["nginx_proxy_manager".to_string()]
        );
    }

    #[test]
    fn test_stale_managed_proxy_app_codes_match_hyphenated_aliases() {
        let apps = vec![stacker_client::ProjectAppInfo {
            id: 1,
            project_id: 1,
            code: "nginx-proxy-manager".to_string(),
            name: "Nginx Proxy Manager".to_string(),
            image: "jc21/nginx-proxy-manager".to_string(),
            enabled: true,
            deploy_order: None,
            parent_app_code: None,
        }];

        assert_eq!(
            stale_managed_proxy_app_codes(&apps, "nginx_proxy_manager"),
            vec!["nginx-proxy-manager".to_string()]
        );
    }

    #[test]
    fn test_stale_managed_proxy_app_codes_ignore_unrelated_apps() {
        let apps = vec![stacker_client::ProjectAppInfo {
            id: 2,
            project_id: 1,
            code: "status-panel-web".to_string(),
            name: "Status Panel".to_string(),
            image: "trydirect/status".to_string(),
            enabled: true,
            deploy_order: None,
            parent_app_code: None,
        }];

        assert!(stale_managed_proxy_app_codes(&apps, "nginx_proxy_manager").is_empty());
    }

    #[test]
    fn test_normalize_user_service_base_url_from_token_endpoint() {
        let url = normalize_user_service_base_url("https://api.try.direct/oauth_server/token");
        assert_eq!(url, "https://api.try.direct");
    }

    #[test]
    fn test_normalize_user_service_base_url_from_direct_login_endpoint() {
        let url = normalize_user_service_base_url("https://dev.try.direct/server/user/auth/login");
        assert_eq!(url, "https://dev.try.direct/server/user");
    }

    #[test]
    fn test_provider_code_for_remote_hetzner() {
        assert_eq!(provider_code_for_remote("hetzner"), "htz");
        assert_eq!(provider_code_for_remote("aws"), "aws");
        assert_eq!(provider_code_for_remote("linode"), "lo");
        assert_eq!(provider_code_for_remote("vultr"), "vu");
    }

    #[test]
    fn test_build_remote_deploy_payload_contains_required_fields() {
        let cfg = sample_cloud_config();
        let payload = build_remote_deploy_payload(&cfg);
        assert!(payload.get("provider").is_some());
        assert!(payload.get("region").is_some());
        assert!(payload.get("server").is_some());
        assert!(payload.get("os").is_some());
        assert!(payload.get("commonDomain").is_some());
        assert!(payload.get("selected_plan").is_some());
        assert!(payload.get("payment_type").is_some());
        assert!(payload.get("subscriptions").is_some());
        assert!(payload.get("stack_code").is_some());
        assert_eq!(
            payload.get("stack_code").and_then(|v| v.as_str()),
            Some("custom-stack")
        );
    }

    #[test]
    fn test_build_remote_deploy_payload_uses_project_identity_when_set() {
        let cfg = ConfigBuilder::new()
            .name("test-cloud-app")
            .project_identity("registered-stack-code")
            .deploy_target(DeployTarget::Cloud)
            .cloud(CloudConfig {
                provider: CloudProvider::Hetzner,
                orchestrator: CloudOrchestrator::Local,
                region: Some("fsn1".to_string()),
                size: Some("cpx21".to_string()),
                install_image: None,
                remote_payload_file: None,
                ssh_key: Some(PathBuf::from("/home/user/.ssh/id_ed25519")),
                key: None,
                server: None,
                public_ports: Vec::new(),
            })
            .build()
            .unwrap();

        let payload = build_remote_deploy_payload(&cfg);
        assert_eq!(
            payload.get("stack_code").and_then(|v| v.as_str()),
            Some("registered-stack-code")
        );
    }

    #[test]
    fn test_validate_remote_deploy_payload_accepts_generated_payload() {
        let _env = crate::cli::test_support::ENV_LOCK.lock().unwrap();
        std::env::set_var("STACKER_CLOUD_TOKEN", "test-token-value");
        let cfg = sample_cloud_config();
        let payload = build_remote_deploy_payload(&cfg);
        let result = validate_remote_deploy_payload(&payload);
        std::env::remove_var("STACKER_CLOUD_TOKEN");
        assert!(result.is_ok());
    }

    #[test]
    fn test_resolve_remote_cloud_credentials_accepts_digitalocean_token() {
        let _env = crate::cli::test_support::ENV_LOCK.lock().unwrap();
        std::env::remove_var("STACKER_CLOUD_TOKEN");
        std::env::remove_var("STACKER_DIGITALOCEAN_TOKEN");
        std::env::set_var("DIGITALOCEAN_TOKEN", "do-token-value");

        let creds = resolve_remote_cloud_credentials("do");

        std::env::remove_var("DIGITALOCEAN_TOKEN");

        assert_eq!(
            creds.get("cloud_token").and_then(|v| v.as_str()),
            Some("do-token-value")
        );
    }

    #[test]
    fn test_validate_remote_deploy_payload_rejects_missing_common_domain() {
        let payload = serde_json::json!({
            "provider": "htz",
            "region": "nbg1",
            "server": "cx23",
            "os": "ubuntu-22.04",
            "stack_code": "demo",
            "selected_plan": "free",
            "payment_type": "subscription",
            "subscriptions": []
        });

        let err = validate_remote_deploy_payload(&payload).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("commonDomain"));
    }

    #[test]
    fn test_validate_remote_deploy_payload_rejects_empty_stack_code() {
        let payload = serde_json::json!({
            "provider": "htz",
            "region": "nbg1",
            "server": "cx23",
            "os": "ubuntu-22.04",
            "commonDomain": "example.com",
            "stack_code": "",
            "selected_plan": "free",
            "payment_type": "subscription",
            "subscriptions": [],
            "cloud_token": "token"
        });

        let err = validate_remote_deploy_payload(&payload).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("stack_code"));
    }

    #[test]
    fn test_persist_remote_payload_snapshot_writes_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let payload = serde_json::json!({
            "provider": "htz",
            "region": "nbg1",
            "server": "cx23",
            "os": "ubuntu-22.04",
            "commonDomain": "localhost",
            "stack_code": "demo-stack",
            "selected_plan": "free",
            "payment_type": "subscription",
            "subscriptions": []
        });

        let path = persist_remote_payload_snapshot(dir.path(), &payload).unwrap();
        assert!(path.exists());

        let raw = std::fs::read_to_string(path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.get("provider").and_then(|v| v.as_str()), Some("htz"));
    }

    fn sample_server_config() -> StackerConfig {
        ConfigBuilder::new()
            .name("test-server-app")
            .deploy_target(DeployTarget::Server)
            .server(ServerConfig {
                host: "192.168.1.100".to_string(),
                user: "deploy".to_string(),
                ssh_key: Some(PathBuf::from("/home/user/.ssh/id_rsa")),
                port: 22,
            })
            .build()
            .unwrap()
    }

    fn sample_context(dry_run: bool) -> DeployContext {
        DeployContext {
            config_path: PathBuf::from("/project/stacker.yml"),
            compose_path: PathBuf::from("/project/docker-compose.yml"),
            project_dir: PathBuf::from("/project"),
            dry_run,
            image: None,
            project_name_override: None,
            key_name_override: None,
            key_id_override: None,
            server_name_override: None,
            runtime: "runc".to_string(),
            config_bundle: None,
            managed_proxy_feature_enabled: true,
            force_new: false,
        }
    }

    // ── Phase 6 tests ───────────────────────────────

    #[test]
    fn test_build_run_command_with_cloud_config() {
        let config = sample_cloud_config();
        let context = sample_context(false);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Apply);
        let args = args_as_string(&cmd.build_args());

        assert!(args.contains("-v /project/stacker.yml:/app/stacker.yml"));
        assert!(args.contains("-v /project/docker-compose.yml:/app/docker-compose.yml"));
        assert!(args.contains("-e CLOUD_PROVIDER=hetzner"));
        assert!(args.contains("-e CLOUD_REGION=fsn1"));
        assert!(args.contains("-e PROJECT_NAME=test-cloud-app"));
    }

    #[test]
    fn test_run_command_mounts_stacker_yml() {
        let config = sample_cloud_config();
        let context = sample_context(false);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Apply);
        let args = cmd.build_args();

        let mount_idx = args.iter().position(|a| a == "-v").unwrap();
        let mount_val = &args[mount_idx + 1];
        assert!(mount_val.contains("stacker.yml:/app/stacker.yml"));
    }

    #[test]
    fn test_run_command_mounts_ssh_key() {
        let config = sample_cloud_config();
        let context = sample_context(false);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Apply);
        let args = args_as_string(&cmd.build_args());

        assert!(args.contains("-v /home/user/.ssh/id_ed25519:/root/.ssh/id_rsa"));
    }

    #[test]
    fn test_resolve_ssh_key_path_expands_tilde_with_explicit_home() {
        let resolved = resolve_ssh_key_path_with_home(
            Path::new("~/.ssh/website-deploy-key"),
            Some(Path::new("/tmp/test-home")),
        );

        assert_eq!(
            resolved,
            PathBuf::from("/tmp/test-home/.ssh/website-deploy-key")
        );
    }

    #[test]
    fn test_resolve_ssh_key_path_keeps_absolute_path() {
        let resolved = resolve_ssh_key_path_with_home(
            Path::new("/var/keys/website-deploy-key"),
            Some(Path::new("/tmp/test-home")),
        );

        assert_eq!(resolved, PathBuf::from("/var/keys/website-deploy-key"));
    }

    #[test]
    fn test_run_command_plan_mode() {
        let config = sample_cloud_config();
        let context = sample_context(true);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Plan);
        let args = cmd.build_args();

        let last = args.last().unwrap();
        assert_eq!(last, "plan");
        assert!(!args.contains(&"apply".to_string()));
    }

    #[test]
    fn test_run_command_apply_mode() {
        let config = sample_cloud_config();
        let context = sample_context(false);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Apply);
        let args = cmd.build_args();

        let last = args.last().unwrap();
        assert_eq!(last, "apply");
        assert!(!args.contains(&"plan".to_string()));
    }

    #[test]
    fn test_install_container_image_tag() {
        let cmd = InstallContainerCommand::new(None);
        let args = cmd.build_args();

        assert!(args.contains(&DEFAULT_INSTALL_IMAGE.to_string()));
    }

    // ── Additional tests ────────────────────────────

    #[test]
    fn test_install_container_custom_image() {
        let cmd = InstallContainerCommand::new(Some("custom/installer:v2"));
        let args = cmd.build_args();

        assert!(args.contains(&"custom/installer:v2".to_string()));
        assert!(!args.contains(&DEFAULT_INSTALL_IMAGE.to_string()));
    }

    #[test]
    fn test_deploy_context_default_image() {
        let ctx = sample_context(false);
        assert_eq!(ctx.install_image(), DEFAULT_INSTALL_IMAGE);
    }

    #[test]
    fn test_deploy_context_custom_image() {
        let ctx = DeployContext {
            config_path: PathBuf::from("/p/stacker.yml"),
            compose_path: PathBuf::from("/p/docker-compose.yml"),
            project_dir: PathBuf::from("/p"),
            dry_run: false,
            image: Some("mycompany/install:v3".to_string()),
            project_name_override: None,
            key_name_override: None,
            key_id_override: None,
            server_name_override: None,
            runtime: "runc".to_string(),
            config_bundle: None,
            managed_proxy_feature_enabled: true,
            force_new: false,
        };
        assert_eq!(ctx.install_image(), "mycompany/install:v3");
    }

    #[test]
    fn test_should_run_managed_proxy_preflight_skips_force_new_cloud() {
        let mut ctx = sample_context(false);
        ctx.force_new = true;

        assert!(!should_run_managed_proxy_preflight(
            &ctx,
            DeployTarget::Cloud
        ));
        assert!(should_run_managed_proxy_preflight(
            &ctx,
            DeployTarget::Server
        ));
    }

    #[test]
    fn test_local_deploy_dry_run() {
        let config = ConfigBuilder::new().name("local-app").build().unwrap();
        let context = sample_context(true);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        let result = strategy.deploy(&config, &context, &executor).unwrap();
        assert_eq!(result.target, DeployTarget::Local);
        assert!(
            result.message.contains("dry-run") || result.message.contains("previewed"),
            "dry-run message should indicate preview, got: {}",
            result.message
        );

        // Dry-run should NOT invoke docker at all (no compose call)
        let recorded = executor.recorded_calls.lock().unwrap();
        // Only the compose-version probe may have been called (from resolve_compose_cmd),
        // but the actual compose up/config should NOT be called.
        assert!(
            !recorded
                .iter()
                .any(|(_, args)| args.contains(&"up".to_string())),
            "dry-run must not call docker compose up"
        );
        assert!(
            !recorded
                .iter()
                .any(|(_, args)| args.contains(&"config".to_string())),
            "dry-run must not call docker compose config"
        );
    }

    #[test]
    fn test_local_deploy_apply() {
        let config = ConfigBuilder::new().name("local-app").build().unwrap();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        let result = strategy.deploy(&config, &context, &executor).unwrap();
        assert_eq!(result.target, DeployTarget::Local);
        assert!(result.message.contains("started"));

        let args = executor.last_args();
        assert!(args.contains(&"up".to_string()));
        assert!(args.contains(&"-d".to_string()));
        assert!(args.contains(&"--build".to_string()));
    }

    // Regression test for GH issue #235: without an explicit `-p`, Compose
    // derives the project name from the compose file's containing directory
    // — since every project's compose lives under `.stacker/`, every
    // project defaulted to the same Compose project ("stacker"), so
    // deploying project B would recreate/destroy project A's containers.
    #[test]
    fn test_local_deploy_namespaces_compose_project_by_identity() {
        let config = ConfigBuilder::new().name("Miniflux Prod").build().unwrap();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        strategy.deploy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        let p_index = args
            .iter()
            .position(|a| a == "-p")
            .expect("docker compose up should pass -p <project-name>");
        assert_eq!(
            args.get(p_index + 1).map(String::as_str),
            Some("miniflux-prod"),
            "project name should be derived from stacker.yml's name/identity, not the compose \
             file's directory, got args: {:?}",
            args
        );
    }

    #[test]
    fn test_local_deploy_uses_project_identity_over_name_for_project_name() {
        let config = ConfigBuilder::new()
            .name("stacker") // matches the old universal default — must not collide
            .project_identity("miniflux-blue")
            .build()
            .unwrap();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        strategy.deploy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        let p_index = args.iter().position(|a| a == "-p").unwrap();
        assert_eq!(
            args.get(p_index + 1).map(String::as_str),
            Some("miniflux-blue")
        );
    }

    #[test]
    fn test_local_destroy_uses_same_project_name_as_deploy() {
        let config = ConfigBuilder::new().name("ntfy").build().unwrap();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        strategy.destroy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        let p_index = args
            .iter()
            .position(|a| a == "-p")
            .expect("docker compose down should pass -p <project-name>");
        assert_eq!(args.get(p_index + 1).map(String::as_str), Some("ntfy"));
    }

    #[test]
    fn test_local_deploy_failure() {
        let config = ConfigBuilder::new().name("local-app").build().unwrap();
        let context = sample_context(false);
        // Daemon is up; the compose command itself fails.
        let executor = MockExecutor::failure("service failed to start").with_docker_info_ok();
        let strategy = LocalDeploy;

        let result = strategy.deploy(&config, &context, &executor);
        assert!(matches!(result, Err(CliError::DeployFailed { .. })));
    }

    // ── GH issue #212: clear error when the Docker daemon is not running ──

    #[test]
    fn test_ensure_docker_daemon_running_ok_when_info_succeeds() {
        let executor = MockExecutor::success();
        assert!(ensure_docker_daemon_running(&executor).is_ok());
        let (program, args) = executor.last_call();
        assert_eq!(program, "docker");
        assert_eq!(args.first().map(String::as_str), Some("info"));
    }

    #[test]
    fn test_ensure_docker_daemon_running_errors_when_info_fails() {
        let executor = MockExecutor::failure("Cannot connect to the Docker daemon");
        assert!(matches!(
            ensure_docker_daemon_running(&executor),
            Err(CliError::ContainerRuntimeUnavailable)
        ));
    }

    #[test]
    fn test_local_deploy_aborts_with_clear_error_when_daemon_down() {
        let config = ConfigBuilder::new().name("local-app").build().unwrap();
        let context = sample_context(false);
        // Global failure ⇒ `docker info` also fails ⇒ daemon considered down.
        let executor = MockExecutor::failure(
            "unable to get image 'postgres:16-alpine': unexpected end of JSON input",
        );
        let strategy = LocalDeploy;

        let result = strategy.deploy(&config, &context, &executor);
        assert!(
            matches!(result, Err(CliError::ContainerRuntimeUnavailable)),
            "daemon-down local deploy should return the clear runtime error, got: {result:?}"
        );

        // The daemon probe must run before any `compose up`.
        let calls = executor.recorded_calls.lock().unwrap();
        let info_idx = calls
            .iter()
            .position(|(p, a)| p == "docker" && a.first().map(String::as_str) == Some("info"));
        assert!(
            info_idx.is_some(),
            "expected a `docker info` pre-flight probe"
        );
        let up_idx = calls.iter().position(|(_, a)| a.iter().any(|x| x == "up"));
        if let (Some(i), Some(u)) = (info_idx, up_idx) {
            assert!(i < u, "daemon probe must precede `compose up`");
        }
    }

    // ── GH issue #238: server --dry-run must not touch Docker ──

    #[test]
    fn test_server_deploy_dry_run_does_not_invoke_docker() {
        let config = sample_server_config();
        let context = sample_context(true);
        // If dry-run touches Docker at all, this failing executor will
        // surface as a DeployFailed error instead of a clean plan result.
        let executor = MockExecutor::failure(
            "Unable to find image 'trydirect/install-service:latest' locally",
        );
        let strategy = ServerDeploy;

        let result = strategy.deploy(&config, &context, &executor);
        assert!(
            result.is_ok(),
            "server dry-run must not depend on Docker/install-service being available: {result:?}"
        );

        let calls = executor.recorded_calls.lock().unwrap();
        assert!(
            calls.is_empty(),
            "server dry-run must not execute any external command, ran: {calls:?}"
        );
    }

    #[test]
    fn test_server_deploy_dry_run_reports_server_host() {
        let config = sample_server_config();
        let context = sample_context(true);
        let executor = MockExecutor::success();
        let strategy = ServerDeploy;

        let result = strategy.deploy(&config, &context, &executor).unwrap();
        assert_eq!(result.target, DeployTarget::Server);
        assert_eq!(result.server_ip.as_deref(), Some("192.168.1.100"));
    }

    #[test]
    fn test_stderr_indicates_daemon_down() {
        assert!(stderr_indicates_daemon_down(
            "unable to get image 'postgres:16-alpine': unexpected end of JSON input"
        ));
        assert!(stderr_indicates_daemon_down(
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?"
        ));
        assert!(stderr_indicates_daemon_down(
            "error during connect: Get \"http://...\": EOF"
        ));
        assert!(!stderr_indicates_daemon_down(
            "service 'db' failed to build"
        ));
        assert!(!stderr_indicates_daemon_down("port is already allocated"));
    }

    #[test]
    fn test_local_destroy() {
        let config = ConfigBuilder::new().name("local-app").build().unwrap();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        strategy.destroy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        assert!(args.contains(&"down".to_string()));
        assert!(args.contains(&"--volumes".to_string()));
    }

    #[test]
    fn test_local_deploy_uses_env_file_when_configured() {
        let config = ConfigBuilder::new()
            .name("local-app")
            .env_file(".env")
            .build()
            .unwrap();
        let context = sample_context(false); // real deploy, not dry-run
        let executor = MockExecutor::success();
        let strategy = LocalDeploy;

        strategy.deploy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        assert!(args.contains(&"--env-file".to_string()));
        assert!(args.contains(&"/project/.env".to_string()));
    }

    #[test]
    fn test_cloud_deploy_validates_provider() {
        let config = ConfigBuilder::new().name("no-cloud").build().unwrap();
        let strategy = CloudDeploy;
        let result = strategy.validate(&config);
        assert!(result.is_err());
    }

    #[test]
    fn test_cloud_deploy_has_provider_passes() {
        let config = sample_cloud_config();
        let strategy = CloudDeploy;
        assert!(strategy.validate(&config).is_ok());
    }

    #[test]
    fn test_normalize_stacker_server_url_strips_api_v1_suffix() {
        assert_eq!(
            normalize_stacker_server_url("https://stacker.example.com/api/v1"),
            "https://stacker.example.com"
        );
        assert_eq!(
            normalize_stacker_server_url("https://stacker.example.com/api/v1/"),
            "https://stacker.example.com"
        );
    }

    #[test]
    fn test_normalize_stacker_server_url_strips_direct_login_suffix() {
        assert_eq!(
            normalize_stacker_server_url("https://dev.try.direct/server/user/auth/login"),
            "https://dev.try.direct/server/user"
        );
    }

    #[test]
    fn test_normalize_stacker_server_url_preserves_legacy_stacker_route() {
        assert_eq!(
            normalize_stacker_server_url("https://dev.try.direct/stacker"),
            "https://dev.try.direct/stacker"
        );
    }

    #[test]
    fn test_normalize_stacker_server_url_preserves_api_gateway_host() {
        assert_eq!(
            normalize_stacker_server_url("https://api.try.direct"),
            "https://api.try.direct"
        );
    }

    #[test]
    fn test_resolve_saved_stacker_base_url_prefers_saved_server_url() {
        let creds = StoredCredentials {
            access_token: "token".to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            email: Some("user@example.com".to_string()),
            server_url: Some("https://dev.try.direct/stacker".to_string()),
            org: None,
            domain: None,
        };

        assert_eq!(
            resolve_saved_stacker_base_url(&creds),
            "https://dev.try.direct/stacker"
        );
    }

    #[test]
    fn test_resolve_saved_stacker_base_url_falls_back_to_default() {
        let creds = StoredCredentials {
            access_token: "token".to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            email: Some("user@example.com".to_string()),
            server_url: None,
            org: None,
            domain: None,
        };

        assert_eq!(
            resolve_saved_stacker_base_url(&creds),
            stacker_client::DEFAULT_STACKER_URL
        );
    }

    #[test]
    fn test_ensure_remote_cloud_credentials_available_accepts_saved_cloud_id() {
        let env_creds = serde_json::Map::new();
        assert!(ensure_remote_cloud_credentials_available(Some(12), "htz", &env_creds).is_ok());
    }

    #[test]
    fn test_ensure_remote_cloud_credentials_available_accepts_env_token() {
        let mut env_creds = serde_json::Map::new();
        env_creds.insert(
            "cloud_token".to_string(),
            serde_json::Value::String("token".to_string()),
        );
        assert!(ensure_remote_cloud_credentials_available(None, "htz", &env_creds).is_ok());
    }

    #[test]
    fn test_ensure_remote_cloud_credentials_available_fails_without_saved_or_env_creds() {
        let env_creds = serde_json::Map::new();
        let err = ensure_remote_cloud_credentials_available(None, "htz", &env_creds).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("No saved cloud credentials were found"));
        assert!(msg.contains("HCLOUD_TOKEN"));
    }

    #[test]
    fn test_canonicalize_registry_server_maps_docker_hub_urls_to_docker_io() {
        assert_eq!(
            canonicalize_registry_server("https://index.docker.io/v1/".to_string()),
            "docker.io"
        );
        assert_eq!(
            canonicalize_registry_server("https://registry-1.docker.io".to_string()),
            "docker.io"
        );
        assert_eq!(
            canonicalize_registry_server("hub.docker.com".to_string()),
            "docker.io"
        );
    }

    #[test]
    fn test_resolve_docker_registry_credentials_defaults_to_docker_io_when_auth_present() {
        let config = ConfigBuilder::new()
            .name("private-app")
            .registry(RegistryConfig {
                username: Some("syncopia-user".to_string()),
                password: Some("secret".to_string()),
                server: None,
            })
            .build()
            .unwrap();

        let creds = resolve_docker_registry_credentials(&config);
        assert_eq!(
            creds.get("docker_username").and_then(|v| v.as_str()),
            Some("syncopia-user")
        );
        assert_eq!(
            creds.get("docker_password").and_then(|v| v.as_str()),
            Some("secret")
        );
        assert_eq!(
            creds.get("docker_registry").and_then(|v| v.as_str()),
            Some("docker.io")
        );
    }

    #[test]
    fn test_resolve_docker_registry_credentials_sends_empty_when_no_config() {
        let config = ConfigBuilder::new().name("public-app").build().unwrap();

        let creds = resolve_docker_registry_credentials(&config);
        assert!(creds.get("docker_username").is_none());
        assert!(creds.get("docker_password").is_none());
        assert_eq!(
            creds.get("docker_registry").and_then(|v| v.as_str()),
            Some("")
        );
    }

    #[test]
    fn test_cloud_deploy_runs_install_container() {
        let config = sample_cloud_config();
        let context = sample_context(false);
        let executor = MockExecutor::success();
        let strategy = CloudDeploy;

        let result = strategy.deploy(&config, &context, &executor).unwrap();
        assert_eq!(result.target, DeployTarget::Cloud);

        let (program, args) = executor.last_call();
        assert_eq!(program, "docker");
        assert!(args.contains(&"run".to_string()));
        assert!(args.contains(&DEFAULT_INSTALL_IMAGE.to_string()));
        assert!(args.contains(&"apply".to_string()));
    }

    #[test]
    fn test_cloud_deploy_dry_run_uses_plan() {
        let config = sample_cloud_config();
        let context = sample_context(true);
        let executor = MockExecutor::success();
        let strategy = CloudDeploy;

        strategy.deploy(&config, &context, &executor).unwrap();

        let args = executor.last_args();
        assert!(args.contains(&"plan".to_string()));
        assert!(!args.contains(&"apply".to_string()));
    }

    #[test]
    fn test_server_deploy_validates_host() {
        let config = ConfigBuilder::new().name("no-server").build().unwrap();
        let strategy = ServerDeploy;
        let result = strategy.validate(&config);
        assert!(result.is_err());
    }

    #[test]
    fn test_server_deploy_has_host_passes() {
        let config = sample_server_config();
        let strategy = ServerDeploy;
        assert!(strategy.validate(&config).is_ok());
    }

    #[test]
    fn test_server_deploy_sets_env_vars() {
        let config = sample_server_config();
        let context = sample_context(false);
        let cmd = InstallContainerCommand::from_config(&config, &context, InstallAction::Apply);
        let args = args_as_string(&cmd.build_args());

        assert!(args.contains("-e SERVER_HOST=192.168.1.100"));
        assert!(args.contains("-e SERVER_USER=deploy"));
        assert!(args.contains("-e SERVER_PORT=22"));
    }

    #[test]
    fn test_extract_server_ip_from_terraform_output() {
        let stdout = "Apply complete!\n\nOutputs:\n\nserver_ip = \"203.0.113.42\"\n";
        assert_eq!(extract_server_ip(stdout), Some("203.0.113.42".to_string()));
    }

    #[test]
    fn test_extract_server_ip_public_ip() {
        let stdout = "public_ip = 10.0.0.5\n";
        assert_eq!(extract_server_ip(stdout), Some("10.0.0.5".to_string()));
    }

    #[test]
    fn test_extract_server_ip_none() {
        assert_eq!(extract_server_ip("no ip here"), None);
    }

    #[test]
    fn test_strategy_for_factory() {
        // Verify the factory returns something for each variant (no panic).
        let _ = strategy_for(&DeployTarget::Local);
        let _ = strategy_for(&DeployTarget::Cloud);
        let _ = strategy_for(&DeployTarget::Server);
    }

    #[test]
    fn test_install_action_as_str() {
        assert_eq!(InstallAction::Plan.as_str(), "plan");
        assert_eq!(InstallAction::Apply.as_str(), "apply");
        assert_eq!(InstallAction::Destroy.as_str(), "destroy");
    }

    #[test]
    fn test_command_output_success() {
        let output = CommandOutput {
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
        };
        assert!(output.success());

        let output = CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "fail".to_string(),
        };
        assert!(!output.success());
    }

    #[test]
    fn test_install_command_remove_after_default() {
        let cmd = InstallContainerCommand::new(None);
        let args = cmd.build_args();
        assert!(args.contains(&"--rm".to_string()));
    }

    #[test]
    fn test_install_command_no_remove() {
        let cmd = InstallContainerCommand::new(None).remove_after(false);
        let args = cmd.build_args();
        assert!(!args.contains(&"--rm".to_string()));
    }

    // ── Port-conflict preflight helpers ─────────────────

    #[test]
    fn test_parse_compose_host_port_string_host_container() {
        let v = serde_yaml::Value::String("3000:3000".to_string());
        assert_eq!(
            parse_compose_host_port(&v, &std::collections::HashMap::new()),
            Some("3000".to_string())
        );
    }

    #[test]
    fn test_parse_compose_host_port_string_ip_host_container() {
        let v = serde_yaml::Value::String("127.0.0.1:8080:80".to_string());
        assert_eq!(
            parse_compose_host_port(&v, &std::collections::HashMap::new()),
            Some("8080".to_string())
        );
    }

    #[test]
    fn test_parse_compose_host_port_mapping() {
        let mut m = serde_yaml::Mapping::new();
        m.insert(
            serde_yaml::Value::String("published".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(3000u64)),
        );
        m.insert(
            serde_yaml::Value::String("target".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(3000u64)),
        );
        let v = serde_yaml::Value::Mapping(m);
        assert_eq!(
            parse_compose_host_port(&v, &std::collections::HashMap::new()),
            Some("3000".to_string())
        );
    }

    #[test]
    fn test_parse_compose_host_port_container_only() {
        // Port without host binding: "3000" → no host port to parse
        let v = serde_yaml::Value::String("3000".to_string());
        assert_eq!(
            parse_compose_host_port(&v, &std::collections::HashMap::new()),
            None
        );
    }

    // ── Port-spec normalization: ranges & ${VAR} expansion ─────────

    #[test]
    fn test_expand_host_ports_single() {
        assert_eq!(expand_host_ports("3000"), vec![3000u16]);
        assert_eq!(expand_host_ports(" 80 "), vec![80u16]);
    }

    #[test]
    fn test_expand_host_ports_range() {
        assert_eq!(
            expand_host_ports("8100-8105"),
            vec![8100u16, 8101, 8102, 8103, 8104, 8105]
        );
        assert_eq!(expand_host_ports("9000-9000"), vec![9000u16]);
    }

    #[test]
    fn test_expand_host_ports_garbage_is_skipped_not_probed() {
        // These are the exact strings the old preflight fed to bind():
        // each produced an invalid address, always errored, and was reported
        // as "already allocated". They must expand to NOTHING now.
        assert!(expand_host_ports("-7130}").is_empty());
        assert!(expand_host_ports("8100-8105x").is_empty());
        assert!(expand_host_ports("${APP_PORT}").is_empty());
        assert!(expand_host_ports("").is_empty());
        assert!(expand_host_ports("70000").is_empty()); // out of u16 range
    }

    #[test]
    fn test_expand_host_ports_range_cap() {
        // A pathological range must not expand into 65k probes.
        assert!(expand_host_ports("1-65535").is_empty());
        assert_eq!(expand_host_ports("1-1024").len(), 1024); // fits the cap
        assert!(expand_host_ports("1-1100").is_empty()); // over the cap
    }

    #[test]
    fn test_resolve_port_spec_vars_default_form() {
        let env = std::collections::HashMap::new();
        // unset variable → default is used
        assert_eq!(
            resolve_port_spec_vars("${STACKER_TEST_UNSET_XYZ:-7130}", &env),
            Some("7130".to_string())
        );
        // unset variable, dash form
        assert_eq!(
            resolve_port_spec_vars("${STACKER_TEST_UNSET_XYZ-7131}", &env),
            Some("7131".to_string())
        );
        // plain text untouched
        assert_eq!(
            resolve_port_spec_vars("8080:80", &env),
            Some("8080:80".to_string())
        );
    }

    #[test]
    fn test_resolve_port_spec_vars_from_dotenv() {
        let mut env = std::collections::HashMap::new();
        env.insert("APP_PORT".to_string(), "7130".to_string());
        assert_eq!(
            resolve_port_spec_vars("${APP_PORT}:7130", &env),
            Some("7130:7130".to_string())
        );
        assert_eq!(
            resolve_port_spec_vars("${APP_PORT:-9999}:7130", &env),
            Some("7130:7130".to_string())
        );
    }

    #[test]
    fn test_resolve_port_spec_vars_unresolvable_is_none() {
        let env = std::collections::HashMap::new();
        // No default, not set anywhere → None (caller skips the port).
        assert_eq!(
            resolve_port_spec_vars("${STACKER_TEST_UNSET_XYZ}:80", &env),
            None
        );
        assert_eq!(
            resolve_port_spec_vars("$STACKER_TEST_UNSET_XYZ:80", &env),
            None
        );
        // ${VAR:?err} with unset var → None (compose would abort; we skip).
        assert_eq!(
            resolve_port_spec_vars("${STACKER_TEST_UNSET_XYZ:?required}:80", &env),
            None
        );
    }

    #[test]
    fn test_parse_compose_host_port_resolves_default_expansion() {
        // Regression: the old parser split this on ':' FIRST and returned the
        // literal "-7130}" as the host port.
        let env = std::collections::HashMap::new();
        let v = serde_yaml::Value::String("${APP_PORT:-7130}:7130".to_string());
        assert_eq!(parse_compose_host_port(&v, &env), Some("7130".to_string()));
    }

    #[test]
    fn test_parse_compose_host_port_unresolvable_var_is_none() {
        let env = std::collections::HashMap::new();
        let v = serde_yaml::Value::String("${STACKER_TEST_UNSET_XYZ}:7130".to_string());
        assert_eq!(parse_compose_host_port(&v, &env), None);
    }

    #[test]
    fn test_collect_compose_host_port_services_expands_range_and_env() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            r#"
services:
  middlemanager:
    image: foo
    ports:
      - "8100-8102:8100-8102"
  app:
    image: bar
    ports:
      - "${{STACKER_TEST_UNSET_XYZ:-7130}}:7130"
"#
        )
        .unwrap();
        let pairs = collect_compose_host_port_services(tmp.path());
        let ports: Vec<&str> = pairs.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(ports, vec!["8100", "8101", "8102", "7130"]);
    }

    /// First port of `len` consecutive ports that are free right now on
    /// 0.0.0.0, searched below the Linux ephemeral range (32768-60999) so the
    /// kernel does not hand them out to outgoing connections meanwhile.
    /// Panics when no such range exists: a test must not pass on a skipped
    /// precondition.
    fn free_contiguous_port_range_below_ephemeral(len: u16) -> u16 {
        const LOW: u16 = 20000;
        const HIGH: u16 = 32768;
        // Start at a per-process offset so parallel test processes using
        // this helper do not all probe the same ports first.
        let span = (HIGH - LOW) / len;
        let start_slot = (std::process::id() % u32::from(span)) as u16;
        for i in 0..span {
            let first = LOW + ((start_slot + i) % span) * len;
            let all_free = (first..first + len)
                .all(|port| std::net::TcpListener::bind(("0.0.0.0", port)).is_ok());
            if all_free {
                return first;
            }
        }
        panic!("no {len} consecutive free TCP ports in {LOW}..{HIGH} on this host");
    }

    #[test]
    fn test_check_local_host_port_conflicts_range_spec_no_false_positive() {
        use std::io::Write;
        // A range spec on FREE ports must not be reported as a conflict —
        // this is the exact druid repro (BUGS.md §5).
        //
        // The range is probed at test time and taken below 32768: a fixed high
        // range (59110-59115) sits inside the Linux ephemeral port range
        // (32768-60999), where any outgoing connection on the machine can
        // hold one of the ports, and that is then — correctly — reported.
        let first = free_contiguous_port_range_below_ephemeral(6);
        let last = first + 5;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"{first}-{last}:8100-8105\"\n"
        )
        .unwrap();
        // None of first..=last is bound by this test; MockExecutor returns
        // empty `docker compose ps` output (no own containers).
        let executor = MockExecutor::success_with_stdout("");
        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        assert!(
            conflicts.is_empty(),
            "free range must not be reported as a conflict: {:?}",
            conflicts
        );
    }

    #[test]
    fn test_check_local_host_port_conflicts_range_reports_only_real_occupant() {
        use std::io::Write;
        // Occupy ONE port inside a declared range; only that port may be
        // reported (and by name). 59103 is a fixed high port — if it's taken
        // by something else on the machine the assertion still holds, since
        // whoever holds it is exactly the kind of external owner we flag.
        let listener = match std::net::TcpListener::bind("0.0.0.0:59103") {
            Ok(l) => l,
            Err(_) => return, // port unavailable on this machine — skip
        };

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"59100-59105:8100-8105\"\n"
        )
        .unwrap();
        let executor = MockExecutor::success_with_stdout("");
        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        drop(listener);
        assert_eq!(
            conflicts.len(),
            1,
            "exactly the occupied port: {:?}",
            conflicts
        );
        assert!(
            conflicts[0].contains("59103"),
            "conflict must name 59103: {:?}",
            conflicts
        );
    }

    #[test]
    fn test_check_local_host_port_conflicts_default_expansion_free_port() {
        use std::io::Write;
        // ${VAR:-default} resolving to a free port → no conflict (the
        // insforge repro, BUGS.md §6: used to report "port -7130} occupied").
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  app:\n    image: nginx\n    ports:\n      - \"${{STACKER_TEST_UNSET_XYZ:-59110}}:7130\"\n"
        )
        .unwrap();
        let executor = MockExecutor::success_with_stdout("");
        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        assert!(
            conflicts.is_empty(),
            "unresolvable-or-default spec must not conflict: {:?}",
            conflicts
        );
    }

    #[test]
    fn test_check_local_host_port_conflicts_unresolvable_var_skipped() {
        use std::io::Write;
        // `${VAR}` with no default and nowhere set → skip the spec entirely
        // (compose will fail with its own clear error at up-time).
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  app:\n    image: nginx\n    ports:\n      - \"${{STACKER_TEST_UNSET_XYZ}}:7130\"\n"
        )
        .unwrap();
        let executor = MockExecutor::success_with_stdout("");
        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        assert!(
            conflicts.is_empty(),
            "unresolvable var must be skipped, not probed: {:?}",
            conflicts
        );
    }

    #[test]
    fn test_collect_compose_host_port_services() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            r#"
services:
  web:
    image: nginx
    ports:
      - "8080:80"
  api:
    image: myapp
    ports:
      - "127.0.0.1:9000:9000"
"#
        )
        .unwrap();
        let pairs = collect_compose_host_port_services(tmp.path());
        let ports: Vec<&str> = pairs.iter().map(|(p, _)| p.as_str()).collect();
        assert!(ports.contains(&"8080"), "expected 8080");
        assert!(ports.contains(&"9000"), "expected 9000");
    }

    #[test]
    fn test_extract_port_from_docker_ps_entry_standard() {
        assert_eq!(
            extract_port_from_docker_ps_entry("0.0.0.0:3000->3000/tcp"),
            Some("3000".to_string())
        );
    }

    #[test]
    fn test_extract_port_from_docker_ps_entry_ipv6() {
        assert_eq!(
            extract_port_from_docker_ps_entry(":::8080->8080/tcp"),
            Some("8080".to_string())
        );
    }

    #[test]
    fn test_extract_port_from_docker_ps_entry_container_only() {
        assert_eq!(extract_port_from_docker_ps_entry("3000/tcp"), None);
    }

    #[test]
    fn test_check_local_host_port_conflicts_free_port() {
        use std::io::{Seek, Write};
        // Use a high ephemeral port unlikely to be occupied by another process.
        // The bind→drop→re-check sequence is inherently racy in a parallel test
        // suite (another test can grab the released ephemeral port in between),
        // so retry with a fresh port before declaring failure.
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        for attempt in 0..5 {
            let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
            let free_port = listener.local_addr().unwrap().port();
            drop(listener); // release it

            tmp.as_file_mut()
                .set_len(0)
                .and_then(|_| tmp.as_file_mut().seek(std::io::SeekFrom::Start(0)))
                .unwrap();
            write!(
                tmp,
                "services:\n  web:\n    image: nginx\n    ports:\n      - \"{}:80\"\n",
                free_port
            )
            .unwrap();

            let executor = MockExecutor::success();
            let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
            if conflicts.is_empty() {
                return;
            }
            assert!(
                attempt < 4,
                "expected no conflicts for free port {} after {} attempts: {:?}",
                free_port,
                attempt + 1,
                conflicts
            );
        }
    }

    #[test]
    fn test_check_local_host_port_conflicts_own_container_excluded() {
        use std::io::Write;

        // Occupy a port to simulate an existing container
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Keep listener alive — port IS occupied

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"{}:80\"\n",
            port
        )
        .unwrap();

        // Simulate `docker compose ps` reporting the same port as owned by us
        let ps_output = format!("0.0.0.0:{}->80/tcp", port);
        let executor = MockExecutor::success_with_stdout(&ps_output);

        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        drop(listener);
        assert!(
            conflicts.is_empty(),
            "port owned by our own compose project should not be flagged: {:?}",
            conflicts
        );
    }

    #[test]
    fn test_check_local_host_port_conflicts_external_conflict() {
        use std::io::Write;

        // Occupy a port to simulate an external process
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Keep listener alive — port IS occupied by external

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"{}:80\"\n",
            port
        )
        .unwrap();

        // Simulate `docker compose ps` returning empty (no own containers on this port)
        let executor = MockExecutor::success_with_stdout("");

        let conflicts = check_local_host_port_conflicts(tmp.path(), "myproject", &executor);
        drop(listener);
        assert!(
            !conflicts.is_empty(),
            "external port conflict should be reported"
        );
        assert!(
            conflicts[0].contains(&port.to_string()),
            "conflict message should mention the port"
        );
    }

    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
    // Port conflict detection in install-container output
    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

    #[test]
    fn test_detect_port_conflicts_in_output_bind_error() {
        let stderr = "Error response from daemon: driver failed programming external connectivity on endpoint nginx-proxy-manager (abc123): Bind for 0.0.0.0:80 failed: port is already allocated";
        let hints = detect_port_conflicts_in_output(stderr, "");
        assert!(
            !hints.is_empty(),
            "should detect port conflict from Bind error"
        );
        assert!(
            hints.iter().any(|h| h.contains("80")),
            "should include port 80 in hints: {:?}",
            hints
        );
    }

    #[test]
    fn test_detect_port_conflicts_in_output_already_allocated() {
        let stderr = "Error: failed to start container: port 443 is already allocated";
        let hints = detect_port_conflicts_in_output(stderr, "");
        assert!(!hints.is_empty(), "should detect port conflict");
        assert!(
            hints.iter().any(|h| h.contains("443")),
            "should include port 443 in hints: {:?}",
            hints
        );
    }

    #[test]
    fn test_detect_port_conflicts_in_output_stdout() {
        // Docker sometimes emits port errors on stdout instead of stderr
        let stdout = "Container nginx-proxy-manager  Starting\nError response from daemon: driver failed programming external connectivity on endpoint nginx-proxy-manager: Bind for 0.0.0.0:8080 failed: port is already allocated";
        let hints = detect_port_conflicts_in_output("", stdout);
        assert!(!hints.is_empty(), "should detect port conflict from stdout");
        assert!(
            hints.iter().any(|h| h.contains("8080")),
            "should include port 8080: {:?}",
            hints
        );
    }

    // BUGS.md #20: a port held by the stack being deployed is not a conflict —
    // `docker compose up` replaces those containers. The live shape (2026-11-13):
    // docker-proxy holds 5678 for the shipped stack's own `project-n8n-1`,
    // labelled `my.stacker.service=n8n`, and the deploy paused anyway.
    #[test]
    fn test_classify_remote_conflicts_ignores_the_stacks_own_containers() {
        let output = "__LISTENERS__\n\
docker-proxy\t0.0.0.0:5678\n\
__CONTAINERS__\nn8n\tproject-n8n-1\t0.0.0.0:5678->5678/tcp\n";
        let services = vec![("5678".to_string(), "n8n".to_string())];
        let conflicts = classify_remote_conflicts(&services, output, "root@host");
        assert!(
            conflicts.is_empty(),
            "own container is replaceable: {conflicts:?}"
        );
    }

    #[test]
    fn test_classify_remote_conflicts_flags_foreign_containers_and_host_processes() {
        let output = "__LISTENERS__\n\
nginx\t0.0.0.0:8080\n\
docker-proxy\t0.0.0.0:5678\n\
__CONTAINERS__\n\tleftover-n8n-1\t0.0.0.0:5678->5678/tcp\n\
other\tsomeone-elses-1\t0.0.0.0:8080->80/tcp\n";
        let services = vec![
            ("5678".to_string(), "n8n".to_string()),
            ("8080".to_string(), "n8n".to_string()),
        ];
        let conflicts = classify_remote_conflicts(&services, output, "root@host");
        assert_eq!(conflicts.len(), 2, "{conflicts:?}");
        assert!(
            conflicts.iter().any(|c| c.contains("5678")),
            "{conflicts:?}"
        );
        assert!(
            conflicts.iter().any(|c| c.contains("8080")),
            "{conflicts:?}"
        );
    }

    #[test]
    fn test_classify_remote_conflicts_accepts_netstat_style_listeners() {
        let output = "__LISTENERS__\n\
3651988/nginx\t0.0.0.0:8080\n\
__CONTAINERS__\n";
        let services = vec![("8080".to_string(), "n8n".to_string())];
        let conflicts = classify_remote_conflicts(&services, output, "root@host");
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    }

    #[test]
    fn test_detect_port_conflicts_in_output_no_conflict() {
        let stderr = "Build failed: could not resolve dependency";
        let hints = detect_port_conflicts_in_output(stderr, "");
        assert!(hints.is_empty(), "should not flag non-port errors");
    }

    /// Exact Ansible preflight_port_conflicts.yml failure (exit 42): the
    /// PRECHECK_PORT_CONFLICT marker when ingress ports 80/443/81 are taken
    /// on the target host (here by a caddy container).
    const PRECHECK_PORT_CONFLICT_ANSIBLE_ERROR: &str = r#"fatal: [46.224.127.228]: FAILED! => {"changed": false, "cmd": "...", "failed_when_result": true, "msg": "non-zero return code", "rc": 42, "stderr": "", "stdout": "PRECHECK_PORT_CONFLICT\nRequired ingress ports 80, 443, or 81 are already occupied.\nlisteners:\nLISTEN 0      4096   0.0.0.0:80  0.0.0.0:* users:((\"docker-proxy\",pid=3651988,fd=8))\ndocker_ps:\ncaddy\t0.0.0.0:80->80/tcp, 0.0.0.0:443->443/tcp"}"#;

    #[test]
    fn test_detect_port_conflicts_in_output_precheck_marker() {
        // Regression: the ingress-port precheck marker returned no hints, so
        // legacy payloads without error_kind were left unclassified and the
        // CLI printed "An unclassified internal error occurred".
        let hints = detect_port_conflicts_in_output("", PRECHECK_PORT_CONFLICT_ANSIBLE_ERROR);
        assert!(
            !hints.is_empty(),
            "should detect port conflict from precheck marker"
        );
    }

    #[test]
    fn test_detect_port_conflicts_in_output_precheck_marker_lists_ingress_ports() {
        let hints = detect_port_conflicts_in_output("", PRECHECK_PORT_CONFLICT_ANSIBLE_ERROR);
        let joined = hints.join("\n");
        assert!(
            joined.contains("80") && joined.contains("443"),
            "should list the occupied ingress ports: {joined}"
        );
    }

    #[test]
    fn test_format_preflight_port_conflicts() {
        let conflicts = vec![
            "port 80 (service 'nginx') is already occupied".to_string(),
            "port 443 (service 'nginx') is already occupied".to_string(),
        ];
        let msg = format_preflight_port_conflicts("server", &conflicts);
        assert!(msg.contains("server"), "should mention target: {}", msg);
        assert!(msg.contains("port 80"), "should mention port 80: {}", msg);
        assert!(msg.contains("port 443"), "should mention port 443: {}", msg);
        assert!(
            msg.contains("stacker.yml"),
            "should refer to stacker.yml: {}",
            msg
        );
    }

    #[test]
    fn test_check_remote_host_port_conflicts_empty_compose() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(tmp, "version: '3'\n# no services with ports\n").unwrap();
        // No SSH should be called since there are no ports to check
        let conflicts = check_remote_host_port_conflicts(
            tmp.path(),
            "user@fakehost",
            &["-i", "/dev/null", "-p", "22"],
        );
        assert!(
            conflicts.is_empty(),
            "empty compose should have no conflicts"
        );
    }

    #[test]
    fn test_check_remote_host_port_conflicts_ssh_unreachable_is_silent() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(
            tmp,
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"8080:80\"\n"
        )
        .unwrap();
        // Use an unreachable host — function MUST NOT panic, just return empty
        let conflicts = check_remote_host_port_conflicts(
            tmp.path(),
            "nobody@nonexistent.invalid",
            &["-i", "/dev/null", "-p", "22", "-o", "ConnectTimeout=1"],
        );
        assert!(
            conflicts.is_empty(),
            "unreachable SSH should return empty (best-effort): {:?}",
            conflicts
        );
    }

    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
    // Security-audit follow-up tests — CommandExecutor timeout.
    //
    // These tests are written FIRST (TDD). They MUST fail against the
    // current `execute_with_timeout` default impl, which uses
    // `std::thread::scope` around a blocking `Command::output()` — the
    // scope joins on exit, so even when `recv_timeout` fires the closure
    // does not return until the child process exits. Net effect: the
    // "300-second timeout" is cosmetic.
    //
    // After the fix (Phase 4 of the plan), `execute_with_timeout` (or its
    // successor `execute_hook`) must spawn a `Child`, poll deadline with
    // `try_wait`, and `child.kill()` on miss — these tests then turn green
    // in ~3 seconds for a 30-second sleep with a 2-second budget.
    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

    /// C2: a real timeout must actually terminate the child process and
    /// return within the timeout budget — NOT block until the child
    /// finishes naturally.
    ///
    /// Marked `#[ignore]` because it spawns a real `sleep 30`. Run with:
    ///     cargo test -p stacker --lib test_execute_with_timeout_actually_terminates_child -- --ignored --nocapture
    #[test]
    #[ignore]
    fn test_execute_with_timeout_actually_terminates_child() {
        use std::time::{Duration, Instant};

        let executor = ShellExecutor;
        let timeout = Duration::from_secs(2);
        let started = Instant::now();
        let result = executor.execute_with_timeout("sleep", &["30"], timeout, None);
        let elapsed = started.elapsed();

        // The call must error on timeout.
        assert!(
            result.is_err(),
            "execute_with_timeout must return Err on timeout, got Ok"
        );

        // Wall-clock must be within ~3s — significantly less than the
        // 30s sleep. With the buggy `thread::scope` implementation this
        // assertion fires because elapsed ≈ 30s.
        assert!(
            elapsed < Duration::from_secs(5),
            "execute_with_timeout must terminate the child within timeout budget; \
             actual elapsed = {:?} (sleep child should have been killed)",
            elapsed
        );
    }

    /// Phase 8b: a hook that emits far more stdout than the pipe-level
    /// OOM cap must NOT be captured verbatim into memory. After the
    /// bounded-pipe-reader lands, captured stdout is at or under the
    /// pipe cap regardless of how much the child wrote.
    ///
    /// Marked `#[ignore]` because it spawns a real shell child that
    /// dumps ~10 MiB of data. Run with:
    ///     cargo test -p stacker --lib test_execute_with_timeout_caps_large_stdout -- --ignored --nocapture
    #[test]
    #[ignore]
    fn test_execute_with_timeout_caps_large_stdout() {
        use std::time::Duration;

        let executor = ShellExecutor;
        // Emit ~10 MiB of ASCII bytes on stdout — well above the 1 MiB+slack
        // pipe cap the bounded reader enforces.
        let result = executor
            .execute_with_timeout(
                "sh",
                &[
                    "-c",
                    // 10 * 1024 * 1024 = 10485760 bytes of 'A' + newline.
                    "yes A | head -c 10485760",
                ],
                Duration::from_secs(20),
                None,
            )
            .expect("execute_with_timeout should complete despite large stdout");

        assert_eq!(result.exit_code, 0, "child must exit 0");
        assert!(
            result.stdout.len() <= HOOK_PIPE_OUTPUT_MAX_BYTES,
            "captured stdout must be capped at or below HOOK_PIPE_OUTPUT_MAX_BYTES ({}), \
             got {} bytes — bounded pipe reader is not enforcing the OOM defence",
            HOOK_PIPE_OUTPUT_MAX_BYTES,
            result.stdout.len(),
        );
    }

    /// Phase 8b sibling: same guarantee for stderr. A hostile hook can
    /// pick either channel; both must be bounded.
    #[test]
    #[ignore]
    fn test_execute_with_timeout_caps_large_stderr() {
        use std::time::Duration;

        let executor = ShellExecutor;
        let result = executor
            .execute_with_timeout(
                "sh",
                &["-c", "yes A | head -c 10485760 >&2"],
                Duration::from_secs(20),
                None,
            )
            .expect("execute_with_timeout should complete despite large stderr");

        assert_eq!(result.exit_code, 0);
        assert!(
            result.stderr.len() <= HOOK_PIPE_OUTPUT_MAX_BYTES,
            "captured stderr must be capped at or below HOOK_PIPE_OUTPUT_MAX_BYTES ({}), \
             got {} bytes",
            HOOK_PIPE_OUTPUT_MAX_BYTES,
            result.stderr.len(),
        );
    }

    /// Phase 8b hang-defence: writing past the OS pipe buffer without a
    /// concurrent reader hangs the child on write. This test proves the
    /// bounded reader drains both pipes concurrently so the child can
    /// exit even when its output exceeds the cap by orders of magnitude.
    ///
    /// If this test hangs (rather than fails), the fix is missing the
    /// "keep reading past the cap into /dev/null" drain step.
    #[test]
    #[ignore]
    fn test_execute_with_timeout_drains_past_cap_so_child_exits() {
        use std::time::{Duration, Instant};

        let executor = ShellExecutor;
        // ~50 MiB — well past any reasonable pipe cap and past the OS
        // pipe buffer (usually 64 KiB), so without concurrent draining
        // the child would block on write forever.
        let started = Instant::now();
        let result = executor
            .execute_with_timeout(
                "sh",
                &["-c", "yes A | head -c 52428800"],
                Duration::from_secs(30),
                None,
            )
            .expect("child must complete even with 50 MiB of stdout");
        let elapsed = started.elapsed();

        assert_eq!(result.exit_code, 0);
        // 50 MiB / plausible RAM bandwidth should be seconds, not
        // minutes. If we ever get close to the 30s timeout, the drain
        // is not happening concurrently.
        assert!(
            elapsed < Duration::from_secs(20),
            "child took {:?} to complete a 50 MiB dump — drain is not \
             running concurrently with try_wait",
            elapsed
        );
    }

    /// C2 sibling: when a child process is timed out, a follow-up call
    /// to the same executor must succeed promptly — no zombie state,
    /// no thread leak that holds resources.
    ///
    /// Marked `#[ignore]` for the same reason.
    #[test]
    #[ignore]
    fn test_executor_remains_usable_after_timeout() {
        use std::time::{Duration, Instant};

        let executor = ShellExecutor;
        let _ = executor.execute_with_timeout("sleep", &["10"], Duration::from_secs(1), None);

        // Now run a quick command and assert it completes quickly.
        let started = Instant::now();
        let result = executor.execute("/bin/sh", &["-c", "echo ok"]);
        let elapsed = started.elapsed();

        assert!(result.is_ok(), "Follow-up exec must succeed: {:?}", result);
        let output = result.unwrap();
        assert_eq!(output.exit_code, 0);
        assert!(
            elapsed < Duration::from_secs(2),
            "Follow-up exec must run promptly, elapsed = {:?}",
            elapsed
        );
    }
}
